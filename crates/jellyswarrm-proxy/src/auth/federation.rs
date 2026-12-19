//! Coordinate local-user creation and synchronization across configured Jellyfin backends.
use std::sync::Arc;

use tracing::{error, info, warn};

use crate::{
    auth::service::UserAuthorizationService,
    domain::security::{decrypt_password, HashedPassword, Password},
    servers::storage::{Server, ServerStorageService},
};
use jellyfin_api::JellyfinClient;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyncStatus {
    Created,
    AlreadyExists,
    ExistsWithDifferentPassword,
    Failed,
    Skipped,
    Deleted,
    NotFound,
}

#[derive(Debug, Clone)]
pub(crate) struct ServerSyncResult {
    pub(crate) server_name: String,
    pub(crate) status: SyncStatus,
    pub(crate) message: Option<String>,
}

impl ServerSyncResult {
    fn new(server: &Server, status: SyncStatus, message: Option<String>) -> Self {
        Self {
            server_name: server.name.clone(),
            status,
            message,
        }
    }

    fn failed(server: &Server, message: impl Into<String>) -> Self {
        Self::new(server, SyncStatus::Failed, Some(message.into()))
    }
}

#[derive(Clone)]
pub(crate) struct FederatedUserService {
    server_storage: Arc<ServerStorageService>,
    user_authorization: Arc<UserAuthorizationService>,
    credentials: crate::config::AdminCredentials,
}

impl FederatedUserService {
    pub(crate) fn new(
        server_storage: Arc<ServerStorageService>,
        user_authorization: Arc<UserAuthorizationService>,
        credentials: crate::config::AdminCredentials,
    ) -> Self {
        Self {
            server_storage,
            user_authorization,
            credentials,
        }
    }

    async fn servers_for(&self, operation: &str) -> Vec<Server> {
        self.server_storage
            .list_servers()
            .await
            .unwrap_or_else(|e| {
                error!("Failed to list servers for {operation}: {e}");
                Vec::new()
            })
    }

    /// Both operations need the same admin session and case-insensitive lookup.
    /// Keep a missing account distinct from a failed lookup.
    async fn lookup_user(
        &self,
        server: &Server,
        admin_key: &HashedPassword,
        username: &str,
    ) -> Result<(JellyfinClient, Option<String>), ServerSyncResult> {
        let admin = self
            .server_storage
            .get_server_admin(server.id)
            .await
            .map_err(|e| {
                ServerSyncResult::failed(server, format!("Failed to get admin creds: {e}"))
            })?
            .ok_or_else(|| {
                ServerSyncResult::new(
                    server,
                    SyncStatus::Skipped,
                    Some("No admin credentials".into()),
                )
            })?;
        let password = decrypt_password(&admin.password, admin_key).map_err(|e| {
            error!(
                "Failed to decrypt admin password for server {}: {e}",
                server.name
            );
            ServerSyncResult::failed(server, "Failed to decrypt admin password")
        })?;
        let info = crate::config::CLIENT_INFO.clone();
        let client = JellyfinClient::new(server.url.as_str(), info).map_err(|e| {
            error!("Failed to create jellyfin client: {e}");
            ServerSyncResult::failed(server, format!("Client error: {e}"))
        })?;
        client
            .authenticate_by_name(&admin.username, password.as_str())
            .await
            .map_err(|e| {
                error!(
                    "Failed to authenticate as admin on server {}: {e}",
                    server.name
                );
                ServerSyncResult::failed(server, format!("Admin auth failed: {e}"))
            })?;
        let users = client.get_users().await.map_err(|e| {
            error!("Failed to list users on server {}: {e}", server.name);
            ServerSyncResult::failed(server, format!("Failed to list users: {e}"))
        })?;
        let id = users
            .into_iter()
            .find(|user| user.name.eq_ignore_ascii_case(username))
            .map(|user| user.id);
        Ok((client, id))
    }

