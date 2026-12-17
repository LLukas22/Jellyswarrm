//! An explicit administrator scan collects size and coverage independently of viewer catalogs.
use super::LibraryAdministration;
pub(crate) mod progress;
pub(crate) mod rankings;
use crate::{domain::security::decrypt_password, servers::Server};
use futures_util::{stream, StreamExt};
use jellyfin_api::{
    library_pagination::LibraryPagination,
    models::{BaseItem, IncludeBaseItemFields, IncludeItemTypes},
    JellyfinClient,
};
use progress::{HostProgress, HostStage, RunningScan};
use rankings::Title;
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
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Report {
    pub(crate) totals: Totals,
    pub(crate) libraries: Vec<(String, u64, u64)>,
    // Earlier snapshots contained only provider keys, without display titles.
    pub(crate) catalog: Option<Vec<Title>>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct HostReport {
    pub(crate) name: String,
    pub(crate) id: i64,
    pub(crate) scanned_at: Option<String>,
    pub(crate) issue: Option<String>,
    pub(crate) report: Option<sqlx::types::Json<Report>>,
    pub(crate) previous_totals: Option<sqlx::types::Json<Totals>>,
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
                        items: saved.totals.counts.values().sum(),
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
    ) -> Result<Report, &'static str> {
        let admin = self
            .servers
            .get_server_admin(server.id)
            .await
            .map_err(|_| "Credential lookup failed")?
            .ok_or("Needs admin credentials")?;
        let password = decrypt_password(&admin.password, &self.admin_key)
            .map_err(|_| "Credentials unavailable")?;
        let client = JellyfinClient::new_with_client(
            server.url.as_str(),
            jellyfin_api::ClientInfo {
                device_id: format!("jellyswarrm-stats-{}", uuid::Uuid::new_v4()),
                ..crate::config::CLIENT_INFO.clone()
            },
            self.transport.clone(),
        )
        .map_err(|_| "Invalid server URL")?;
        let user = client
            .authenticate_by_name(&admin.username, password.as_str())
            .await
            .map_err(|_| "Connection or sign-in failed")?;
        let result = if user.policy.is_some_and(|p| p.is_administrator) {
            collect(&client, &user.id, progress)
                .await
                .map_err(|_| "Inventory incomplete")
        } else {
            Err("Needs administrator access")
        };
        let _ = client.logout().await;
        result
    }
}

async fn collect(
    client: &JellyfinClient,
    user_id: &str,
    progress: &(impl Fn(HostStage) + Sync),
) -> anyhow::Result<Report> {
    use IncludeItemTypes::*;
    let mut report = Report {
        catalog: Some(Vec::new()),
        ..Report::default()
    };
    let mut seen_items = HashSet::new();
    let mut sources = HashSet::new();
    let folders = client.get_media_folders(None).await?;
    let libraries = folders.len();
    for (finished_libraries, folder) in folders.into_iter().enumerate() {
        let reading = |items, total| {
            progress(HostStage::Reading {
                library: folder.name.clone(),
                finished_libraries,
                libraries,
                items,
                total,
            });
        };
        reading(0, 0);
        let mut pages = LibraryPagination::default();
        let mut library_totals = Totals::default();
        let mut library_sources = HashSet::new();
        loop {
            let page = client
                .get_items(
                    user_id,
                    Some(&folder.id),
                    true,
                    Some(vec![
                        Movie,
                        Series,
                        Episode,
                        MusicArtist,
                        MusicAlbum,
                        Audio,
                        Book,
                    ]),
                    Some(250),
                    Some(pages.fetched_count().try_into()?),
                    Some("SortName".into()),
                    Some("Ascending".into()),
                    Some(vec![
                        IncludeBaseItemFields::ProviderIds,
                        IncludeBaseItemFields::MediaSources,
                        IncludeBaseItemFields::MediaStreams,
                    ]),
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
                library_totals.observe_size(&item, &mut library_sources);
                if seen_items.insert(item.id.clone()) {
                    report.observe(item, &mut sources);
                }
            }
            if done == Some(true) {
                break;
            }
        }
        report.libraries.push((
            folder.name,
            pages.fetched_count() as u64,
            library_totals.bytes,
        ));
    }
    Ok(report)
}

impl Report {
    fn observe(&mut self, item: BaseItem, sources: &mut HashSet<String>) {
        *self.totals.counts.entry(item.type_.clone()).or_default() += 1;
        if let Some(title) = Title::from_item(&item) {
            self.catalog.get_or_insert_with(Vec::new).push(title);
        }
        self.totals.observe_size(&item, sources);
    }
}

impl Totals {
    fn observe_size(&mut self, item: &BaseItem, sources: &mut HashSet<String>) {
        if !matches!(item.type_.as_str(), "Movie" | "Episode" | "Audio" | "Book") {
            return;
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
                self.add_size(source["Size"].as_u64());
            }
        } else {
            self.add_size(item.extra.get("Size").and_then(|v| v.as_u64()));
        }
    }

    fn add_size(&mut self, size: Option<u64>) {
        match size {
            Some(bytes) => self.bytes += bytes,
            None => self.missing_sizes += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn statistics_count_items_distinct_sources_and_host_title_matches() {
        let mut report = Report {
            catalog: Some(Vec::new()),
            ..Report::default()
        };
        let mut sources = HashSet::new();
        for (id, kind) in [
            ("a", "Movie"),
            ("b", "Movie"),
            ("c", "Series"),
            ("d", "Book"),
        ] {
            let item = serde_json::from_value(json!({"Id":id,"Name":"Example","Type":kind,
                "ProviderIds":{"Tmdb":"123"},"MediaSources":[{"Id":"first","Size":1024},{"Id":"second"}]})).unwrap();
            report.observe(item, &mut sources);
        }
        assert_eq!(report.totals.counts["Movie"], 2);
        assert_eq!(report.catalog.unwrap().len(), 3);
        assert_eq!(report.totals.bytes, 1024);
        assert_eq!(report.totals.missing_sizes, 1);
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
        let report = collect(&client, "user", &|stage: HostStage| {
            stages.lock().unwrap().push(stage);
        })
        .await
        .unwrap();
        assert_eq!(report.totals.counts["Movie"], 2);
        let percents: Vec<_> = stages
            .lock()
            .unwrap()
            .iter()
            .map(HostStage::percent)
            .collect();
        assert_eq!(percents, [0, 25, 50, 50, 50]);
    }
}
