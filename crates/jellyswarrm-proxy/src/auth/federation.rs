//! Coordinate local-user creation and synchronization across configured Jellyfin backends.
use std::sync::Arc;

use tracing::{error, info, warn};

use crate::{
    auth::{
        service::UserAuthorizationService,
        temporary_login::{AdminLoginError, AdminLogins, TemporaryLogin},
    },
    domain::security::{HashedPassword, Password},
    servers::storage::{Server, ServerStorageService},
};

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
    admins: AdminLogins,
}

impl FederatedUserService {
    pub(crate) fn new(
        server_storage: Arc<ServerStorageService>,
        user_authorization: Arc<UserAuthorizationService>,
        admins: AdminLogins,
    ) -> Self {
        Self {
            server_storage,
            user_authorization,
            admins,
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
        username: &str,
    ) -> Result<(TemporaryLogin, Option<String>), ServerSyncResult> {
        let admin = self.admins.open(server, "federation").await.map_err(|e| {
            if matches!(e, AdminLoginError::NotConfigured) {
                return ServerSyncResult::new(server, SyncStatus::Skipped, Some(e.to_string()));
            }
            error!("Failed to sign in as admin on server {}: {e}", server.name);
            ServerSyncResult::failed(server, e.to_string())
        })?;
        let users = match admin.client.get_users().await {
            Ok(users) => users,
            Err(e) => {
                error!("Failed to list users on server {}: {e}", server.name);
                admin.close().await;
                return Err(ServerSyncResult::failed(
                    server,
                    format!("Failed to list users: {e}"),
                ));
            }
        };
        let id = users
            .into_iter()
            .find(|user| user.name.eq_ignore_ascii_case(username))
            .map(|user| user.id);
        Ok((admin, id))
    }

    /// Create missing users. Only map an existing account after verifying its password.
    pub(crate) async fn sync_user_to_all_servers(
        &self,
        username: &str,
        password: &Password,
        user_id: &str,
    ) -> Vec<ServerSyncResult> {
        let mut results = Vec::new();
        for server in self.servers_for("sync").await {
            let result = match self.lookup_user(&server, username).await {
                Ok((admin, remote_id)) => {
                    let synced = self
                        .sync_user(&admin, &server, remote_id, username, password, user_id)
                        .await;
                    admin.close().await;
                    synced
                }
                Err(result) => result,
            };
            info!(server = %server.name, status = ?result.status, "Synced user {username}");
            results.push(result);
        }
        results
    }

    async fn sync_user(
        &self,
        admin: &TemporaryLogin,
        server: &Server,
        remote_id: Option<String>,
        username: &str,
        password: &Password,
        user_id: &str,
    ) -> ServerSyncResult {
        let status = if remote_id.is_some() {
            let transport = &self.admins.transport;
            match TemporaryLogin::open(transport, server, "validation", username, password).await {
                Ok(login) => login.close().await,
                Err(_) => {
                    return ServerSyncResult::new(
                        server,
                        SyncStatus::ExistsWithDifferentPassword,
                        Some("User exists with different password".into()),
                    )
                }
            }
            SyncStatus::AlreadyExists
        } else {
            let password = Some(password.as_str()).filter(|password| !password.is_empty());
            if let Err(e) = admin.client.create_user(username, password).await {
                warn!(
                    "Failed to sync user {username} to server {}: {e}",
                    server.name
                );
                return ServerSyncResult::failed(server, format!("Sync failed: {e}"));
            }
            SyncStatus::Created
        };
        let mapping_key = HashedPassword::from(password);
        match self
            .user_authorization
            .add_server_mapping(user_id, server, username, password, Some(&mapping_key))
            .await
        {
            Ok(_) => ServerSyncResult::new(server, status, None),
            Err(e) => {
                error!(
                    "Failed to create local mapping for synced user on server {}: {e}",
                    server.name
                );
                ServerSyncResult::failed(server, format!("Failed to save local mapping: {e}"))
            }
        }
    }

    pub(crate) async fn delete_user_from_all_servers(
        &self,
        username: &str,
    ) -> Vec<ServerSyncResult> {
        let mut results = Vec::new();
        for server in self.servers_for("delete").await {
            let result = match self.lookup_user(&server, username).await {
                Ok((admin, remote_id)) => {
                    let result = match &remote_id {
                        None => ServerSyncResult::new(&server, SyncStatus::NotFound, None),
                        Some(id) => match admin.client.delete_user(id).await {
                            Ok(()) => ServerSyncResult::new(&server, SyncStatus::Deleted, None),
                            Err(e) => {
                                ServerSyncResult::failed(&server, format!("Delete failed: {e}"))
                            }
                        },
                    };
                    admin.close().await;
                    result
                }
                Err(result) => result,
            };
            info!(server = %server.name, status = ?result.status, message = result.message, "Deleted user {username}");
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
        let key = credentials.password().into();
        let admins = AdminLogins::new(storage.clone(), key, reqwest::Client::new());
        let service = FederatedUserService::new(storage, users.clone(), admins);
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
