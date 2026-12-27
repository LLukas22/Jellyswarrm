//! Read every host for the statistics. The catalog index supplies counts and
//! titles; these scans add what it does not hold: file sizes and video formats.
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::Context;
use futures_util::{stream, StreamExt};
use jellyfin_api::{
    error::Error as BackendError,
    models::{IncludeBaseItemFields, IncludeItemTypes, ItemsResponse, MediaFolder},
    JellyfinClient,
};
use jellyswarrm_media::ServerId;
use tracing::Instrument;

use crate::{
    auth::temporary_login::{AdminLoginError, AdminLogins, TemporaryLogin},
    indexer::blocking,
    servers::Server,
    services::Services,
    statistics::inventory::{self, Index, Scan},
    ui::library_views::LibraryViews,
};

/// Items per page. A page that times out is asked for again at half the size,
/// since listing every file of an item makes large pages slow.
const PAGE_SIZE: usize = 250;
const MIN_PAGE_SIZE: usize = 25;
const PAGE_ATTEMPTS: u32 = 4;
const LIBRARY_CHANGED: &str = "Library changed during scan";

/// Logs why a host could not be read and returns the status shown for it.
pub(super) fn failed(error: anyhow::Error) -> &'static str {
    tracing::warn!(
        error = AsRef::<dyn std::error::Error>::as_ref(&error),
        "Statistics scan failed"
    );
    match error.downcast_ref::<BackendError>() {
        Some(BackendError::Network(error)) if error.is_timeout() => "Host timed out",
        Some(BackendError::Network(_)) => "Connection failed",
        Some(BackendError::Unauthorized | BackendError::Forbidden) => "Access denied",
        Some(BackendError::ServerError(_)) => "Host returned an error",
        _ => "Inventory incomplete",
    }
}

/// Scans every host in the background and reports how far it is.
#[derive(Clone)]
pub(crate) struct StatisticsAdministration {
    pub(super) services: Services,
    pub(super) views: LibraryViews,
    admins: AdminLogins,
    pub(super) page_timeout: Duration,
    progress: ScanProgress,
}

impl StatisticsAdministration {
    pub(crate) fn new(
        services: Services,
        views: LibraryViews,
        admins: AdminLogins,
        page_timeout: Duration,
    ) -> Self {
        Self {
            services,
            views,
            admins,
            page_timeout,
            progress: ScanProgress::default(),
        }
    }

    /// Hosts of the running scan, or `None` while no scan runs.
    pub(crate) fn progress(&self) -> Option<Vec<HostProgress>> {
        self.progress.snapshot()
    }

    /// Starts a scan in the background, unless one is already running. It does
    /// not depend on the request, so leaving the page does not cancel it.
    pub(crate) async fn start_scan(&self) -> Result<(), sqlx::Error> {
        let servers = self.services.server_storage.list_servers().await?;
        if let Some(running) = self.progress.begin(&servers) {
            let administration = self.clone();
            tokio::spawn(async move {
                administration.run_scan(&servers, &running).await;
            });
        }
        Ok(())
    }

    /// Saves each host as it finishes, so a slow host does not hold back others.
    async fn run_scan(&self, servers: &[Server], running: &RunningScan) {
        stream::iter(servers)
            .for_each_concurrent(3, |server| async move {
                let report = |stage| running.set(server.id, stage);
                report(HostStage::Connecting);
                let span = tracing::info_span!("statistics", server = %server.name);
                let result = self.scan_host(server, &report).instrument(span).await;
                let outcome = match &result {
                    Ok(saved) => HostStage::Done {
                        items: saved.items.len() as u64,
                        partial: saved.partial,
                        note: saved.note,
                    },
                    Err(issue) => HostStage::Failed(issue),
                };
                let index = self.index(server.id).await.unwrap_or_default();
                let saved = self.services.statistics.save_scan(server.id, index, result);
                match saved.await {
                    Ok(()) => report(outcome),
                    Err(error) => {
                        tracing::error!(error = &error as &dyn std::error::Error, server = %server.name, "Could not save a statistics scan");
                        report(HostStage::Failed("Could not save results"));
                    }
                }
            })
            .await;
    }

