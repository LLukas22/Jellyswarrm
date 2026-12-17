//! Request-independent library discovery. Complete administrator inventories may
//! replace stored inventories; mapped-user sightings are additive, never pruning.
use crate::{
    application::library_views::{discovered, LibraryViews, ViewError, WINDOW},
    domain::ids::ServerId,
    persistence::epochs,
    servers::storage::ServerAdmin,
};
use futures_util::{stream, StreamExt};
use std::{sync::Arc, time::Instant};
use tokio::sync::Mutex;

#[derive(PartialEq, Eq)]
struct DiscoveryKey {
    url: String,
    revision: u64,
    admin: Option<(i64, chrono::DateTime<chrono::Utc>)>,
    mappings: Option<epochs::Stamp>,
}
type LastDiscovery = Arc<Mutex<Option<(DiscoveryKey, Instant)>>>;
pub(crate) mod statistics;

use crate::{
    auth::{service::LocalUser, UserAuthorizationService},
    domain::security::{decrypt_password, HashedPassword},
    libraries::VirtualLibraryService,
    servers::{Server, ServerStorageService},
};

#[derive(Debug)]
pub(crate) enum DiscoveryStage {
    Servers,
    Users,
    AdminCredentials,
    Mapping,
    Authentication,
    Inventory,
    Persistence,
}

#[derive(Debug)]
pub(crate) struct DiscoveryIssue {
    pub(crate) server: Option<String>,
    pub(crate) user: Option<String>,
    pub(crate) stage: DiscoveryStage,
}

#[derive(Clone)]
pub(crate) struct LibraryAdministration {
    servers: Arc<ServerStorageService>,
    users: Arc<UserAuthorizationService>,
    libraries: Arc<VirtualLibraryService>,
    views: LibraryViews,
    admin_key: HashedPassword,
    transport: reqwest::Client,
    statistics_scan: statistics::progress::ScanProgress,
    checks: moka::sync::Cache<ServerId, LastDiscovery>,
}

impl LibraryAdministration {
    pub(crate) fn new(
        servers: Arc<ServerStorageService>,
        users: Arc<UserAuthorizationService>,
        libraries: Arc<VirtualLibraryService>,
        views: LibraryViews,
        admin_key: HashedPassword,
        transport: reqwest::Client,
    ) -> Self {
        Self {
            servers,
            users,
            libraries,
            views,
            admin_key,
            transport,
            statistics_scan: Default::default(),
            checks: moka::sync::Cache::new(1024),
        }
    }

    pub(crate) async fn refresh(&self) -> Vec<DiscoveryIssue> {
        self.discover(true).await
    }

    pub(crate) async fn refresh_if_due(&self) -> Vec<DiscoveryIssue> {
        self.discover(false).await
    }

