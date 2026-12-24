//! Show what every host holds, rank its titles and follow running scans.
use crate::{
    application::admin::statistics::{
        placement::{destinations, Moved},
        progress::{HostProgress, HostStage},
    },
    domain::ids::ServerId,
    http::state::ManagementState,
    libraries::service::LibraryIndex,
    statistics::{rankings::RankedTitle, HostReport, Statistics, KINDS},
};
use askama::Template;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Form,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

#[derive(Template)]
#[template(path = "admin/statistics.html")]
struct Overview {
    ui_route: String,
    hosts: Vec<HostRow>,
    connected: usize,
    /// Hosts with figures from the index or a scan.
    reports: usize,
    scanned: usize,
    partial: usize,
    items: String,
    storage: String,
    storage_change: Option<String>,
    /// Files without a size.
    missing: Option<String>,
    counts: Vec<(&'static str, String, String)>,
    scan: Option<ScanView>,
}

struct HostRow {
    name: String,
    status: String,
    scanned: String,
    items: String,
    size: String,
    change: String,
    libraries: Vec<(String, String, String)>,
}

/// Refreshes itself every second while a scan runs.
#[derive(Template)]
#[template(path = "admin/statistics_progress.html")]
struct ScanProgressPanel {
    ui_route: String,
    scan: ScanView,
}

struct ScanView {
    finished: usize,
    hosts: Vec<ScanHost>,
}

struct ScanHost {
    id: i64,
    name: String,
    state: &'static str,
    icon: &'static str,
    detail: String,
    percent: usize,
}

impl From<Vec<HostProgress>> for ScanView {
    fn from(hosts: Vec<HostProgress>) -> Self {
        Self {
            finished: hosts.iter().filter(|host| host.stage.finished()).count(),
            hosts: hosts.into_iter().map(ScanHost::from).collect(),
        }
    }
}

impl From<HostProgress> for ScanHost {
    fn from(host: HostProgress) -> Self {
        let percent = host.stage.percent();
        let (state, icon, detail) = match host.stage {
            HostStage::Waiting => ("waiting", "fa-clock", "Waiting".into()),
            HostStage::Connecting => ("active", "fa-rotate", "Connecting…".into()),
            HostStage::Reading {
                library, total: 0, ..
            } => ("active", "fa-rotate", library),
            HostStage::Reading {
                library,
                items,
                total,
                ..
            } => {
                let (items, total) = (number(items as u64), number(total as u64));
                let detail = format!("{library} · {items} of {total}");
                ("active", "fa-rotate", detail)
            }
            HostStage::Done {
                items,
                partial,
                note,
            } => {
                let source = if partial { " · via linked users" } else { "" };
                let note = note.map(|note| format!(" · {note}")).unwrap_or_default();
                let detail = format!("{} items{source}{note}", number(items));
                ("done", "fa-circle-check", detail)
            }
            HostStage::Failed(issue) => ("failed", "fa-circle-exclamation", issue.into()),
        };
        Self {
            id: host.id.as_i64(),
            name: host.name,
            state,
            icon,
            detail,
            percent,
        }
    }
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

impl Overview {
    fn new(
        rows: &[HostReport],
        connected: usize,
        scan: Option<ScanView>,
        ui_route: String,
    ) -> Self {
        let mut totals = BTreeMap::<&str, u64>::new();
        let mut previous = BTreeMap::<&str, u64>::new();
        let mut hosts = Vec::new();
        let (mut bytes, mut unknown, mut reports, mut scanned, mut partial) = (0, 0, 0, 0, 0);
        let mut comparable = true;
        let mut previous_bytes = 0;
        for row in rows {
            let was_scanned = row.scanned();
            let status = match &row.issue {
                Some(issue) => issue,
                None if was_scanned && row.totals.partial => "Scanned via linked users",
                None if was_scanned => "Scanned",
                None if row.indexed => "Not scanned",
                None => "No data yet",
            };
            let mut host = HostRow {
                name: row.name.clone(),
                status: status.into(),
                scanned: row.scanned_at.clone().unwrap_or_else(|| "—".into()),
                items: "—".into(),
                size: "—".into(),
                change: "—".into(),
                libraries: Vec::new(),
            };
            if row.has_data() {
                reports += 1;
                partial += usize::from(row.totals.partial);
                host.items = number(row.totals.counts.values().sum());
                for (kind, count) in &row.totals.counts {
                    *totals.entry(kind).or_default() += count;
                }
                // A change of access is not a change of the library.
                let previous_totals = row
                    .previous_totals
                    .as_ref()
                    .filter(|prev| prev.partial == row.totals.partial);
                if let Some(prev) = previous_totals {
                    previous_bytes += prev.bytes;
                    host.change = change(row.totals.bytes, prev.bytes, size);
                    for (kind, n) in &prev.counts {
                        *previous.entry(kind).or_default() += n;
                    }
                } else {
                    comparable = false;
                }
            }
            if was_scanned {
                scanned += 1;
                bytes += row.totals.bytes;
                unknown += row.totals.missing_sizes;
                host.size = size(row.totals.bytes);
                host.libraries = row
                    .libraries
                    .iter()
                    .map(|(name, n, bytes)| (name.clone(), number(*n), size(*bytes)))
                    .collect();
            }
            hosts.push(host);
        }
        let counts = KINDS
            .iter()
            .map(|(key, label)| {
                let n = *totals.get(key).unwrap_or(&0);
                let delta = if comparable && reports > 0 {
                    change(n, *previous.get(key).unwrap_or(&0), number)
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
            scanned,
            partial,
            items: number(totals.values().sum()),
            storage: size(bytes),
            storage_change: (comparable && reports > 0)
                .then(|| change(bytes, previous_bytes, size)),
            missing: (unknown > 0).then(|| number(unknown)),
            counts,
            scan,
        }
    }
}

pub(crate) async fn refresh(State(state): State<ManagementState>) -> Response {
    if let Err(error) = state.statistics_administration.start_scan().await {
        tracing::error!(
            error = &error as &dyn std::error::Error,
            "Could not start the statistics scan"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not start the scan.",
        )
            .into_response();
    }
    page(State(state)).await
}

pub(crate) async fn progress(State(state): State<ManagementState>) -> Response {
    match scan_view(&state) {
        Some(scan) => crate::ui::render(ScanProgressPanel {
            ui_route: state.paths.ui_route(),
            scan,
        }),
        // Without content the panel stays until the overview reloads, so the
        // page changes only once.
        None => (StatusCode::NO_CONTENT, [("HX-Trigger", "scan-finished")]).into_response(),
    }
}

fn scan_view(state: &ManagementState) -> Option<ScanView> {
    let progress = state.statistics_administration.progress();
    progress.map(ScanView::from)
}

pub(crate) async fn page(State(state): State<ManagementState>) -> Response {
    // Read before the reports: a scan that ends in between still reloads the page.
    let scan = scan_view(&state);
    match state.statistics.current().await {
        Ok(statistics) => {
            let mut connected = 0;
            for row in &statistics.hosts {
                connected += usize::from(
                    state
                        .server_storage
                        .server_status(ServerId::new(row.id))
                        .await
                        .is_healthy(),
                );
            }
            crate::ui::render(Overview::new(
                &statistics.hosts,
                connected,
                scan,
                state.paths.ui_route(),
            ))
        }
        Err(error) => unavailable(&error),
    }
}

fn unavailable(error: &sqlx::Error) -> Response {
    tracing::error!(
        error = error as &dyn std::error::Error,
        "Could not load library statistics"
    );
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not load library statistics.",
    )
        .into_response()
}

fn host_names(statistics: &Statistics) -> HashMap<i64, &str> {
    let hosts = statistics.hosts.iter();
    hosts.map(|host| (host.id, host.name.as_str())).collect()
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct TitleQuery {
    q: String,
    kind: String,
    format: String,
    page: usize,
}

#[derive(Template)]
#[template(path = "admin/statistics_titles.html")]
struct TitlesPage<'a> {
    ui_route: String,
    results: TitleResults<'a>,
}

pub(crate) async fn titles(State(state): State<ManagementState>) -> Response {
    match titles_and_libraries(&state).await {
        Ok((statistics, libraries)) => crate::ui::render(TitlesPage {
            ui_route: state.paths.ui_route(),
            results: TitleResults::new(
                &statistics,
                &libraries,
                &TitleQuery::default(),
                state.paths.ui_route(),
            ),
        }),
        Err(error) => unavailable(&error),
    }
}

#[derive(Template)]
#[template(path = "admin/statistics_results.html")]
struct TitleResults<'a> {
    ui_route: String,
    rows: Vec<(&'a RankedTitle, Vec<&'a str>, PlacementView)>,
    total: String,
    /// Qualifies "hosts" when a video format decides the order.
    ranked_by: &'static str,
    page: usize,
    pages: usize,
    /// Hosts without any titles, without video formats, and with titles only
    /// from linked users.
    missing: usize,
    unscanned: usize,
    partial: usize,
}

impl<'a> TitleResults<'a> {
    fn new(
        statistics: &'a Statistics,
        libraries: &LibraryIndex,
        query: &TitleQuery,
        ui_route: String,
    ) -> Self {
        const PAGE_SIZE: usize = 25;
        let needle = query.q.trim().to_lowercase();
        type Count = fn(&RankedTitle) -> usize;
        let (ranked_by, format): (_, Option<Count>) = match query.format.as_str() {
            "hd" => ("HD ", Some(|title| title.hd)),
            "uhd" => ("4K ", Some(|title| title.uhd)),
            "hdr" => ("HDR ", Some(|title| title.hdr)),
            _ => ("", None),
        };
        let mut matches: Vec<_> = statistics
            .titles
            .iter()
            .filter(|title| match query.kind.as_str() {
                "movie" => !title.series,
                "series" => title.series,
                _ => true,
            })
            .filter(|title| format.is_none_or(|hosts| hosts(title) > 0))
            .filter(|title| title.search_names.contains(&needle))
            .collect();
        if let Some(hosts) = format {
            // Stable, so ties keep the overall ranking.
            matches.sort_by_key(|title| std::cmp::Reverse(hosts(title)));
        }
        let names = host_names(statistics);
        let hosts = |wanted: fn(&HostReport) -> bool| {
            statistics.hosts.iter().filter(|host| wanted(host)).count()
        };
        let pages = matches.len().div_ceil(PAGE_SIZE).max(1);
        let page = query.page.clamp(1, pages);
        let rows = matches
            .iter()
            .skip((page - 1) * PAGE_SIZE)
            .take(PAGE_SIZE)
            .map(|title| {
                let hosts = title.hosts.iter().filter_map(|id| names.get(id).copied());
                let mut hosts: Vec<_> = hosts.collect();
                hosts.sort_unstable();
                (*title, hosts, PlacementView::new(title, &names, libraries))
            })
            .collect();
        Self {
            ui_route,
            rows,
            ranked_by,
            total: number(matches.len() as u64),
            page,
            pages,
            missing: hosts(|host| !host.has_data()),
            unscanned: hosts(|host| host.indexed && !host.scanned()),
            partial: hosts(|host| host.totals.partial && host.has_data()),
        }
    }
}

pub(crate) async fn results(
    State(state): State<ManagementState>,
    Query(query): Query<TitleQuery>,
) -> Response {
    match titles_and_libraries(&state).await {
        Ok((statistics, libraries)) => crate::ui::render(TitleResults::new(
            &statistics,
            &libraries,
            &query,
            state.paths.ui_route(),
        )),
        Err(error) => unavailable(&error),
    }
}

async fn titles_and_libraries(
    state: &ManagementState,
) -> Result<(Arc<Statistics>, Arc<LibraryIndex>), sqlx::Error> {
    let statistics = state.statistics.current().await?;
    Ok((statistics, state.virtual_library_service.index().await?))
}

/// Which library a title is shown in, and where it can go.
struct PlacementView {
    /// Any copy identifies the title: rankings change as libraries do.
    copy: (i64, String),
    series: bool,
    hosts: Vec<(i64, String)>,
    /// ID, name and whether every copy is there.
    libraries: Vec<(String, String, bool)>,
    /// Hosts whose copy was moved, and the library showing it.
    current: Vec<(String, String)>,
    notices: Vec<String>,
}

impl PlacementView {
    fn new(title: &RankedTitle, names: &HashMap<i64, &str>, index: &LibraryIndex) -> Self {
        let name = |id: &i64| Some((*id, (*names.get(id)?).to_owned()));
        let placed: Vec<_> = title
            .copies
            .iter()
            .map(|(host, item)| (host, index.placement(ServerId::new(*host), item)))
            .collect();
        let mut current: Vec<_> = placed
            .iter()
            .filter_map(|(host, library)| Some((name(host)?.1, library.as_ref()?.name.clone())))
            .collect();
        current.sort_unstable();
        current.dedup();
        let libraries = destinations(index, title.series).map(|library| {
            let all = placed
                .iter()
                .all(|(_, placed)| placed.is_some_and(|p| p.virtual_id == library.virtual_id));
            (library.virtual_id.clone(), library.name.clone(), all)
        });
        Self {
            copy: title.copies.first().cloned().unwrap_or_default(),
            series: title.series,
            hosts: title.hosts.iter().filter_map(name).collect(),
            libraries: libraries.collect(),
            current,
            notices: Vec::new(),
        }
    }
}

#[derive(Template)]
#[template(path = "admin/title_placement.html")]
struct PlacementForm {
    ui_route: String,
    placement: PlacementView,
}

#[derive(serde::Deserialize)]
pub(crate) struct MoveTitle {
    copy_host: i64,
    copy_item: String,
    /// Empty for the original library.
    library: String,
    /// Empty for every host.
    #[serde(default)]
    host: String,
}

pub(crate) async fn move_title(
    State(state): State<ManagementState>,
    Form(form): Form<MoveTitle>,
) -> Response {
    let Ok(host) = Some(form.host.trim())
        .filter(|host| !host.is_empty())
        .map(str::parse::<i64>)
        .transpose()
    else {
        return (StatusCode::BAD_REQUEST, "Unknown host.").into_response();
    };
    let statistics = match state.statistics.current().await {
        Ok(statistics) => statistics,
        Err(error) => return unavailable(&error),
    };
    let copy = (form.copy_host, form.copy_item);
    let Some(title) = statistics.titles.iter().find(|t| t.copies.contains(&copy)) else {
        return (StatusCode::NOT_FOUND, "This title is no longer available.").into_response();
    };
    let libraries = &state.virtual_library_service;
    let result = if form.library.is_empty() {
        let copies: Vec<_> = title
            .copies
            .iter()
            .filter(|(id, _)| host.is_none_or(|host| host == *id))
            .map(|(id, item)| (ServerId::new(*id), item.clone()))
            .collect();
        let reset = libraries.reset_titles(&copies).await;
        reset.map(|()| vec!["Shown in its original library.".to_owned()])
    } else {
        state
            .statistics_administration
            .move_title(libraries, title, host, &form.library)
            .await
            .map(|moved| match moved {
                Some(moved) => notices(moved),
                None => vec!["This library cannot show the title. Reload the page.".to_owned()],
            })
    };
    let (notices, index) = match (result, libraries.index().await) {
        (Ok(notices), Ok(index)) => (notices, index),
        (Err(error), _) | (_, Err(error)) => {
            tracing::error!(
                error = &error as &dyn std::error::Error,
                "Could not move a title to another library"
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not move the title.",
            )
                .into_response();
        }
    };
    let names = host_names(&statistics);
    let mut placement = PlacementView::new(title, &names, &index);
    placement.notices = notices;
    crate::ui::render(PlacementForm {
        ui_route: state.paths.ui_route(),
        placement,
    })
}

fn notices(moved: Moved) -> Vec<String> {
    let mut notices = Vec::new();
    if moved.copies > 0 {
        notices.push("Moved. Open apps show it after they reload the library.".to_owned());
    }
    if !moved.already_there.is_empty() {
        let hosts = moved.already_there.join(", ");
        notices.push(format!("Already in this library on {hosts}."));
    }
    for (host, reason) in moved.failed {
        notices.push(format!("Not moved on {host}: {reason}."));
    }
    notices
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(name: &str, series: bool, hosts: Vec<i64>, uhd: usize) -> RankedTitle {
        RankedTitle {
            series,
            copies: hosts.iter().map(|host| (*host, name.into())).collect(),
            hosts,
            search_names: name.to_lowercase(),
            name: name.into(),
            year: None,
            scanned: 1,
            hd: 0,
            uhd,
            hdr: 0,
        }
    }

    #[test]
    fn titles_are_searched_filtered_and_paged() {
        let mut titles = vec![
            title("Dune", false, vec![1, 2], 1),
            title("Heat", false, vec![2], 2),
            title("Dark", true, vec![1], 0),
        ];
        titles.extend((0..30).map(|i| title(&format!("Film {i}"), false, vec![1], 0)));
        let host = |id, name: &str| HostReport {
            id,
            name: name.into(),
            indexed: true,
            ..HostReport::default()
        };
        let statistics = Statistics {
            titles,
            hosts: vec![host(1, "Beta"), host(2, "Alpha")],
        };
        let index = LibraryIndex::default();
        let find = |q: &str, kind: &str, format: &str, page| {
            let (q, kind, format) = (q.into(), kind.into(), format.into());
            let query = TitleQuery {
                q,
                kind,
                format,
                page,
            };
            let found = TitleResults::new(&statistics, &index, &query, "ui".into());
            let names: Vec<_> = found.rows.iter().map(|(t, ..)| t.name.clone()).collect();
            (names, found.page, found.pages)
        };
        assert_eq!(find(" DUNE ", "", "", 0), (vec!["Dune".into()], 1, 1));
        assert_eq!(find("", "series", "", 1).0, ["Dark"]);
        assert_eq!(find("", "", "uhd", 1).0, ["Heat", "Dune"]);
        let (rows, page, pages) = find("", "", "", 99);
        assert_eq!((rows.len(), page, pages), (8, 2, 2));
        assert!(find("nothing", "", "", 1).0.is_empty());
        let all = TitleResults::new(&statistics, &index, &TitleQuery::default(), "ui".into());
        assert_eq!(all.rows[0].1, ["Alpha", "Beta"]);
        assert_eq!((all.missing, all.unscanned), (0, 2));
    }

    #[test]
    fn hosts_show_counts_before_their_first_scan() {
        let mut indexed = HostReport {
            indexed: true,
            ..HostReport::default()
        };
        indexed.totals.counts.insert("Movie".into(), 1200);
        let empty = HostReport::default();
        let overview = Overview::new(&[indexed, empty], 2, None, "ui".into());
        assert_eq!((overview.reports, overview.scanned), (1, 0));
        assert_eq!(overview.counts[0].1, "1,200");
        let [indexed, empty] = overview.hosts.as_slice() else {
            unreachable!()
        };
        assert_eq!((&*indexed.items, &*indexed.size), ("1,200", "—"));
        assert_eq!(indexed.status, "Not scanned");
        assert_eq!((&*empty.items, &*empty.status), ("—", "No data yet"));
    }

    #[tokio::test]
    async fn a_finished_scan_keeps_its_panel_until_the_overview_reloads() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::persistence::MIGRATOR.run(&pool).await.unwrap();
        let fixture =
            crate::test_support::adapters::AdapterFixture::new(pool, Default::default()).await;
        let response = progress(State(fixture.management.clone())).await;
        // htmx does not swap a response without content.
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let event = response.headers()["HX-Trigger"].to_str().unwrap();
        let overview = Overview::new(&[], 0, None, "ui".into()).render().unwrap();
        assert!(overview.contains(&format!("hx-trigger=\"{event}\"")));
    }
}
