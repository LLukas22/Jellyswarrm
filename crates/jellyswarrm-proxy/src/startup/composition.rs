//! Construct services and both routers' state from loaded configuration.
use crate::{
    application::{
        self,
        client_sessions::{access::MediaAccess, SessionOperations},
        media_services::MediaServices,
        syncplay::SyncPlayOperations,
    },
    auth::{
        mapping_authentication::MappingAuthenticator, quick_connect::QuickConnectStorage,
        UserAuthorizationService,
    },
    bandwidth::BandwidthService,
    client_sessions,
    config::{
        service::ConfigurationService, AdminCredentials, AppConfig, Paths, SettingsView,
        StartupConfig,
    },
    http::{assets::JELLYFIN_UI_VERSION, state::AppState},
    libraries::VirtualLibraryService,
    media::MediaStorageService,
    playback::PlaybackRegistry,
    servers::ServerStorageService,
    statistics::StatisticsService,
    syncplay::SyncPlayService,
    translation::{
        request_processor::RequestProcessor, response_processor::ResponseProcessor,
        url_processor::UrlProcessor, ProxyProcessors,
    },
    ui::state::ManagementState,
};
use std::sync::Arc;

pub(super) struct HttpClients {
    pub(super) api: reqwest::Client,
    pub(super) hls: reqwest::Client,
    pub(super) streaming: reqwest::Client,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn adapter_state(
    clients: HttpClients,
    config: AppConfig,
    paths: Paths,
    user_authorization: Arc<UserAuthorizationService>,
    server_storage: Arc<ServerStorageService>,
    media_storage: Arc<MediaStorageService>,
    virtual_library_service: Arc<VirtualLibraryService>,
    statistics: Arc<StatisticsService>,
    bandwidth: Arc<BandwidthService>,
) -> (AppState, ManagementState) {
    let credentials = config.admin_credentials();
    let startup = config.startup_config();
    let catalog_disk = paths.data.join("cache").join("catalog");
    let config = Arc::new(tokio::sync::RwLock::new(config));
    let settings = SettingsView::new(config.clone());
    let configuration = ConfigurationService::new(config, paths);
    let playback_registry = Arc::new(PlaybackRegistry::new());
    let urls = UrlProcessor::new(
        media_storage.clone(),
        virtual_library_service.clone(),
        playback_registry.clone(),
        user_authorization.clone(),
        settings.clone(),
    );
    let translation = Arc::new(ProxyProcessors {
        request_processor: RequestProcessor::new(media_storage.clone(), user_authorization.clone()),
        response_processor: ResponseProcessor::new(
            media_storage.clone(),
            user_authorization.clone(),
        ),
        url_processor: urls,
    });
    let selection = application::request::selection::UrlSelection::new(
        media_storage.clone(),
        server_storage.clone(),
        virtual_library_service.clone(),
    );
    let connections = client_sessions::connections::ConnectionHub::default();
    let client_sessions = Arc::new(client_sessions::ClientSessionService::new(
        connections.clone(),
    ));
    let syncplay = Arc::new(SyncPlayService::with_connections(connections));
    let catalog_snapshots = Arc::new(
        application::catalog::snapshots::CatalogSnapshots::new(startup.catalog_cache)
            .with_change_tracking()
            .with_disk(catalog_disk),
    );
    let mapping_authenticator = MappingAuthenticator::new(
        user_authorization.clone(),
        clients.api.clone(),
        credentials.password(),
    );
    let media: MediaServices = application::media_services::MediaServiceHandles {
        mapping_authenticator,
        reqwest_client: clients.api,
        hls_client: clients.hls,
        streaming_reqwest_client: clients.streaming,
        user_authorization,
        server_storage,
        media_storage,
        virtual_library_service,
        statistics,
        bandwidth,
        playback_registry,
        config: settings,
        url_selection: selection,
        translation,
        client_sessions,
        catalog_snapshots,
        version_hints: Arc::new(crate::media::version_preference::VersionHints::new()),
        url_prefix: startup.url_prefix.as_ref().map(ToString::to_string),
    }
    .into();
    adapter_states(media, syncplay, configuration, credentials, &startup)
}

/// The state of both routers over one set of media services. HTTP fixtures use
/// this too, so tests exercise the production wiring.
pub(crate) fn adapter_states(
    media: MediaServices,
    syncplay: Arc<SyncPlayService>,
    configuration: ConfigurationService,
    credentials: AdminCredentials,
    startup: &StartupConfig,
) -> (AppState, ManagementState) {
    let media_access = MediaAccess::new(
        media.user_authorization.clone(),
        media.media_storage.clone(),
        media.url_selection.clone(),
    );
    let sessions = SessionOperations::new(
        media.user_authorization.clone(),
        media.client_sessions.clone(),
        syncplay.clone(),
        media.config.clone(),
        media_access.clone(),
        media.mapping_authenticator.clone(),
    );
    let authentication = application::accounts::AuthenticationService {
        user_authorization: media.user_authorization.clone(),
        server_storage: media.server_storage.clone(),
        settings: media.config.clone(),
        client_sessions: media.client_sessions.clone(),
        mapping_authenticator: media.mapping_authenticator.clone(),
    };
    let management = ManagementState::new(
        &media,
        sessions.clone(),
        configuration,
        credentials,
        startup,
        JELLYFIN_UI_VERSION.clone(),
    );
    let app = AppState::new(
        media,
        sessions,
        SyncPlayOperations::new(syncplay, media_access),
        authentication,
        QuickConnectStorage::new(),
    );
    (app, management)
}
