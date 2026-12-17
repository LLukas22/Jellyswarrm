use super::*;
use crate::application::admin::libraries::statistics::{HostReport, Report};

impl ServerStorageService {
    pub(crate) async fn statistics(&self) -> Result<Vec<HostReport>, sqlx::Error> {
        sqlx::query_as(
            "SELECT s.name, s.id, i.scanned_at, i.issue, i.report, i.previous_totals
                        FROM servers s LEFT JOIN inventory_statistics i ON i.server_id = s.id
                        ORDER BY s.name COLLATE NOCASE, s.id",
        )
        .fetch_all(&self.pool)
        .await
    }

    pub(crate) async fn save_statistics(
        &self,
        results: Vec<(ServerId, Result<Report, &'static str>)>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for (id, result) in results {
            let (report, issue) = match result {
                Ok(report) => (Some(sqlx::types::Json(report)), None),
                Err(issue) => (None, Some(issue)),
            };
            // Include only servers still registered when the scan commits.
            sqlx::query("INSERT INTO inventory_statistics(server_id, report, scanned_at, issue)
                SELECT id, ?1, CASE WHEN ?1 IS NOT NULL THEN CURRENT_TIMESTAMP END, ?2 FROM servers WHERE id = ?3
                ON CONFLICT(server_id) DO UPDATE SET
                    previous_totals = json_extract(inventory_statistics.report, '$.totals'),
                    report = COALESCE(excluded.report, inventory_statistics.report),
                    scanned_at = COALESCE(excluded.scanned_at, inventory_statistics.scanned_at),
                    issue = excluded.issue")
                .bind(report).bind(issue).bind(id.as_i64()).execute(&mut *tx).await?;
        }
        tx.commit().await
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
        registry
            .save_statistics(vec![(id, Ok(report))])
            .await
            .unwrap();
        registry
            .save_statistics(vec![(id, Err("Offline"))])
            .await
            .unwrap();
        let stale = registry.statistics().await.unwrap().pop().unwrap();
        assert_eq!(stale.report.unwrap().totals.bytes, 1024);
        assert_eq!(stale.issue.as_deref(), Some("Offline"));
        registry
            .save_statistics(vec![(id, Ok(Report::default()))])
            .await
            .unwrap();
        let empty = registry.statistics().await.unwrap().pop().unwrap();
        assert_eq!(empty.report.unwrap().totals.bytes, 0);
        assert_eq!(empty.previous_totals.unwrap().bytes, 1024);
        assert!(empty.issue.is_none());
    }
}
