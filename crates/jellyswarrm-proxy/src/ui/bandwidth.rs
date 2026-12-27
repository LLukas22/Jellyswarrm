//! Server-rendered network diagram. Keep the two proxy legs independent.
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use askama::Template;
use axum::{
    extract::{Query, State},
    response::{Html, IntoResponse, Response},
};
use jellyswarrm_media::ServerId;
use moka::sync::Cache;
use reqwest::header::AUTHORIZATION;
use serde::Deserialize;

use crate::{
    bandwidth::{DeviceSpeeds, Estimate, Signal},
    config::MediaStreamingMode,
    domain::user_id::UserId,
    protocol::url::join_server_url,
    servers::Server,
    services::Services,
    ui::{auth::AuthenticatedUser, state::ManagementState},
};

#[derive(Deserialize)]
pub(crate) struct Filter {
    #[serde(default)]
    user: String,
}

#[derive(Template)]
#[template(path = "components/bandwidth_graph.html")]
struct Graph {
    height: usize,
    center: usize,
    devices: Vec<Node>,
    servers: Vec<Node>,
    redirects: Vec<Direct>,
    selected: bool,
    pending: bool,
}

struct Node {
    name: String,
    detail: String,
    y: usize,
    rate: Option<Rate>,
    missing: &'static str,
}

struct Direct {
    from: usize,
    to: usize,
    lane: usize,
    description: String,
    rate: Rate,
}

struct Rate {
    value: String,
    hint: String,
}

impl From<Estimate> for Rate {
    fn from(Estimate { bps, age, signal }: Estimate) -> Self {
        let mbps = bps as f64 / 1e6;
        let value = match bps {
            1_000_000_000.. => format!("{:.2} Gbps", mbps / 1000.0),
            ..100_000 => format!("{:.1} kbps", mbps * 1000.0),
            _ => format!("{mbps:.1} Mbps"),
        };
        let time = match age {
            ..60 => "Just now".into(),
            60..3600 => format!("{} min ago", age / 60),
            _ => format!("{} h ago", age / 3600),
        };
        let (value, source) = match signal {
            Signal::TestInterval => (value, "Speed test"),
            Signal::TestSend => (value, "Server timing"),
            Signal::ProxySend => (value, "Proxied transfer"),
            Signal::Backend => (value, "Measured by Jellyswarrm"),
            Signal::BufferGrowth => (value, "Estimated from how fast the player buffers"),
            Signal::PlaybackFloor => (format!("≥ {value}"), "Played without falling behind"),
            Signal::TranscodeFloor => (
                format!("≥ {value}"),
                "Based on the transcode's target bitrate",
            ),
            Signal::BufferedPlayback => (
                format!("{value} played"),
                "Already buffered · Network speed unknown",
            ),
        };
        Self {
            value,
            hint: format!("{source} · {time}"),
        }
    }
}

impl From<BackendSpeed> for Node {
    fn from(backend: BackendSpeed) -> Self {
        Self {
            name: backend.server.name,
            detail: backend.server.media_streaming_mode.to_string(),
            y: 0,
            rate: backend.speed.map(Rate::from),
            missing: match backend.test {
                BackendTest::Running => "Testing…",
                BackendTest::NoSession => "No login",
                BackendTest::Failed => "Test failed",
                BackendTest::Complete => "No sample",
            },
        }
    }
}

/// Numbers devices that share a name.
fn device_nodes<'a>(devices: impl Iterator<Item = &'a DeviceSpeeds>, username: &str) -> Vec<Node> {
    let mut seen = HashMap::<&str, usize>::new();
    devices
        .map(|device| {
            let number = seen.entry(&device.name).or_default();
            *number += 1;
            Node {
                name: match number {
                    1 => device.name.clone(),
                    _ => format!("{} ({number})", device.name),
                },
                detail: username.to_owned(),
                y: 0,
                rate: device.proxy.map(Rate::from),
                missing: "No sample",
            }
        })
        .collect()
}

impl Graph {
    fn build(report: ConnectionReport, username: &str, selected: bool) -> Self {
        let mut direct = Vec::new();
        for (from, device) in report.devices.values().enumerate() {
            for (to, backend) in report.backends.iter().enumerate() {
                let server = &backend.server;
                if server.media_streaming_mode != MediaStreamingMode::Redirect {
                    continue;
                }
                if let Some(estimate) = device.direct.get(&server.id) {
                    direct.push((from, to, Rate::from(*estimate)));
                }
            }
        }
        let pending = report
            .backends
            .iter()
            .any(|backend| backend.test == BackendTest::Running);
        let mut devices = device_nodes(report.devices.values(), username);
        let mut servers: Vec<Node> = report.backends.into_iter().map(Node::from).collect();

        // Evenly space the two columns independently. Each direct link gets
        // its own label lane above or below the proxy.
        let span = (devices.len().max(servers.len()) * 88).max(144 + direct.len().div_ceil(2) * 84);
        let center = 34 + span / 2;
        for nodes in [&mut devices, &mut servers] {
            let count = nodes.len();
            for (i, node) in nodes.iter_mut().enumerate() {
                node.y = 34 + span * (2 * i + 1) / (2 * count);
            }
        }
        direct.sort_by_key(|(a, b, _)| devices[*a].y + servers[*b].y);
        // Put the middle route on the side closest to its endpoints.
        let mut top = direct.len() / 2;
        if !direct.len().is_multiple_of(2) {
            let (a, b, _) = direct[top];
            if devices[a].y + servers[b].y <= center * 2 {
                top += 1;
            }
        }
        let redirects = direct
            .into_iter()
            .enumerate()
            .map(|(i, (a, b, rate))| {
                let left = &devices[a];
                let right = &servers[b];
                let lane = if i < top {
                    center - 74 - (top - i - 1) * 42
                } else {
                    center + 74 + (i - top) * 42
                };
                let port = |y| if i < top { y - 19 } else { y + 19 };
                Direct {
                    from: port(left.y),
                    to: port(right.y),
                    lane,
                    description: format!("{} · {} ↔ {}", left.detail, left.name, right.name),
                    rate,
                }
            })
            .collect();
        Self {
            height: span + 38,
            center,
            devices,
            servers,
            redirects,
            selected,
            pending,
        }
    }
}

