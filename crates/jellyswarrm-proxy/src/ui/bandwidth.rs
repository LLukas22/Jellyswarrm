//! Server-rendered network diagram. Keep the two proxy legs independent.
use crate::{
    application::media_services::MediaServices,
    bandwidth::{backend, Backend, Recent},
    ui::auth::AuthenticatedUser,
};
use askama::Template;
use axum::{
    extract::{Query, State},
    response::{Html, IntoResponse, Response},
};
use serde::Deserialize;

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
    fn new(bps: i64, age: i64, source: &str) -> Self {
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

    fn at_least(row: &Recent, source: &str) -> Self {
        let mut rate = Self::new(row.bps, row.age, source);
        rate.value.insert_str(0, "≥ ");
        rate
    }
}

fn client_rate(rows: &[Recent]) -> Option<Rate> {
    // Prefer a local probe. A proxy send can also be paced by the upstream.
    rows.iter()
        .filter_map(|row| {
            let (priority, source) = match (row.server_id, row.signal.as_str()) {
                (None, "Test interval") => (0, "Speed test"),
                (None, "Test send") => (1, "Server timing"),
                (Some(_), "Proxy send") if row.mode == "Proxy" => (2, "Proxied transfer"),
                _ => return None,
            };
            Some(((priority, row.age), row, source))
        })
        .min_by_key(|(key, _, _)| *key)
        .map(|(_, r, source)| Rate::new(r.bps, r.age, source))
}

/// Best knowledge of a direct connection. Steady playback only proves a lower
/// bound, so it matters without an estimate or once it exceeds an older one.
fn direct_rate(rows: &[Recent], server: &Backend) -> Option<Rate> {
    if server.mode != "Redirect" {
        return None;
    }
    let newest = |floor: bool| {
        rows.iter()
            .filter(|row| row.mode == "Redirect" && row.server_id == Some(server.id))
            .filter_map(|row| {
                let (is_floor, source) = match row.signal.as_str() {
                    "Client test" => (false, "Measured by the client"),
                    "Buffer growth" => (false, "Estimated from how fast the player buffers"),
                    "Playback floor" => (true, "Played without falling behind"),
                    "Transcode floor" => (true, "Based on the transcode's target bitrate"),
                    _ => return None,
                };
                (is_floor == floor).then_some((row, source))
            })
            .min_by_key(|(row, _)| row.age)
    };
    let (speed, floor) = (newest(false), newest(true));
    match (speed, floor) {
        (Some((speed, _)), Some((floor, source)))
            if floor.age < speed.age && floor.bps > speed.bps =>
        {
            Some(Rate::at_least(floor, source))
        }
        (Some((speed, source)), _) => Some(Rate::new(speed.bps, speed.age, source)),
        (None, Some((floor, source))) => Some(Rate::at_least(floor, source)),
        (None, None) => rows
            .iter()
            .filter(|row| {
                row.mode == "Redirect"
                    && row.server_id == Some(server.id)
                    && row.signal == "Buffered playback"
            })
            .min_by_key(|row| row.age)
            .map(|row| {
                let mut rate =
                    Rate::new(row.bps, row.age, "Already buffered · Network speed unknown");
                rate.value.push_str(" played");
                rate
            }),
    }
}

impl Graph {
    fn build(
        rows: &[Recent],
        servers: &[Backend],
        probes: &[backend::Probe],
        selected: bool,
    ) -> Self {
        let mut devices = Vec::new();
        let mut direct = Vec::new();
        for group in rows.chunk_by(Recent::same_device) {
            let client = &group[0];
            let device = client.device_name();
            for (index, server) in servers.iter().enumerate() {
                if let Some(rate) = direct_rate(group, server) {
                    direct.push((devices.len(), index, rate));
                }
            }
            devices.push(Node {
                name: device,
                detail: client.username.clone(),
                y: 0,
                rate: client_rate(group),
                missing: "No sample",
            });
        }
        let mut servers: Vec<_> = servers
            .iter()
            .zip(probes)
            .map(|(s, probe)| Node {
                missing: match probe {
                    backend::Probe::Running => "Testing…",
                    backend::Probe::NoSession => "No login",
                    backend::Probe::Failed => "Test failed",
                    backend::Probe::Complete => "No sample",
                },
                name: s.name.clone(),
                detail: s.mode.clone(),
                y: 0,
                rate: s
                    .bps
                    .zip(s.age)
                    .map(|(bps, age)| Rate::new(bps, age, "Measured by Jellyswarrm")),
            })
            .collect();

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
            pending: probes.iter().any(|p| matches!(p, backend::Probe::Running)),
        }
    }
}

/// All servers, plus the devices of any one user.
pub(crate) async fn admin_graph(
    Query(filter): Query<Filter>,
    State(state): State<MediaServices>,
) -> Response {
    let servers = state.bandwidth.backends().await;
    respond(&state, &filter.user, servers).await
}

/// The signed-in user's own devices and connected servers. The user comes from
/// the login alone, so nobody can ask for someone else's.
pub(crate) async fn user_graph(
    AuthenticatedUser(user): AuthenticatedUser,
    State(state): State<MediaServices>,
) -> Response {
    let servers = connected(&state, user.id.as_str()).await;
    respond(&state, user.id.as_str(), servers).await
}

async fn connected(state: &MediaServices, user: &str) -> Result<Vec<Backend>, sqlx::Error> {
    let connected = state.user_authorization.get_mapped_servers(user).await?;
    let mut servers = state.bandwidth.backends().await?;
    servers.retain(|server| connected.iter().any(|c| c.id.as_i64() == server.id));
    Ok(servers)
}

async fn respond(
    state: &MediaServices,
    user: &str,
    servers: Result<Vec<Backend>, sqlx::Error>,
) -> Response {
    let load = async {
        let servers = servers?;
        let probes = backend::refresh(state, &servers);
        let rows = state.bandwidth.recent(user).await?;
        Ok::<_, sqlx::Error>(Graph::build(&rows, &servers, &probes, !user.is_empty()))
    };
    match load.await {
        Ok(graph) => crate::ui::render(graph),
        Err(error) => {
            tracing::error!(%error, "Could not load bandwidth observations");
            Html("<small>Bandwidth stats are temporarily unavailable.</small>").into_response()
        }
    }
}
