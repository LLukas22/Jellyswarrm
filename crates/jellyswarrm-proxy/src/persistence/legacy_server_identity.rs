//! Canonicalize legacy backend identity data before normal SQL migrations run.
use std::collections::HashMap;

use anyhow::{anyhow, Context, Result};
use sqlx::{Row, Sqlite, SqlitePool, Transaction};

use crate::servers::url::ServerUrl;

#[derive(Debug, Clone)]
struct LegacyServer {
    id: i64,
    canonical_url: String,
    already_canonical: bool,
}

#[derive(Debug)]
struct LegacyMapping {
    id: i64,
    server_id: Option<i64>,
    server_url: String,
}

#[derive(Debug)]
struct LegacyMediaMapping {
    id: i64,
    server_id: Option<i64>,
    server_url: String,
}

pub(crate) async fn canonicalize_legacy_server_identity(pool: &SqlitePool) -> Result<()> {
    let mut tx = pool.begin().await?;

    if !table_exists(&mut tx, "servers").await? {
        tx.commit().await?;
        return Ok(());
    }

    let servers = load_servers(&mut tx).await?;
    if servers.is_empty() {
        tx.commit().await?;
        return Ok(());
    }

    let canonical_server_ids = canonical_server_ids(&servers);
    let canonical_server_urls = canonical_server_urls(&servers);

    // Owned logins postdate the unique server/mapping indexes and retirement
    // of legacy sessions. Check the URL copies in SQLite before taking any
    // write lock or transferring the entire catalog to Rust on every restart.
    if servers
        .iter()
        .all(|s| s.already_canonical && canonical_server_ids[&s.id] == s.id)
        && table_exists(&mut tx, "login_sessions").await?
        && !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM server_mappings m LEFT JOIN servers s ON s.id=m.server_id
                           WHERE s.id IS NULL OR m.server_url IS NOT s.url)
                 OR EXISTS(SELECT 1 FROM media_mappings m LEFT JOIN servers s ON s.id=m.server_id
                           WHERE s.id IS NULL OR m.server_url IS NOT s.url)",
        )
        .fetch_one(&mut *tx)
        .await?
    {
        tx.commit().await?;
        return Ok(());
    }

    if table_exists(&mut tx, "server_admins").await? {
        merge_server_admins(&mut tx, &canonical_server_ids).await?;
    }

    if table_exists(&mut tx, "server_mappings").await? {
        let has_server_id = column_exists(&mut tx, "server_mappings", "server_id").await?;
        canonicalize_server_mappings(
            &mut tx,
            has_server_id,
            &canonical_server_ids,
            &canonical_server_urls,
        )
        .await?;
    }

    if table_exists(&mut tx, "media_mappings").await? {
        let has_server_id = column_exists(&mut tx, "media_mappings", "server_id").await?;
        canonicalize_media_mappings(
            &mut tx,
            has_server_id,
            &canonical_server_ids,
            &canonical_server_urls,
        )
        .await?;
    }

    if table_exists(&mut tx, "authorization_sessions").await?
        && table_exists(&mut tx, "server_mappings").await?
    {
        sqlx::query(
            r#"
            UPDATE authorization_sessions
            SET server_url = (
                SELECT server_mappings.server_url
                FROM server_mappings
                WHERE server_mappings.id = authorization_sessions.mapping_id
            )
            WHERE EXISTS (
                SELECT 1
                FROM server_mappings
                WHERE server_mappings.id = authorization_sessions.mapping_id
            )
            "#,
        )
        .execute(&mut *tx)
        .await?;
    }

    merge_servers(&mut tx, &servers).await?;

    tx.commit().await?;
    Ok(())
}

async fn table_exists(tx: &mut Transaction<'_, Sqlite>, table: &str) -> Result<bool> {
    let count = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COUNT(*)
        FROM sqlite_master
        WHERE type = 'table' AND name = ?
        "#,
    )
    .bind(table)
    .fetch_one(&mut **tx)
    .await?;

    Ok(count > 0)
}