    /// What the library index has of the host.
    async fn index(&self, server: ServerId) -> Result<Option<Index>, &'static str> {
        let libraries = self.services.indexer.libraries();
        let index = blocking(move || libraries.index(server)).await;
        let index = index.map_err(|_| "Could not read the local index")?;
        index.map_err(|_| "Could not read the local index")
    }

    pub(super) async fn scan_host(
        &self,
        server: &Server,
        progress: &(impl Fn(HostStage) + Sync),
    ) -> Result<Scan, &'static str> {
        let indexed: HashSet<String> = self
            .index(server.id)
            .await?
            .into_iter()
            .flat_map(|index| index.into_keys())
            .collect();
        match self.scan_as_admin(server, &indexed, progress).await? {
            Some(scan) => Ok(scan),
            None => self.scan_linked(server, &indexed, progress).await,
        }
    }

    /// `None` when the host has no saved account that is still an administrator.
    async fn scan_as_admin(
        &self,
        server: &Server,
        indexed: &HashSet<String>,
        progress: &(impl Fn(HostStage) + Sync),
    ) -> Result<Option<Scan>, &'static str> {
        let login = match self.admins.open(server, "stats").await {
            Ok(login) => login,
            Err(
                AdminLoginError::NotConfigured
                | AdminLoginError::Decryption(_)
                | AdminLoginError::Backend(BackendError::AuthenticationFailed(_)),
            ) => return Ok(None),
            Err(AdminLoginError::Storage(_)) => return Err("Credential lookup failed"),
            Err(AdminLoginError::Backend(error)) => return Err(failed(error.into())),
        };
        let result = if login.is_administrator() {
            async {
                let folders = login.client.get_media_folders(None).await?;
                let libraries = folders.into_iter().map(|folder| library(&login, folder));
                let types = item_types();
                collect(
                    libraries.collect(),
                    &types,
                    indexed,
                    progress,
                    self.page_timeout,
                )
                .await
            }
            .await
            .map(Some)
            .map_err(failed)
        } else {
            Ok(None)
        };
        login.close().await;
        result
    }
}

/// A library and the account that reads it.
pub(super) struct Library<'a> {
    client: &'a JellyfinClient,
    user_id: &'a str,
    folder: MediaFolder,
}

pub(super) fn library(login: &TemporaryLogin, folder: MediaFolder) -> Library<'_> {
    Library {
        client: &login.client,
        user_id: &login.user.id,
        folder,
    }
}

pub(super) fn item_types() -> Vec<IncludeItemTypes> {
    use IncludeItemTypes::*;
    vec![Movie, Series, Episode, MusicArtist, MusicAlbum, Audio, Book]
}

pub(super) fn file_types() -> Vec<IncludeItemTypes> {
    use IncludeItemTypes::*;
    vec![Movie, Episode, Audio, Book]
}

/// Reads `types` from every library. Items in `indexed` are already known, so
/// only their sizes and formats are kept.
///
/// A library may change while it is read: the host adds items, or items with
/// the same sort name move between pages. It is still read to its end, each
/// item counted once, and the scan notes the change.
pub(super) async fn collect(
    libraries: Vec<Library<'_>>,
    types: &[IncludeItemTypes],
    indexed: &HashSet<String>,
    progress: &(impl Fn(HostStage) + Sync),
    timeout: Duration,
) -> anyhow::Result<Scan> {
    let mut scan = Scan::default();
    let mut seen_items = HashSet::new();
    let mut sources = HashSet::new();
    let count = libraries.len();
    for (finished_libraries, library) in libraries.into_iter().enumerate() {
        let name = &library.folder.name;
        let reading = |items, total| {
            progress(HostStage::Reading {
                library: name.clone(),
                finished_libraries,
                libraries: count,
                items,
                total,
            });
        };
        reading(0, 0);
        let (mut library_files, mut library_bytes) = (0, 0);
        let mut library_sources = HashSet::new();
        let mut library_items = HashSet::new();
        // The host's position, which also counts items it repeated.
        let (mut offset, mut size, mut total, mut changed) = (0, PAGE_SIZE, None, false);
        loop {
            let page = page(&library, types, offset, &mut size, timeout)
                .await
                .with_context(|| format!("reading library \"{name}\" at item {offset}"))?;
            let page_total = usize::try_from(page.total_record_count)?;
            changed |= total.is_some_and(|total| total != page_total);
            total = Some(page_total);
            offset += page.items.len();
            let before = library_items.len();
            for item in page.items {
                if !library_items.insert(item.id.clone()) {
                    continue;
                }
                library_files += u64::from(inventory::is_file(&item.type_));
                library_bytes += inventory::sizes(&item, &mut library_sources).0;
                if seen_items.insert(item.id.clone()) {
                    scan.observe(item, &mut sources, indexed);
                }
            }
            reading(library_items.len(), page_total.max(library_items.len()));
            // A page of only repeated items would never end the library.
            if library_items.len() == before || offset >= page_total {
                break;
            }
        }
        if changed || total != Some(library_items.len()) || offset != library_items.len() {
            scan.note = Some(LIBRARY_CHANGED);
        }
        scan.libraries
            .push((library.folder.name, library_files, library_bytes));
    }
    Ok(scan)
}

