//! Persist the backend registry and track availability through background health checks.
use futures_util::StreamExt;
use sqlx::{sqlite::SqliteRow, Row, SqlitePool};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{error, info};

use jellyfin_api::{
    client::{ClientInfo, JellyfinClient},
    models::PublicSystemInfo,
};
use jellyswarrm_media::ServerId;

use crate::{
    auth::service::CredentialFormat,
    config::MediaStreamingMode,
    domain::security::{EncryptedPassword, EncryptionKey, HashedPassword, Password},
    error::ApplicationError,
    persistence::epochs::{Epoch, EpochCache, SERVERS},
    servers::url::ServerUrl,
};

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub(crate) struct Server {
    pub(crate) id: ServerId,
    pub(crate) name: String,
    pub(crate) url: ServerUrl,
    pub(crate) priority: i32,
    pub(crate) media_streaming_mode: MediaStreamingMode,
}

impl Server {
    pub(crate) fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Self::from_columns(row, ["id", "name", "url"])
    }

    pub(crate) fn from_session_join_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Self::from_columns(row, ["server_id", "server_name", "server_url_full"])
    }

    fn from_columns(
        row: &SqliteRow,
        [id, name, url]: [&'static str; 3],
    ) -> Result<Self, sqlx::Error> {
        Ok(Server {
            id: ServerId::new(row.try_get(id)?),
            name: row.try_get(name)?,
            url: parse_server_url_column(url, row.try_get(url)?)?,
            priority: row.try_get("priority")?,
            media_streaming_mode: row
                .try_get::<String, _>("media_streaming_mode")?
                .parse()
                .unwrap_or(MediaStreamingMode::Redirect),
        })
    }
}

pub(crate) fn parse_server_url_column(
    column: &'static str,
    value: String,
) -> Result<ServerUrl, sqlx::Error> {
    ServerUrl::parse(&value).map_err(|err| sqlx::Error::ColumnDecode {
        index: column.into(),
        source: Box::new(err),
    })
}

#[derive(Debug, Clone)]
pub(crate) struct ServerAdmin {
    pub(crate) id: i64,
    pub(crate) username: String,
    pub(crate) password: EncryptedPassword,
    pub(crate) credential_format: CredentialFormat,
    pub(crate) updated_at: chrono::DateTime<chrono::Utc>,
}