async fn column_exists(
    tx: &mut Transaction<'_, Sqlite>,
    table: &str,
    column: &str,
) -> Result<bool> {
    let count =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
            .bind(table)
            .bind(column)
            .fetch_one(&mut **tx)
            .await?;

    Ok(count > 0)
}

async fn load_servers(tx: &mut Transaction<'_, Sqlite>) -> Result<Vec<LegacyServer>> {
    let rows = sqlx::query("SELECT id, url FROM servers ORDER BY id ASC")
        .fetch_all(&mut **tx)
        .await?;

    rows.into_iter()
        .map(|row| {
            let id = row.get("id");
            let url: String = row.get("url");
            let canonical_url = ServerUrl::canonicalize(&url).with_context(|| {
                format!("Invalid server URL in database for server id {id}: {url}")
            })?;

            Ok(LegacyServer {
                id,
                already_canonical: url == canonical_url,
                canonical_url,
            })
        })
        .collect()
}

fn canonical_server_ids(servers: &[LegacyServer]) -> HashMap<i64, i64> {
    let mut canonical_by_url = HashMap::<&str, i64>::new();
    for server in servers {
        canonical_by_url
            .entry(server.canonical_url.as_str())
            .and_modify(|id| *id = (*id).min(server.id))
            .or_insert(server.id);
    }

    servers
        .iter()
        .map(|server| {
            let canonical_id = canonical_by_url[server.canonical_url.as_str()];
            (server.id, canonical_id)
        })
        .collect()
}

fn canonical_server_urls(servers: &[LegacyServer]) -> HashMap<i64, String> {
    servers
        .iter()
        .map(|server| (server.id, server.canonical_url.clone()))
        .collect()
}

async fn merge_server_admins(
    tx: &mut Transaction<'_, Sqlite>,
    canonical_server_ids: &HashMap<i64, i64>,
) -> Result<()> {
    let rows = sqlx::query("SELECT id, server_id FROM server_admins ORDER BY id ASC")
        .fetch_all(&mut **tx)
        .await?;

    let mut admin_by_server = HashMap::<i64, i64>::new();
    let mut duplicate_admin_ids = Vec::new();

    for row in rows {
        let admin_id = row.get("id");
        let server_id = row.get("server_id");
        let Some(&canonical_server_id) = canonical_server_ids.get(&server_id) else {
            continue;
        };

        if let Some(existing_admin_id) = admin_by_server.get_mut(&canonical_server_id) {
            duplicate_admin_ids.push(admin_id);
            *existing_admin_id = (*existing_admin_id).min(admin_id);
        } else {
            admin_by_server.insert(canonical_server_id, admin_id);
        }
    }

    for admin_id in duplicate_admin_ids {
        sqlx::query("DELETE FROM server_admins WHERE id = ?")
            .bind(admin_id)
            .execute(&mut **tx)
            .await?;
    }

    for (canonical_server_id, admin_id) in admin_by_server {
        sqlx::query("UPDATE server_admins SET server_id = ? WHERE id = ?")
            .bind(canonical_server_id)
            .bind(admin_id)
            .execute(&mut **tx)
            .await?;
    }

    Ok(())
}