/// The page at `offset`, tried again while the host may still answer it.
async fn page(
    library: &Library<'_>,
    types: &[IncludeItemTypes],
    offset: usize,
    size: &mut usize,
    timeout: Duration,
) -> Result<ItemsResponse, BackendError> {
    for attempt in 1.. {
        let error = match library
            .client
            .get_items(
                library.user_id,
                Some(&library.folder.id),
                true,
                Some(types.to_vec()),
                Some(*size as i32),
                Some(offset as i32),
                Some("SortName".into()),
                Some("Ascending".into()),
                Some(vec![
                    IncludeBaseItemFields::ProviderIds,
                    IncludeBaseItemFields::MediaSources,
                ]),
                // A server may otherwise list a collection in place of
                // the movies in it.
                Some(false),
                Some(timeout),
            )
            .await
        {
            Ok(page) => return Ok(page),
            Err(error) => error,
        };
        // An unreadable page reads the same next time.
        let retry = match &error {
            BackendError::Network(error) => !error.is_decode(),
            BackendError::ServerError(_) => true,
            _ => false,
        };
        if !retry || attempt == PAGE_ATTEMPTS {
            return Err(error);
        }
        if matches!(&error, BackendError::Network(error) if error.is_timeout()) {
            *size = (*size / 2).max(MIN_PAGE_SIZE);
        }
        let library = &library.folder.name;
        tracing::warn!(
            library,
            offset,
            attempt,
            error = &error as &dyn std::error::Error,
            "Retrying a statistics page"
        );
        tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
    }
    unreachable!("the last attempt returns")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HostStage {
    Waiting,
    Connecting,
    Reading {
        library: String,
        finished_libraries: usize,
        libraries: usize,
        items: usize,
        total: usize,
    },
    Done {
        items: u64,
        /// Read through linked users, who may not see every library.
        partial: bool,
        /// Why the result may be slightly off, such as a library that
        /// changed while it was read.
        note: Option<&'static str>,
    },
    Failed(&'static str),
}

impl HostStage {
    pub(crate) fn finished(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Failed(_))
    }

    /// Libraries weigh the same, since a library's size is known only once its
    /// first page arrives.
    pub(crate) fn percent(&self) -> usize {
        match self {
            Self::Waiting | Self::Connecting => 0,
            Self::Reading {
                finished_libraries,
                libraries,
                items,
                total,
                ..
            } => {
                let current = (100 * items).checked_div(*total).unwrap_or(0).min(100);
                (100 * finished_libraries + current)
                    .checked_div(*libraries)
                    .unwrap_or(0)
                    .min(100)
            }
            Self::Done { .. } | Self::Failed(_) => 100,
        }
    }
}

#[derive(Clone)]
pub(crate) struct HostProgress {
    pub(crate) id: ServerId,
    pub(crate) name: String,
    pub(crate) stage: HostStage,
}

/// The hosts of the running scan, or `None` while no scan runs.
#[derive(Clone, Default)]
pub(crate) struct ScanProgress(Arc<Mutex<Option<Vec<HostProgress>>>>);

impl ScanProgress {
    fn lock(&self) -> MutexGuard<'_, Option<Vec<HostProgress>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn snapshot(&self) -> Option<Vec<HostProgress>> {
        self.lock().clone()
    }

    /// Claims the scan, or returns `None` when one is already running.
    pub(crate) fn begin(&self, servers: &[Server]) -> Option<RunningScan> {
        let mut hosts = self.lock();
        if hosts.is_some() {
            return None;
        }
        let waiting = servers.iter().map(|server| HostProgress {
            id: server.id,
            name: server.name.clone(),
            stage: HostStage::Waiting,
        });
        *hosts = Some(waiting.collect());
        Some(RunningScan(self.clone()))
    }
}

/// Ends the scan when dropped, also if its task panics.
pub(crate) struct RunningScan(ScanProgress);

impl RunningScan {
    pub(crate) fn set(&self, id: ServerId, stage: HostStage) {
        let mut hosts = self.0.lock();
        if let Some(host) = hosts.iter_mut().flatten().find(|host| host.id == id) {
            host.stage = stage;
        }
    }
}

impl Drop for RunningScan {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn percent_advances_through_libraries() {
        let reading = |finished_libraries, items, total| {
            HostStage::Reading {
                library: "Films".into(),
                finished_libraries,
                libraries: 4,
                items,
                total,
            }
            .percent()
        };
        assert_eq!(reading(0, 0, 0), 0);
        assert_eq!(reading(0, 500, 1000), 12);
        assert_eq!(reading(1, 0, 0), 25);
        assert_eq!(reading(3, 10, 10), 100);
        assert_eq!(HostStage::Failed("Offline").percent(), 100);
    }