impl<'r> sqlx::FromRow<'r, SqliteRow> for ServerAdmin {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let credential_format = match row.try_get::<String, _>("credential_format")?.as_str() {
            "legacy" => CredentialFormat::Legacy,
            "session_v1" => CredentialFormat::SessionV1,
            other => {
                return Err(sqlx::Error::Decode(
                    format!("unknown server admin credential format: {other}").into(),
                ))
            }
        };
        Ok(Self {
            id: row.try_get("id")?,
            username: row.try_get("username")?,
            password: row.try_get("password")?,
            credential_format,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ServerHealthStatus {
    /// Server is healthy
    Healthy(PublicSystemInfo),
    /// Server is unhealthy with reason
    Unhealthy(String),
}

const REGISTRY_DOMAINS: &[&Epoch] = &[&SERVERS];

#[derive(Debug, Clone)]
pub(crate) struct ServerStorageService {
    pool: SqlitePool,
    /// Every server, in priority order. The table is tiny and read by almost
    /// every request.
    registry: EpochCache<(), Arc<[Server]>>,
    health_status: Arc<RwLock<HashMap<ServerId, ServerHealthStatus>>>,
    http_client: reqwest::Client,
}

impl ServerStorageService {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        let http_client = reqwest::Client::builder()
            .user_agent(concat!(
                "Jellyswarrm API Client/",
                env!("CARGO_PKG_VERSION")
            ))
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|e| {
                error!(
                    "Failed to create server health-check client with timeout: {}",
                    e
                );
                reqwest::Client::new()
            });
        Self {
            pool,
            registry: EpochCache::new(REGISTRY_DOMAINS, 1, std::time::Duration::from_secs(3600)),
            health_status: Arc::new(RwLock::new(HashMap::new())),
            http_client,
        }
    }

    pub(crate) async fn add_server(
        &self,
        name: &str,
        url: &str,
        priority: i32,
        media_streaming_mode: MediaStreamingMode,
    ) -> Result<ServerId, ApplicationError> {
        let url = ServerUrl::parse(url).map_err(ApplicationError::invalid)?;
        let now = chrono::Utc::now();

        let result = sqlx::query(
            r#"
            INSERT INTO servers (name, url, priority, media_streaming_mode, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(name)
        .bind(url.as_str())
        .bind(priority)
        .bind(media_streaming_mode.to_string())
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        SERVERS.bump();

        let server_id = ServerId::new(result.last_insert_rowid());
        info!(
            "Added server: {} ({}) with priority {}",
            name, url, priority
        );
        Ok(server_id)
    }

    pub(crate) async fn upsert_preconfigured_server(
        &self,
        name: &str,
        url: &str,
        priority: i32,
        media_streaming_mode: MediaStreamingMode,
    ) -> Result<ServerId, ApplicationError> {
        let url = ServerUrl::parse(url).map_err(ApplicationError::invalid)?;
        let existing_id =
            sqlx::query_scalar::<_, i64>("SELECT id FROM servers WHERE RTRIM(TRIM(url), '/') = ?")
                .bind(url.as_str())
                .fetch_optional(&self.pool)
                .await?;

        let Some(existing_id) = existing_id else {
            return self
                .add_server(name, url.as_str(), priority, media_streaming_mode)
                .await;
        };

        self.write(
            sqlx::query(
                r#"
                UPDATE servers
                SET name = ?, url = ?, priority = ?, media_streaming_mode = ?, updated_at = ?
                WHERE id = ?
                "#,
            )
            .bind(name)
            .bind(url.as_str())
            .bind(priority)
            .bind(media_streaming_mode.to_string())
            .bind(chrono::Utc::now())
            .bind(existing_id),
        )
        .await?;

        info!("Updated preconfigured server: {} ({})", name, url);
        Ok(ServerId::new(existing_id))
    }

    pub(crate) async fn get_server_by_id(
        &self,
        id: ServerId,
    ) -> Result<Option<Server>, sqlx::Error> {
        let servers = self.registry().await?;
        Ok(servers.iter().find(|server| server.id == id).cloned())
    }

    pub(crate) async fn list_servers(&self) -> Result<Vec<Server>, sqlx::Error> {
        Ok(self.registry().await?.to_vec())
    }

    async fn registry(&self) -> Result<Arc<[Server]>, sqlx::Error> {
        self.registry
            .get_or_load((), async {
                let rows = sqlx::query(
                    r#"
                    SELECT id, name, url, priority, media_streaming_mode, created_at, updated_at
                    FROM servers
                    ORDER BY priority DESC, name ASC
                    "#,
                )
                .fetch_all(&self.pool)
                .await?;
                rows.iter()
                    .map(Server::from_row)
                    .collect::<Result<Arc<[Server]>, sqlx::Error>>()
            })
            .await
    }

    pub(crate) async fn update_server_priority(
        &self,
        server_id: ServerId,
        new_priority: i32,
    ) -> Result<bool, sqlx::Error> {
        self.write(
            sqlx::query("UPDATE servers SET priority = ?, updated_at = ? WHERE id = ?")
                .bind(new_priority)
                .bind(chrono::Utc::now())
                .bind(server_id.as_i64()),
        )
        .await
    }

    pub(crate) async fn update_server_media_streaming_mode(
        &self,
        server_id: ServerId,
        media_streaming_mode: MediaStreamingMode,
    ) -> Result<bool, sqlx::Error> {
        self.write(
            sqlx::query("UPDATE servers SET media_streaming_mode = ?, updated_at = ? WHERE id = ?")
                .bind(media_streaming_mode.to_string())
                .bind(chrono::Utc::now())
                .bind(server_id.as_i64()),
        )
        .await
    }

    pub(crate) async fn delete_server(&self, server_id: ServerId) -> Result<bool, sqlx::Error> {
        let query = sqlx::query("DELETE FROM servers WHERE id = ?").bind(server_id.as_i64());
        let deleted = self.write(query).await?;
        self.health_status.write().await.remove(&server_id);
        Ok(deleted)
    }

    /// Change the registry and drop its cached copy. `false` means no such server.
    async fn write(
        &self,
        query: sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    ) -> Result<bool, sqlx::Error> {
        let result = query.execute(&self.pool).await?;
        SERVERS.bump();
        Ok(result.rows_affected() > 0)
    }

    /// Long-lived work; the application runtime owns its spawning/cancellation.
    pub(crate) async fn health_check_loop(&self, wait_time_secs: u64) {
        info!("Starting server health check loop");
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(wait_time_secs)).await;
            self.check_servers_health().await;
        }
    }

    pub(crate) async fn check_servers_health(&self) {
        let servers = match self.list_servers().await {
            Ok(servers) => servers,
            Err(e) => {
                error!("Failed to list servers for health check: {}", e);
                return;
            }
        };
        let checks = servers.into_iter().map(|server| async move {
            let info = match self.public_client(&server) {
                Ok(client) => client.get_public_system_info().await,
                Err(error) => Err(error),
            };
            let status = info.map_or_else(
                |error| ServerHealthStatus::Unhealthy(error.to_string()),
                ServerHealthStatus::Healthy,
            );
            (server.id, status)
        });
        let mut checks = futures_util::stream::iter(checks).buffer_unordered(5);
        // A server that takes long to answer does not keep the others waiting.
        while let Some((server_id, status)) = checks.next().await {
            let mut known = self.health_status.write().await;
            if let Some(previous) = known.get(&server_id).filter(|known| **known != status) {
                info!("Server ID {server_id} health status changed: {previous:?} -> {status:?}");
            }
            known.insert(server_id, status);
        }
    }

    pub(crate) async fn server_status(&self, server_id: ServerId) -> ServerHealthStatus {
        let health = self.health_status.read().await;
        health
            .get(&server_id)
            .unwrap_or(&ServerHealthStatus::Unhealthy(
                "Unknown Server Status".to_string(),
            ))
            .clone()
    }

    /// Whether the last health check reached the server.
    pub(crate) async fn is_online(&self, server_id: ServerId) -> bool {
        let health = self.health_status.read().await;
        matches!(health.get(&server_id), Some(ServerHealthStatus::Healthy(_)))
    }

    /// For endpoints that need no login.
    pub(crate) fn public_client(
        &self,
        server: &Server,
    ) -> Result<JellyfinClient, jellyfin_api::error::Error> {
        let http = self.http_client.clone();
        JellyfinClient::new_with_client(server.url.as_str(), ClientInfo::default(), http)
    }

    /// Get the best available server (highest priority, healthy, active)
    pub(crate) async fn get_best_server(&self) -> Result<Option<Server>, sqlx::Error> {
        let servers = self.registry().await?;
        for server in servers.iter() {
            if self.is_online(server.id).await {
                return Ok(Some(server.clone()));
            }
        }
        if !servers.is_empty() {
            error!("No healthy servers found, falling back to first available server");
        }
        Ok(servers.first().cloned())
    }

    pub(crate) async fn add_server_admin(
        &self,
        server_id: ServerId,
        username: &str,
        password: &EncryptedPassword,
    ) -> Result<i64, sqlx::Error> {
        let now = chrono::Utc::now();

        let result = sqlx::query(
            r#"
            INSERT OR REPLACE INTO server_admins (server_id, username, password, credential_format, created_at, updated_at)
            VALUES (?, ?, ?, 'session_v1', ?, ?)
            "#,
        )
        .bind(server_id.as_i64())
        .bind(username)
        .bind(password)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;

        let admin_id = result.last_insert_rowid();
        info!("Added admin for server ID: {}", server_id);
        Ok(admin_id)
    }

    #[cfg(test)]
    pub(crate) async fn add_legacy_server_admin(
        &self,
        server_id: ServerId,
        username: &str,
        password: &EncryptedPassword,
    ) -> Result<i64, sqlx::Error> {
        let now = chrono::Utc::now();
        let result = sqlx::query(
            r#"
            INSERT OR REPLACE INTO server_admins (server_id, username, password, credential_format, created_at, updated_at)
            VALUES (?, ?, ?, 'legacy', ?, ?)
            "#,
        )
        .bind(server_id.as_i64())
        .bind(username)
        .bind(password)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(result.last_insert_rowid())
    }

    /// Check discovery availability without loading any stored credentials.
    pub(crate) async fn server_ids_with_admin(&self) -> Result<Vec<ServerId>, sqlx::Error> {
        let ids = sqlx::query_scalar("SELECT server_id FROM server_admins")
            .fetch_all(&self.pool)
            .await?;
        Ok(ids.into_iter().map(ServerId::new).collect())
    }

    pub(crate) async fn get_server_admin(
        &self,
        server_id: ServerId,
    ) -> Result<Option<ServerAdmin>, sqlx::Error> {
        let row = sqlx::query_as::<_, ServerAdmin>(
            r#"
            SELECT id, server_id, username, password, credential_format, created_at, updated_at
            FROM server_admins 
            WHERE server_id = ?
            "#,
        )
        .bind(server_id.as_i64())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row)
    }

