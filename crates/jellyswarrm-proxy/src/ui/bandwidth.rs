//! Server-rendered network diagram. Keep the two proxy legs independent.
use crate::{
    application::bandwidth::{BackendSpeed, BackendTest, ConnectionReport},
    bandwidth::{self, Bound, DeviceSpeeds, Estimate, Signal},
    config::MediaStreamingMode,
    domain::user_id::UserId,
    http::state::ManagementState,
    ui::auth::AuthenticatedUser,
};
use askama::Template;
use axum::{
    extract::{Query, State},
    response::{Html, IntoResponse, Response},
};
use serde::Deserialize;
use std::collections::HashMap;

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

impl Rate {
    fn new(rate: bandwidth::Rate, source: &str) -> Self {
        let bandwidth::Rate { bps, age } = rate;
        let value = if bps >= 1_000_000_000 {
            format!("{:.2} Gbps", bps as f64 / 1_000_000_000.0)
        } else if bps < 100_000 {
            format!("{:.1} kbps", bps as f64 / 1000.0)
        } else {
            format!("{:.1} Mbps", bps as f64 / 1_000_000.0)
        };
        let time = match age {
            ..60 => "Just now".into(),
            60..3600 => format!("{} min ago", age / 60),
            _ => format!("{} h ago", age / 3600),
        };
        Self {
            value,
            hint: format!("{source} · {time}"),
        }
    }
}

impl From<Estimate> for Rate {
    fn from(estimate: Estimate) -> Self {
        let source = match estimate.signal {
            Signal::TestInterval => "Speed test",
            Signal::TestSend => "Server timing",
            Signal::ProxySend => "Proxied transfer",
            Signal::ClientLimit => "Limit set by the client",
            Signal::ClientTest => "Measured by the client",
            Signal::BufferGrowth => "Estimated from how fast the player buffers",
            Signal::PlaybackFloor => "Played without falling behind",
            Signal::TranscodeFloor => "Based on the transcode's target bitrate",
            Signal::BufferedPlayback => "Already buffered · Network speed unknown",
        };
        let mut rate = Self::new(estimate.rate, source);
        match estimate.signal.bound() {
            Bound::Measured => {}
            Bound::AtLeast => rate.value.insert_str(0, "≥ "),
            Bound::PlaybackOnly => rate.value.push_str(" played"),
        }
        rate
    }
}

impl From<BackendSpeed> for Node {
    fn from(backend: BackendSpeed) -> Self {
        Self {
            name: backend.server.name,
            detail: backend.server.media_streaming_mode.to_string(),
            y: 0,
            rate: backend
                .rate
                .map(|rate| Rate::new(rate, "Measured by Jellyswarrm")),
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
    /// `username` owns the devices. Without one only servers are shown.
    fn build(report: ConnectionReport, username: Option<&str>) -> Self {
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
        let mut devices = device_nodes(report.devices.values(), username.unwrap_or_default());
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
            selected: username.is_some(),
            pending,
        }
    }
}

/// All servers, plus the devices of any one user.
pub(crate) async fn admin_graph(
    Query(filter): Query<Filter>,
    State(state): State<ManagementState>,
) -> Response {
    if filter.user.is_empty() {
        return respond(state.connection_speeds.all_backends(None).await, None);
    }
    let user = UserId::from(filter.user);
    let report = async {
        let name = state.user_authorization.get_user_by_id(&user).await?;
        let report = state.connection_speeds.all_backends(Some(&user)).await?;
        Ok::<_, sqlx::Error>((report, name.map(|user| user.original_username)))
    };
    match report.await {
        Ok((report, name)) => respond(Ok(report), Some(&name.unwrap_or_default())),
        Err(error) => respond(Err(error), None),
    }
}

/// The signed-in user's own devices and connected servers. The user comes from
/// the login alone, so nobody can ask for someone else's.
pub(crate) async fn user_graph(
    AuthenticatedUser(user): AuthenticatedUser,
    State(state): State<ManagementState>,
) -> Response {
    let report = state.connection_speeds.connected_backends(&user.id).await;
    respond(report, Some(&user.username))
}

fn respond(report: Result<ConnectionReport, sqlx::Error>, username: Option<&str>) -> Response {
    match report {
        Ok(report) => crate::ui::render(Graph::build(report, username)),
        Err(error) => {
            tracing::error!(%error, "Could not load connection speeds");
            Html("<small>Connection speeds are temporarily unavailable.</small>").into_response()
        }
    }
}
