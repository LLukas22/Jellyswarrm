use super::*;
use crate::{
    application::admin::libraries::statistics::{
        rankings::{Rankings, Title},
        HostReport, Report,
    },
    persistence::epochs,
};

pub(super) const TITLE_INDEX_DOMAINS: &[&epochs::Epoch] = &[&epochs::SERVERS, &epochs::STATISTICS];

#[derive(Default)]
pub(crate) struct TitleIndex {
    pub(crate) rankings: Rankings,
    pub(crate) names: HashMap<i64, String>,
    /// Hosts without a saved title inventory.
    pub(crate) missing: usize,
    /// Hosts read through linked users, who may not see every library.
    pub(crate) partial: usize,
}

type TitleRow = (i64, String, Option<sqlx::types::Json<Vec<Title>>>, bool);

impl ServerStorageService {
    pub(crate) async fn title_index(&self) -> Result<Arc<TitleIndex>, sqlx::Error> {
        self.title_index
            .get_or_load((), self.load_title_index())
            .await
    }

    async fn load_title_index(&self) -> Result<Arc<TitleIndex>, sqlx::Error> {
        let rows: Vec<TitleRow> = sqlx::query_as(
            "SELECT s.id, s.name, json_extract(i.report, '$.catalog'),
                    COALESCE(json_extract(i.report, '$.totals.partial'), 0)
             FROM servers s LEFT JOIN inventory_statistics i ON i.server_id = s.id
             ORDER BY s.id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut index = TitleIndex::default();
        let mut catalog = Vec::new();
        for (id, name, titles, partial) in rows {
            index.partial += usize::from(partial);
            index.names.insert(id, name);
            match titles {
                Some(titles) => catalog.extend(titles.0.into_iter().map(|title| (id, title))),
                None => index.missing += 1,
            }
        }
        index.rankings = Rankings::from_catalog(catalog);
        Ok(Arc::new(index))
    }

    pub(crate) async fn statistics(&self) -> Result<Vec<HostReport>, sqlx::Error> {
        sqlx::query_as(
            "SELECT s.name, s.id, i.scanned_at, i.issue, i.previous_totals,
                        json_remove(i.report, '$.catalog') AS report
                        FROM servers s LEFT JOIN inventory_statistics i ON i.server_id = s.id
                        ORDER BY s.name COLLATE NOCASE, s.id",
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Saves one host's scan. A failed scan keeps the previous report.
    pub(crate) async fn save_statistics(
        &self,
        id: ServerId,
        result: Result<Report, &'static str>,
    ) -> Result<(), sqlx::Error> {
        let (report, issue) = match result {
            Ok(report) => (Some(sqlx::types::Json(report)), None),
            Err(issue) => (None, Some(issue)),
        };
        // The server may have been deleted while it was scanned.
        sqlx::query(
            "INSERT INTO inventory_statistics(server_id, report, scanned_at, issue)
                SELECT id, ?1, CASE WHEN ?1 IS NOT NULL THEN CURRENT_TIMESTAMP END, ?2 FROM servers WHERE id = ?3
                ON CONFLICT(server_id) DO UPDATE SET
                    previous_totals = json_extract(inventory_statistics.report, '$.totals'),
                    report = COALESCE(excluded.report, inventory_statistics.report),
                    scanned_at = COALESCE(excluded.scanned_at, inventory_statistics.scanned_at),
                    issue = excluded.issue",
        )
        .bind(report)
        .bind(issue)
        .bind(id.as_i64())
        .execute(&self.pool)
        .await?;
        epochs::STATISTICS.bump();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::MIGRATOR;

    #[tokio::test]
    async fn statistics_keep_failed_hosts_and_accept_empty_successful_scans() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let registry = ServerStorageService::new(pool);
        let id = registry
            .add_server(
                "Example",
                "http://example.test",
                1,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let mut report = Report::default();
        report.totals.bytes = 1024;
        registry.save_statistics(id, Ok(report)).await.unwrap();
        registry.save_statistics(id, Err("Offline")).await.unwrap();
        let stale = registry.statistics().await.unwrap().pop().unwrap();
        assert_eq!(stale.report.unwrap().totals.bytes, 1024);
        assert_eq!(stale.issue.as_deref(), Some("Offline"));
        registry
            .save_statistics(id, Ok(Report::default()))
            .await
            .unwrap();
        let empty = registry.statistics().await.unwrap().pop().unwrap();
        assert_eq!(empty.report.unwrap().totals.bytes, 0);
        assert_eq!(empty.previous_totals.unwrap().bytes, 1024);
        assert!(empty.issue.is_none());
    }

    #[tokio::test]
    async fn title_index_follows_scans_and_keeps_failed_hosts() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let registry = ServerStorageService::new(pool);
        let mut ids = Vec::new();
        for name in ["First", "Second"] {
            let url = format!("http://{name}.test");
            let mode = MediaStreamingMode::Proxy;
            ids.push(registry.add_server(name, &url, 1, mode).await.unwrap());
        }
        let index = registry.title_index().await.unwrap();
        assert_eq!((index.rankings.titles.len(), index.missing), (0, 2));

        let item = serde_json::from_value(serde_json::json!({
            "Id": "movie", "Name": "Dune", "Type": "Movie", "ProviderIds": {"Tmdb": "1"}
        }))
        .unwrap();
        let report = || Report {
            catalog: Some(vec![Title::from_item(&item).unwrap()]),
            ..Report::default()
        };
        registry
            .save_statistics(ids[0], Ok(report()))
            .await
            .unwrap();
        registry
            .save_statistics(ids[1], Err("Offline"))
            .await
            .unwrap();
        let index = registry.title_index().await.unwrap();
        assert_eq!(index.rankings.titles[0].hosts, [ids[0].as_i64()]);
        assert_eq!(index.missing, 1);

        registry
            .save_statistics(ids[0], Err("Offline"))
            .await
            .unwrap();
        registry
            .save_statistics(ids[1], Ok(report()))
            .await
            .unwrap();
        let index = registry.title_index().await.unwrap();
        assert_eq!(index.rankings.titles[0].hosts.len(), 2);
        assert_eq!(index.missing, 0);
        // The overview does not load the titles.
        let rows = registry.statistics().await.unwrap();
        assert!(rows
            .into_iter()
            .all(|row| row.report.unwrap().0.catalog.is_none()));
    }
}
