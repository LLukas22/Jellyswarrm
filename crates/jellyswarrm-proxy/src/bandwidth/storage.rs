//! Persist the latest observations and look up what is known about a connection.
use super::{
    direct_estimate,
    meter::{BackendMeter, ClientMeter, ClientProbes},
    proxy_estimate,
    redirect::Redirects,
    DeviceSpeeds, Estimate, Rate, Signal,
};
use crate::{
    auth::service::AuthorizationSession,
    config::MediaStreamingMode,
    domain::{ids::ServerId, user_id::UserId},
    protocol::device::Device,
    servers::Server,
};
use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashMap};
use tokio::sync::{mpsc, Mutex};

pub(super) enum Observation {
    Device(Sample),
    Backend { server: ServerId, bps: i64 },
}

pub(super) struct Sample {
    pub(super) user: UserId,
    pub(super) device: Device,
    /// `None` for speed tests, which end at Jellyswarrm.
    pub(super) server: Option<(ServerId, MediaStreamingMode)>,
    pub(super) signal: Signal,
    pub(super) bps: i64,
}

#[derive(sqlx::FromRow)]
struct Row {
    device_id: String,
    device: String,
    server_id: Option<i64>,
    redirected: bool,
    signal: Signal,
    #[sqlx(flatten)]
    rate: Rate,
}

pub(crate) struct BandwidthService {
    pool: SqlitePool,
    queue: mpsc::Sender<Observation>,
    pending: Mutex<mpsc::Receiver<Observation>>,
    probes: ClientProbes,
    pub(super) redirects: Redirects,
}

impl BandwidthService {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        // Never block a media response on a SQLite writer or accumulate unbounded work.
        let (queue, pending) = mpsc::channel(128);
        Self {
            pool,
            queue,
            pending: Mutex::new(pending),
            probes: ClientProbes::default(),
            redirects: Redirects::default(),
        }
    }

    /// Saves queued observations until cancelled.
    pub(crate) async fn write_loop(&self) {
        let mut pending = self.pending.lock().await;
        while let Some(observation) = pending.recv().await {
            let saved = match observation {
                Observation::Device(sample) => self.save_sample(sample).await,
                Observation::Backend { server, bps } => self.save_backend(server, bps).await,
            };
            if let Err(error) = saved {
                tracing::warn!(%error, "Could not save bandwidth observation");
            }
        }
    }

    /// The user's devices seen in the last 24 hours, by client device ID.
    pub(crate) async fn devices(
        &self,
        user: &UserId,
    ) -> Result<BTreeMap<String, DeviceSpeeds>, sqlx::Error> {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT device_id, device, server_id, mode = 'Redirect' AS redirected, signal, bps,
                    unixepoch() - updated AS age
             FROM bandwidth_profiles
             WHERE user_id = ? AND updated >= unixepoch() - 86400
             ORDER BY device_id, updated DESC,
                      signal IN ('Client test', 'Test interval') DESC, rowid DESC",
        )
        .bind(user)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .chunk_by(|a, b| a.device_id == b.device_id)
            .map(|rows| {
                let mut proxied = Vec::new();
                let mut direct: HashMap<_, Vec<_>> = HashMap::new();
                for row in rows {
                    let estimate = Estimate {
                        rate: row.rate,
                        signal: row.signal,
                    };
                    match row.server_id {
                        Some(server) if row.redirected => direct
                            .entry(ServerId::new(server))
                            .or_default()
                            .push(estimate),
                        _ => proxied.push(estimate),
                    }
                }
                let speeds = DeviceSpeeds {
                    name: rows[0].device.clone(),
                    proxy: proxy_estimate(&proxied),
                    direct: direct
                        .into_iter()
                        .filter_map(|(server, seen)| Some((server, direct_estimate(&seen)?)))
                        .collect(),
                };
                (rows[0].device_id.clone(), speeds)
            })
            .collect())
    }

    /// How fast Jellyswarrm reached each backend in the last 24 hours.
    pub(crate) async fn backends(&self) -> Result<HashMap<ServerId, Rate>, sqlx::Error> {
        let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT server_id, bps, unixepoch() - updated FROM backend_bandwidth
             WHERE updated >= unixepoch() - 86400",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(server, bps, age)| (ServerId::new(server), Rate { bps, age }))
            .collect())
    }

    pub(crate) async fn save_backend(&self, server: ServerId, bps: i64) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO backend_bandwidth(server_id, bps) VALUES (?, ?)
             ON CONFLICT(server_id) DO UPDATE SET bps = excluded.bps, updated = unixepoch()",
        )
        .bind(server.as_i64())
        .bind(bps)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn save_sample(&self, sample: Sample) -> Result<(), sqlx::Error> {
        let (server, mode) = sample.server.unzip();
        sqlx::query(
            "INSERT INTO bandwidth_profiles(user_id, device_id, device, server_id, mode, signal, bps)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET device = excluded.device, bps = excluded.bps,
                 samples = CASE WHEN updated < unixepoch() - 86400 THEN 1 ELSE samples + 1 END,
                 updated = unixepoch()",
        )
        .bind(sample.user)
        .bind(sample.device.device_id)
        .bind(sample.device.device)
        .bind(server.map(ServerId::as_i64))
        .bind(mode.map(|mode| mode.to_string()).unwrap_or_default())
        .bind(sample.signal)
        .bind(sample.bps)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The bitrate limit a client asked for. It may be a manual choice.
    pub(crate) fn limit(&self, session: &AuthorizationSession, server: &Server, bps: i64) {
        if (1..i64::from(i32::MAX)).contains(&bps) {
            self.record(session, Some(server), Signal::ClientLimit, bps);
        }
    }

    pub(crate) fn record(
        &self,
        session: &AuthorizationSession,
        server: Option<&Server>,
        signal: Signal,
        bps: i64,
    ) {
        if !Device::has_known_device_id(&session.device.device_id) {
            return;
        }
        let _ = self.queue.try_send(Observation::Device(Sample {
            user: session.user_id.clone(),
            device: session.device.clone(),
            server: server.map(|server| (server.id, server.media_streaming_mode)),
            signal,
            bps,
        }));
    }

    /// Call when a speed test request arrives. Jellyfin Web waits for each
    /// response before requesting the next larger size. The interval includes
    /// RTT and client processing, but unlike socket write timing it includes
    /// the time spent draining the previous response.
    pub(crate) fn probe(&self, session: &AuthorizationSession, size: Option<u64>) {
        if let Some(bps) = self.probes.finish(session, size) {
            self.record(session, None, Signal::TestInterval, bps);
        }
    }

    /// Times the reply to a client's speed test for `requested` bytes.
    pub(crate) fn test_meter(
        &self,
        session: &AuthorizationSession,
        requested: Option<u64>,
    ) -> ClientMeter {
        ClientMeter::test(self.queue.clone(), self.probes.clone(), session, requested)
    }

    /// Times a proxied stream on its way to the client.
    pub(crate) fn stream_meter(
        &self,
        session: &AuthorizationSession,
        server: &Server,
    ) -> ClientMeter {
        ClientMeter::stream(self.queue.clone(), self.probes.clone(), session, server)
    }

    /// Times a transfer from a backend to Jellyswarrm.
    pub(crate) fn backend_meter(&self, server: &Server) -> BackendMeter {
        BackendMeter::new(self.queue.clone(), server.id)
    }
}