async fn canonicalize_server_mappings(
    tx: &mut Transaction<'_, Sqlite>,
    has_server_id: bool,
    canonical_server_ids: &HashMap<i64, i64>,
    canonical_server_urls: &HashMap<i64, String>,
) -> Result<()> {
    let rows = if has_server_id {
        sqlx::query(
            "SELECT id, user_id, server_id, server_url FROM server_mappings ORDER BY id ASC",
        )
        .fetch_all(&mut **tx)
        .await?
    } else {
        sqlx::query("SELECT id, user_id, NULL as server_id, server_url FROM server_mappings ORDER BY id ASC")
            .fetch_all(&mut **tx)
            .await?
    };

    let mut groups = HashMap::<(String, String), Vec<LegacyMapping>>::new();
    for row in rows {
        let server_id = row.get::<Option<i64>, _>("server_id");
        let server_url: String = row.get("server_url");
        let canonical_url = if let Some(server_id) = server_id {
            let canonical_server_id = canonical_server_ids
                .get(&server_id)
                .copied()
                .unwrap_or(server_id);
            canonical_server_urls
                .get(&canonical_server_id)
                .cloned()
                .ok_or_else(|| anyhow!("Missing canonical URL for server id {server_id}"))?
        } else {
            ServerUrl::canonicalize(&server_url).with_context(|| {
                format!(
                    "Invalid server mapping URL in database for mapping {}: {server_url}",
                    row.get::<i64, _>("id")
                )
            })?
        };

        groups
            .entry((row.get("user_id"), canonical_url))
            .or_default()
            .push(LegacyMapping {
                id: row.get("id"),
                server_id,
                server_url,
            });
    }

    for ((_, canonical_url), mut mappings) in groups {
        mappings.sort_by_key(|mapping| mapping.id);
        let canonical_mapping_id = mappings[0].id;
        let duplicate_mapping_ids = mappings
            .iter()
            .skip(1)
            .map(|mapping| mapping.id)
            .collect::<Vec<_>>();

        retire_duplicate_mapping_sessions(tx, &canonical_url, &duplicate_mapping_ids).await?;

        for duplicate_mapping_id in duplicate_mapping_ids {
            sqlx::query("DELETE FROM server_mappings WHERE id = ?")
                .bind(duplicate_mapping_id)
                .execute(&mut **tx)
                .await?;
        }

        if has_server_id {
            let server_id = mappings[0]
                .server_id
                .and_then(|server_id| canonical_server_ids.get(&server_id).copied())
                .ok_or_else(|| anyhow!("Missing server id for mapping {}", mappings[0].id))?;
            if mappings[0].server_id == Some(server_id) && mappings[0].server_url == canonical_url {
                continue;
            }
            sqlx::query("UPDATE server_mappings SET server_id = ?, server_url = ? WHERE id = ?")
                .bind(server_id)
                .bind(&canonical_url)
                .bind(canonical_mapping_id)
                .execute(&mut **tx)
                .await?;
        } else if mappings[0].server_url != canonical_url {
            sqlx::query("UPDATE server_mappings SET server_url = ? WHERE id = ?")
                .bind(&canonical_url)
                .bind(canonical_mapping_id)
                .execute(&mut **tx)
                .await?;
        }
    }

    Ok(())
}

