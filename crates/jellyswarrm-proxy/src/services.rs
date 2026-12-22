//! The proxy's long-lived services, one handle for each. Built once at startup
//! and passed to every handler as `State<Services>`.
use std::{sync::Arc, time::Duration};

use sqlx::SqlitePool;
use tokio::sync::RwLock;

use crate::{
    auth::{
        mapping_authentication::MappingAuthenticator, quick_connect::QuickConnectStorage,
        UserAuthorizationService,
    },
    bandwidth::BandwidthService,
    client_sessions::{connections::ConnectionHub, ClientSessionService},
    config::{AppConfig, SettingsView, StartupConfig},
    index::snapshots::CatalogSnapshots,
    indexer::Indexer,
    libraries::VirtualLibraryService,
    media::{version_preference::VersionHints, MediaStorageService},
    playback::PlaybackRegistry,
    servers::ServerStorageService,
    statistics::StatisticsService,
    syncplay::SyncPlayService,
    translation::Translator,
};

/// Cheap to clone: axum does so for every request. Tasks that outlive one keep
/// their own clone. Derefs to [`ServiceHandles`] for the fields.
#[derive(Clone)]
pub(crate) struct Services(Arc<ServiceHandles>);

impl std::ops::Deref for Services {
    type Target = ServiceHandles;
    fn deref(&self) -> &ServiceHandles {
        &self.0
    }
}

/// Tests replace single services on their own copy.
#[cfg(test)]
impl std::ops::DerefMut for Services {
    fn deref_mut(&mut self) -> &mut ServiceHandles {
        Arc::make_mut(&mut self.0)
    }
}

#[derive(Clone)]
pub(crate) struct ServiceHandles {
    pub(crate) mapping_authenticator: MappingAuthenticator,
    /// For API calls, which are answered within the configured timeout.
    pub(crate) reqwest_client: reqwest::Client,
    /// Like `streaming_reqwest_client`, but rejects redirects before a second
    /// request is sent.
    pub(crate) hls_client: reqwest::Client,
    /// For media. Responses can take hours and are forwarded byte for byte, so
    /// it has no total timeout and leaves them compressed.
    pub(crate) streaming_reqwest_client: reqwest::Client,
    pub(crate) user_authorization: Arc<UserAuthorizationService>,
    pub(crate) server_storage: Arc<ServerStorageService>,
    pub(crate) media_storage: Arc<MediaStorageService>,
    pub(crate) virtual_library_service: Arc<VirtualLibraryService>,
    pub(crate) statistics: Arc<StatisticsService>,
    pub(crate) bandwidth: Arc<BandwidthService>,
    pub(crate) playback_registry: Arc<PlaybackRegistry>,
    pub(crate) config: SettingsView,
    pub(crate) translation: Arc<Translator>,
    pub(crate) client_sessions: Arc<ClientSessionService>,
    pub(crate) syncplay: Arc<SyncPlayService>,
    pub(crate) quick_connect: QuickConnectStorage,
    /// Reads the backends' libraries in the background.
    pub(crate) indexer: Arc<Indexer>,
    /// Each viewer's listings.
    pub(crate) catalog_snapshots: Arc<CatalogSnapshots>,
    /// Default version per merged item for playback that names none.
    pub(crate) version_hints: Arc<VersionHints>,
}

impl Services {
    pub(crate) fn new(
        pool: SqlitePool,
        config: Arc<RwLock<AppConfig>>,
        startup: &StartupConfig,
        users: UserAuthorizationService,
        catalog_snapshots: CatalogSnapshots,
    ) -> reqwest::Result<Self> {
        let timeout = Duration::from_secs(startup.timeout);
        let http = || {
            let agent = concat!("Jellyswarrm API Client/", env!("CARGO_PKG_VERSION"));
            reqwest::Client::builder().user_agent(agent)
        };
        let streaming = || {
            http()
                .connect_timeout(timeout)
                .tcp_nodelay(true)
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
        };
        let reqwest_client = http().timeout(timeout).build()?;
        let no_redirects = reqwest::redirect::Policy::none();

        let config = SettingsView::new(config);
        let user_authorization = Arc::new(users);
        let server_storage = ServerStorageService::new(pool.clone());
        let media_storage = MediaStorageService::new(pool.clone());
        let virtual_library_service = Arc::new(VirtualLibraryService::new(
            pool.clone(),
            server_storage.clone(),
            media_storage.clone(),
        ));
        let media_storage = Arc::new(media_storage);
        let playback_registry = Arc::new(PlaybackRegistry::new());
        let connections = ConnectionHub::default();
        Ok(Self(Arc::new(ServiceHandles {
            mapping_authenticator: MappingAuthenticator::new(
                user_authorization.clone(),
                reqwest_client.clone(),
            ),
            hls_client: streaming().redirect(no_redirects).build()?,
            streaming_reqwest_client: streaming().build()?,
            reqwest_client,
            translation: Arc::new(Translator {
                media: media_storage.clone(),
                libraries: virtual_library_service.clone(),
                users: user_authorization.clone(),
                playback: playback_registry.clone(),
                config: config.clone(),
                url_prefix: startup.url_prefix.as_ref().map(ToString::to_string),
            }),
            user_authorization,
            server_storage: Arc::new(server_storage),
            media_storage,
            virtual_library_service,
            statistics: Arc::new(StatisticsService::new(pool.clone())),
            bandwidth: Arc::new(BandwidthService::new(pool)),
            playback_registry,
            config,
            syncplay: Arc::new(SyncPlayService::with_connections(connections.clone())),
            client_sessions: Arc::new(ClientSessionService::new(connections)),
            quick_connect: QuickConnectStorage::new(),
            indexer: Arc::new(Indexer::new(
                catalog_snapshots.store.clone(),
                catalog_snapshots.settings,
            )),
            catalog_snapshots: Arc::new(catalog_snapshots),
            version_hints: Arc::new(VersionHints::new()),
        })))
    }

    pub(crate) fn url_prefix(&self) -> Option<&str> {
        self.translation.url_prefix.as_deref()
    }

    pub(crate) fn remove_prefix<'a>(&self, path: &'a str) -> &'a str {
        crate::protocol::url::strip_url_prefix(path, self.url_prefix())
    }

    pub(crate) async fn deduplicate_media_enabled(&self) -> bool {
        self.config.read().await.deduplicate_media
    }

    pub(crate) async fn prefer_best_version_enabled(&self) -> bool {
        self.config.read().await.prefer_best_version
    }

    pub(crate) async fn merge_libraries_enabled(&self) -> bool {
        self.config.read().await.merge_libraries
    }
}
