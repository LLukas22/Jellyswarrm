use super::*;
use crate::{
    application::admin::libraries::statistics::{
        inventory::{combine, pack, unpack, Index, IndexedItem, ScannedItem},
        rankings::Rankings,
        HostReport, LibrarySize, Scan, Totals,
    },
    persistence::epochs,
};
use sqlx::types::Json;

/// Removing a mapping removes its index.
pub(super) const DOMAINS: &[&epochs::Epoch] =
    &[&epochs::SERVERS, &epochs::STATISTICS, &epochs::AUTH];

#[derive(Default)]
pub(crate) struct Statistics {
    pub(crate) hosts: Vec<HostReport>,
    pub(crate) rankings: Rankings,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Report {
    totals: Totals,
    libraries: Vec<LibrarySize>,
}

#[derive(sqlx::FromRow)]
struct HostRow {
    id: i64,
    name: String,
    scanned_at: Option<String>,
    issue: Option<String>,
    report: Option<Json<Report>>,
    previous_totals: Option<Json<Totals>>,
    files: Option<Vec<u8>>,
}

impl ServerStorageService {
    /// Every host's figures and titles, kept until an index or scan changes.
    pub(crate) async fn statistics(&self) -> Result<Arc<Statistics>, sqlx::Error> {
        self.statistics
            .get_or_load((), self.load_statistics())
            .await
    }

    async fn load_statistics(&self) -> Result<Arc<Statistics>, sqlx::Error> {
        let rows: Vec<HostRow> = sqlx::query_as(
            "SELECT s.id, s.name, i.scanned_at, i.issue, i.report, i.previous_totals, i.files
             FROM servers s LEFT JOIN inventory_statistics i ON i.server_id = s.id
             ORDER BY s.name COLLATE NOCASE, s.id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut indexes: HashMap<i64, Vec<Vec<u8>>> = HashMap::new();
        let packed: Vec<(i64, Vec<u8>)> = sqlx::query_as(
            "SELECT m.server_id, i.items
             FROM statistics_index i JOIN server_mappings m ON m.id = i.mapping_id
             ORDER BY i.mapping_id",
        )
        .fetch_all(&self.pool)
        .await?;
        for (server, items) in packed {
            indexes.entry(server).or_default().push(items);
        }
        blocking(move || {
            let mut statistics = Statistics::default();
            let mut catalog = Vec::new();
            for row in rows {
                let index = indexes.remove(&row.id).map(|packed| merge(&packed));
                let index = index.transpose()?;
                let scan = row.files.as_deref().map(unpack::<ScannedItem>);
                let indexed = index.is_some();
                let (mut totals, titles) = combine(row.id, index, scan.transpose()?);
                let report = row.report.map(|report| report.0);
                totals.partial = report.as_ref().is_none_or(|scan| scan.totals.partial);
                catalog.extend(titles);
                statistics.hosts.push(HostReport {
                    name: row.name,
                    id: row.id,
                    totals,
                    indexed,
                    scanned_at: row.scanned_at,
                    issue: row.issue,
                    libraries: report.map(|report| report.libraries).unwrap_or_default(),
                    previous_totals: row.previous_totals.map(|totals| totals.0),
                });
            }
            statistics.rankings = Rankings::from_catalog(catalog);
            Ok(Arc::new(statistics))
        })
        .await
    }

    /// Everything the host's linked accounts see, or `None` before any of
    /// them was indexed.
    pub(crate) async fn statistics_index(
        &self,
        server: ServerId,
    ) -> Result<Option<Index>, sqlx::Error> {
        let packed: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT i.items FROM statistics_index i JOIN server_mappings m ON m.id = i.mapping_id
             WHERE m.server_id = ? ORDER BY i.mapping_id",
        )
        .bind(server.as_i64())
        .fetch_all(&self.pool)
        .await?;
        if packed.is_empty() {
            return Ok(None);
        }
        blocking(move || merge(&packed)).await.map(Some)
    }

