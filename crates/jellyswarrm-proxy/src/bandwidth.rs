//! Passive, best-effort observations. A playback limit is a client preference,
//! never a throughput sample. A client's speed test is answered by a backend,
//! but only its reply from Jellyswarrm is timed, so it names no backend.
use crate::{auth::service::AuthorizationSession, protocol::device::Device, servers::Server};
use sqlx::SqlitePool;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub(crate) mod backend;
mod redirect;

#[derive(Clone)]
pub(crate) struct Bandwidth {
    pool: SqlitePool,
    queue: mpsc::Sender<Observation>,
    probes: moka::sync::Cache<(String, String), ClientProbe>,
    redirects: redirect::Redirects,
    /// Backends tested recently, successfully or not.
    attempts: moka::sync::Cache<i64, backend::Probe>,
}

#[derive(Clone)]
struct ClientProbe {
    next_size: u64,
    bytes: u64,
    start: Instant,
}

enum Observation {
    Device(Sample),
    Backend { server: i64, bps: i64 },
}

struct Sample {
    user: String,
    device: Device,
    server: Option<i64>,
    mode: String,
    signal: &'static str,
    bps: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct Recent {
    user_id: String,
    device_id: String,
    pub(crate) server_id: Option<i64>,
    device_number: i64,
    pub(crate) username: String,
    pub(crate) device: String,
    #[cfg(test)]
    pub(crate) destination: String,
    pub(crate) mode: String,
    pub(crate) signal: String,
    pub(crate) bps: i64,
    #[cfg(test)]
    pub(crate) samples: i64,
    pub(crate) age: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct Backend {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) mode: String,
    pub(crate) bps: Option<i64>,
    pub(crate) age: Option<i64>,
}

impl Recent {
    pub(crate) fn same_device(&self, other: &Self) -> bool {
        self.user_id == other.user_id && self.device_id == other.device_id
    }

    pub(crate) fn device_name(&self) -> String {
        if self.device_number > 1 {
            format!("{} ({})", self.device, self.device_number)
        } else {
            self.device.clone()
        }
    }
}

impl Bandwidth {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        // Never block a media response on a SQLite writer or accumulate unbounded work.
        let (queue, mut rx) = mpsc::channel::<Observation>(128);
        let db = pool.clone();
        tokio::spawn(async move {
            while let Some(sample) = rx.recv().await {
                if let Err(error) = sample.save(&db).await {
                    tracing::warn!(%error, "Could not save bandwidth observation");
                }
            }
        });
        let probes = moka::sync::Cache::builder()
            .max_capacity(4096)
            .time_to_live(Duration::from_secs(5))
            .build();
        Self {
            pool,
            queue,
            probes,
            redirects: Default::default(),
            attempts: moka::sync::Cache::builder()
                .max_capacity(1024)
                .time_to_live(Duration::from_secs(300))
                .build(),
        }
    }

    pub(crate) async fn user_choices(&self) -> Result<Vec<(String, String)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, original_username FROM users ORDER BY original_username COLLATE NOCASE, id",
        )
        .fetch_all(&self.pool)
        .await
    }

    pub(crate) async fn recent(&self, user: &str) -> Result<Vec<Recent>, sqlx::Error> {
        if user.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as(
            "SELECT b.user_id, b.device_id, b.server_id, u.original_username AS username, b.device,
                    dense_rank() OVER (PARTITION BY b.user_id, b.device ORDER BY b.device_id) AS device_number,
                    coalesce(s.name, 'Jellyswarrm') AS destination, b.mode,
                    b.signal, b.bps, b.samples, unixepoch() - b.updated AS age
             FROM bandwidth_profiles b JOIN users u ON u.id = b.user_id
             LEFT JOIN servers s ON s.id = b.server_id
             WHERE b.user_id = ? AND b.updated >= unixepoch() - 86400
             ORDER BY username COLLATE NOCASE, b.user_id, b.device_id, destination COLLATE NOCASE,
                      b.server_id, b.mode, b.updated DESC,
                      b.signal IN ('Client test', 'Test interval') DESC, b.rowid DESC",
        )
        .bind(user)
        .fetch_all(&self.pool)
        .await
    }

    pub(crate) async fn backends(&self) -> Result<Vec<Backend>, sqlx::Error> {
        sqlx::query_as(
            "SELECT s.id, s.name, s.media_streaming_mode AS mode, b.bps, unixepoch() - b.updated AS age
             FROM servers s LEFT JOIN backend_bandwidth b
               ON b.server_id = s.id AND b.updated >= unixepoch() - 86400
             ORDER BY s.priority DESC, s.name COLLATE NOCASE, s.id",
        ).fetch_all(&self.pool).await
    }

    pub(crate) fn backend_meter(&self, server: &Server) -> BackendMeter {
        BackendMeter {
            queue: self.queue.clone(),
            server: server.id.as_i64(),
            start: Instant::now(),
            downstream: Duration::ZERO,
            bytes: 0,
        }
    }

    pub(crate) fn limit(&self, session: &AuthorizationSession, server: &Server, bps: i64) {
        if (1..i32::MAX as i64).contains(&bps) {
            self.record(session, Some(server), "Client limit", bps);
        }
    }

    pub(crate) fn record(
        &self,
        session: &AuthorizationSession,
        server: Option<&Server>,
        signal: &'static str,
        bps: i64,
    ) {
        let device = &session.device;
        if !Device::has_known_device_id(&device.device_id) {
            return;
        }
        let _ = self.queue.try_send(Observation::Device(Sample {
            user: session.user_id.as_str().to_owned(),
            device: device.clone(),
            server: server.map(|s| s.id.as_i64()),
            mode: server
                .map(|s| s.media_streaming_mode.to_string())
                .unwrap_or_default(),
            signal,
            bps,
        }));
    }

    /// Call when a speed test request arrives. Jellyfin Web waits for each
    /// response before requesting the next larger size. The interval includes
    /// RTT and client processing, but unlike socket write timing it includes
    /// the time spent draining the previous response.
    pub(crate) fn probe(&self, session: &AuthorizationSession, size: Option<u64>) {
        let key = (
            session.user_id.as_str().to_owned(),
            session.device.device_id.clone(),
        );
        let Some(previous) = self.probes.remove(&key) else {
            return;
        };
        let elapsed = previous.start.elapsed().as_secs_f64();
        if size == Some(previous.next_size) && (0.001..=5.0).contains(&elapsed) {
            self.record(
                session,
                None,
                "Test interval",
                (previous.bytes as f64 * 8.0 / elapsed) as i64,
            );
        }
    }

    pub(crate) fn test_meter(
        &self,
        session: &AuthorizationSession,
        requested: Option<u64>,
    ) -> Meter {
        let mut meter = self.meter(session, None);
        meter.requested = requested;
        meter
    }

    pub(crate) fn meter(&self, session: &AuthorizationSession, server: Option<&Server>) -> Meter {
        Meter {
            bandwidth: self.clone(),
            requested: None,
            user: session.user_id.as_str().to_owned(),
            device: session.device.clone(),
            server: server.map(|s| s.id.as_i64()),
            start: Instant::now(),
            bytes: 0,
        }
    }
}

