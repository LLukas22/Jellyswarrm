//! Titles and counts follow the local index. An explicit scan adds what the
//! index does not hold: file sizes and video formats.
use super::LibraryAdministration;
pub(crate) mod inventory;
mod linked;
pub(crate) mod progress;
pub(crate) mod rankings;
use crate::{
    domain::{ids::normalize_media_id, security::decrypt_password},
    servers::Server,
};
use futures_util::{stream, StreamExt};
use inventory::{is_file, is_missing_episode, kind_index, ScannedItem};
use jellyfin_api::{
    library_pagination::LibraryPagination,
    models::{BaseItem, IncludeBaseItemFields, IncludeItemTypes, MediaFolder},
    JellyfinClient,
};
use progress::{HostProgress, HostStage, RunningScan};
use rankings::{Formats, Title};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

pub(crate) const KINDS: [(&str, &str); 7] = [
    ("Movie", "Movies"),
    ("Series", "Series"),
    ("Episode", "Episodes"),
    ("MusicArtist", "Artists"),
    ("MusicAlbum", "Albums"),
    ("Audio", "Songs"),
    ("Book", "Ebooks"),
];

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Totals {
    pub(crate) counts: BTreeMap<String, u64>,
    pub(crate) bytes: u64,
    pub(crate) missing_sizes: u64,
    /// Known only through linked users, who may not see every library.
    #[serde(default)]
    pub(crate) partial: bool,
}

/// What one host's scan read.
#[derive(Default)]
pub(crate) struct Scan {
    pub(crate) libraries: Vec<LibrarySize>,
    pub(crate) items: Vec<ScannedItem>,
    /// Read through linked users, who may not see every library.
    pub(crate) partial: bool,
}

/// Name, files and bytes.
pub(crate) type LibrarySize = (String, u64, u64);

/// A host's live figures, and what its scans recorded.
#[derive(Default)]
pub(crate) struct HostReport {
    pub(crate) name: String,
    pub(crate) id: i64,
    pub(crate) totals: Totals,
    /// A linked account's library is in the local index.
    pub(crate) indexed: bool,
    pub(crate) scanned_at: Option<String>,
    pub(crate) issue: Option<String>,
    pub(crate) libraries: Vec<LibrarySize>,
    /// Figures at the scan before the last one.
    pub(crate) previous_totals: Option<Totals>,
}

impl LibraryAdministration {
    /// Hosts of the running scan, or `None` while no scan runs.
    pub(crate) fn statistics_progress(&self) -> Option<Vec<HostProgress>> {
        self.statistics_scan.snapshot()
    }

    /// Starts a scan in the background, unless one is already running. It does
    /// not depend on the request, so leaving the page does not cancel it.
    pub(crate) async fn start_statistics_scan(&self) -> Result<(), sqlx::Error> {
        let servers = self.servers.list_servers().await?;
        if let Some(running) = self.statistics_scan.begin(&servers) {
            let administration = self.clone();
            tokio::spawn(async move {
                administration.run_statistics_scan(&servers, &running).await;
            });
        }
        Ok(())
    }

    /// Saves each host as it finishes, so a slow host does not hold back others.
    async fn run_statistics_scan(&self, servers: &[Server], running: &RunningScan) {
        stream::iter(servers)
            .for_each_concurrent(3, |server| async move {
                let report = |stage| running.set(server.id, stage);
                report(HostStage::Connecting);
                let result = self.scan_statistics(server, &report).await;
                let outcome = match &result {
                    Ok(saved) => HostStage::Done {
                        items: saved.items.len() as u64,
                        partial: saved.partial,
                    },
                    Err(issue) => HostStage::Failed(issue),
                };
                match self.servers.save_statistics(server.id, result).await {
                    Ok(()) => report(outcome),
                    Err(error) => {
                        tracing::error!(%error, server = %server.name, "Could not save library statistics");
                        report(HostStage::Failed("Could not save results"));
                    }
                }
            })
            .await;
    }

    async fn scan_statistics(
        &self,
        server: &Server,
        progress: &(impl Fn(HostStage) + Sync),
    ) -> Result<Scan, &'static str> {
        let index = self.servers.statistics_index(server.id).await;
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

    fn statistics_client(&self, server: &Server) -> Result<JellyfinClient, &'static str> {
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
        let client = self.statistics_client(server)?;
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
                library_files += u64::from(is_file(&item.type_));
                library_bytes += sizes(&item, &mut library_sources).0;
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

impl Scan {
    fn observe(
        &mut self,
        item: BaseItem,
        sources: &mut HashSet<String>,
        indexed: &HashSet<String>,
    ) {
        let Some(kind) = kind_index(&item.type_) else {
            return;
        };
        if is_missing_episode(&item.type_, item.extra.get("LocationType")) {
            return;
        }
        let id = normalize_media_id(&item.id);
        let indexed = indexed.contains(&id);
        let title = (!indexed).then(|| {
            let provider_ids = item.extra.get("ProviderIds").cloned();
            Title::new(&item.type_, &item.name, item.production_year, provider_ids)
        });
        let (bytes, missing) = sizes(&item, sources);
        self.items.push(ScannedItem {
            id,
            kind,
            bytes,
            missing,
            formats: Formats::from_item(&item),
            indexed,
            title: title.flatten(),
        });
    }
}

/// Bytes of the item's files not in `sources` yet, and how many lack a size.
fn sizes(item: &BaseItem, sources: &mut HashSet<String>) -> (u64, u64) {
    let (mut bytes, mut missing) = (0, 0);
    let mut add = |size: Option<u64>| match size {
        Some(size) => bytes += size,
        None => missing += 1,
    };
    if !is_file(&item.type_) {
        return (0, 0);
    }
    let media = item.extra.get("MediaSources").and_then(|v| v.as_array());
    if let Some(media) = media.filter(|v| !v.is_empty()) {
        for source in media {
            if source["Path"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| source["Id"].as_str().filter(|s| !s.is_empty()))
                .is_some_and(|key| !sources.insert(key.to_owned()))
            {
                continue;
            }
            add(source["Size"].as_u64());
        }
    } else {
        add(item.extra.get("Size").and_then(|v| v.as_u64()));
    }
    (bytes, missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scans_count_each_file_once_and_keep_titles_the_index_lacks() {
        let mut scan = Scan::default();
        let mut sources = HashSet::new();
        let indexed = HashSet::from(["a".to_owned()]);
        for (id, kind) in [
            ("a", "Movie"),
            ("b", "Movie"),
            ("c", "Series"),
            ("d", "Book"),
        ] {
            let item = serde_json::from_value(json!({"Id":id,"Name":"Example","Type":kind,
                "ProviderIds":{"Tmdb":"123"},"MediaSources":[{"Id":"first","Size":1024},{"Id":"second"}]})).unwrap();
            scan.observe(item, &mut sources, &indexed);
        }
        let (totals, titles) = inventory::combine(1, None, Some(scan.items));
        assert_eq!(totals.counts["Movie"], 2);
        // The title of an indexed item is not stored again.
        assert_eq!(titles.len(), 2);
        assert_eq!((totals.bytes, totals.missing_sizes), (1024, 1));
    }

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