    /// Replaces what one linked account sees, after its library was read completely.
    pub(crate) async fn save_statistics_index(
        &self,
        server: ServerId,
        user_id: &str,
        mut items: Vec<IndexedItem>,
    ) -> Result<(), sqlx::Error> {
        let packed = blocking(move || {
            // Backends may change their order without changing the library.
            items.sort_unstable_by(|a, b| a.id().cmp(b.id()));
            pack(&items)
        })
        .await?;
        let saved = sqlx::query(
            "INSERT INTO statistics_index(mapping_id, items)
             SELECT id, ?1 FROM server_mappings WHERE server_id = ?2 AND user_id = ?3
             ON CONFLICT(mapping_id) DO UPDATE SET items = excluded.items
             WHERE statistics_index.items IS NOT excluded.items",
        )
        .bind(packed)
        .bind(server.as_i64())
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        if saved.rows_affected() > 0 {
            epochs::STATISTICS.bump();
        }
        Ok(())
    }

    /// Saves one host's scan. A failed scan keeps the previous one.
    pub(crate) async fn save_statistics(
        &self,
        id: ServerId,
        result: Result<Scan, &'static str>,
    ) -> Result<(), sqlx::Error> {
        let (report, files, issue) = match result {
            Ok(scan) => {
                let index = self.statistics_index(id).await?;
                let (report, files) = blocking(move || {
                    let files = pack(&scan.items)?;
                    let (mut totals, _) = combine(id.as_i64(), index, Some(scan.items));
                    totals.partial = scan.partial;
                    let libraries = scan.libraries;
                    Ok((Report { totals, libraries }, files))
                })
                .await?;
                (Some(Json(report)), Some(files), None)
            }
            Err(issue) => (None, None, Some(issue)),
        };
        // The server may have been deleted while it was scanned.
        sqlx::query(
            "INSERT INTO inventory_statistics(server_id, report, files, scanned_at, issue)
                SELECT id, ?1, ?2, CASE WHEN ?1 IS NOT NULL THEN CURRENT_TIMESTAMP END, ?3 FROM servers WHERE id = ?4
                ON CONFLICT(server_id) DO UPDATE SET
                    previous_totals = CASE WHEN excluded.report IS NULL THEN inventory_statistics.previous_totals
                        ELSE json_extract(inventory_statistics.report, '$.totals') END,
                    report = COALESCE(excluded.report, inventory_statistics.report),
                    files = COALESCE(excluded.files, inventory_statistics.files),
                    scanned_at = COALESCE(excluded.scanned_at, inventory_statistics.scanned_at),
                    issue = excluded.issue",
        )
        .bind(report)
        .bind(files)
        .bind(issue)
        .bind(id.as_i64())
        .execute(&self.pool)
        .await?;
        epochs::STATISTICS.bump();
        Ok(())
    }
}

/// One entry per item, however many accounts see it.
fn merge(packed: &[Vec<u8>]) -> std::io::Result<Index> {
    let mut index = Index::new();
    for items in packed {
        for item in unpack::<IndexedItem>(items)? {
            index.entry(item.id().to_owned()).or_insert(item);
        }
    }
    Ok(index)
}

/// Large libraries take a while to pack and join.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, sqlx::Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(std::io::Error::other)
        .and_then(|result| result)
        .map_err(sqlx::Error::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::MIGRATOR;
    use serde_json::json;

    async fn registry(names: &[&str]) -> (ServerStorageService, Vec<ServerId>) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let registry = ServerStorageService::new(pool);
        let mut ids = Vec::new();
        for name in names {
            let url = format!("http://{name}.test");
            let mode = MediaStreamingMode::Proxy;
            ids.push(registry.add_server(name, &url, 1, mode).await.unwrap());
        }
        (registry, ids)
    }