    /// Create missing users. Only map an existing account after verifying its password.
    pub(crate) async fn sync_user_to_all_servers(
        &self,
        username: &str,
        password: &Password,
        user_id: &str,
    ) -> Vec<ServerSyncResult> {
        let servers = self.servers_for("sync").await;
        let admin_key = self.credentials.password().into();
        let mapping_key = HashedPassword::from(password);
        let mut results = Vec::with_capacity(servers.len());
        for server in servers {
            let (client, remote_id) = match self.lookup_user(&server, &admin_key, username).await {
                Ok(found) => found,
                Err(result) => {
                    if matches!(result.status, SyncStatus::Skipped) {
                        warn!(
                            "Skipping sync for server {}: No admin credentials configured",
                            server.name
                        );
                    }
                    results.push(result);
                    continue;
                }
            };
            let status = if let Some(id) = remote_id {
                // User login must never replace the admin client's token.
                let Ok(user_client) =
                    JellyfinClient::new(server.url.as_str(), crate::config::CLIENT_INFO.clone())
                else {
                    continue;
                };
                let status = if user_client
                    .authenticate_by_name(username, password.as_str())
                    .await
                    .is_ok()
                {
                    SyncStatus::AlreadyExists
                } else {
                    SyncStatus::ExistsWithDifferentPassword
                };
                info!(
                    "Synced user {username} to server {} (Remote ID: {id}, Status: {status:?})",
                    server.name
                );
                if matches!(status, SyncStatus::ExistsWithDifferentPassword) {
                    results.push(ServerSyncResult::new(
                        &server,
                        status,
                        Some("User exists with different password".into()),
                    ));
                    continue;
                }
                status
            } else {
                let password = password.as_str();
                match client
                    .create_user(username, (!password.is_empty()).then_some(password))
                    .await
                {
                    Ok(user) => {
                        info!(
                            "Synced user {username} to server {} (Remote ID: {}, Status: Created)",
                            server.name, user.id
                        );
                        SyncStatus::Created
                    }
                    Err(e) => {
                        warn!(
                            "Failed to sync user {username} to server {}: {e}",
                            server.name
                        );
                        results.push(ServerSyncResult::failed(
                            &server,
                            format!("Sync failed: {e}"),
                        ));
                        continue;
                    }
                }
            };
            let result = match self
                .user_authorization
                .add_server_mapping(user_id, &server, username, password, Some(&mapping_key))
                .await
            {
                Ok(_) => ServerSyncResult::new(&server, status, None),
                Err(e) => {
                    error!(
                        "Failed to create local mapping for synced user on server {}: {e}",
                        server.name
                    );
                    ServerSyncResult::failed(&server, format!("Failed to save local mapping: {e}"))
                }
            };
            results.push(result);
        }
        results
    }

    pub(crate) async fn delete_user_from_all_servers(
        &self,
        username: &str,
    ) -> Vec<ServerSyncResult> {
        let servers = self.servers_for("delete").await;
        let admin_key = self.credentials.password().into();
        let mut results = Vec::with_capacity(servers.len());
        for server in servers {
            let result = match self.lookup_user(&server, &admin_key, username).await {
                Err(result) => result,
                Ok((_, None)) => ServerSyncResult::new(&server, SyncStatus::NotFound, None),
                Ok((client, Some(id))) => match client.delete_user(&id).await {
                    Ok(()) => {
                        info!(
                            "Deleted user {username} from server {} (Deleted: true)",
                            server.name
                        );
                        ServerSyncResult::new(&server, SyncStatus::Deleted, None)
                    }
                    Err(e) => {
                        warn!(
                            "Failed to delete user {username} from server {}: {e}",
                            server.name
                        );
                        ServerSyncResult::failed(&server, format!("Delete failed: {e}"))
                    }
                },
            };
            results.push(result);
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{AppConfig, MediaStreamingMode},
        domain::security::encrypt_password,
        persistence::MIGRATOR,
    };
    use serde_json::json;
    use wiremock::{
        matchers::{body_partial_json, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn federation_maps_only_created_or_verified_users_and_deletes_by_remote_id() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let storage = Arc::new(ServerStorageService::new(pool.clone()));
        let users = Arc::new(UserAuthorizationService::new(pool));
        let credentials = AppConfig::default().admin_credentials();
        let backend = MockServer::start().await;
        let server = storage
            .add_server("media", &backend.uri(), 1, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let password = encrypt_password(&"secret".into(), &credentials.password().into()).unwrap();
        storage
            .add_server_admin(server, "admin", &password)
            .await
            .unwrap();
        let service = FederatedUserService::new(storage, users.clone(), credentials);
        for name in ["admin", "existing"] {
            Mock::given(path("/Users/AuthenticateByName"))
                .and(body_partial_json(json!({"Username":name})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "AccessToken":"token", "User":{"Name":name,"Id":name}
                })))
                .mount(&backend)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/Users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"Name":"Existing","Id":"remote"}, {"Name":"Mismatch","Id":"other"}
            ])))
            .mount(&backend)
            .await;
        Mock::given(method("POST"))
            .and(path("/Users/New"))
            .and(body_partial_json(json!({"Name":"new"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"Name":"new","Id":"created"})),
            )
            .expect(1)
            .mount(&backend)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/Users/remote"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&backend)
            .await;
        let password = Password::from("pw");
        for (name, expected, mapped) in [
            ("new", SyncStatus::Created, true),
            ("existing", SyncStatus::AlreadyExists, true),
            ("mismatch", SyncStatus::ExistsWithDifferentPassword, false),
        ] {
            let user = users.create_user(name, &password).await.unwrap();
            let results = service
                .sync_user_to_all_servers(name, &password, &user.id)
                .await;
            assert_eq!(results[0].status, expected);
            assert_eq!(
                users
                    .get_server_mapping_by_server_id(&user.id, server)
                    .await
                    .unwrap()
                    .is_some(),
                mapped
            );
        }
        assert_eq!(
            service.delete_user_from_all_servers("existing").await[0].status,
            SyncStatus::Deleted
        );
        assert_eq!(
            service.delete_user_from_all_servers("absent").await[0].status,
            SyncStatus::NotFound
        );
    }
}
