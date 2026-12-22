//! Opt-in HTTP fixture wiring; core media tests do not construct these handles.
use super::*;
use crate::{
    auth::{mapping_authentication::MappingAuthenticator, quick_connect::QuickConnectStorage},
    config::{service::ConfigurationService, Paths},
    http::state::AppState,
    startup::composition::adapter_states,
    ui::state::ManagementState,
};
use axum::extract::FromRef;

#[derive(Clone)]
pub(crate) struct AdapterFixture {
    media: MediaFixture,
    pub(crate) app: AppState,
    pub(crate) management: ManagementState,
    pub(crate) sessions: application::client_sessions::SessionOperations,
    pub(crate) quick_connect: QuickConnectStorage,
    pub(crate) syncplay: Arc<SyncPlayService>,
}
impl std::ops::Deref for AdapterFixture {
    type Target = MediaFixture;
    fn deref(&self) -> &MediaFixture {
        &self.media
    }
}
impl AdapterFixture {
    pub(crate) async fn new(pool: sqlx::SqlitePool, config: AppConfig) -> Self {
        Self::from_media(MediaFixture::new(pool, config)).await
    }
    pub(crate) async fn from_media(mut media: MediaFixture) -> Self {
        let config = media.config.read().await.clone();
        let credentials = config.admin_credentials();
        // Like production, everything shares one set of mapping locks. Callers
        // may have replaced the authorization service since the media was built.
        media.services.mapping_authenticator = MappingAuthenticator::new(
            media.user_authorization.clone(),
            media.reqwest_client.clone(),
            credentials.password(),
        );
        let syncplay = Arc::new(SyncPlayService::with_connections(
            media.client_sessions.connections.clone(),
        ));
        let (app, management) = adapter_states(
            media.services.clone(),
            syncplay.clone(),
            ConfigurationService::new(media.config.clone(), Paths::temporary()),
            credentials,
            &config.startup_config(),
        );
        Self {
            sessions: FromRef::from_ref(&app),
            quick_connect: FromRef::from_ref(&app),
            media,
            app,
            management,
            syncplay,
        }
    }
}
