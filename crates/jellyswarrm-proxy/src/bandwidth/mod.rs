//! How fast devices, Jellyswarrm and backends reach each other.
//!
//! Transfers and playback reports leave passive, best-effort observations.
//! [`BandwidthService`] keeps the latest one per connection and source, and
//! answers with the one that describes each connection best.
use std::collections::{BTreeMap, HashMap};

use jellyswarrm_media::ServerId;
use sqlx::{query::Query, sqlite::SqliteArguments, FromRow, Sqlite, SqlitePool};
use tokio::task::JoinHandle;

use crate::{
    auth::service::AuthorizationSession, domain::user_id::UserId, protocol::caller::Device,
    servers::Server,
};

mod meter;
mod redirect;

/// Where an estimate comes from, and so how far it can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
pub(crate) enum Signal {
    /// Time between two requests of the client's own speed test.
    #[sqlx(rename = "Test interval")]
    TestInterval,
    /// Time Jellyswarrm needed to send a speed test reply.
    #[sqlx(rename = "Test send")]
    TestSend,
    /// A proxied stream, which the backend can slow down as well.
    #[sqlx(rename = "Proxy send")]
    ProxySend,
    /// A transfer from a backend to Jellyswarrm.
    Backend,
    /// How fast a player filled its buffer straight from a backend.
    #[sqlx(rename = "Buffer growth")]
    BufferGrowth,
    /// Playback kept up, so the connection is at least this fast.
    #[sqlx(rename = "Playback floor")]
    PlaybackFloor,
    /// The same for a transcode, assuming it reaches its target bitrate.
    #[sqlx(rename = "Transcode floor")]
    TranscodeFloor,
    /// Played from the buffer. The connection's speed is unknown.
    #[sqlx(rename = "Buffered playback")]
    BufferedPlayback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct Estimate {
    pub(crate) bps: i64,
    /// In seconds.
    pub(crate) age: i64,
    pub(crate) signal: Signal,
}

impl Estimate {
    /// Whether this still says more about a connection than a newer estimate.
    fn outlives(self, newer: Self) -> bool {
        use Signal::*;
        match (self.signal, newer.signal) {
            (TestInterval, TestSend | ProxySend) | (TestSend, ProxySend) => true,
            (BufferGrowth, PlaybackFloor | TranscodeFloor) => self.bps >= newer.bps,
            (BufferGrowth | PlaybackFloor | TranscodeFloor, BufferedPlayback) => true,
            _ => false,
        }
    }
}

/// What the recent connections of one device achieved.
pub(crate) struct DeviceSpeeds {
    pub(crate) name: String,
    /// To Jellyswarrm. Applies to everything that is proxied.
    pub(crate) proxy: Option<Estimate>,
    /// Straight to a backend in redirect mode.
    pub(crate) direct: HashMap<ServerId, Estimate>,
}

#[derive(sqlx::FromRow)]
struct Row {
    device_id: String,
    device: String,
    server_id: Option<i64>,
    #[sqlx(flatten)]
    estimate: Estimate,
}

pub(crate) struct BandwidthService {
    pool: SqlitePool,
    tests: meter::ClientTests,
    plays: redirect::Plays,
}

impl BandwidthService {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            tests: meter::client_tests(),
            plays: redirect::plays(),
        }
    }

    /// The user's devices of the last 24 hours, by client device ID.
    pub(crate) async fn devices(
        &self,
        user: &UserId,
    ) -> Result<BTreeMap<String, DeviceSpeeds>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT device_id, device, server_id, signal, bps, unixepoch() - updated AS age
             FROM bandwidth_profiles WHERE user_id = ? AND updated >= unixepoch() - 86400
             ORDER BY updated DESC",
        )
        .bind(user)
        .fetch_all(&self.pool)
        .await?;
        let mut devices = BTreeMap::new();
        // Skips signals that only another version knows.
        for row in rows.iter().filter_map(|row| Row::from_row(row).ok()) {
            let device = devices
                .entry(row.device_id)
                .or_insert_with(|| DeviceSpeeds {
                    name: row.device,
                    proxy: None,
                    direct: HashMap::new(),
                });
            let older = row.estimate;
            let best = match row.server_id {
                Some(server) if older.signal != Signal::ProxySend => {
                    device.direct.entry(ServerId::new(server)).or_insert(older)
                }
                _ => device.proxy.get_or_insert(older),
            };
            if older.outlives(*best) {
                *best = older;
            }
        }
        Ok(devices)
    }

    /// How fast Jellyswarrm reached each backend in the last 24 hours.
    pub(crate) async fn backends(&self) -> Result<HashMap<ServerId, Estimate>, sqlx::Error> {
        let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT server_id, bps, unixepoch() - updated FROM backend_bandwidth
             WHERE updated >= unixepoch() - 86400",
        )
        .fetch_all(&self.pool)
        .await?;
        let signal = Signal::Backend;
        Ok(rows
            .into_iter()
            .map(|(server, bps, age)| (ServerId::new(server), Estimate { bps, age, signal }))
            .collect())
    }

    pub(crate) fn record_backend(&self, server: ServerId, bps: i64) -> JoinHandle<()> {
        self.save(
            sqlx::query(
                "INSERT INTO backend_bandwidth(server_id, bps) VALUES (?, ?)
                 ON CONFLICT(server_id) DO UPDATE SET bps = excluded.bps, updated = unixepoch()",
            )
            .bind(server.as_i64())
            .bind(bps),
        )
    }

    /// `server` is `None` for speed tests, which end at Jellyswarrm.
    fn record(
        &self,
        session: &AuthorizationSession,
        server: Option<&Server>,
        signal: Signal,
        bps: i64,
    ) {
        let device = &session.device;
        if !Device::has_known_device_id(&device.device_id) {
            return;
        }
        let mode = server.map(|server| server.media_streaming_mode.to_string());
        self.save(
            sqlx::query(
                "INSERT INTO bandwidth_profiles(user_id, device_id, device, server_id, mode, signal, bps)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT DO UPDATE SET device = excluded.device, bps = excluded.bps,
                     samples = samples + 1, updated = unixepoch()",
            )
            .bind(session.user_id.clone())
            .bind(device.device_id.clone())
            .bind(device.device.clone())
            .bind(server.map(|server| server.id.as_i64()))
            .bind(mode.unwrap_or_default())
            .bind(signal)
            .bind(bps),
        );
    }

    /// In the background: a busy database must not stall playback.
    fn save(&self, query: Query<'static, Sqlite, SqliteArguments>) -> JoinHandle<()> {
        let pool = self.pool.clone();
        tokio::spawn(async move {
            if let Err(error) = query.execute(&pool).await {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Could not save bandwidth observation"
                );
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Signal::*, *};

    #[test]
    fn better_sources_outlive_newer_estimates() {
        let seen = |signal, bps| Estimate {
            bps,
            age: 0,
            signal,
        };
        for (older, newer, outlives) in [
            (seen(TestInterval, 42), seen(TestSend, 80), true),
            (seen(TestSend, 42), seen(ProxySend, 80), true),
            (seen(ProxySend, 80), seen(TestSend, 42), false),
            (seen(ProxySend, 80), seen(ProxySend, 42), false),
            // Steady playback only proves a lower bound.
            (seen(BufferGrowth, 20), seen(PlaybackFloor, 10), true),
            (seen(BufferGrowth, 20), seen(TranscodeFloor, 30), false),
            (seen(PlaybackFloor, 30), seen(BufferGrowth, 20), false),
            (seen(PlaybackFloor, 10), seen(BufferedPlayback, 99), true),
        ] {
            assert_eq!(older.outlives(newer), outlives, "{older:?} {newer:?}");
        }
    }
}