    /// Atomically upgrade a single legacy `server_admins` row to `session_v1`
    /// only if its ciphertext has not changed since it was read.
    pub(crate) async fn upgrade_server_admin_credential(
        &self,
        admin: &ServerAdmin,
        reencrypted: &EncryptedPassword,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE server_admins \
             SET password = ?, credential_format = 'session_v1', updated_at = ? \
             WHERE id = ? AND credential_format = 'legacy' AND password = ?",
        )
        .bind(reencrypted)
        .bind(chrono::Utc::now())
        .bind(admin.id)
        .bind(&admin.password)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Migrate legacy `server_admins` rows (encrypted with SHA-256 of the old
    /// plaintext admin password) to HKDF-SHA256(`session_key`) + AES-256-GCM.
    pub(crate) async fn upgrade_legacy_server_admins(
        &self,
        session_key: &[u8],
        legacy_admin_password: &Password,
    ) -> anyhow::Result<usize> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let legacy_rows = sqlx::query_as::<_, ServerAdmin>(
            r#"
            SELECT id, server_id, username, password, credential_format, created_at, updated_at
            FROM server_admins
            WHERE credential_format = 'legacy'
            "#,
        )
        .fetch_all(&mut *tx)
        .await?;

        if legacy_rows.is_empty() {
            tx.commit().await?;
            return Ok(0);
        }

        anyhow::ensure!(
            !crate::auth::credentials::is_argon2_hash(legacy_admin_password.as_str()),
            "Cannot decrypt legacy server_admins rows after admin password was already hashed"
        );

        let new_key = EncryptionKey::for_server_admins(session_key)?;
        let legacy_hash = HashedPassword::from(legacy_admin_password);
        let hash_key = EncryptionKey::from_password(legacy_hash.as_str());
        let raw_key = EncryptionKey::from_password(legacy_admin_password.as_str());
        let now = chrono::Utc::now();
        let mut upgraded = 0usize;

        for row in legacy_rows {
            let plaintext = hash_key
                .decrypt(&row.password)
                .or_else(|_| raw_key.decrypt(&row.password))?;
            let reencrypted = new_key.encrypt(&plaintext)?;
            sqlx::query(
                "UPDATE server_admins SET password = ?, credential_format = 'session_v1', updated_at = ? WHERE id = ?",
            )
            .bind(reencrypted.as_str())
            .bind(now)
            .bind(row.id)
            .execute(&mut *tx)
            .await?;
            upgraded += 1;
        }

        tx.commit().await?;
        Ok(upgraded)
    }

