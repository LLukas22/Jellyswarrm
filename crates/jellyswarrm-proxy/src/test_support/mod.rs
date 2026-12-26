//! Test-only fixtures: in-memory services, mock backends and requests.
use std::sync::Arc;

use jellyswarrm_media::{MediaAlias, MediaKind, MediaObservation, MediaProvider, ServerId};
use sha2::{Digest, Sha256};

use crate::{
    auth::{
        service::{AuthChange, AuthorizationSession, LocalCredential, LocalUser, MappingAuth},
        UserAuthorizationService,
    },
    config::{AppConfig, MediaStreamingMode},
    domain::security::Password,
    error::ApplicationError,
    index::snapshots::CatalogSnapshots,
    media::storage::MediaCatalogSnapshot,
    playback::{
        LiveStreamBinding, PlaybackRegistry, PreparedLiveStream, RevisionedPlaybackSession,
    },
    protocol::{authorization::Authorization, caller::Device},
    request::{body::BodyClaims, caller::RequestContext, ClientRequest},
    servers::Server,
    services::Services,
};

pub(crate) mod adapters;
pub(crate) mod alloc;
pub(crate) mod catalog;

/// Puts `request::analyze` in front of a test's own routes, as `router.rs` does.
pub(crate) fn analyzed(router: axum::Router, services: &Services) -> axum::Router {
    let analyze = axum::middleware::from_fn_with_state(services.clone(), crate::request::analyze);
    router.layer(analyze)
}

/// An empty in-memory database with the current schema.
pub(crate) async fn memory_pool() -> sqlx::SqlitePool {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::persistence::MIGRATOR.run(&pool).await.unwrap();
    pool
}

/// Someone signed in to the proxy.
pub(crate) fn viewer() -> LocalUser {
    LocalUser {
        id: "viewer".into(),
        login_id: None,
        fixture_token: "proxy-token".into(),
        original_username: "Viewer".into(),
        local_credential: LocalCredential::Passwordless,
    }
}

/// A backend that nothing listens on.
pub(crate) fn server(id: i64) -> Server {
    Server {
        id: ServerId::new(id),
        name: format!("Server {id}"),
        url: crate::servers::url::ServerUrl::parse("http://backend.invalid").unwrap(),
        priority: 100,
        media_streaming_mode: MediaStreamingMode::Redirect,
    }
}

/// The [`viewer`]'s login on `server`.
pub(crate) fn session_on(server: &Server) -> (AuthorizationSession, Server) {
    let session = AuthorizationSession {
        user_id: "viewer".into(),
        device: Device::from_useragent("Test"),
        upstream_device_id: None,
        jellyfin_token: "backend-token".into(),
        original_user_id: "backend-viewer".into(),
    };
    (session, server.clone())
}

/// A request with its body read, as handlers get it.
pub(crate) fn client_request(http: reqwest::Request, context: RequestContext) -> ClientRequest {
    let mut request = ClientRequest::new(http, context);
    request.body = BodyClaims::of(&request.http, &request.route).unwrap();
    request
}

/// Media services plus the writable configuration behind `services.config`.
#[derive(Clone)]
pub(crate) struct MediaFixture {
    pub(crate) services: Services,
    pub(crate) config: Arc<tokio::sync::RwLock<AppConfig>>,
}
impl std::ops::Deref for MediaFixture {
    type Target = Services;
    fn deref(&self) -> &Services {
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
        let startup = config.startup_config();
        let config = Arc::new(tokio::sync::RwLock::new(config));
        let snapshots = CatalogSnapshots::default();
        let services = Services::new(pool, config.clone(), &startup, authorization, snapshots);
        let services = services.unwrap();
        Self { services, config }
    }
    pub(crate) async fn in_memory() -> Self {
        Self::new(memory_pool().await, AppConfig::default())
    }
    pub(crate) async fn add_server(&self, name: &str, url: &str, priority: i32) -> Server {
        let mode = MediaStreamingMode::Redirect;
        let servers = &self.server_storage;
        let id = servers.add_server(name, url, priority, mode).await.unwrap();
        servers.get_server_by_id(id).await.unwrap().unwrap()
    }
    /// The virtual ID of an item on `server`.
    pub(crate) async fn add_item(&self, original: &str, server: &Server) -> String {
        let original = original.into();
        let media = &self.media_storage;
        let mapping = media.get_or_create_media_mapping(&original, server).await;
        mapping.unwrap().virtual_media_id.into_string()
    }
    /// Merge `copies` (virtual IDs) into one movie. Returns its virtual ID.
    pub(crate) async fn merge(&self, copies: &[(&str, &Server)]) -> String {
        let movie = MediaAlias {
            provider: MediaProvider::Tmdb,
            kind: MediaKind::Movie,
            provider_id: "42".into(),
        };
        let snapshots = copies.iter().map(|(id, server)| MediaCatalogSnapshot {
            indexed: None,
            source_key: (*id).into(),
            server_id: server.id,
            complete: true,
            observations: vec![MediaObservation {
                virtual_media_id: (*id).into(),
                kind: MediaKind::Movie,
                aliases: [movie.clone()].into(),
            }],
        });
        let snapshots: Vec<_> = snapshots.collect();
        let media = &self.media_storage;
        let generation = media.begin_media_reconciliation().await.unwrap();
        let groups = media
            .reconcile_media_catalog("configured:library", "viewer", generation, &snapshots, true)
            .await
            .unwrap();
        let id = groups[&copies[0].0.into()].virtual_media_id.as_str();
        id.to_owned()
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
    ) -> Result<Option<RevisionedPlaybackSession>, ApplicationError> {
        self.owned_session(&id.into(), &viewer.into()).await
    }
}

