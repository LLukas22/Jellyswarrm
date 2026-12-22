//! Canonicalize legacy backend identity data before normal SQL migrations run.
use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, Context, Result};
use sqlx::{AssertSqlSafe, Sqlite, SqlitePool, Transaction};

use crate::servers::url::ServerUrl;

type Tx<'a> = Transaction<'a, Sqlite>;

struct LegacyServer {
    /// The oldest server with the same address, possibly this one.
    canonical_id: i64,
    canonical_url: String,
    stored_url: String,
}

type Servers = HashMap<i64, LegacyServer>;

pub(crate) async fn canonicalize_legacy_server_identity(pool: &SqlitePool) -> Result<()> {
    let mut tx = pool.begin().await?;
    if table_exists(&mut tx, "servers").await? {
        let servers = load_servers(&mut tx).await?;
        if !servers.is_empty() && !is_canonical(&mut tx, &servers).await? {
            merge_server_admins(&mut tx, &servers).await?;
            merge_mappings(&mut tx, "server_mappings", "user_id", &servers).await?;
            merge_mappings(&mut tx, "media_mappings", "original_media_id", &servers).await?;
            update_session_urls(&mut tx).await?;
            merge_servers(&mut tx, &servers).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

async fn table_exists(tx: &mut Tx<'_>, table: &str) -> Result<bool> {
    let query = "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?)";
    let exists = sqlx::query_scalar(query).bind(table);
    Ok(exists.fetch_one(&mut **tx).await?)
}

async fn column_exists(tx: &mut Tx<'_>, table: &str, column: &str) -> Result<bool> {
    let query = "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name = ?)";
    let exists = sqlx::query_scalar(query).bind(table).bind(column);
    Ok(exists.fetch_one(&mut **tx).await?)
}

async fn load_servers(tx: &mut Tx<'_>) -> Result<Servers> {
    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, url FROM servers ORDER BY id")
        .fetch_all(&mut **tx)
        .await?;
    let mut oldest = HashMap::new();
    rows.into_iter()
        .map(|(id, stored_url)| {
            let canonical_url = ServerUrl::canonicalize(&stored_url).with_context(|| {
                format!("Invalid server URL in database for server id {id}: {stored_url}")
            })?;
            let server = LegacyServer {
                canonical_id: *oldest.entry(canonical_url.clone()).or_insert(id),
                canonical_url,
                stored_url,
            };
            Ok((id, server))
        })
        .collect()
}

/// Owned logins postdate the unique server/mapping indexes and retirement
/// of legacy sessions. Check the URL copies in SQLite before taking any
/// write lock or transferring the entire catalog to Rust on every restart.
async fn is_canonical(tx: &mut Tx<'_>, servers: &Servers) -> Result<bool> {
    let canonical = servers.iter().all(|(id, server)| {
        server.canonical_id == *id && server.stored_url == server.canonical_url
    }) && table_exists(tx, "login_sessions").await?
        && !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM server_mappings m LEFT JOIN servers s ON s.id=m.server_id
                           WHERE s.id IS NULL OR m.server_url IS NOT s.url)
                 OR EXISTS(SELECT 1 FROM media_mappings m LEFT JOIN servers s ON s.id=m.server_id
                           WHERE s.id IS NULL OR m.server_url IS NOT s.url)",
        )
        .fetch_one(&mut **tx)
        .await?;
    Ok(canonical)
}

async fn merge_server_admins(tx: &mut Tx<'_>, servers: &Servers) -> Result<()> {
    if !table_exists(tx, "server_admins").await? {
        return Ok(());
    }
    let rows: Vec<(i64, i64)> =
        sqlx::query_as("SELECT id, server_id FROM server_admins ORDER BY id")
            .fetch_all(&mut **tx)
            .await?;
    let mut owned = HashSet::new();
    let (kept, duplicates): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .filter_map(|(id, server)| Some((id, servers.get(&server)?.canonical_id)))
        .partition(|(_, server_id)| owned.insert(*server_id));
    for (id, _) in duplicates {
        delete(tx, "server_admins", id).await?;
    }
    for (id, server_id) in kept {
        sqlx::query("UPDATE server_admins SET server_id = ? WHERE id = ?")
            .bind(server_id)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn delete(tx: &mut Tx<'_>, table: &str, id: i64) -> Result<()> {
    sqlx::query(AssertSqlSafe(format!("DELETE FROM {table} WHERE id = ?")))
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Keep the oldest row for each `owner` and server address in `table`.
async fn merge_mappings(
    tx: &mut Tx<'_>,
    table: &str,
    owner: &str,
    servers: &Servers,
) -> Result<()> {
    if !table_exists(tx, table).await? {
        return Ok(());
    }
    let has_server_id = column_exists(tx, table, "server_id").await?;
    let server_id = if has_server_id { "server_id" } else { "NULL" };
    let query = format!("SELECT id, {owner}, {server_id}, server_url FROM {table} ORDER BY id");
    let rows: Vec<(i64, String, Option<i64>, String)> = sqlx::query_as(AssertSqlSafe(query))
        .fetch_all(&mut **tx)
        .await?;

    let mut owned = HashSet::new();
    let mut outdated = Vec::new();
    for (id, owner, server_id, stored_url) in rows {
        let server = server_id
            .map(|id| {
                servers
                    .get(&id)
                    .ok_or_else(|| anyhow!("Unknown server id {id}"))
            })
            .transpose()
            .with_context(|| format!("Invalid server in {table} row {id}"))?;
        let url = match server {
            Some(server) => server.canonical_url.clone(),
            None => ServerUrl::canonicalize(&stored_url)
                .with_context(|| format!("Invalid server URL in {table} row {id}: {stored_url}"))?,
        };
        if !owned.insert((owner, url.clone())) {
            if table == "server_mappings" {
                retire_sessions(tx, &url, id).await?;
            }
            delete(tx, table, id).await?;
            continue;
        }
        let canonical_id = server.map(|server| server.canonical_id);
        if has_server_id && canonical_id.is_none() {
            return Err(anyhow!("Missing server id in {table} row {id}"));
        }
        if canonical_id != server_id || url != stored_url {
            outdated.push((id, canonical_id, url));
        }
    }

    // The addresses are unique per owner: the duplicates must be gone by now.
    let server_id = if has_server_id {
        "server_id = ?1, "
    } else {
        ""
    };
    let query = format!("UPDATE {table} SET {server_id}server_url = ?2 WHERE id = ?3");
    for (id, server_id, url) in outdated {
        sqlx::query(AssertSqlSafe(query.as_str()))
            .bind(server_id)
            .bind(url)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Duplicate mappings may predate both Quick Connect and session encryption.
/// Capture disposable tokens before deleting the mapping and its evidence of ownership.
async fn retire_sessions(tx: &mut Tx<'_>, url: &str, mapping_id: i64) -> Result<()> {
    if !table_exists(tx, "authorization_sessions").await? {
        return Ok(());
    }
    let format = if column_exists(tx, "authorization_sessions", "token_format").await? {
        "a.token_format"
    } else {
        "'legacy'"
    };
    let owner = if column_exists(tx, "server_mappings", "auth_method").await? {
        "m.auth_method='password' AND m.encrypted_token IS NULL"
    } else {
        "1"
    };
    sqlx::query("CREATE TABLE IF NOT EXISTS retiring_duplicate_sessions(server_url TEXT NOT NULL, token TEXT NOT NULL, format TEXT NOT NULL)").execute(&mut **tx).await?;
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO retiring_duplicate_sessions SELECT DISTINCT ?, a.jellyfin_token, {format}
         FROM authorization_sessions a JOIN server_mappings m ON m.id=a.mapping_id
         WHERE {owner} AND a.jellyfin_token IS NOT NULL AND m.id = ?"
    )))
    .bind(url)
    .bind(mapping_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query("DELETE FROM authorization_sessions WHERE mapping_id = ?")
        .bind(mapping_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn update_session_urls(tx: &mut Tx<'_>) -> Result<()> {
    if table_exists(tx, "authorization_sessions").await?
        && table_exists(tx, "server_mappings").await?
    {
        sqlx::query(
            "UPDATE authorization_sessions SET server_url = m.server_url
             FROM server_mappings m WHERE m.id = authorization_sessions.mapping_id",
        )
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn merge_servers(tx: &mut Tx<'_>, servers: &Servers) -> Result<()> {
    let (kept, duplicates): (Vec<_>, Vec<_>) = servers
        .iter()
        .partition(|(id, server)| server.canonical_id == **id);
    for (id, _) in duplicates {
        delete(tx, "servers", *id).await?;
    }
    for (id, server) in kept {
        sqlx::query("UPDATE servers SET url = ? WHERE id = ?")
            .bind(&server.canonical_url)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sqlx::SqlitePool;

    use super::*;

    #[tokio::test]
    async fn current_catalog_restarts_read_only_and_repairs_stale_urls() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::persistence::MIGRATOR.run(&pool).await.unwrap();
        sqlx::query("INSERT INTO servers(name,url) VALUES('Backend','http://example.test')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO media_mappings(virtual_media_id, original_media_id, server_id, server_url)
            VALUES ('virtual','original',1,'http://old.test')",
        )
        .execute(&pool)
        .await
        .unwrap();
        canonicalize_legacy_server_identity(&pool).await.unwrap();
        let url: String = sqlx::query_scalar("SELECT server_url FROM media_mappings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(url, "http://example.test");
        sqlx::query("PRAGMA query_only=ON")
            .execute(&pool)
            .await
            .unwrap();
        canonicalize_legacy_server_identity(&pool).await.unwrap();
    }

    #[tokio::test]
    async fn cleanup_merges_canonical_server_identity_without_orphaning_sessions() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();

        sqlx::query(
            r#"
            CREATE TABLE servers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                url TEXT NOT NULL,
                priority INTEGER NOT NULL DEFAULT 100,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"
            CREATE TABLE server_admins (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                server_id INTEGER NOT NULL UNIQUE,
                username TEXT NOT NULL,
                password TEXT NOT NULL
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"
            CREATE TABLE server_mappings (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id TEXT NOT NULL,
                server_url TEXT NOT NULL,
                mapped_username TEXT NOT NULL,
                mapped_password TEXT NOT NULL,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(user_id, server_url)
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"
            CREATE TABLE authorization_sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id TEXT NOT NULL,
                mapping_id INTEGER NOT NULL,
                server_url TEXT NOT NULL,
                client TEXT NOT NULL,
                device TEXT NOT NULL,
                device_id TEXT NOT NULL,
                version TEXT NOT NULL,
                jellyfin_token TEXT,
                original_user_id TEXT NOT NULL,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(user_id, mapping_id, device_id)
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"
            CREATE TABLE media_mappings (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                virtual_media_id TEXT NOT NULL UNIQUE,
                original_media_id TEXT NOT NULL,
                server_url TEXT NOT NULL,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(original_media_id, server_url)
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("INSERT INTO servers (name, url) VALUES (?, ?), (?, ?), (?, ?)")
            .bind("one")
            .bind("https://Example.com/jellyfin///?x=1#fragment")
            .bind("duplicate")
            .bind("https://example.com/jellyfin/")
            .bind("other")
            .bind("https://other.example")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO server_admins (server_id, username, password) VALUES (1, 'a', 'p'), (2, 'b', 'p')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO server_mappings (user_id, server_url, mapped_username, mapped_password) VALUES (?, ?, 'u', 'p'), (?, ?, 'u', 'p'), (?, ?, 'v', 'p')",
        )
        .bind("user")
        .bind("https://example.com/jellyfin/?query=1")
        .bind("user")
        .bind("https://example.com/jellyfin/")
        .bind("other-user")
        .bind("https://other.example/")
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"
            INSERT INTO authorization_sessions
                (id, user_id, mapping_id, server_url, client, device, device_id, version, jellyfin_token, original_user_id, created_at, updated_at)
            VALUES
                (10, 'user', 1, 'https://example.com/jellyfin/?query=1', 'c', 'd', 'same-device', '1', 'token-old', 'orig', '2026-01-01 00:00:00Z', '2026-01-01 00:00:00Z'),
                (5, 'user', 2, 'https://example.com/jellyfin/', 'c', 'd', 'same-device', '1', 'token-new', 'orig', '2026-01-02 00:00:00Z', '2026-01-02 00:00:00Z'),
                (6, 'user', 2, 'https://example.com/jellyfin/', 'c', 'd', 'other-device', '1', 'token-other', 'orig', '2026-01-02 00:00:00Z', '2026-01-02 00:00:00Z')
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media_mappings (virtual_media_id, original_media_id, server_url) VALUES ('v1', 'item', ?), ('v2', 'item', ?)",
        )
        .bind("https://example.com/jellyfin/?query=1")
        .bind("https://example.com/jellyfin/")
        .execute(&pool)
        .await
        .unwrap();

        canonicalize_legacy_server_identity(&pool).await.unwrap();

        let server_count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM servers")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(server_count, 2);

        let canonical_url = sqlx::query_scalar::<_, String>("SELECT url FROM servers WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(canonical_url, "https://example.com/jellyfin");

        let admin_count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM server_admins WHERE server_id = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(admin_count, 1);

        let mapping_count = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM server_mappings WHERE user_id = 'user'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(mapping_count, 1);

        let orphaned_sessions = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(*)
            FROM authorization_sessions auth
            LEFT JOIN server_mappings mapping ON mapping.id = auth.mapping_id
            WHERE mapping.id IS NULL
            "#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(orphaned_sessions, 0);

        let session_count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM authorization_sessions")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(session_count, 1);
        let retired: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM retiring_duplicate_sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(retired, 2);
        let media_count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media_mappings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(media_count, 1);
    }
}
