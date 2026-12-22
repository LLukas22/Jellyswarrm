//! Construct services and the handler state from loaded configuration.
use crate::{
    application::{
        self,
        admin::{
            libraries::LibraryAdministration,
            servers::{ServerAdministration, ServerCredentials},
            statistics::StatisticsAdministration,
            users::UserAdministration,
        },
        bandwidth::ConnectionSpeeds,
        client_sessions::{access::MediaAccess, SessionOperations},
        syncplay::SyncPlayOperations,
    },
    auth::{
        federation::FederatedUserService, mapping_authentication::MappingAuthenticator,
        quick_connect::QuickConnectStorage, UserAuthorizationService,
    },
    bandwidth::BandwidthService,
    client_sessions,
    config::{AppConfig, Paths, SettingsView},
    domain::security::MappingEncryptionKey,
    http::state::{AdapterPaths, AppState, ManagementState, SettingsState},
    libraries::VirtualLibraryService,
    media::MediaStorageService,
    playback::PlaybackRegistry,
    servers::ServerStorageService,
    statistics::StatisticsService,
    syncplay::SyncPlayService,
    translation::{
        request_analyzer::RequestAnalyzer, request_processor::RequestProcessor,
        response_processor::ResponseProcessor, url_processor::UrlProcessor, ProxyProcessors,
    },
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
) -> AppState {
    let credentials = config.admin_credentials();
    let server_admin_key = MappingEncryptionKey::for_server_admins(&config.session_key)
        .expect("validated session key");
    let startup = config.startup_config();
    let adapter_paths = AdapterPaths::new(&startup);
    let catalog_cache = startup.catalog_cache;
    let catalog_disk = paths.data.join("cache").join("catalog");
    let url_prefix = adapter_paths.url_prefix();
    let config = Arc::new(tokio::sync::RwLock::new(config));
    let settings = SettingsView::new(config.clone());
    let configuration = crate::config::service::ConfigurationService::new(config, paths);
    let playback_registry = Arc::new(PlaybackRegistry::new());
    let urls = UrlProcessor::new(
        media_storage.clone(),
        virtual_library_service.clone(),
        playback_registry.clone(),
        user_authorization.clone(),
        settings.clone(),
    );
    let translation = Arc::new(ProxyProcessors::new(
        RequestProcessor::new(media_storage.clone(), user_authorization.clone()),
        RequestAnalyzer::new(
            media_storage.clone(),
            server_storage.clone(),
            playback_registry.clone(),
            user_authorization.clone(),
        ),
        ResponseProcessor::new(media_storage.clone(), user_authorization.clone()),
        urls,
    ));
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
    let quick_connect = QuickConnectStorage::new();
    let catalog_snapshots = Arc::new(
        application::catalog::snapshots::CatalogSnapshots::new(catalog_cache)
            .with_change_tracking()
            .with_disk(catalog_disk),
    );
    let media_access = MediaAccess::new(
        user_authorization.clone(),
        media_storage.clone(),
        selection.clone(),
    );
    let mapping_authenticator = MappingAuthenticator::new(
        user_authorization.clone(),
        clients.api.clone(),
        credentials.password(),
    );
    let session_operations = SessionOperations::new(
        user_authorization.clone(),
        client_sessions.clone(),
        syncplay.clone(),
        settings.clone(),
        media_access.clone(),
        mapping_authenticator.clone(),
    );
    let syncplay_operations = SyncPlayOperations::new(syncplay, media_access);
    let authentication = application::accounts::AuthenticationService {
        user_authorization: user_authorization.clone(),
        server_storage: server_storage.clone(),
        settings: settings.clone(),
        client_sessions: client_sessions.clone(),
        mapping_authenticator: mapping_authenticator.clone(),
    };
    let library_views = crate::application::library_views::LibraryViews::new(
        catalog_snapshots.clone(),
        virtual_library_service.clone(),
        user_authorization.clone(),
        mapping_authenticator.clone(),
    );
    let management = ManagementState {
        user_authorization: user_authorization.clone(),
        server_storage: server_storage.clone(),
        virtual_library_service: virtual_library_service.clone(),
        statistics: statistics.clone(),
        federated_users: Arc::new(FederatedUserService::new(
            server_storage.clone(),
            user_authorization.clone(),
            server_admin_key.clone(),
        )),
        quick_connect: quick_connect.clone(),
        settings: settings.clone(),
        configuration: configuration.clone(),
        paths: adapter_paths.clone(),
        sessions: session_operations.clone(),
        server_credentials: ServerCredentials::new(
            server_storage.clone(),
            clients.api.clone(),
            server_admin_key.clone(),
        ),
        server_administration: ServerAdministration::new(
            server_storage.clone(),
            playback_registry.clone(),
            catalog_snapshots.clone(),
        ),
        library_views: library_views.clone(),
        library_administration: LibraryAdministration::new(
            server_storage.clone(),
            user_authorization.clone(),
            virtual_library_service.clone(),
            library_views.clone(),
            server_admin_key.clone(),
            clients.api.clone(),
        ),
        statistics_administration: StatisticsAdministration::new(
            server_storage.clone(),
            user_authorization.clone(),
            library_views,
            statistics.clone(),
            server_admin_key.clone(),
            clients.api.clone(),
            // A statistics page lists every file of its items: allow more time.
            std::time::Duration::from_secs(startup.timeout.saturating_mul(6).clamp(120, 600)),
        ),
        user_administration: UserAdministration::new(
            server_storage.clone(),
            user_authorization.clone(),
            server_admin_key,
            clients.api.clone(),
        ),
        connection_speeds: ConnectionSpeeds::new(
            bandwidth.clone(),
            user_authorization.clone(),
            clients.streaming.clone(),
        ),
        mapping_authenticator: mapping_authenticator.clone(),
        credentials,
    };
    let settings_state = SettingsState {
        settings: settings.clone(),
        configuration,
        paths: adapter_paths,
    };
    let media: application::media_services::MediaServices =
        application::media_services::MediaServiceHandles {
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
            url_prefix,
        }
        .into();
    AppState::new(
        media,
        session_operations,
        syncplay_operations,
        authentication,
        management,
        settings_state,
        quick_connect,
    )
}
