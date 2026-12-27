//! Persist what scans found on each host, and join it with the library index.
use super::{
    inventory::{combine, pack, unpack, Index, LibrarySize, Scan, ScannedItem},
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
    /// By the versions of the indexed libraries.
    current: EpochCache<Vec<u64>, Arc<Statistics>>,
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

impl StatisticsService {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            current: EpochCache::new(DOMAINS, 1, Duration::from_secs(3600)),
        }
    }

    /// Every host's figures and titles, kept until a library or scan changes.
    /// `index` reads the libraries of a host, which have these `versions`.
    pub(crate) async fn current(
        &self,
        versions: Vec<u64>,
        index: impl Fn(ServerId) -> std::io::Result<Option<Index>> + Send + 'static,
    ) -> Result<Arc<Statistics>, sqlx::Error> {
        self.current.get_or_load(versions, self.load(index)).await
    }

    async fn load(
        &self,
        index: impl Fn(ServerId) -> std::io::Result<Option<Index>> + Send + 'static,
    ) -> Result<Arc<Statistics>, sqlx::Error> {
        let rows: Vec<HostRow> = sqlx::query_as(
            "SELECT s.id, s.name, scan.scanned_at, scan.issue, scan.report, scan.previous_totals,
                    scan.files
             FROM servers s
             LEFT JOIN statistics_scans scan ON scan.server_id = s.id
             ORDER BY s.name COLLATE NOCASE, s.id",
        )
        .fetch_all(&self.pool)
        .await?;
        blocking(move || {
            let mut statistics = Statistics::default();
            let mut copies = Vec::new();
            for row in rows {
                let index = index(ServerId::new(row.id))?;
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

    /// Saves the scan of a host with this `index`. A failed scan keeps the previous one.
    pub(crate) async fn save_scan(
        &self,
        id: ServerId,
        index: Option<Index>,
        result: Result<Scan, &'static str>,
    ) -> Result<(), sqlx::Error> {
        let (report, files, issue) = match result {
            Ok(scan) => {
                let note = scan.note;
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

    use crate::{
        config::MediaStreamingMode, persistence::MIGRATOR, servers::ServerStorageService,
        statistics::inventory::IndexedItem,
    };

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

    fn movies(ids: &[&str]) -> Index {
        let movie =
            |id: &&str| json!({"Id": id, "Name": id, "Type": "Movie", "ProviderIds": {"Tmdb": id}});
        let items = ids.iter().map(movie);
        items
            .map(|item| serde_json::from_value::<MediaItem>(item).unwrap())
            .map(|item| (item.id.clone(), IndexedItem::new(&item.id, &item).unwrap()))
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
        service.save_scan(ids[0], None, Ok(scan(10))).await.unwrap();
        service.save_scan(ids[0], None, Ok(scan(30))).await.unwrap();
        service
            .save_scan(ids[0], None, Err("Offline"))
            .await
            .unwrap();
        let statistics = service.current(vec![], |_| Ok(None)).await.unwrap();
        let host = &statistics.hosts[0];
        assert_eq!(host.totals.bytes, 30);
        assert_eq!(host.previous_totals.as_ref().unwrap().bytes, 10);
        assert_eq!(host.issue.as_deref(), Some("Offline"));
        assert!(!host.totals.partial);

        service
            .save_scan(ids[0], None, Ok(Scan::default()))
            .await
            .unwrap();
        let statistics = service.current(vec![], |_| Ok(None)).await.unwrap();
        assert_eq!(statistics.hosts[0].totals.bytes, 0);
        assert!(statistics.hosts[0].issue.is_none());

        // A finished scan with a note keeps its report and shows the note.
        let note = Some("Library changed during scan");
        let noted = Scan { note, ..scan(40) };
        service.save_scan(ids[0], None, Ok(noted)).await.unwrap();
        let host = &service.current(vec![], |_| Ok(None)).await.unwrap().hosts[0];
        assert_eq!((host.totals.bytes, host.issue.as_deref()), (40, note));
    }

    #[tokio::test]
    async fn titles_and_counts_need_no_scan() {
        let (service, ids) = service(&["First", "Second"]).await;
        let (first, second) = (ids[0], ids[1]);
        let current = |version, held: &'static [&str]| {
            service.current(vec![version], move |server| {
                let held = if server == first { held } else { &["dune"] };
                Ok(Some(movies(held)))
            })
        };
        let statistics = current(1, &["dune", "heat", "alien"]).await.unwrap();
        assert_eq!(statistics.hosts[0].totals.counts["Movie"], 3);
        assert_eq!(statistics.hosts[1].totals.counts["Movie"], 1);
        assert_eq!(statistics.hosts[1].id, second.as_i64());
        assert!(statistics.hosts[0].totals.partial);
        let top = &statistics.titles[0];
        assert_eq!(
            (top.name.as_str(), top.hosts.len(), top.scanned),
            ("dune", 2, 0)
        );
        // Libraries are only read again once they changed.
        let again = service.current(vec![1], |_| panic!("the same libraries"));
        assert!(Arc::ptr_eq(&again.await.unwrap(), &statistics));

        let index = Some(movies(&["dune", "heat", "alien"]));
        service.save_scan(first, index, Ok(scan(10))).await.unwrap();
        let statistics = current(1, &["dune", "heat", "alien"]).await.unwrap();
        let top = &statistics.titles[0];
        assert_eq!((top.scanned, top.uhd), (1, 1));

        // Removed from the host.
        let statistics = current(2, &["heat", "alien"]).await.unwrap();
        assert_eq!(statistics.hosts[0].totals.counts["Movie"], 2);
        assert_eq!(statistics.hosts[0].totals.bytes, 0);

        // Until a host is read, there is only its scan.
        let statistics = service.current(vec![], |_| Ok(None)).await.unwrap();
        assert!(!statistics.hosts[0].indexed);
        assert_eq!(statistics.hosts[0].totals.bytes, 10);
    }
}