    pub(crate) async fn delete_server_admin(
        &self,
        server_id: ServerId,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            DELETE FROM server_admins 
            WHERE server_id = ?
            "#,
        )
        .bind(server_id.as_i64())
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use crate::persistence::MIGRATOR;

    use super::*;

    #[tokio::test]
    async fn test_server_storage_service() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();

        MIGRATOR.run(&pool).await.unwrap();
        let service = ServerStorageService::new(pool);

        // Test adding a server
        let server_id = service
            .add_server(
                "test-server",
                "http://localhost:8096",
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();

        // Test getting the server
        let server = service.get_server_by_id(server_id).await.unwrap();
        assert!(server.is_some());

        let server = server.unwrap();
        assert_eq!(server.name, "test-server");
        assert_eq!(server.url.as_str(), "http://localhost:8096");
        assert_eq!(server.priority, 100);
        assert_eq!(server.media_streaming_mode, MediaStreamingMode::Redirect);

        let duplicate_url = service
            .add_server(
                "duplicate-url-server",
                "http://localhost:8096/",
                100,
                MediaStreamingMode::Redirect,
            )
            .await;
        assert!(duplicate_url.is_err());

        // Test listing servers
        let servers = service.list_servers().await.unwrap();
        assert_eq!(servers.len(), 1);

        // Test updating priority
        let updated = service
            .update_server_priority(server_id, 200)
            .await
            .unwrap();
        assert!(updated);

        let updated = service
            .update_server_media_streaming_mode(server_id, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        assert!(updated);

        let server = service.get_server_by_id(server_id).await.unwrap().unwrap();
        assert_eq!(server.media_streaming_mode, MediaStreamingMode::Proxy);
    }

    #[tokio::test]
    async fn upsert_preconfigured_server_should_update_existing_server_by_url() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let service = ServerStorageService::new(pool);
        let original_id = service
            .add_server(
                "Movies",
                "http://localhost:8096",
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();

        let updated_id = service
            .upsert_preconfigured_server(
                "Movies 1",
                "http://localhost:8096/",
                101,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();

        let updated = service.get_server_by_id(updated_id).await.unwrap().unwrap();
        assert_eq!(
            (
                updated_id,
                updated.name,
                updated.priority,
                updated.media_streaming_mode
            ),
            (
                original_id,
                "Movies 1".to_string(),
                101,
                MediaStreamingMode::Proxy
            )
        );
    }

    #[tokio::test]
    async fn upgrade_legacy_server_admins_migrates_to_session_v1_and_refuses_hashed_key() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let service = ServerStorageService::new(pool);
        let server_id = service
            .add_server(
                "Vault",
                "http://localhost:8096",
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();

        let legacy_pw = Password::from("old-plain-admin");
        let legacy_hash = HashedPassword::from(&legacy_pw);
        let encrypted = EncryptionKey::from_password(legacy_hash.as_str())
            .encrypt(&Password::from("backend-admin-secret"))
            .unwrap();
        service
            .add_legacy_server_admin(server_id, "jellyadmin", &encrypted)
            .await
            .unwrap();

        let session_key = [42u8; 64];
        let argon_hash = crate::auth::credentials::hash_argon2_password_async(legacy_pw.clone())
            .await
            .unwrap();
        assert!(service
            .upgrade_legacy_server_admins(&session_key, &Password::from(argon_hash))
            .await
            .is_err());

        let upgraded = service
            .upgrade_legacy_server_admins(&session_key, &legacy_pw)
            .await
            .unwrap();
        assert_eq!(upgraded, 1);

        let admin = service.get_server_admin(server_id).await.unwrap().unwrap();
        assert_eq!(admin.credential_format, CredentialFormat::SessionV1);
        let decrypted = EncryptionKey::for_server_admins(&session_key)
            .unwrap()
            .decrypt(&admin.password)
            .unwrap();
        assert_eq!(decrypted.as_str(), "backend-admin-secret");

        assert_eq!(
            service
                .upgrade_legacy_server_admins(&session_key, &legacy_pw)
                .await
                .unwrap(),
            0
        );
    }
}
