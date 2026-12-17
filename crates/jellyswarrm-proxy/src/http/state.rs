//! Service handles for the HTTP and UI handlers, built at startup.
use crate::{
    application::{
        accounts::AuthenticationService,
        admin::{
            libraries::LibraryAdministration,
            servers::{ServerAdministration, ServerCredentials},
            statistics::StatisticsAdministration,
            users::UserAdministration,
        },
        bandwidth::ConnectionSpeeds,
        client_sessions::SessionOperations,
        media_services::MediaServices,
        syncplay::SyncPlayOperations,
    },
    auth::{
        federation::FederatedUserService, mapping_authentication::MappingAuthenticator,
        quick_connect::QuickConnectStorage, UserAuthorizationService,
    },
    config::{service::ConfigurationService, AdminCredentials, SettingsView},
    libraries::VirtualLibraryService,
    servers::ServerStorageService,
    statistics::StatisticsService,
};
use axum::extract::FromRef;
use std::sync::Arc;

/// Cheap to clone: axum clones the state of the matched route for every request.
#[derive(Clone)]
pub(crate) struct AppState(Arc<AppStateParts>);

struct AppStateParts {
    media: MediaServices,
    sessions: SessionOperations,
    syncplay: SyncPlayOperations,
    authentication: AuthenticationService,
    management: ManagementState,
    settings: SettingsState,
    quick_connect: crate::auth::quick_connect::QuickConnectStorage,
    paths: AdapterPaths,
}

impl AppState {
    pub(crate) fn new(
        media: MediaServices,
        sessions: SessionOperations,
        syncplay: SyncPlayOperations,
        authentication: AuthenticationService,
        management: ManagementState,
        settings: SettingsState,
        quick_connect: crate::auth::quick_connect::QuickConnectStorage,
    ) -> Self {
        let paths = management.paths.clone();
        Self(Arc::new(AppStateParts {
            media,
            sessions,
            syncplay,
            authentication,
            management,
            settings,
            quick_connect,
            paths,
        }))
    }
}

macro_rules! state_parts {
    ($($field:ident: $type:ty),* $(,)?) => {
        $(impl FromRef<AppState> for $type {
            fn from_ref(state: &AppState) -> Self {
                state.0.$field.clone()
            }
        })*
    };
}

state_parts! {
    media: MediaServices,
    sessions: SessionOperations,
    syncplay: SyncPlayOperations,
    authentication: AuthenticationService,
    management: ManagementState,
    settings: SettingsState,
    quick_connect: crate::auth::quick_connect::QuickConnectStorage,
    paths: AdapterPaths,
}

impl FromRef<AppState> for reqwest::Client {
    fn from_ref(state: &AppState) -> Self {
        state.0.media.reqwest_client.clone()
    }
}
impl FromRef<AppState> for std::sync::Arc<crate::auth::UserAuthorizationService> {
    fn from_ref(state: &AppState) -> Self {
        state.0.media.user_authorization.clone()
    }
}
impl FromRef<AppState> for std::sync::Arc<crate::servers::ServerStorageService> {
    fn from_ref(state: &AppState) -> Self {
        state.0.media.server_storage.clone()
    }
}

/// Immutable adapter paths resolved at startup, not writable configuration.
#[derive(Clone)]
pub(crate) struct AdapterPaths {
    ui_route: String,
    url_prefix: Option<String>,
}
impl AdapterPaths {
    pub(crate) fn new(startup: &crate::config::StartupConfig) -> Self {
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

/// Management handles. Reads use snapshots; persistence uses ConfigurationService.
#[derive(Clone)]
pub(crate) struct SettingsState {
    pub(crate) settings: SettingsView,
    pub(crate) configuration: ConfigurationService,
    pub(crate) paths: AdapterPaths,
}

/// Administration services are built once at startup from the same shared handles.
#[derive(Clone)]
pub(crate) struct ManagementState {
    pub(crate) user_authorization: Arc<UserAuthorizationService>,
    pub(crate) server_storage: Arc<ServerStorageService>,
    pub(crate) virtual_library_service: Arc<VirtualLibraryService>,
    pub(crate) statistics: Arc<StatisticsService>,
    pub(crate) federated_users: Arc<FederatedUserService>,
    pub(crate) quick_connect: QuickConnectStorage,
    pub(crate) credentials: AdminCredentials,
    pub(crate) settings: SettingsView,
    pub(crate) configuration: ConfigurationService,
    pub(crate) paths: AdapterPaths,
    pub(crate) sessions: SessionOperations,
    pub(crate) mapping_authenticator: MappingAuthenticator,
    pub(crate) server_credentials: ServerCredentials,
    pub(crate) server_administration: ServerAdministration,
    pub(crate) library_views: crate::application::library_views::LibraryViews,
    pub(crate) library_administration: LibraryAdministration,
    pub(crate) statistics_administration: StatisticsAdministration,
    pub(crate) user_administration: UserAdministration,
    pub(crate) connection_speeds: ConnectionSpeeds,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adapter_paths_are_startup_snapshots_and_preserve_prefix_semantics() {
        let mut config = crate::config::AppConfig {
            url_prefix: Some("proxy".into()),
            ui_route: "manage".into(),
            ..Default::default()
        };
        let paths = AdapterPaths::new(&config.startup_config());
        config.url_prefix = None;
        config.ui_route = "changed".into();
        assert_eq!(paths.ui_route(), "proxy/manage");
        assert_eq!(paths.url_prefix().as_deref(), Some("proxy"));
        let unprefixed = AdapterPaths::new(&config.startup_config());
        assert_eq!(unprefixed.ui_route(), "changed");
    }
}
