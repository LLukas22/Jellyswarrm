//! Persist what the library index and scans found on each host.
use super::{
    inventory::{combine, pack, unpack, Index, IndexedItem, LibrarySize, Scan, ScannedItem},
    rankings::rank,
    HostReport, Statistics, Totals,
};
use crate::persistence::epochs::{self, EpochCache};
use jellyswarrm_media::ServerId;
use sqlx::{types::Json, SqlitePool};
use std::{sync::Arc, time::Duration};

const DOMAINS: &[&epochs::Epoch] = &[&epochs::SERVERS, &epochs::STATISTICS];

#[derive(Debug)]
pub(crate) struct StatisticsService {
    pool: SqlitePool,
    current: EpochCache<(), Arc<Statistics>>,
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
    items: Option<Vec<u8>>,
}

impl StatisticsService {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            current: EpochCache::new(DOMAINS, 1, Duration::from_secs(3600)),
        }
    }

    /// Every host's figures and titles, kept until an index or scan changes.
    pub(crate) async fn current(&self) -> Result<Arc<Statistics>, sqlx::Error> {
        self.current.get_or_load((), self.load()).await
    }

    async fn load(&self) -> Result<Arc<Statistics>, sqlx::Error> {
        let rows: Vec<HostRow> = sqlx::query_as(
            "SELECT s.id, s.name, scan.scanned_at, scan.issue, scan.report, scan.previous_totals,
                    scan.files, i.items
             FROM servers s
             LEFT JOIN statistics_scans scan ON scan.server_id = s.id
             LEFT JOIN statistics_index i ON i.server_id = s.id
             ORDER BY s.name COLLATE NOCASE, s.id",
        )
        .fetch_all(&self.pool)
        .await?;
        blocking(move || {
            let mut statistics = Statistics::default();
            let mut copies = Vec::new();
            for row in rows {
                let index = row.items.as_deref().map(unpack_index).transpose()?;
                let scan = row.files.as_deref().map(unpack::<ScannedItem>);
                let indexed = index.is_some();
                let (mut totals, titles) = combine(row.id, index, scan.transpose()?);
                let report = row.report.map(|report| report.0);
                totals.partial = report.as_ref().is_none_or(|scan| scan.totals.partial);
                copies.extend(titles);
                statistics.hosts.push(HostReport {
                    id: row.id,
                    name: row.name,
                    totals,
                    indexed,
                    scanned_at: row.scanned_at,
                    issue: row.issue,
                    libraries: report.map(|report| report.libraries).unwrap_or_default(),
                    previous_totals: row.previous_totals.map(|totals| totals.0),
                });
            }
            statistics.titles = rank(copies);
            Ok(Arc::new(statistics))
        })
        .await
    }

    /// Everything in the host's libraries, or `None` before they were indexed.
    pub(crate) async fn index(&self, server: ServerId) -> Result<Option<Index>, sqlx::Error> {
        let packed = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT items FROM statistics_index WHERE server_id = ?",
        )
        .bind(server.as_i64())
        .fetch_optional(&self.pool)
        .await?;
        match packed {
            Some(packed) => blocking(move || unpack_index(&packed)).await.map(Some),
            None => Ok(None),
        }
    }

    /// Replaces what the host's libraries hold.
    pub(crate) async fn save_index(
        &self,
        server: ServerId,
        mut items: Vec<IndexedItem>,
    ) -> Result<(), sqlx::Error> {
        let packed = blocking(move || {
            // Backends may change their order without changing the library.
            items.sort_unstable_by(|a, b| a.id().cmp(b.id()));
            pack(&items)
        })
        .await?;
        let saved = sqlx::query(
            "INSERT INTO statistics_index(server_id, items)
             SELECT id, ?1 FROM servers WHERE id = ?2
             ON CONFLICT(server_id) DO UPDATE SET items = excluded.items
             WHERE statistics_index.items IS NOT excluded.items",
        )
        .bind(packed)
        .bind(server.as_i64())
        .execute(&self.pool)
        .await?;
        if saved.rows_affected() > 0 {
            epochs::STATISTICS.bump();
        }
        Ok(())
    }

    /// Saves one host's scan. A failed scan keeps the previous one.
    pub(crate) async fn save_scan(
        &self,
        id: ServerId,
        result: Result<Scan, &'static str>,
    ) -> Result<(), sqlx::Error> {
        let (report, files, issue) = match result {
            Ok(scan) => {
                let note = scan.note;
                let index = self.index(id).await?;
                let (report, files) = blocking(move || {
                    let files = pack(&scan.items)?;
                    let (mut totals, _) = combine(id.as_i64(), index, Some(scan.items));
                    totals.partial = scan.partial;
                    let libraries = scan.libraries;
                    Ok((Report { totals, libraries }, files))
                })
                .await?;
                (Some(Json(report)), Some(files), note)
            }
            Err(issue) => (None, None, Some(issue)),
        };
        // The server may have been deleted while it was scanned.
        sqlx::query(
            "INSERT INTO statistics_scans(server_id, report, files, scanned_at, issue)
                SELECT id, ?1, ?2, CASE WHEN ?1 IS NOT NULL THEN CURRENT_TIMESTAMP END, ?3 FROM servers WHERE id = ?4
                ON CONFLICT(server_id) DO UPDATE SET
                    previous_totals = CASE WHEN excluded.report IS NULL THEN statistics_scans.previous_totals
                        ELSE json_extract(statistics_scans.report, '$.totals') END,
                    report = COALESCE(excluded.report, statistics_scans.report),
                    files = COALESCE(excluded.files, statistics_scans.files),
                    scanned_at = COALESCE(excluded.scanned_at, statistics_scans.scanned_at),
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

fn unpack_index(packed: &[u8]) -> std::io::Result<Index> {
    let items = unpack::<IndexedItem>(packed)?.into_iter();
    Ok(items.map(|item| (item.id().to_owned(), item)).collect())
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
    use jellyswarrm_media::MediaItem;
    use serde_json::json;

    use crate::{config::MediaStreamingMode, persistence::MIGRATOR, servers::ServerStorageService};

    use super::*;

    async fn service(names: &[&str]) -> (StatisticsService, Vec<ServerId>) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let registry = ServerStorageService::new(pool.clone());
        let mut ids = Vec::new();
        for name in names {
            let url = format!("http://{name}.test");
            let mode = MediaStreamingMode::Proxy;
            ids.push(registry.add_server(name, &url, 1, mode).await.unwrap());
        }
        (StatisticsService::new(pool), ids)
    }

    fn movies(ids: &[&str]) -> Vec<IndexedItem> {
        let movie =
            |id: &&str| json!({"Id": id, "Name": id, "Type": "Movie", "ProviderIds": {"Tmdb": id}});
        let items = ids.iter().map(movie);
        items
            .map(|item| serde_json::from_value::<MediaItem>(item).unwrap())
            .map(|item| IndexedItem::new(&item.id, &item).unwrap())
            .collect()
    }

    fn scan(bytes: u64) -> Scan {
        let item = json!({"id": "dune", "kind": 0, "bytes": bytes, "missing": 0, "indexed": true, "formats": {"hd": false, "uhd": true, "hdr": false}});
        Scan {
            items: vec![serde_json::from_value(item).unwrap()],
            ..Scan::default()
        }
    }

    #[tokio::test]
    async fn scans_keep_failed_hosts_and_compare_with_the_scan_before() {
        let (service, ids) = service(&["Host"]).await;
        service.save_scan(ids[0], Ok(scan(10))).await.unwrap();
        service.save_scan(ids[0], Ok(scan(30))).await.unwrap();
        service.save_scan(ids[0], Err("Offline")).await.unwrap();
        let statistics = service.current().await.unwrap();
        let host = &statistics.hosts[0];
        assert_eq!(host.totals.bytes, 30);
        assert_eq!(host.previous_totals.as_ref().unwrap().bytes, 10);
        assert_eq!(host.issue.as_deref(), Some("Offline"));
        assert!(!host.totals.partial);

        service
            .save_scan(ids[0], Ok(Scan::default()))
            .await
            .unwrap();
        let statistics = service.current().await.unwrap();
        assert_eq!(statistics.hosts[0].totals.bytes, 0);
        assert!(statistics.hosts[0].issue.is_none());

        // A finished scan with a note keeps its report and shows the note.
        let note = Some("Library changed during scan");
        let noted = Scan { note, ..scan(40) };
        service.save_scan(ids[0], Ok(noted)).await.unwrap();
        let host = &service.current().await.unwrap().hosts[0];
        assert_eq!((host.totals.bytes, host.issue.as_deref()), (40, note));
    }

    #[tokio::test]
    async fn titles_and_counts_need_no_scan() {
        let (service, ids) = service(&["First", "Second"]).await;
        let save = |server, items: &[&str]| service.save_index(server, movies(items));
        save(ids[0], &["dune", "heat", "alien"]).await.unwrap();
        save(ids[1], &["dune"]).await.unwrap();
        // A server that was removed meanwhile has nothing to save.
        save(ServerId::new(99), &["ghost"]).await.unwrap();

        let statistics = service.current().await.unwrap();
        assert_eq!(statistics.hosts[0].totals.counts["Movie"], 3);
        assert_eq!(statistics.hosts[1].totals.counts["Movie"], 1);
        assert!(statistics.hosts[0].totals.partial);
        let top = &statistics.titles[0];
        assert_eq!(
            (top.name.as_str(), top.hosts.len(), top.scanned),
            ("dune", 2, 0)
        );

        service.save_scan(ids[0], Ok(scan(10))).await.unwrap();
        let statistics = service.current().await.unwrap();
        let top = &statistics.titles[0];
        assert_eq!((top.scanned, top.uhd), (1, 1));

        // Removed from the host.
        save(ids[0], &["heat", "alien"]).await.unwrap();
        let statistics = service.current().await.unwrap();
        assert_eq!(statistics.hosts[0].totals.counts["Movie"], 2);
        assert_eq!(statistics.hosts[0].totals.bytes, 0);
    }

    #[tokio::test]
    async fn saving_an_unchanged_index_keeps_the_cached_statistics() {
        let (service, ids) = service(&["Host"]).await;
        let save = |items: &[&str]| service.save_index(ids[0], movies(items));
        save(&["dune", "heat"]).await.unwrap();
        let packed = || async {
            sqlx::query_scalar::<_, Vec<u8>>("SELECT items FROM statistics_index")
                .fetch_one(&service.pool)
                .await
                .unwrap()
        };
        let before = packed().await;
        save(&["heat", "dune"]).await.unwrap();
        assert_eq!(packed().await, before);
    }
}
