//! Report connection speeds, and speed test backends nobody streams from.
//! Proxied streams are timed as they pass. The tests cover idle and
//! redirect-only backends, and run only while someone looks at the report.
use crate::{
    auth::UserAuthorizationService,
    bandwidth::{BandwidthService, DeviceSpeeds, Rate},
    domain::{ids::ServerId, user_id::UserId},
    protocol::url::join_server_url,
    servers::{Server, ServerStorageService},
};
use moka::sync::Cache;
use reqwest::header::AUTHORIZATION;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

/// Reuse any estimate younger than this.
const FRESH: i64 = 15 * 60;
/// The small download settles slow links. Only fast ones need the larger.
const SIZES: [u64; 2] = [500_000, 4_000_000];
const LONG_ENOUGH: Duration = Duration::from_millis(250);
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackendTest {
    Running,
    NoSession,
    Failed,
    Complete,
}

pub(crate) struct BackendSpeed {
    pub(crate) server: Server,
    pub(crate) rate: Option<Rate>,
    pub(crate) test: BackendTest,
}

pub(crate) struct ConnectionReport {
    /// By client device ID.
    pub(crate) devices: BTreeMap<String, DeviceSpeeds>,
    pub(crate) backends: Vec<BackendSpeed>,
}

#[derive(Clone)]
pub(crate) struct ConnectionSpeeds {
    bandwidth: Arc<BandwidthService>,
    servers: Arc<ServerStorageService>,
    users: Arc<UserAuthorizationService>,
    /// Must not negotiate compression, so that bytes match the wire.
    transport: reqwest::Client,
    /// Backends tested recently, successfully or not.
    tests: Cache<ServerId, BackendTest>,
}

impl ConnectionSpeeds {
    pub(crate) fn new(
        bandwidth: Arc<BandwidthService>,
        servers: Arc<ServerStorageService>,
        users: Arc<UserAuthorizationService>,
        transport: reqwest::Client,
    ) -> Self {
        Self {
            bandwidth,
            servers,
            users,
            transport,
            tests: Cache::builder()
                .max_capacity(1024)
                .time_to_live(Duration::from_secs(300))
                .build(),
        }
    }

    /// Every backend, plus the devices of any one user.
    pub(crate) async fn all_backends(
        &self,
        user: Option<&UserId>,
    ) -> Result<ConnectionReport, sqlx::Error> {
        self.report(user, self.servers.list_servers().await?).await
    }

    /// The user's own devices and only the backends they are connected to.
    pub(crate) async fn connected_backends(
        &self,
        user: &UserId,
    ) -> Result<ConnectionReport, sqlx::Error> {
        let servers = self.users.get_mapped_servers(user).await?;
        self.report(Some(user), servers).await
    }

    async fn report(
        &self,
        user: Option<&UserId>,
        servers: Vec<Server>,
    ) -> Result<ConnectionReport, sqlx::Error> {
        let rates = self.bandwidth.backends().await?;
        let backends = self.test_stale(servers, |server| rates.get(&server.id).copied());
        let devices = match user {
            Some(user) => self.bandwidth.devices(user).await?,
            None => BTreeMap::new(),
        };
        Ok(ConnectionReport { devices, backends })
    }

    /// Snapshot the state before starting downloads so the first report always
    /// asks for a follow-up, even if a download finishes while it is rendered.
    fn test_stale(
        &self,
        servers: Vec<Server>,
        rate: impl Fn(&Server) -> Option<Rate>,
    ) -> Vec<BackendSpeed> {
        let mut due = Vec::new();
        let backends = servers
            .into_iter()
            .map(|server| {
                let rate = rate(&server);
                let test = if rate.is_some_and(|rate| rate.age < FRESH) {
                    BackendTest::Complete
                } else {
                    let claim = self.tests.entry(server.id).or_insert(BackendTest::Running);
                    if claim.is_fresh() {
                        due.push(server.id);
                    }
                    claim.into_value()
                };
                BackendSpeed { server, rate, test }
            })
            .collect();
        if !due.is_empty() {
            let speeds = self.clone();
            tokio::spawn(async move {
                // Avoid competing for Jellyswarrm's own connection.
                for id in due {
                    let result = speeds.test(id).await.unwrap_or_else(|error| {
                        tracing::debug!(server_id = %id, %error, "Backend speed test failed");
                        BackendTest::Failed
                    });
                    speeds.tests.insert(id, result);
                }
            });
        }
        backends
    }

    async fn test(&self, id: ServerId) -> anyhow::Result<BackendTest> {
        // Jellyfin requires a login here. Borrow the most recent one for the server.
        let Some((session, server)) = self.users.latest_session(id).await? else {
            return Ok(BackendTest::NoSession);
        };
        let auth = session.to_authorization().to_header_value();
        let mut bps = None;
        for size in SIZES {
            let Ok((rate, elapsed)) = self.download(&server, &auth, size).await.inspect_err(
                |error| tracing::debug!(server = %server.name, size, %error, "Backend speed test failed"),
            ) else {
                break;
            };
            bps = Some(rate);
            if elapsed >= LONG_ENOUGH {
                break;
            }
        }
        let Some(bps) = bps else {
            return Ok(BackendTest::Failed);
        };
        self.bandwidth.save_backend(id, bps).await?;
        Ok(BackendTest::Complete)
    }

    async fn download(
        &self,
        server: &Server,
        auth: &str,
        size: u64,
    ) -> anyhow::Result<(i64, Duration)> {
        let mut url = join_server_url(&server.url, "/Playback/BitrateTest");
        url.set_query(Some(&format!("Size={size}")));
        let mut response = self
            .transport
            .get(url)
            .header(AUTHORIZATION, auth)
            .timeout(TIMEOUT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(reqwest::Error::without_url)?;
        let start = Instant::now();
        let mut bytes = 0;
        // Jellyfin can round up to a full buffer. Stop at the first chunk
        // crossing the target and time the bytes actually delivered.
        let enough = |bytes| bytes >= size || (bytes >= 128_000 && start.elapsed() >= LONG_ENOUGH);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            bytes += chunk.len() as u64;
            if enough(bytes) {
                break;
            }
        }
        anyhow::ensure!(enough(bytes), "expected {size} bytes, received {bytes}");
        let elapsed = start.elapsed();
        let seconds = elapsed.as_secs_f64().max(0.001);
        Ok(((bytes as f64 * 8.0 / seconds) as i64, elapsed))
    }
}
