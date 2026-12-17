//! An explicit administrator scan collects size and coverage independently of viewer catalogs.
use super::LibraryAdministration;
use crate::{domain::security::decrypt_password, servers::Server};
use futures_util::{stream, StreamExt};
use jellyfin_api::{
    library_pagination::LibraryPagination,
    models::{BaseItem, IncludeBaseItemFields, IncludeItemTypes},
    JellyfinClient,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};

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
    // Each host contributes at most once to a matched title.
    pub(crate) titles: BTreeMap<String, BTreeSet<String>>,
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
    pub(crate) async fn refresh_statistics(&self) -> Result<(), sqlx::Error> {
        let Ok(_guard) = self.scan_lock.try_lock() else {
            // Share the result of the scan already in progress.
            drop(self.scan_lock.lock().await);
            return Ok(());
        };
        let servers = self.servers.list_servers().await?;
        let results = stream::iter(servers)
            .map(|server| async move { (server.id, self.scan_statistics(&server).await) })
            .buffer_unordered(3)
            .collect::<Vec<_>>()
            .await;
        self.servers.save_statistics(results).await
    }

    async fn scan_statistics(&self, server: &Server) -> Result<Report, &'static str> {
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
            collect(&client, &user.id)
                .await
                .map_err(|_| "Inventory incomplete")
        } else {
            Err("Needs administrator access")
        };
        let _ = client.logout().await;
        result
    }
}

async fn collect(client: &JellyfinClient, user_id: &str) -> anyhow::Result<Report> {
    use IncludeItemTypes::*;
    let mut report = Report::default();
    let mut seen_items = HashSet::new();
    let mut sources = HashSet::new();
    for folder in client.get_media_folders(None).await? {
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
                    ]),
                )
                .await?;
            let total = usize::try_from(page.total_record_count)?;
            let done = pages.accept_page(Some(total), page.items.iter().map(|i| i.id.as_str()))?;
            anyhow::ensure!(
                pages.fetched_count() <= total,
                "Inconsistent inventory count"
            );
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
        if let Some(ids) = item
            .extra
            .get("ProviderIds")
            .and_then(|v| v.as_object())
            .filter(|_| matches!(item.type_.as_str(), "Movie" | "Series"))
        {
            for provider in ["tmdb", "imdb", "tvdb"] {
                if let Some(id) = ids
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(provider))
                    .and_then(|(_, v)| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.titles
                        .entry(item.type_.clone())
                        .or_default()
                        .insert(format!("{provider}:{id}"));
                    break;
                }
            }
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
        let mut report = Report::default();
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
        assert_eq!(report.titles["Movie"].len(), 1);
        assert_eq!(report.titles["Series"].len(), 1);
        assert_eq!(report.totals.bytes, 1024);
        assert_eq!(report.totals.missing_sizes, 1);
    }
}
