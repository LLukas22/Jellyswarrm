use crate::{
    application::admin::libraries::statistics::{HostReport, KINDS},
    domain::ids::ServerId,
    http::state::ManagementState,
};
use askama::Template;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::collections::BTreeMap;

#[derive(Template)]
#[template(path = "admin/statistics.html")]
struct Statistics {
    ui_route: String,
    hosts: Vec<HostRow>,
    connected: usize,
    reports: usize,
    libraries: usize,
    storage: String,
    storage_change: Option<String>,
    missing: String,
    counts: Vec<(&'static str, String, String)>,
    redundancy: BTreeMap<usize, [usize; 2]>,
}

struct HostRow {
    name: String,
    status: String,
    scanned: String,
    size: String,
    change: String,
    libraries: Vec<(String, String, String)>,
}

fn number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024.0 || unit == "PiB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.2} {unit}")
            };
        }
        value /= 1024.0;
    }
    unreachable!()
}

fn change(current: u64, previous: u64, fmt: fn(u64) -> String) -> String {
    let sign = match current.cmp(&previous) {
        std::cmp::Ordering::Less => "−",
        std::cmp::Ordering::Equal => "",
        std::cmp::Ordering::Greater => "+",
    };
    format!("{sign}{}", fmt(current.abs_diff(previous)))
}

impl Statistics {
    fn new(rows: Vec<HostReport>, connected: usize, ui_route: String) -> Self {
        let mut totals = BTreeMap::<String, u64>::new();
        let mut previous = BTreeMap::<String, u64>::new();
        let mut matches = BTreeMap::<(String, String), usize>::new();
        let mut hosts = Vec::new();
        let (mut bytes, mut unknown, mut libraries, mut reports) = (0, 0, 0, 0);
        let mut comparable = true;
        let mut previous_bytes = 0;
        for row in rows {
            let mut host = HostRow {
                name: row.name,
                status: row.issue.unwrap_or_else(|| {
                    if row.report.is_some() {
                        "Scanned"
                    } else {
                        "Awaiting scan"
                    }
                    .into()
                }),
                scanned: row.scanned_at.unwrap_or_else(|| "—".into()),
                size: "—".into(),
                change: "—".into(),
                libraries: Vec::new(),
            };
            if let Some(report) = row.report {
                reports += 1;
                bytes += report.totals.bytes;
                unknown += report.totals.missing_sizes;
                libraries += report.libraries.len();
                host.size = size(report.totals.bytes);
                host.libraries = report
                    .libraries
                    .iter()
                    .map(|(name, n, bytes)| (name.clone(), number(*n), size(*bytes)))
                    .collect();
                for (kind, count) in &report.totals.counts {
                    *totals.entry(kind.clone()).or_default() += count;
                }
                if let Some(prev) = row.previous_totals {
                    previous_bytes += prev.bytes;
                    host.change = change(report.totals.bytes, prev.bytes, size);
                    for (kind, n) in &prev.counts {
                        *previous.entry(kind.clone()).or_default() += n;
                    }
                } else {
                    comparable = false;
                }
                for (kind, keys) in &report.titles {
                    for key in keys {
                        *matches.entry((kind.clone(), key.clone())).or_default() += 1;
                    }
                }
            }
            hosts.push(host);
        }
        let mut redundancy = BTreeMap::<usize, [usize; 2]>::new();
        for ((kind, _), n) in matches {
            if n >= 2 {
                redundancy.entry(n).or_default()[usize::from(kind == "Series")] += 1;
            }
        }
        let counts = KINDS
            .iter()
            .map(|(key, label)| {
                let n = *totals.get(*key).unwrap_or(&0);
                let delta = if comparable && reports > 0 {
                    change(n, *previous.get(*key).unwrap_or(&0), number)
                } else {
                    "—".into()
                };
                (*label, number(n), delta)
            })
            .collect();
        Self {
            ui_route,
            hosts,
            connected,
            reports,
            libraries,
            storage: size(bytes),
            storage_change: (comparable && reports > 0)
                .then(|| change(bytes, previous_bytes, size)),
            missing: number(unknown),
            counts,
            redundancy,
        }
    }
}

pub(crate) async fn refresh(State(state): State<ManagementState>) -> Response {
    if let Err(error) = state.library_administration.refresh_statistics().await {
        tracing::error!(%error, "Could not save library statistics");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save inventory statistics.",
        )
            .into_response();
    }
    page(State(state)).await
}

pub(crate) async fn page(State(state): State<ManagementState>) -> Response {
    match state.server_storage.statistics().await {
        Ok(rows) => {
            let mut connected = 0;
            for row in &rows {
                connected += usize::from(
                    state
                        .server_storage
                        .server_status(ServerId::new(row.id))
                        .await
                        .is_healthy(),
                );
            }
            crate::ui::render(Statistics::new(rows, connected, state.paths.ui_route()))
        }
        Err(error) => {
            tracing::error!(%error,"Could not load library statistics");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not load inventory statistics.",
            )
                .into_response()
        }
    }
}