    async fn discover(&self, force: bool) -> Vec<DiscoveryIssue> {
        let servers = match self.servers.list_servers().await {
            Ok(servers) => servers,
            Err(error) => {
                tracing::error!(%error,"Could not list servers for library discovery");
                return vec![DiscoveryIssue {
                    server: None,
                    user: None,
                    stage: DiscoveryStage::Servers,
                }];
            }
        };
        stream::iter(servers)
            .map(|server| async move {
                let mut issues = Vec::new();
                if let Err(stage) = self.refresh_server(&server, force, &mut issues).await {
                    issue(&mut issues, &server, None, stage);
                }
                issues
            })
            .buffered(4)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    async fn refresh_server(
        &self,
        server: &Server,
        force: bool,
        issues: &mut Vec<DiscoveryIssue>,
    ) -> Result<(), DiscoveryStage> {
        // Serialize writes per backend. A slow inventory may never overwrite a
        // newer explicit refresh, and concurrent page opens share its result.
        let slot = self.checks.get_with(server.id, Default::default);
        let mut last = slot.lock().await;
        let admin = self
            .servers
            .get_server_admin(server.id)
            .await
            .map_err(|_| DiscoveryStage::AdminCredentials)?;
        let key = DiscoveryKey {
            url: server.url.as_str().to_owned(),
            revision: self.views.revision(server.id),
            admin: admin.as_ref().map(|a| (a.id, a.updated_at)),
            mappings: admin.is_none().then(|| epochs::stamp(&[&epochs::AUTH])),
        };
        if !force
            && self.views.caching_enabled()
            && last
                .as_ref()
                .is_some_and(|(previous, at)| *previous == key && at.elapsed() < WINDOW)
        {
            return Ok(());
        }
        *last = None;
        if let Some(admin) = admin {
            self.discover_admin(server, admin).await?;
        } else {
            let users = self
                .users
                .mapped_users(server.id)
                .await
                .map_err(|_| DiscoveryStage::Users)?;
            self.discover_mapped(server, &users, force, issues).await;
        }
        if issues.is_empty() {
            *last = Some((key, Instant::now()));
        }
        Ok(())
    }

    async fn discover_admin(
        &self,
        server: &Server,
        admin: ServerAdmin,
    ) -> Result<(), DiscoveryStage> {
        let password = decrypt_password(&admin.password, &self.admin_key)
            .map_err(|_| DiscoveryStage::AdminCredentials)?;
        let client = jellyfin_api::JellyfinClient::new_with_client(
            server.url.as_str(),
            crate::config::CLIENT_INFO.clone(),
            self.transport.clone(),
        )
        .map_err(|_| DiscoveryStage::Authentication)?;
        client
            .authenticate_by_name(&admin.username, password.as_str())
            .await
            .map_err(|_| DiscoveryStage::Authentication)?;
        let folders = client.get_media_folders(None).await;
        let _ = client.logout().await;
        let libraries = folders
            .map_err(|_| DiscoveryStage::Inventory)?
            .into_iter()
            .filter_map(|folder| discovered(server.id, folder))
            .collect::<Vec<_>>();
        self.libraries
            .replace_discovered_libraries(server.id, &libraries)
            .await
            .map_err(|_| DiscoveryStage::Persistence)
    }

    async fn discover_mapped(
        &self,
        server: &Server,
        users: &[LocalUser],
        force: bool,
        issues: &mut Vec<DiscoveryIssue>,
    ) {
        for user in users {
            if let Err(error) = self
                .views
                .refresh_mapped_inventory(&user.id, server, force)
                .await
            {
                issue(
                    issues,
                    server,
                    Some(user),
                    match error {
                        ViewError::Storage => DiscoveryStage::Mapping,
                        ViewError::Access => DiscoveryStage::Authentication,
                        ViewError::Upstream => DiscoveryStage::Inventory,
                    },
                );
            }
        }
    }
}

fn issue(
    issues: &mut Vec<DiscoveryIssue>,
    server: &Server,
    user: Option<&LocalUser>,
    stage: DiscoveryStage,
) {
    issues.push(DiscoveryIssue {
        server: Some(server.name.clone()),
        user: user.map(|user| user.original_username.clone()),
        stage,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libraries::service::DiscoveredLibrary;
    use crate::{
        config::MediaStreamingMode,
        domain::security::{encrypt_password, Password},
        media::MediaStorageService,
        persistence::MIGRATOR,
    };
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn additive_or_failed_discovery_preserves_inventory_but_complete_admin_inventory_can_prune(
    ) {
        let upstream = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let registry = ServerStorageService::new(pool.clone());
        let media = MediaStorageService::new(pool.clone());
        let libraries = VirtualLibraryService::new(pool.clone(), registry.clone(), media);
        let users = UserAuthorizationService::new(pool);
        let id = registry
            .add_server("Backend", &upstream.uri(), 100, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        libraries
            .track_discovered_libraries(&[DiscoveredLibrary {
                server_id: id,
                original_library_id: "existing".into(),
                name: "Movies".into(),
                collection_type: "movies".into(),
            }])
            .await
            .unwrap();
        let password = Password::from("admin-key");
        let key: HashedPassword = (&password).into();
        // The services share the same SQLite pool, so clones see the same data.
        let users = Arc::new(users);
        let operation = LibraryAdministration::new(
            Arc::new(registry.clone()),
            users.clone(),
            Arc::new(libraries.clone()),
            LibraryViews::new(
                Arc::default(),
                Arc::new(libraries.clone()),
                users.clone(),
                crate::auth::mapping_authentication::MappingAuthenticator::new(
                    users.clone(),
                    reqwest::Client::new(),
                    password,
                ),
            ),
            key.clone(),
            reqwest::Client::new(),
        );
        assert!(operation.refresh().await.is_empty());
        assert_eq!(
            libraries.list_discovered_libraries().await.unwrap().len(),
            1
        );
        registry
            .add_server_admin(
                id,
                "admin",
                &encrypt_password(&"password".into(), &key).unwrap(),
            )
            .await
            .unwrap();
        Mock::given(method("POST")).and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"AccessToken":"admin-token", "User":{"Id":"admin", "Name":"Admin"}})))
            .mount(&upstream).await;
        // Unmatched inventory fetch fails: not evidence for deleting old rows.
        let problems = operation.refresh().await;
        assert!(problems
            .iter()
            .any(|problem| matches!(problem.stage, DiscoveryStage::Inventory)));
        assert_eq!(
            libraries.list_discovered_libraries().await.unwrap().len(),
            1
        );
        Mock::given(method("GET"))
            .and(path("/Library/MediaFolders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"Items":[]})))
            .mount(&upstream)
            .await;
        assert!(operation.refresh().await.is_empty());
        let reads = upstream.received_requests().await.unwrap().len();
        assert!(operation.refresh_if_due().await.is_empty());
        assert_eq!(upstream.received_requests().await.unwrap().len(), reads);
        assert!(operation.refresh().await.is_empty());
        assert!(upstream.received_requests().await.unwrap().len() > reads);
        assert!(libraries
            .list_discovered_libraries()
            .await
            .unwrap()
            .is_empty());
    }
}