/// Logins without a backend to sign in on.
impl UserAuthorizationService {
    /// A new user who is signed in with `fixture_token`.
    pub(crate) async fn fixture_user(
        &self,
        name: &str,
        password: &Password,
    ) -> Result<LocalUser, sqlx::Error> {
        let mut user = self.create_user(name, password).await?;
        let device = Device {
            client: "Test".into(),
            device: "Device".into(),
            device_id: "fixture".into(),
            version: "1".into(),
        };
        user.login_id = Some(self.fixture_login(&user.id, &device).await?);
        Ok(user)
    }

    /// Sign the user's `fixture_token` in on a server they have a mapping for.
    pub(crate) async fn bind_fixture_login(
        &self,
        user_id: &str,
        server: &Server,
        authorization: &Authorization,
        jellyfin_token: String,
        original_user_id: String,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<i64, sqlx::Error> {
        let _changed = AuthChange;
        let mapping = self.get_server_mapping(user_id, server.id).await?;
        let mapping = mapping.ok_or(sqlx::Error::RowNotFound)?;
        let login_id = self.fixture_login(user_id, &authorization.device()).await?;
        sqlx::query_scalar(
            "INSERT INTO login_sessions(user_id, login_id, mapping_id, server_url, upstream_device_id,
                 jellyfin_token, owned, original_user_id, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(login_id,mapping_id) DO UPDATE SET jellyfin_token=excluded.jellyfin_token,
                 expires_at=excluded.expires_at, upstream_device_id=excluded.upstream_device_id
             RETURNING id",
        )
        .bind(user_id)
        .bind(login_id)
        .bind(mapping.id)
        .bind(server.url.as_str())
        .bind(&authorization.device_id)
        .bind(self.encrypt_session_token(&jellyfin_token)?)
        .bind(matches!(mapping.auth, MappingAuth::Password { .. }))
        .bind(original_user_id)
        .bind(expires_at)
        .fetch_one(&self.pool)
        .await
    }

    /// Store a mapping's credential like an old installation: unencrypted, or
    /// encrypted with a password.
    pub(crate) async fn make_legacy(&self, mapping_id: i64, stored: &str) {
        let _changed = AuthChange;
        sqlx::query(
            "UPDATE server_mappings SET credential_format = 'legacy',
                 mapped_password = CASE auth_method WHEN 'password' THEN ?1 ELSE '' END,
                 encrypted_token = CASE auth_method WHEN 'quick_connect' THEN ?1 END
             WHERE id = ?2",
        )
        .bind(stored)
        .bind(mapping_id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn fixture_login(&self, user_id: &str, device: &Device) -> Result<i64, sqlx::Error> {
        let _changed = AuthChange;
        let token = format!("fixture-login-{user_id}");
        sqlx::query_scalar(
            "INSERT INTO client_logins(user_id, token_hash, client, device, device_id, version)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(token_hash) DO UPDATE SET client=excluded.client, device=excluded.device,
                device_id=excluded.device_id, version=excluded.version
             RETURNING id",
        )
        .bind(user_id)
        .bind(Sha256::digest(token).to_vec())
        .bind(&device.client)
        .bind(&device.device)
        .bind(&device.device_id)
        .bind(&device.version)
        .fetch_one(&self.pool)
        .await
    }
}