/// All servers, plus the devices of any one user.
pub(crate) async fn admin_graph(
    Query(filter): Query<Filter>,
    State(state): State<ManagementState>,
) -> Response {
    let servers = state.server_storage.list_servers().await;
    graph(&state, &filter.user.into(), servers).await
}

/// The signed-in user's own devices and connected servers. The user comes from
/// the login alone, so nobody can ask for someone else's.
pub(crate) async fn user_graph(
    AuthenticatedUser(user): AuthenticatedUser,
    State(state): State<ManagementState>,
) -> Response {
    let servers = state.user_authorization.get_mapped_servers(&user.id).await;
    graph(&state, &user.id, servers).await
}

/// Without a `user` only servers are shown.
async fn graph(
    state: &ManagementState,
    user: &UserId,
    servers: Result<Vec<Server>, sqlx::Error>,
) -> Response {
    let load = async {
        let report = state.connection_speeds.report(user, servers?).await?;
        let owner = state.user_authorization.get_user_by_id(user).await?;
        let username = owner.map(|owner| owner.original_username);
        Ok::<_, sqlx::Error>(Graph::build(
            report,
            &username.unwrap_or_default(),
            !user.is_empty(),
        ))
    };
    match load.await {
        Ok(graph) => crate::ui::render(graph),
        Err(error) => {
            tracing::error!(
                error = &error as &dyn std::error::Error,
                "Could not load connection speeds"
            );
            Html("<small>Connection speeds are temporarily unavailable.</small>").into_response()
        }
    }
}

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
    pub(crate) speed: Option<Estimate>,
    pub(crate) test: BackendTest,
}

pub(crate) struct ConnectionReport {
    /// By client device ID.
    pub(crate) devices: BTreeMap<String, DeviceSpeeds>,
    pub(crate) backends: Vec<BackendSpeed>,
}

/// The measured speeds. Proxied streams are timed as they pass. Backends nobody
/// streams from through the proxy get a speed test, but only while someone looks
/// at the report.
#[derive(Clone)]
pub(crate) struct ConnectionSpeeds {
    services: Services,
    /// Backends tested recently, successfully or not.
    tests: Cache<ServerId, BackendTest>,
}

impl ConnectionSpeeds {
    pub(crate) fn new(services: Services) -> Self {
        Self {
            services,
            tests: Cache::builder()
                .max_capacity(1024)
                .time_to_live(Duration::from_secs(300))
                .build(),
        }
    }

    /// The devices of one user and Jellyswarrm's connections to `servers`.
    ///
    /// Speeds that are missing or old are tested in the background. Reports
    /// show the test as running until a later one picks up the result.
    pub(crate) async fn report(
        &self,
        user: &UserId,
        servers: Vec<Server>,
    ) -> Result<ConnectionReport, sqlx::Error> {
        let devices = self.services.bandwidth.devices(user).await?;
        let speeds = self.services.bandwidth.backends().await?;
        let mut due = Vec::new();
        let backends = servers
            .into_iter()
            .map(|server| {
                let speed = speeds.get(&server.id).copied();
                let test = if speed.is_some_and(|speed| speed.age < FRESH) {
                    BackendTest::Complete
                } else {
                    let claim = self.tests.entry(server.id).or_insert(BackendTest::Running);
                    if claim.is_fresh() {
                        due.push(server.id);
                    }
                    claim.into_value()
                };
                BackendSpeed {
                    server,
                    speed,
                    test,
                }
            })
            .collect();
        if !due.is_empty() {
            let speeds = self.clone();
            tokio::spawn(async move {
                // Avoid competing for Jellyswarrm's own connection.
                for id in due {
                    let result = speeds.test(id).await.unwrap_or_else(|error| {
                        tracing::debug!(server_id = %id, error = AsRef::<dyn std::error::Error>::as_ref(&error), "Backend speed test failed");
                        BackendTest::Failed
                    });
                    speeds.tests.insert(id, result);
                }
            });
        }
        Ok(ConnectionReport { devices, backends })
    }

    async fn test(&self, id: ServerId) -> anyhow::Result<BackendTest> {
        // Jellyfin requires a login here. Borrow the most recent one for the server.
        let Some((session, server)) = self.services.user_authorization.latest_session(id).await?
        else {
            return Ok(BackendTest::NoSession);
        };
        let auth = session.to_authorization().to_header_value();
        let mut result = self.download(&server, &auth, SIZES[0]).await?;
        if result.1 < LONG_ENOUGH {
            let larger = self.download(&server, &auth, SIZES[1]).await;
            result = larger.unwrap_or(result);
        }
        let _ = self.services.bandwidth.record_backend(id, result.0).await;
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
        // This client does not negotiate compression, so bytes match the wire.
        let mut response = self
            .services
            .streaming_reqwest_client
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
