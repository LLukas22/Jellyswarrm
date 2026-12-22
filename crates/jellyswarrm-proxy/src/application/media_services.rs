//! Media capabilities shared by catalog, playback, routing, and generic forwarding.
//! Every handle is reference counted: workflows borrow `&MediaServices`, and
//! bounded source tasks clone it. Accounts, administration, SyncPlay, and Quick
//! Connect keep their own state and are not reachable from here.
use crate::{
    application::{
        catalog::snapshots::CatalogSnapshots,
        error::ApplicationError,
        request::{response, UpstreamRequestBuilder},
    },
    auth::UserAuthorizationService,
    bandwidth::BandwidthService,
    client_sessions::ClientSessionService,
    config::SettingsView,
    libraries::VirtualLibraryService,
    media::{version_preference::VersionHints, MediaStorageService},
    playback::PlaybackRegistry,
    servers::{Server, ServerStorageService},
    statistics::StatisticsService,
    translation::{
        response_processor::{ResponseProcessingContext, ResponseProcessingProfile, Translated},
        ProxyProcessors,
    },
};
use std::sync::Arc;

use super::request::selection::UrlSelection;

/// Cheap to clone: handlers extract it for every request. Fields are reached
/// through [`MediaServiceHandles`].
#[derive(Clone)]
pub(crate) struct MediaServices(Arc<MediaServiceHandles>);

impl From<MediaServiceHandles> for MediaServices {
    fn from(handles: MediaServiceHandles) -> Self {
        Self(Arc::new(handles))
    }
}

impl std::ops::Deref for MediaServices {
    type Target = MediaServiceHandles;
    fn deref(&self) -> &MediaServiceHandles {
        &self.0
    }
}

/// Tests replace single services on their own copy.
#[cfg(test)]
impl std::ops::DerefMut for MediaServices {
    fn deref_mut(&mut self) -> &mut MediaServiceHandles {
        Arc::make_mut(&mut self.0)
    }
}

#[derive(Clone)]
pub(crate) struct MediaServiceHandles {
    pub(crate) mapping_authenticator: crate::auth::mapping_authentication::MappingAuthenticator,
    pub(crate) reqwest_client: reqwest::Client,
    pub(crate) hls_client: reqwest::Client,
    pub(crate) streaming_reqwest_client: reqwest::Client,
    pub(crate) user_authorization: Arc<UserAuthorizationService>,
    pub(crate) server_storage: Arc<ServerStorageService>,
    pub(crate) media_storage: Arc<MediaStorageService>,
    pub(crate) virtual_library_service: Arc<VirtualLibraryService>,
    pub(crate) statistics: Arc<StatisticsService>,
    pub(crate) bandwidth: Arc<BandwidthService>,
    pub(crate) playback_registry: Arc<PlaybackRegistry>,
    pub(crate) config: SettingsView,
    pub(crate) url_selection: UrlSelection,
    pub(crate) translation: Arc<ProxyProcessors>,
    pub(crate) client_sessions: Arc<ClientSessionService>,
    pub(crate) catalog_snapshots: Arc<CatalogSnapshots>,
    /// Default version per merged item for playback that names none.
    pub(crate) version_hints: Arc<VersionHints>,
    /// Fixed at startup, like the router mount it mirrors.
    pub(crate) url_prefix: Option<String>,
}

impl MediaServices {
    pub(crate) fn url_prefix(&self) -> Option<&str> {
        self.url_prefix.as_deref()
    }

    pub(crate) fn remove_prefix<'a>(&self, path: &'a str) -> &'a str {
        crate::protocol::url::strip_url_prefix(path, self.url_prefix())
    }

    pub(crate) fn request_builder(&self) -> UpstreamRequestBuilder<'_> {
        UpstreamRequestBuilder::new(&self.translation.url_processor, self.url_prefix())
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

    /// Translate a backend's JSON for the client holding `token`.
    pub(crate) async fn process_response_json(
        &self,
        payload: &mut serde_json::Value,
        server: &Server,
        profile: ResponseProcessingProfile,
        token: Option<&str>,
    ) -> Result<Translated, ApplicationError> {
        let context = ResponseProcessingContext {
            server: server.clone(),
            proxy_server_id: self.config.read().await.server_id.clone(),
            proxy_api_key: token.map(str::to_owned),
            profile,
        };
        let translation = &self.translation.response_processor;
        Ok(translation.translate(payload, &context).await?)
    }

    pub(crate) async fn execute_processed_json(
        &self,
        request: reqwest::Request,
        server: &Server,
        profile: ResponseProcessingProfile,
        token: Option<&str>,
    ) -> Result<serde_json::Value, ApplicationError> {
        let mut payload = response::execute_json_request(&self.reqwest_client, request).await?;
        self.process_response_json(&mut payload, server, profile, token)
            .await?;
        Ok(payload)
    }
}
