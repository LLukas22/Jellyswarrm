//! Service handles for the management pages, built once at startup.
use std::{sync::Arc, time::Duration};

use crate::{
    application::{
        admin::{
            libraries::LibraryAdministration,
            servers::{ServerAdministration, ServerCredentials},
            statistics::StatisticsAdministration,
            users::UserAdministration,
        },
        bandwidth::ConnectionSpeeds,
        client_sessions::SessionOperations,
        library_views::LibraryViews,
        media_services::MediaServices,
        server_mappings::ServerMappings,
    },
    auth::{
        federation::FederatedUserService, mapping_authentication::MappingAuthenticator,
        temporary_login::AdminLogins, UserAuthorizationService,
    },
    config::{service::ConfigurationService, AdminCredentials, SettingsView, StartupConfig},
    domain::security::HashedPassword,
    http::assets::JellyfinUiVersion,
    libraries::VirtualLibraryService,
    servers::ServerStorageService,
    statistics::StatisticsService,
};

/// Management paths resolved at startup, not writable configuration.
#[derive(Clone)]
pub(crate) struct ManagementPaths {
    ui_route: String,
    url_prefix: Option<String>,
}

impl ManagementPaths {
    fn new(startup: &StartupConfig) -> Self {
        Self {
            ui_route: startup.ui_route.to_string(),
            url_prefix: startup.url_prefix.as_ref().map(ToString::to_string),
        }
    }
    pub(crate) fn ui_route(&self) -> String {
        match &self.url_prefix {
            Some(prefix) => format!("{prefix}/{}", self.ui_route),
            None => self.ui_route.clone(),
        }
    }
    pub(crate) fn url_prefix(&self) -> Option<String> {
        self.url_prefix.clone()
    }
}

/// Everything the management router needs. Settings reads use snapshots;
/// persistence uses ConfigurationService.
#[derive(Clone)]
pub(crate) struct ManagementState {
    pub(crate) user_authorization: Arc<UserAuthorizationService>,
    pub(crate) server_storage: Arc<ServerStorageService>,
    pub(crate) virtual_library_service: Arc<VirtualLibraryService>,
    pub(crate) statistics: Arc<StatisticsService>,
    pub(crate) federated_users: Arc<FederatedUserService>,
    pub(crate) server_mappings: ServerMappings,
    pub(crate) credentials: AdminCredentials,
    pub(crate) settings: SettingsView,
    pub(crate) configuration: ConfigurationService,
    pub(crate) paths: ManagementPaths,
    pub(crate) jellyfin_ui_version: Option<JellyfinUiVersion>,
    pub(crate) http_client: reqwest::Client,
    pub(crate) sessions: SessionOperations,
    pub(crate) mapping_authenticator: MappingAuthenticator,
    pub(crate) server_credentials: ServerCredentials,
    pub(crate) server_administration: ServerAdministration,
    pub(crate) library_views: LibraryViews,
    pub(crate) library_administration: LibraryAdministration,
    pub(crate) statistics_administration: StatisticsAdministration,
    pub(crate) user_administration: UserAdministration,
    pub(crate) connection_speeds: ConnectionSpeeds,
}

impl ManagementState {
    /// Administration shares the media services' storage, caches and clients.
    pub(crate) fn new(
        media: &MediaServices,
        sessions: SessionOperations,
        configuration: ConfigurationService,
        credentials: AdminCredentials,
        startup: &StartupConfig,
        jellyfin_ui_version: Option<JellyfinUiVersion>,
    ) -> Self {
        let encryption_key: HashedPassword = (&credentials.password()).into();
        let servers = &media.server_storage;
        let users = &media.user_authorization;
        let client = &media.reqwest_client;
        let admins = AdminLogins::new(servers.clone(), encryption_key.clone(), client.clone());
        let library_views = LibraryViews::new(
            media.catalog_snapshots.clone(),
            media.virtual_library_service.clone(),
            users.clone(),
            media.mapping_authenticator.clone(),
        );
        Self {
            user_authorization: users.clone(),
            server_storage: servers.clone(),
            virtual_library_service: media.virtual_library_service.clone(),
            statistics: media.statistics.clone(),
            federated_users: Arc::new(FederatedUserService::new(
                servers.clone(),
                users.clone(),
                admins.clone(),
            )),
            server_mappings: ServerMappings::new(
                servers.clone(),
                users.clone(),
                client.clone(),
                encryption_key.clone(),
            ),
            settings: media.config.clone(),
            configuration,
            paths: ManagementPaths::new(startup),
            jellyfin_ui_version,
            http_client: client.clone(),
            sessions,
            mapping_authenticator: media.mapping_authenticator.clone(),
            server_credentials: ServerCredentials::new(
                servers.clone(),
                client.clone(),
                encryption_key,
            ),
            server_administration: ServerAdministration::new(
                servers.clone(),
                media.playback_registry.clone(),
                media.catalog_snapshots.clone(),
            ),
            library_administration: LibraryAdministration::new(
                servers.clone(),
                users.clone(),
                media.virtual_library_service.clone(),
                library_views.clone(),
                admins.clone(),
            ),
            statistics_administration: StatisticsAdministration::new(
                servers.clone(),
                users.clone(),
                library_views.clone(),
                media.statistics.clone(),
                admins.clone(),
                // A statistics page lists every file of its items: allow more time.
                Duration::from_secs(startup.timeout.saturating_mul(6).clamp(120, 600)),
            ),
            library_views,
            user_administration: UserAdministration::new(servers.clone(), users.clone(), admins),
            connection_speeds: ConnectionSpeeds::new(
                media.bandwidth.clone(),
                users.clone(),
                media.streaming_reqwest_client.clone(),
            ),
            credentials,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn management_paths_are_startup_snapshots_and_preserve_prefix_semantics() {
        let mut config = crate::config::AppConfig {
            url_prefix: Some("proxy".into()),
            ui_route: "manage".into(),
            ..Default::default()
        };
        let paths = ManagementPaths::new(&config.startup_config());
        config.url_prefix = None;
        config.ui_route = "changed".into();
        assert_eq!(paths.ui_route(), "proxy/manage");
        assert_eq!(paths.url_prefix().as_deref(), Some("proxy"));
        let unprefixed = ManagementPaths::new(&config.startup_config());
        assert_eq!(unprefixed.ui_route(), "changed");
    }
}
