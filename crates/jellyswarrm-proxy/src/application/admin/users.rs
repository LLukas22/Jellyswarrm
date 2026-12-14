//! Query backend Jellyfin user directories using stored server administrator credentials.
use std::{collections::HashMap, sync::Arc};

use crate::{
    auth::{service::MappingAuth, UserAuthorizationService},
    domain::{
        ids::ServerId,
        security::{decrypt_password, HashedPassword},
    },
    servers::{storage::ServerAdmin, Server, ServerStorageService},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredBackendUser {
    pub(crate) server_id: i64,
    pub(crate) server_name: String,
    pub(crate) remote_user_id: String,
    pub(crate) username: String,
    pub(crate) is_administrator: bool,
    pub(crate) linked_local_users: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerUserDiscoveryStatus {
    pub(crate) server_id: i64,
    pub(crate) server_name: String,
    pub(crate) has_admin: bool,
    pub(crate) user_count: usize,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct BackendUserDiscoveryReport {
    pub(crate) users: Vec<DiscoveredBackendUser>,
    pub(crate) server_statuses: Vec<ServerUserDiscoveryStatus>,
}

#[derive(Clone)]
pub(crate) struct UserAdministration {
    servers: Arc<ServerStorageService>,
    users: Arc<UserAuthorizationService>,
    admin_key: HashedPassword,
    transport: reqwest::Client,
}

impl UserAdministration {
    pub(crate) fn new(
        servers: Arc<ServerStorageService>,
        users: Arc<UserAuthorizationService>,
        admin_key: HashedPassword,
        transport: reqwest::Client,
    ) -> Self {
        Self {
            servers,
            users,
            admin_key,
            transport,
        }
    }

    /// Queries every configured backend server with stored admin credentials
    /// and annotates each remote user with any linked local Jellyswarrm users.
    pub(crate) async fn discover_backend_users(&self) -> BackendUserDiscoveryReport {
        let mut report = BackendUserDiscoveryReport::default();

        let servers = match self.servers.list_servers().await {
            Ok(servers) => servers,
            Err(error) => {
                tracing::error!(%error, "Failed to list servers for backend user discovery");
                return report;
            }
        };

        let local_links = self.load_local_links_by_server_user().await;

        for server in servers {
            let admin = match self.servers.get_server_admin(server.id).await {
                Ok(admin) => admin,
                Err(error) => {
                    tracing::error!(%error, server_id = %server.id, "Failed to load server admin credentials");
                    report.server_statuses.push(ServerUserDiscoveryStatus {
                        server_id: server.id.as_i64(),
                        server_name: server.name.clone(),
                        has_admin: false,
                        user_count: 0,
                        error: Some("Could not load admin credentials".to_string()),
                    });
                    continue;
                }
            };

            let Some(admin) = admin else {
                report.server_statuses.push(ServerUserDiscoveryStatus {
                    server_id: server.id.as_i64(),
                    server_name: server.name.clone(),
                    has_admin: false,
                    user_count: 0,
                    error: Some("No server admin configured (configure in Servers)".to_string()),
                });
                continue;
            };

            match self.fetch_server_users(&server, &admin).await {
                Ok(remote_users) => {
                    let count = remote_users.len();
                    for remote in remote_users {
                        let key = (server.id, remote.name.trim().to_ascii_lowercase());
                        let linked_local_users = local_links.get(&key).cloned().unwrap_or_default();
                        let policy = remote.policy.as_ref();
                        report.users.push(DiscoveredBackendUser {
                            server_id: server.id.as_i64(),
                            server_name: server.name.clone(),
                            remote_user_id: remote.id,
                            username: remote.name,
                            is_administrator: policy.is_some_and(|p| p.is_administrator),
                            linked_local_users,
                        });
                    }
                    report.server_statuses.push(ServerUserDiscoveryStatus {
                        server_id: server.id.as_i64(),
                        server_name: server.name,
                        has_admin: true,
                        user_count: count,
                        error: None,
                    });
                }
                Err(message) => {
                    report.server_statuses.push(ServerUserDiscoveryStatus {
                        server_id: server.id.as_i64(),
                        server_name: server.name,
                        has_admin: true,
                        user_count: 0,
                        error: Some(message),
                    });
                }
            }
        }

        report.users.sort_by(|a, b| {
            a.username
                .to_ascii_lowercase()
                .cmp(&b.username.to_ascii_lowercase())
                .then_with(|| a.server_name.cmp(&b.server_name))
        });

        report
    }

    async fn load_local_links_by_server_user(&self) -> HashMap<(ServerId, String), Vec<String>> {
        let mut links: HashMap<(ServerId, String), Vec<String>> = HashMap::new();
        let Ok(local_users) = self.users.list_users().await else {
            return links;
        };
        for local in local_users {
            let Ok(mappings) = self.users.list_server_mappings(&local.id).await else {
                continue;
            };
            for mapping in mappings {
                let mapped_name = match &mapping.auth {
                    MappingAuth::Password { username, .. }
                    | MappingAuth::QuickConnect { username, .. } => {
                        username.trim().to_ascii_lowercase()
                    }
                };
                if mapped_name.is_empty() {
                    continue;
                }
                let entry = links.entry((mapping.server_id, mapped_name)).or_default();
                if !entry.contains(&local.original_username) {
                    entry.push(local.original_username.clone());
                }
            }
        }
        links
    }

    async fn fetch_server_users(
        &self,
        server: &Server,
        admin: &ServerAdmin,
    ) -> Result<Vec<jellyfin_api::models::User>, String> {
        let password = decrypt_password(&admin.password, &self.admin_key)
            .map_err(|_| "Could not decrypt server admin credentials".to_string())?;
        let client = jellyfin_api::JellyfinClient::new_with_client(
            server.url.as_str(),
            crate::config::CLIENT_INFO.clone(),
            self.transport.clone(),
        )
        .map_err(|e| format!("Invalid server client: {e}"))?;

        client
            .authenticate_by_name(&admin.username, password.as_str())
            .await
            .map_err(|e| format!("Admin authentication failed: {e}"))?;

        let users = client
            .get_users()
            .await
            .map_err(|e| format!("Failed to fetch users: {e}"));

        let _ = client.logout().await;
        users
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::MediaStreamingMode,
        domain::security::{encrypt_password, Password},
        persistence::MIGRATOR,
    };
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn discovers_users_across_servers_and_matches_different_local_usernames() {
        let upstream_a = MockServer::start().await;
        let upstream_b = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();

        let servers = Arc::new(ServerStorageService::new(pool.clone()));
        let users = Arc::new(UserAuthorizationService::new(pool));
        let admin_key = HashedPassword::from(&Password::from("proxy-admin"));

        let s1_id = servers
            .add_server(
                "CasaVault",
                &upstream_a.uri(),
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let s2_id = servers
            .add_server(
                "Apollo",
                &upstream_b.uri(),
                50,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let _s3_id = servers
            .add_server(
                "NoAdmin",
                "http://127.0.0.1:9999",
                10,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();

        servers
            .add_server_admin(
                s1_id,
                "admin",
                &encrypt_password(&"secret1".into(), &admin_key).unwrap(),
            )
            .await
            .unwrap();
        servers
            .add_server_admin(
                s2_id,
                "admin",
                &encrypt_password(&"secret2".into(), &admin_key).unwrap(),
            )
            .await
            .unwrap();

        let s1 = servers.get_server_by_id(s1_id).await.unwrap().unwrap();
        let s2 = servers.get_server_by_id(s2_id).await.unwrap().unwrap();

        let dave = users.create_user("David", &"pw".into()).await.unwrap();
        users
            .add_server_mapping(&dave.id, &s1, "dave", &"p1".into(), Some(&admin_key))
            .await
            .unwrap();
        users
            .add_server_mapping(&dave.id, &s2, "Dav", &"p2".into(), Some(&admin_key))
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok-a",
                "User": {"Id": "adm-a", "Name": "admin"}
            })))
            .mount(&upstream_a)
            .await;
        Mock::given(method("GET"))
            .and(path("/Users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"Id": "u1", "Name": "dave", "Policy": {"IsAdministrator": false, "IsDisabled": false}},
                {"Id": "u2", "Name": "alice", "Policy": {"IsAdministrator": true, "IsDisabled": false}}
            ])))
            .mount(&upstream_a)
            .await;

        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok-b",
                "User": {"Id": "adm-b", "Name": "admin"}
            })))
            .mount(&upstream_b)
            .await;
        Mock::given(method("GET"))
            .and(path("/Users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"Id": "u3", "Name": "Dav", "Policy": {"IsAdministrator": false, "IsDisabled": false}}
            ])))
            .mount(&upstream_b)
            .await;

        let admin = UserAdministration::new(servers, users, admin_key, reqwest::Client::new());
        let report = admin.discover_backend_users().await;

        assert_eq!(report.server_statuses.len(), 3);
        assert_eq!(report.users.len(), 3);
        let dave_a = report
            .users
            .iter()
            .find(|u| u.server_name == "CasaVault" && u.username == "dave")
            .unwrap();
        assert_eq!(dave_a.linked_local_users, vec!["David".to_string()]);
        let dave_b = report
            .users
            .iter()
            .find(|u| u.server_name == "Apollo" && u.username == "Dav")
            .unwrap();
        assert_eq!(dave_b.linked_local_users, vec!["David".to_string()]);
        let alice_a = report
            .users
            .iter()
            .find(|u| u.server_name == "CasaVault" && u.username == "alice")
            .unwrap();
        assert!(alice_a.linked_local_users.is_empty());
        assert!(alice_a.is_administrator);
    }
}
