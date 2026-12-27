//! Open SQLite with production durability settings and upgrade legacy identities before migrations.
use super::legacy_server_identity::canonicalize_legacy_server_identity;
use crate::{config::Paths, persistence::MIGRATOR};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use std::time::Duration;
use tracing::{error, info, warn};
pub(crate) async fn connect(paths: &Paths) -> Result<sqlx::SqlitePool, Box<dyn std::error::Error>> {
    let options = SqliteConnectOptions::new()
        .filename(&paths.db)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(30));

    let pool = SqlitePoolOptions::new()
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("PRAGMA wal_autocheckpoint = 1000;")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await?;

    canonicalize_legacy_server_identity(&pool)
        .await
        .unwrap_or_else(|e| {
            error!(
                "Failed to canonicalize legacy server identity data: {:#}",
                e
            );
            std::process::exit(1);
        });

    MIGRATOR.run(&pool).await.unwrap_or_else(|e| {
        error!("Failed to run database migrations: {}", e);
        std::process::exit(1);
    });

    if let Err(error) = return_free_space(&pool).await {
        warn!("Could not shrink the database: {error}");
    }

    Ok(pool)
}

/// Migrations can free most of the file, which SQLite would keep for later. What
/// remains is written anew, so this has to be worth it.
async fn return_free_space(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    let (free, all): (i64, i64) = sqlx::query_as(
        "SELECT freelist_count, page_count FROM pragma_freelist_count, pragma_page_count",
    )
    .fetch_one(pool)
    .await?;
    if free <= all / 2 {
        return Ok(());
    }
    info!("Shrinking the database, {free} of its {all} pages are free");
    sqlx::query("VACUUM").execute(pool).await?;
    let truncate = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)");
    truncate.execute(pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn space_that_was_freed_is_returned_at_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().into());
        let pool = connect(&paths).await.unwrap();
        let fill = "CREATE TABLE filler AS
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
            SELECT randomblob(1000) AS data FROM n";
        for sql in [fill, "DROP TABLE filler"] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        pool.close().await;
        let size = || std::fs::metadata(&paths.db).unwrap().len();
        let full = size();
        connect(&paths).await.unwrap();
        assert!(size() < full / 4, "{} of {full} bytes", size());
    }
}
