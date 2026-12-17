//! Read every host for the statistics. The catalog index supplies counts and
//! titles; these scans add what it does not hold: file sizes and video formats.
mod linked;
pub(crate) mod progress;

use crate::{
    application::library_views::LibraryViews,
    auth::UserAuthorizationService,
    domain::security::{decrypt_password, HashedPassword},
    servers::{Server, ServerStorageService},
    statistics::{
        inventory::{self, Scan},
        StatisticsService,
    },
};
use futures_util::{stream, StreamExt};
use jellyfin_api::{
    library_pagination::LibraryPagination,
    models::{IncludeBaseItemFields, IncludeItemTypes, MediaFolder},
    JellyfinClient,
};
use progress::{HostProgress, HostStage, RunningScan, ScanProgress};
use std::{collections::HashSet, sync::Arc};

/// Scans every host in the background and reports how far it is.
#[derive(Clone)]
pub(crate) struct StatisticsAdministration {
    servers: Arc<ServerStorageService>,
    users: Arc<UserAuthorizationService>,
    views: LibraryViews,
    statistics: Arc<StatisticsService>,
    admin_key: HashedPassword,
    transport: reqwest::Client,
    progress: ScanProgress,
}

impl StatisticsAdministration {
    pub(crate) fn new(
        servers: Arc<ServerStorageService>,
        users: Arc<UserAuthorizationService>,
        views: LibraryViews,
        statistics: Arc<StatisticsService>,
        admin_key: HashedPassword,
        transport: reqwest::Client,
    ) -> Self {
        Self {
            servers,
            users,
            views,
            statistics,
            admin_key,
            transport,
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
        let servers = self.servers.list_servers().await?;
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
                let result = self.scan_host(server, &report).await;
                let outcome = match &result {
                    Ok(saved) => HostStage::Done {
                        items: saved.items.len() as u64,
                        partial: saved.partial,
                    },
                    Err(issue) => HostStage::Failed(issue),
                };
                match self.statistics.save_scan(server.id, result).await {
                    Ok(()) => report(outcome),
                    Err(error) => {
                        tracing::error!(%error, server = %server.name, "Could not save a statistics scan");
                        report(HostStage::Failed("Could not save results"));
                    }
                }
            })
            .await;
    }

    async fn scan_host(
        &self,
        server: &Server,
        progress: &(impl Fn(HostStage) + Sync),
    ) -> Result<Scan, &'static str> {
        let index = self.statistics.index(server.id).await;
        let indexed: HashSet<String> = index
            .map_err(|_| "Could not read the local index")?
            .into_iter()
            .flat_map(|index| index.into_keys())
            .collect();
        match self.scan_as_admin(server, &indexed, progress).await? {
            Some(scan) => Ok(scan),
            None => self.scan_linked(server, &indexed, progress).await,
        }
    }

    fn client(&self, server: &Server) -> Result<JellyfinClient, &'static str> {
        JellyfinClient::new_with_client(
            server.url.as_str(),
            jellyfin_api::ClientInfo {
                device_id: format!("jellyswarrm-stats-{}", uuid::Uuid::new_v4()),
                ..crate::config::CLIENT_INFO.clone()
            },
            self.transport.clone(),
        )
        .map_err(|_| "Invalid server URL")
    }

    /// `None` when the host has no saved account that is still an administrator.
    async fn scan_as_admin(
        &self,
        server: &Server,
        indexed: &HashSet<String>,
        progress: &(impl Fn(HostStage) + Sync),
    ) -> Result<Option<Scan>, &'static str> {
        let Some(admin) = self
            .servers
            .get_server_admin(server.id)
            .await
            .map_err(|_| "Credential lookup failed")?
        else {
            return Ok(None);
        };
        let Ok(password) = decrypt_password(&admin.password, &self.admin_key) else {
            return Ok(None);
        };
        let client = self.client(server)?;
        let user = match client
            .authenticate_by_name(&admin.username, password.as_str())
            .await
        {
            Ok(user) => user,
            Err(jellyfin_api::error::Error::AuthenticationFailed(_)) => return Ok(None),
            Err(_) => return Err("Connection failed"),
        };
        let result = if user.policy.is_some_and(|p| p.is_administrator) {
            async {
                let folders = client.get_media_folders(None).await?;
                let libraries = folders.into_iter().map(|folder| Library {
                    client: &client,
                    user_id: &user.id,
                    folder,
                });
                collect(libraries.collect(), &item_types(), indexed, progress).await
            }
            .await
            .map(Some)
            .map_err(|_| "Inventory incomplete")
        } else {
            Ok(None)
        };
        let _ = client.logout().await;
        result
    }
}

/// A library and the account that reads it.
struct Library<'a> {
    client: &'a JellyfinClient,
    user_id: &'a str,
    folder: MediaFolder,
}

fn item_types() -> Vec<IncludeItemTypes> {
    use IncludeItemTypes::*;
    vec![Movie, Series, Episode, MusicArtist, MusicAlbum, Audio, Book]
}

fn file_types() -> Vec<IncludeItemTypes> {
    use IncludeItemTypes::*;
    vec![Movie, Episode, Audio, Book]
}

/// Reads `types` from every library. Items in `indexed` are already known, so
/// only their sizes and formats are kept.
async fn collect(
    libraries: Vec<Library<'_>>,
    types: &[IncludeItemTypes],
    indexed: &HashSet<String>,
    progress: &(impl Fn(HostStage) + Sync),
) -> anyhow::Result<Scan> {
    let mut scan = Scan::default();
    let mut seen_items = HashSet::new();
    let mut sources = HashSet::new();
    let count = libraries.len();
    for (finished_libraries, library) in libraries.into_iter().enumerate() {
        let Library {
            client,
            user_id,
            folder,
        } = library;
        let reading = |items, total| {
            progress(HostStage::Reading {
                library: folder.name.clone(),
                finished_libraries,
                libraries: count,
                items,
                total,
            });
        };
        reading(0, 0);
        let mut pages = LibraryPagination::default();
        let (mut library_files, mut library_bytes) = (0, 0);
        let mut library_sources = HashSet::new();
        loop {
            let page = client
                .get_items(
                    user_id,
                    Some(&folder.id),
                    true,
                    Some(types.to_vec()),
                    Some(250),
                    Some(pages.fetched_count().try_into()?),
                    Some("SortName".into()),
                    Some("Ascending".into()),
                    Some(vec![
                        IncludeBaseItemFields::ProviderIds,
                        IncludeBaseItemFields::MediaSources,
                    ]),
                    // A server may otherwise list a collection in place of
                    // the movies in it.
                    Some(false),
                )
                .await?;
            let total = usize::try_from(page.total_record_count)?;
            let done = pages.accept_page(Some(total), page.items.iter().map(|i| i.id.as_str()))?;
            anyhow::ensure!(
                pages.fetched_count() <= total,
                "Inconsistent inventory count"
            );
            reading(pages.fetched_count(), total);
            for item in page.items {
                library_files += u64::from(inventory::is_file(&item.type_));
                library_bytes += inventory::sizes(&item, &mut library_sources).0;
                if seen_items.insert(item.id.clone()) {
                    scan.observe(item, &mut sources, indexed);
                }
            }
            if done == Some(true) {
                break;
            }
        }
        scan.libraries
            .push((folder.name, library_files, library_bytes));
    }
    Ok(scan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn collecting_reports_progress_per_library() {
        use wiremock::{
            matchers::{path_regex, query_param},
            Mock, MockServer, ResponseTemplate,
        };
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
        let scan = collect(libraries.collect(), &item_types(), &HashSet::new(), &report)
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
    }
}