    #[test]
    fn only_one_scan_runs_at_a_time() {
        let progress = ScanProgress::default();
        let running = progress.begin(&[]).unwrap();
        assert!(progress.begin(&[]).is_none());
        drop(running);
        assert!(progress.snapshot().is_none());
        assert!(progress.begin(&[]).is_some());
    }

    #[tokio::test]
    async fn collecting_reports_progress_per_library() {
        use wiremock::matchers::path_regex;
        use wiremock::matchers::query_param;
        use wiremock::Mock;
        use wiremock::MockServer;
        use wiremock::ResponseTemplate;
        let upstream = MockServer::start().await;
        let reply = |body| ResponseTemplate::new(200).set_body_json(body);
        Mock::given(path_regex("MediaFolders"))
            .respond_with(reply(json!({"Items": [
                {"Id": "films", "Name": "Films"}, {"Id": "empty", "Name": "Empty"}
            ], "TotalRecordCount": 2})))
            .mount(&upstream)
            .await;
        for (start, id) in [("0", "a"), ("1", "b")] {
            Mock::given(query_param("ParentId", "films"))
                .and(query_param("StartIndex", start))
                .respond_with(reply(json!({
                    "Items": [{"Id": id, "Name": id, "Type": "Movie"}], "TotalRecordCount": 2
                })))
                .mount(&upstream)
                .await;
        }
        Mock::given(query_param("ParentId", "empty"))
            .respond_with(reply(json!({"Items": [], "TotalRecordCount": 0})))
            .mount(&upstream)
            .await;

        let client =
            JellyfinClient::new(&upstream.uri(), crate::config::CLIENT_INFO.clone()).unwrap();
        let stages = std::sync::Mutex::new(Vec::new());
        let libraries = client.get_media_folders(None).await.unwrap();
        let libraries = libraries.into_iter().map(|folder| Library {
            client: &client,
            user_id: "user",
            folder,
        });
        let report = |stage: HostStage| stages.lock().unwrap().push(stage);
        let timeout = Duration::from_secs(5);
        let scan = collect(
            libraries.collect(),
            &item_types(),
            &HashSet::new(),
            &report,
            timeout,
        )
        .await
        .unwrap();
        assert_eq!(scan.items.len(), 2);
        let percents: Vec<_> = stages
            .lock()
            .unwrap()
            .iter()
            .map(HostStage::percent)
            .collect();
        assert_eq!(percents, [0, 25, 50, 50, 50]);
        assert_eq!(scan.note, None);
    }

    async fn read_films(upstream: &wiremock::MockServer, timeout: Duration) -> Scan {
        let client =
            JellyfinClient::new(&upstream.uri(), crate::config::CLIENT_INFO.clone()).unwrap();
        let folder = serde_json::from_value(json!({"Id": "films", "Name": "Films"})).unwrap();
        let films = Library {
            client: &client,
            user_id: "user",
            folder,
        };
        let types = item_types();
        let none = HashSet::new();
        let scan = collect(vec![films], &types, &none, &|_| {}, timeout);
        scan.await.unwrap()
    }

    fn movies(ids: &[&str], total: usize) -> serde_json::Value {
        let items: Vec<_> = ids
            .iter()
            .map(|id| json!({"Id": id, "Name": id, "Type": "Movie"}))
            .collect();
        json!({"Items": items, "TotalRecordCount": total})
    }

    #[tokio::test]
    async fn changing_libraries_are_read_to_the_end_and_slow_pages_shrink() {
        use wiremock::matchers::query_param;
        use wiremock::Mock;
        use wiremock::MockServer;
        use wiremock::ResponseTemplate;
        let reply = |body| ResponseTemplate::new(200).set_body_json(body);
        let upstream = MockServer::start().await;
        // An item is added after the first page, so "b" moves to the next one.
        for (start, body) in [("0", movies(&["a", "b"], 3)), ("2", movies(&["b", "c"], 4))] {
            Mock::given(query_param("StartIndex", start))
                .respond_with(reply(body))
                .mount(&upstream)
                .await;
        }
        let scan = read_films(&upstream, Duration::from_secs(5)).await;
        assert_eq!(scan.libraries, [("Films".to_string(), 3, 0)]);
        assert_eq!(scan.note, Some(LIBRARY_CHANGED));

        let upstream = MockServer::start().await;
        let slow = reply(movies(&["a"], 1)).set_delay(Duration::from_secs(3));
        Mock::given(query_param("Limit", PAGE_SIZE.to_string()))
            .respond_with(slow)
            .mount(&upstream)
            .await;
        Mock::given(query_param("Limit", (PAGE_SIZE / 2).to_string()))
            .respond_with(reply(movies(&["a"], 1)))
            .mount(&upstream)
            .await;
        let scan = read_films(&upstream, Duration::from_millis(500)).await;
        assert_eq!((scan.items.len(), scan.note), (1, None));
    }
}