// Duplicate mappings may predate both Quick Connect and session encryption.
// Capture disposable tokens before deleting the mapping and its evidence of ownership.
async fn retire_duplicate_mapping_sessions(
    tx: &mut Transaction<'_, Sqlite>,
    url: &str,
    ids: &[i64],
) -> Result<()> {
    if ids.is_empty() || !table_exists(tx, "authorization_sessions").await? {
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
    let mut insert = sqlx::QueryBuilder::<Sqlite>::new(
        "INSERT INTO retiring_duplicate_sessions SELECT DISTINCT ",
    );
    insert.push_bind(url).push(format!(",a.jellyfin_token,{format} FROM authorization_sessions a JOIN server_mappings m ON m.id=a.mapping_id WHERE {owner} AND a.jellyfin_token IS NOT NULL AND m.id IN ("));
    let delete =
        sqlx::QueryBuilder::new("DELETE FROM authorization_sessions WHERE mapping_id IN (");
    for mut statement in [insert, delete] {
        let mut list = statement.separated(",");
        for id in ids {
            list.push_bind(*id);
        }
        statement.push(")").build().execute(&mut **tx).await?;
    }
    Ok(())
}

async fn canonicalize_media_mappings(
    tx: &mut Transaction<'_, Sqlite>,
    has_server_id: bool,
    canonical_server_ids: &HashMap<i64, i64>,
    canonical_server_urls: &HashMap<i64, String>,
) -> Result<()> {
    let rows = if has_server_id {
        sqlx::query("SELECT id, original_media_id, server_id, server_url FROM media_mappings ORDER BY id ASC")
            .fetch_all(&mut **tx)
            .await?
    } else {
        sqlx::query("SELECT id, original_media_id, NULL as server_id, server_url FROM media_mappings ORDER BY id ASC")
            .fetch_all(&mut **tx)
            .await?
    };

    let mut groups = HashMap::<(String, String), Vec<LegacyMediaMapping>>::new();
    for row in rows {
        let server_id = row.get::<Option<i64>, _>("server_id");
        let server_url: String = row.get("server_url");
        let canonical_url = if let Some(server_id) = server_id {
            let canonical_server_id = canonical_server_ids
                .get(&server_id)
                .copied()
                .unwrap_or(server_id);
            canonical_server_urls
                .get(&canonical_server_id)
                .cloned()
                .ok_or_else(|| anyhow!("Missing canonical URL for server id {server_id}"))?
        } else {
            ServerUrl::canonicalize(&server_url).with_context(|| {
                format!(
                    "Invalid media mapping URL in database for mapping {}: {server_url}",
                    row.get::<i64, _>("id")
                )
            })?
        };

        groups
            .entry((row.get("original_media_id"), canonical_url))
            .or_default()
            .push(LegacyMediaMapping {
                id: row.get("id"),
                server_id,
                server_url,
            });
    }

    for ((_, canonical_url), mut mappings) in groups {
        mappings.sort_by_key(|mapping| mapping.id);
        let canonical_mapping_id = mappings[0].id;

        for duplicate_mapping in mappings.iter().skip(1) {
            sqlx::query("DELETE FROM media_mappings WHERE id = ?")
                .bind(duplicate_mapping.id)
                .execute(&mut **tx)
                .await?;
        }

        if has_server_id {
            let server_id = mappings[0]
                .server_id
                .and_then(|server_id| canonical_server_ids.get(&server_id).copied())
                .ok_or_else(|| anyhow!("Missing server id for media mapping {}", mappings[0].id))?;
            if mappings[0].server_id == Some(server_id) && mappings[0].server_url == canonical_url {
                continue;
            }
            sqlx::query("UPDATE media_mappings SET server_id = ?, server_url = ? WHERE id = ?")
                .bind(server_id)
                .bind(&canonical_url)
                .bind(canonical_mapping_id)
                .execute(&mut **tx)
                .await?;
        } else if mappings[0].server_url != canonical_url {
            sqlx::query("UPDATE media_mappings SET server_url = ? WHERE id = ?")
                .bind(&canonical_url)
                .bind(canonical_mapping_id)
                .execute(&mut **tx)
                .await?;
        }
    }

    Ok(())
}

async fn merge_servers(tx: &mut Transaction<'_, Sqlite>, servers: &[LegacyServer]) -> Result<()> {
    let mut canonical_by_url = HashMap::<&str, i64>::new();
    for server in servers {
        canonical_by_url
            .entry(server.canonical_url.as_str())
            .and_modify(|id| *id = (*id).min(server.id))
            .or_insert(server.id);
    }

    for server in servers {
        let canonical_id = canonical_by_url[server.canonical_url.as_str()];
        if server.id != canonical_id {
            sqlx::query("DELETE FROM servers WHERE id = ?")
                .bind(server.id)
                .execute(&mut **tx)
                .await?;
        }
    }

    for server in servers {
        let canonical_id = canonical_by_url[server.canonical_url.as_str()];
        if server.id == canonical_id {
            sqlx::query("UPDATE servers SET url = ? WHERE id = ?")
                .bind(&server.canonical_url)
                .bind(server.id)
                .execute(&mut **tx)
                .await?;
        }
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
