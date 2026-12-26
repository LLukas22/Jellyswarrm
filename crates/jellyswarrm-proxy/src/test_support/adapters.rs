//! The management pages' state on top of the shared services, for tests that
//! run the whole router.
use crate::{
    auth::mapping_authentication::MappingAuthenticator,
    config::{service::ConfigurationService, Paths},
    test_support::*,
    ui::state::ManagementState,
};

#[derive(Clone)]
pub(crate) struct AdapterFixture {
    media: MediaFixture,
    pub(crate) management: ManagementState,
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
        // Like production, everything shares one set of mapping locks. Callers
        // may have replaced the authorization service since the media was built.
        media.services.mapping_authenticator = MappingAuthenticator::new(
            media.user_authorization.clone(),
            media.reqwest_client.clone(),
        );
        let management = ManagementState::new(
            media.services.clone(),
            ConfigurationService::new(media.config.clone(), Paths::temporary()),
            &config.startup_config(),
        );
        Self { media, management }
    }
}
