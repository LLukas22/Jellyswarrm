//! Test-only, in-memory media capabilities. Workflow tests need neither a router
//! nor AppState; HTTP fixtures explicitly opt into adapter construction.
use std::sync::Arc;
pub(crate) mod adapters;
pub(crate) mod alloc;
use crate::{
    application::{self, media_services::MediaServices},
    auth::UserAuthorizationService,
    bandwidth::BandwidthService,
    client_sessions::{connections::ConnectionHub, ClientSessionService},
    config::{AppConfig, SettingsView},
    domain::ids::ServerId,
    libraries::VirtualLibraryService,
    media::MediaStorageService,
    playback::{
        LiveStreamBinding, PlaybackRegistry, PreparedLiveStream, RevisionedPlaybackSession,
    },
    servers::ServerStorageService,
    statistics::StatisticsService,
    syncplay::SyncPlayService,
    translation::{
        request_analyzer::RequestAnalyzer, request_processor::RequestProcessor,
        response_processor::ResponseProcessor, url_processor::UrlProcessor, ProxyProcessors,
    },
};

/// Media services plus the writable configuration behind `services.config`.
#[derive(Clone)]
pub(crate) struct MediaFixture {
    pub(crate) services: MediaServices,
    pub(crate) config: Arc<tokio::sync::RwLock<AppConfig>>,
}
impl std::ops::Deref for MediaFixture {
    type Target = MediaServices;
    fn deref(&self) -> &MediaServices {
        &self.services
    }
}
impl MediaFixture {
    pub(crate) fn new(pool: sqlx::SqlitePool, config: AppConfig) -> Self {
        Self::with_authorization(pool.clone(), config, UserAuthorizationService::new(pool))
    }
    pub(crate) fn with_authorization(
        pool: sqlx::SqlitePool,
        config: AppConfig,
        authorization: UserAuthorizationService,
    ) -> Self {
        let server_storage = Arc::new(ServerStorageService::new(pool.clone()));
        let media_storage = Arc::new(MediaStorageService::new(pool.clone()));
        let statistics = Arc::new(StatisticsService::new(pool.clone()));
        let bandwidth = Arc::new(BandwidthService::new(pool.clone()));
        let virtual_library_service = Arc::new(VirtualLibraryService::new(
            pool,
            (*server_storage).clone(),
            (*media_storage).clone(),
        ));
        let user_authorization = Arc::new(authorization);
        let playback_registry = Arc::new(PlaybackRegistry::new());
        let catalog_cache = config.startup_config().catalog_cache;
        let url_prefix = config.url_prefix.as_ref().map(ToString::to_string);
        let mapping_authenticator = crate::auth::mapping_authentication::MappingAuthenticator::new(
            user_authorization.clone(),
            reqwest::Client::new(),
            config.password.clone(),
        );
        let config = Arc::new(tokio::sync::RwLock::new(config));
        let settings = SettingsView::new(config.clone());
        let translation = Arc::new(ProxyProcessors::new(
            RequestProcessor::new(media_storage.clone(), user_authorization.clone()),
            RequestAnalyzer::new(
                media_storage.clone(),
                server_storage.clone(),
                playback_registry.clone(),
                user_authorization.clone(),
            ),
            ResponseProcessor::new(media_storage.clone(), user_authorization.clone()),
            UrlProcessor::new(
                media_storage.clone(),
                virtual_library_service.clone(),
                playback_registry.clone(),
                user_authorization.clone(),
                settings.clone(),
            ),
        ));
        let url_selection = application::request::selection::UrlSelection::new(
            media_storage.clone(),
            server_storage.clone(),
            virtual_library_service.clone(),
        );
        let services = MediaServices::from(application::media_services::MediaServiceHandles {
            mapping_authenticator,
            reqwest_client: reqwest::Client::new(),
            hls_client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .build()
                .unwrap(),
            streaming_reqwest_client: reqwest::Client::new(),
            user_authorization,
            server_storage,
            media_storage,
            virtual_library_service,
            statistics,
            bandwidth,
            playback_registry,
            config: settings,
            url_selection,
            translation,
            client_sessions: Arc::new(ClientSessionService::new(ConnectionHub::default())),
            catalog_snapshots: Arc::new(application::catalog::snapshots::CatalogSnapshots::new(
                catalog_cache,
            )),
            version_hints: Arc::new(crate::media::version_preference::VersionHints::new()),
            url_prefix,
        });
        Self { services, config }
    }
    pub(crate) async fn authentication_service(
        &self,
    ) -> application::accounts::AuthenticationService {
        application::accounts::AuthenticationService {
            user_authorization: self.user_authorization.clone(),
            server_storage: self.server_storage.clone(),
            settings: self.services.config.clone(),
            client_sessions: self.client_sessions.clone(),
            mapping_authenticator: crate::auth::mapping_authentication::MappingAuthenticator::new(
                self.user_authorization.clone(),
                self.reqwest_client.clone(),
                self.config.read().await.password.clone(),
            ),
        }
    }
}

/// Wire-string conveniences for historical fixtures. Production APIs require
/// distinct ID namespaces, especially for session and viewer arguments.
impl PlaybackRegistry {
    pub(crate) async fn register_live_stream(
        &self,
        original: &str,
        viewer: &str,
        server: ServerId,
    ) -> String {
        self.register_live_binding(&original.into(), &viewer.into(), server)
            .await
            .as_str()
            .to_owned()
    }
    pub(crate) async fn prepare_live_stream(
        &self,
        original: &str,
        viewer: &str,
        server: ServerId,
    ) -> Arc<PreparedLiveStream> {
        self.prepare_live_binding(&original.into(), &viewer.into(), server)
            .await
    }
    pub(crate) async fn live_stream(&self, id: &str, viewer: &str) -> Option<LiveStreamBinding> {
        self.live_binding(&id.into(), &viewer.into()).await
    }
    pub(crate) async fn remove_live_stream(&self, id: &str, viewer: &str) {
        self.close_live_binding(&id.into(), &viewer.into()).await;
    }
    pub(crate) async fn resolve_report_session(
        &self,
        id: &str,
        viewer: &str,
    ) -> anyhow::Result<Option<RevisionedPlaybackSession>> {
        self.resolve_report_binding(&id.into(), &viewer.into())
            .await
    }
}
