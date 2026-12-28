//! Coordinate local-user creation and synchronization across configured Jellyfin backends.
use tracing::{error, info};

use crate::{
    auth::{
        service::UserAuthorizationService,
        temporary_login::{AdminLoginError, AdminLogins, TemporaryLogin},
    },
    domain::security::Password,
    servers::Server,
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

/// The account's state on one server, or why it could not get there.
type Outcome = Result<SyncStatus, (SyncStatus, String)>;

fn failed(message: String) -> (SyncStatus, String) {
    (SyncStatus::Failed, message)
}

impl ServerSyncResult {
    fn new(server: Server, username: &str, outcome: Outcome) -> Self {
        let (status, message) = match outcome {
            Ok(status) => (status, None),
            Err((status, message)) => (status, Some(message)),
        };
        if status == SyncStatus::Failed {
            error!(server = %server.name, message, "Could not update user {username}");
        } else {
            info!(server = %server.name, ?status, message, "Updated user {username}");
        }
        Self {
            server_name: server.name,
            status,
            message,
        }
    }
}

/// Both operations sign in with the administrator saved for each server.
impl AdminLogins {
    /// Create missing users. Only map an existing account after verifying its password.
    pub(crate) async fn sync_user_to_all_servers(
        &self,
        users: &UserAuthorizationService,
        username: &str,
        password: &Password,
        user_id: &str,
    ) -> Vec<ServerSyncResult> {
        let mut results = Vec::new();
        for server in self.all_servers().await {
            let result = self
                .sync_user_to_server(users, &server, username, password, user_id, true)
                .await;
            results.push(result);
        }
        results
    }

    /// Syncs or links a mapped account on a specific server, supporting per-server
    /// usernames (e.g. merging `dave` on Server 1 and `Dav` on Server 2 under one local user).
    pub(crate) async fn sync_user_to_server(
        &self,
        users: &UserAuthorizationService,
        server: &Server,
        mapped_username: &str,
        password: &Password,
        user_id: &str,
        create_if_missing: bool,
    ) -> ServerSyncResult {
        let outcome = self
            .ensure_account_for_server(server, mapped_username, password, create_if_missing)
            .await;
        let outcome = match outcome {
            Ok((status, is_backend_admin)) => {
                match users
                    .add_server_mapping(user_id, server, mapped_username, password)
                    .await
                {
                    Ok(mapping_id) => {
                        if is_backend_admin {
                            let _ = users.set_mapping_backend_admin(mapping_id, true).await;
                        }
                        Ok(status)
                    }
                    Err(error) => Err(failed(format!("Failed to save local mapping: {error}"))),
                }
            }
            Err(err) => Err(err),
        };
        ServerSyncResult::new(server.clone(), mapped_username, outcome)
    }

    pub(crate) async fn delete_user_from_all_servers(
        &self,
        username: &str,
    ) -> Vec<ServerSyncResult> {
        let mut results = Vec::new();
        for server in self.all_servers().await {
            let outcome = self.delete_account(&server, username).await;
            results.push(ServerSyncResult::new(server, username, outcome));
        }
        results
    }

    async fn all_servers(&self) -> Vec<Server> {
        self.servers.list_servers().await.unwrap_or_else(|error| {
            error!("Failed to list servers for a federated user: {error}");
            Vec::new()
        })
    }

    async fn ensure_account_for_server(
        &self,
        server: &Server,
        username: &str,
        password: &Password,
        create_if_missing: bool,
    ) -> Result<(SyncStatus, bool), (SyncStatus, String)> {
        if !create_if_missing {
            let login =
                TemporaryLogin::open(&self.transport, server, "validation", username, password)
                    .await
                    .map_err(|error| {
                        failed(format!(
                            "Credential validation failed for '{username}': {error}"
                        ))
                    })?;
            let is_admin = login.is_administrator();
            login.close().await;
            let is_server_admin = self
                .servers
                .get_server_admin(server.id)
                .await
                .ok()
                .flatten()
                .is_some_and(|a| username.trim().eq_ignore_ascii_case(a.username.trim()));
            return Ok((SyncStatus::AlreadyExists, is_admin || is_server_admin));
        }

        let (admin, remote) = self.find_account(server, username).await?;
        let outcome = if let Some(remote) = remote {
            let transport = &self.transport;
            match TemporaryLogin::open(transport, server, "validation", username, password).await {
                Ok(login) => {
                    let is_admin = login.is_administrator();
                    login.close().await;
                    Ok((
                        SyncStatus::AlreadyExists,
                        is_admin || remote.is_administrator || remote.is_server_admin,
                    ))
                }
                Err(_) => Err((
                    SyncStatus::ExistsWithDifferentPassword,
                    "User exists with different password".into(),
                )),
            }
        } else {
            let password = Some(password.as_str()).filter(|password| !password.is_empty());
            match admin.client.create_user(username, password).await {
                Ok(_) => Ok((SyncStatus::Created, false)),
                Err(error) => Err(failed(format!("Sync failed: {error}"))),
            }
        };
        admin.close().await;
        outcome
    }

    async fn delete_account(&self, server: &Server, username: &str) -> Outcome {
        let (admin, remote) = self.find_account(server, username).await?;
        let outcome = match remote {
            None => Ok(SyncStatus::NotFound),
            Some(remote) if remote.is_administrator || remote.is_server_admin => Err((
                SyncStatus::Skipped,
                "Protected backend administrator accounts cannot be deleted via Jellyswarrm".into(),
            )),
            Some(remote) => match admin.client.delete_user(&remote.id).await {
                Ok(()) => Ok(SyncStatus::Deleted),
                Err(error) => Err(failed(format!("Delete failed: {error}"))),
            },
        };
        admin.close().await;
        outcome
    }

    /// The administrator's login and the ID/role of the account with this name, in
    /// any case. A missing account is not the same as a failed lookup.
    async fn find_account(
        &self,
        server: &Server,
        username: &str,
    ) -> Result<(TemporaryLogin, Option<RemoteUserInfo>), (SyncStatus, String)> {
        let admin = self.open(server, "federation").await;
        let admin = admin.map_err(|error| match error {
            AdminLoginError::NotConfigured => (SyncStatus::Skipped, error.to_string()),
            error => failed(error.to_string()),
        })?;
        let server_admin_name = self
            .servers
            .get_server_admin(server.id)
            .await
            .ok()
            .flatten()
            .map(|a| a.username);
        match admin.client.get_users().await {
            Ok(users) => {
                let mut users = users.into_iter();
                let account = users
                    .find(|user| user.name.eq_ignore_ascii_case(username))
                    .map(|user| RemoteUserInfo {
                        id: user.id,
                        is_administrator: user.policy.is_some_and(|p| p.is_administrator),
                        is_server_admin: server_admin_name.as_deref().is_some_and(|admin_name| {
                            username.trim().eq_ignore_ascii_case(admin_name.trim())
                        }),
                    });
                Ok((admin, account))
            }
            Err(error) => {
                admin.close().await;
                Err(failed(format!("Failed to list users: {error}")))
            }
        }
    }
}

struct RemoteUserInfo {
    id: String,
    is_administrator: bool,
    is_server_admin: bool,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use wiremock::{
        matchers::{body_partial_json, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use crate::{
        config::{AppConfig, MediaStreamingMode},
        persistence::MIGRATOR,
        servers::ServerStorageService,
    };

    use super::*;

    #[tokio::test]
    async fn federation_maps_only_created_or_verified_users_and_deletes_by_remote_id() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let storage = Arc::new(ServerStorageService::new(pool.clone()));
        let users = UserAuthorizationService::new(pool);
        let key = AppConfig::default().session_key;
        let backend = MockServer::start().await;
        let server = storage
            .add_server("media", &backend.uri(), 1, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let password = AdminLogins::key(&key).encrypt(&"secret".into()).unwrap();
        storage
            .add_server_admin(server, "admin", &password)
            .await
            .unwrap();
        let admins = AdminLogins::new(storage, &key, reqwest::Client::new());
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
            let results = admins
                .sync_user_to_all_servers(&users, name, &password, &user.id)
                .await;
            assert_eq!(results[0].status, expected);
            assert_eq!(
                users
                    .get_server_mapping(&user.id, server)
                    .await
                    .unwrap()
                    .is_some(),
                mapped
            );
        }
        assert_eq!(
            admins.delete_user_from_all_servers("existing").await[0].status,
            SyncStatus::Deleted
        );
        assert_eq!(
            admins.delete_user_from_all_servers("absent").await[0].status,
            SyncStatus::NotFound
        );
    }

    #[tokio::test]
    async fn federated_delete_refuses_to_delete_backend_administrator() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let storage = Arc::new(ServerStorageService::new(pool));
        let backend = MockServer::start().await;
        let server = storage
            .add_server("media", &backend.uri(), 1, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let session_key = [7u8; 64];
        let password = AdminLogins::key(&session_key)
            .encrypt(&"secret".into())
            .unwrap();
        storage
            .add_server_admin(server, "admin", &password)
            .await
            .unwrap();
        let admins = AdminLogins::new(storage, &session_key, reqwest::Client::new());

        Mock::given(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "AccessToken":"token", "User":{"Name":"admin","Id":"adm"}
            })))
            .mount(&backend)
            .await;
        Mock::given(method("GET"))
            .and(path("/Users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"Name":"ajprox","Id":"creator-id","Policy":{"IsAdministrator":true}},
                {"Name":"regular","Id":"reg-id","Policy":{"IsAdministrator":false}}
            ])))
            .mount(&backend)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/Users/creator-id"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&backend)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/Users/reg-id"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&backend)
            .await;

        let admin_res = admins.delete_user_from_all_servers("ajprox").await;
        assert_eq!(admin_res[0].status, SyncStatus::Skipped);
        let reg_res = admins.delete_user_from_all_servers("regular").await;
        assert_eq!(reg_res[0].status, SyncStatus::Deleted);
        backend.verify().await;
    }
}