    async fn link(registry: &ServerStorageService, server: ServerId, user: &str) {
        sqlx::query(
            "INSERT INTO users(id, virtual_key, original_username, original_password_hash)
             SELECT ?1, ?1, ?1, '' WHERE NOT EXISTS (SELECT 1 FROM users WHERE id = ?1)",
        )
        .bind(user)
        .execute(&registry.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO server_mappings(user_id, server_url, server_id, mapped_username, mapped_password) SELECT ?1, url, id, '', '' FROM servers WHERE id = ?2")
            .bind(user).bind(server.as_i64()).execute(&registry.pool).await.unwrap();
    }

    fn movies(ids: &[&str]) -> Vec<IndexedItem> {
        let movie =
            |id: &&str| json!({"Id": id, "Name": id, "Type": "Movie", "ProviderIds": {"Tmdb": id}});
        let items = ids.iter().map(movie);
        items
            .map(|item| IndexedItem::new(&serde_json::from_value(item).unwrap()).unwrap())
            .collect()
    }

    fn scan(bytes: u64) -> Scan {
        let item = json!({"id": "dune", "kind": 0, "bytes": bytes, "indexed": true, "formats": {"hd": false, "uhd": true, "hdr": false}});
        Scan {
            items: vec![serde_json::from_value(item).unwrap()],
            ..Scan::default()
        }
    }

    #[tokio::test]
    async fn scans_keep_failed_hosts_and_compare_with_the_scan_before() {
        let (registry, ids) = registry(&["Host"]).await;
        registry
            .save_statistics(ids[0], Ok(scan(10)))
            .await
            .unwrap();
        registry
            .save_statistics(ids[0], Ok(scan(30)))
            .await
            .unwrap();
        registry
            .save_statistics(ids[0], Err("Offline"))
            .await
            .unwrap();
        let statistics = registry.statistics().await.unwrap();
        let host = &statistics.hosts[0];
        assert_eq!(host.totals.bytes, 30);
        assert_eq!(host.previous_totals.as_ref().unwrap().bytes, 10);
        assert_eq!(host.issue.as_deref(), Some("Offline"));
        assert!(!host.totals.partial);

        registry
            .save_statistics(ids[0], Ok(Scan::default()))
            .await
            .unwrap();
        let statistics = registry.statistics().await.unwrap();
        assert_eq!(statistics.hosts[0].totals.bytes, 0);
        assert!(statistics.hosts[0].issue.is_none());
    }

    #[tokio::test]
    async fn titles_and_counts_need_no_scan_and_follow_every_linked_account() {
        let (registry, ids) = registry(&["First", "Second"]).await;
        for (server, user) in [(0, "ann"), (0, "ben"), (1, "ann")] {
            link(&registry, ids[server], user).await;
        }
        let save = |server: usize, user, items: &[&str]| {
            registry.save_statistics_index(ids[server], user, movies(items))
        };
        save(0, "ann", &["dune", "heat"]).await.unwrap();
        save(0, "ben", &["alien", "dune"]).await.unwrap();
        save(1, "ann", &["dune"]).await.unwrap();
        // An account without a mapping has nothing to save.
        save(1, "ben", &["ghost"]).await.unwrap();

        let statistics = registry.statistics().await.unwrap();
        assert_eq!(statistics.hosts[0].totals.counts["Movie"], 3);
        assert_eq!(statistics.hosts[1].totals.counts["Movie"], 1);
        assert!(statistics.hosts[0].totals.partial);
        let top = &statistics.rankings.titles[0];
        assert_eq!(
            (top.name.as_str(), top.hosts.len(), top.scanned),
            ("dune", 2, 0)
        );

        registry
            .save_statistics(ids[0], Ok(scan(10)))
            .await
            .unwrap();
        let statistics = registry.statistics().await.unwrap();
        let top = &statistics.rankings.titles[0];
        assert_eq!((top.scanned, top.uhd), (1, 1));

        // Removed from the host, then an account is unlinked.
        save(0, "ann", &["heat"]).await.unwrap();
        save(0, "ben", &["alien"]).await.unwrap();
        let statistics = registry.statistics().await.unwrap();
        assert_eq!(statistics.hosts[0].totals.counts["Movie"], 2);
        assert_eq!(statistics.hosts[0].totals.bytes, 0);
        sqlx::query("DELETE FROM server_mappings WHERE user_id = 'ben'")
            .execute(&registry.pool)
            .await
            .unwrap();
        epochs::AUTH.bump();
        let statistics = registry.statistics().await.unwrap();
        assert_eq!(statistics.hosts[0].totals.counts["Movie"], 1);
    }

    #[tokio::test]
    async fn saving_an_unchanged_index_keeps_the_cached_statistics() {
        let (registry, ids) = registry(&["Host"]).await;
        link(&registry, ids[0], "ann").await;
        let save = |items: &[&str]| registry.save_statistics_index(ids[0], "ann", movies(items));
        save(&["dune", "heat"]).await.unwrap();
        let packed = || async {
            sqlx::query_scalar::<_, Vec<u8>>("SELECT items FROM statistics_index")
                .fetch_one(&registry.pool)
                .await
                .unwrap()
        };
        let before = packed().await;
        save(&["heat", "dune"]).await.unwrap();
        assert_eq!(packed().await, before);
    }
}