impl Observation {
    async fn save(self, pool: &SqlitePool) -> Result<(), sqlx::Error> {
        match self {
            Self::Device(sample) => sample.save(pool).await,
            Self::Backend { server, bps } => {
                sqlx::query(
                    "INSERT INTO backend_bandwidth(server_id, bps) VALUES (?, ?)
                    ON CONFLICT(server_id) DO UPDATE SET bps = excluded.bps, updated = unixepoch()",
                )
                .bind(server)
                .bind(bps)
                .execute(pool)
                .await?;
                Ok(())
            }
        }
    }
}

/// Estimate body throughput after headers. A slow downstream can stop the
/// proxy reading altogether. Skip those windows instead of attributing the
/// reader's speed to the backend or extrapolating from already buffered data.
pub(crate) struct BackendMeter {
    queue: mpsc::Sender<Observation>,
    server: i64,
    start: Instant,
    downstream: Duration,
    bytes: u64,
}

impl BackendMeter {
    pub(crate) fn observe(&mut self, length: usize, last: bool, downstream: Duration) {
        self.bytes += length as u64;
        self.downstream += downstream;
        let elapsed = self.start.elapsed();
        if !last && elapsed < Duration::from_secs(5) {
            return;
        }
        if self.bytes >= 1_000_000
            && elapsed >= Duration::from_millis(100)
            && self.downstream <= elapsed / 5
        {
            let _ = self.queue.try_send(Observation::Backend {
                server: self.server,
                bps: (self.bytes * 8000 / elapsed.as_millis() as u64) as i64,
            });
        }
        self.start = Instant::now();
        self.downstream = Duration::ZERO;
        self.bytes = 0;
    }
}

impl Sample {
    async fn save(self, pool: &SqlitePool) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO bandwidth_profiles(user_id, device_id, device, server_id, mode, signal, bps)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET device = excluded.device, bps = excluded.bps,
                 samples = CASE WHEN updated < unixepoch() - 86400 THEN 1 ELSE samples + 1 END,
                 updated = unixepoch()",
        ).bind(self.user).bind(self.device.device_id).bind(self.device.device)
         .bind(self.server).bind(self.mode).bind(self.signal).bind(self.bps)
         .execute(pool).await?;
        Ok(())
    }
}

/// Timing reads from the response body includes upstream pacing and socket
/// buffers. This is the server's send rate, not an acknowledgement from a client.
pub(crate) struct Meter {
    requested: Option<u64>,
    bandwidth: Bandwidth,
    user: String,
    device: Device,
    server: Option<i64>,
    start: Instant,
    bytes: u64,
}

impl Meter {
    fn key(&self) -> (String, String) {
        (self.user.clone(), self.device.device_id.clone())
    }

    pub(crate) fn observe(&mut self, length: usize, last: bool) {
        self.bytes += length as u64;
        // Match the request sequence by requested size. Jellyfin can send
        // padded responses, so use the actual byte count for the rate.
        if last && Device::has_known_device_id(&self.device.device_id) {
            let next_size = match self.requested {
                Some(500_000) if self.bytes >= 500_000 => Some(1_000_000),
                Some(1_000_000) if self.bytes >= 1_000_000 => Some(3_000_000),
                _ => None,
            };
            if let Some(next_size) = next_size {
                self.bandwidth.probes.insert(
                    self.key(),
                    ClientProbe {
                        next_size,
                        bytes: self.bytes,
                        start: self.start,
                    },
                );
            }
        }
        if self.bytes < 1_000_000 || (!last && self.server.is_none()) {
            return;
        }
        let elapsed = self.start.elapsed();
        if elapsed < Duration::from_millis(100) || (!last && elapsed < Duration::from_secs(5)) {
            return;
        }
        if Device::has_known_device_id(&self.device.device_id) {
            let _ = self.bandwidth.queue.try_send(Observation::Device(Sample {
                user: self.user.clone(),
                device: self.device.clone(),
                server: self.server,
                mode: if self.server.is_some() { "Proxy" } else { "" }.into(),
                signal: if self.server.is_some() {
                    "Proxy send"
                } else {
                    "Test send"
                },
                bps: (self.bytes * 8 * 1000 / elapsed.as_millis() as u64) as i64,
            }));
        }
        self.start = Instant::now();
        self.bytes = 0;
    }
}
