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
        response_processor::{ResponseProcessingContext, ResponseProcessingProfile},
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

    pub(crate) async fn merge_by_title_year_enabled(&self) -> bool {
        let config = self.config.read().await;
        config.deduplicate_media && config.merge_by_title_year
    }

    pub(crate) async fn prefer_best_version_enabled(&self) -> bool {
        self.config.read().await.prefer_best_version
    }

    pub(crate) async fn merge_libraries_enabled(&self) -> bool {
        self.config.read().await.merge_libraries
    }

    pub(crate) async fn process_response_json(
        &self,
        payload: &mut serde_json::Value,
        server: &Server,
        profile: ResponseProcessingProfile,
        token: Option<&str>,
    ) -> Result<bool, ApplicationError> {
        self.process_response_json_with(payload, server, profile, token, None)
            .await
    }

    /// [`Self::process_response_json`] with the mappings
    /// [`Self::prepare_media_mappings`] looked up for `payload`.
    pub(crate) async fn process_response_json_with(
        &self,
        payload: &mut serde_json::Value,
        server: &Server,
        profile: ResponseProcessingProfile,
        token: Option<&str>,
        known: Option<std::sync::Arc<crate::media::storage::PageMappings>>,
    ) -> Result<bool, ApplicationError> {
        let context = ResponseProcessingContext {
            server: server.clone(),
            proxy_server_id: self.config.read().await.server_id.clone(),
            proxy_api_key: token.map(str::to_owned),
            profile,
            collected_media_ids: None,
            known_media_ids: known,
        };
        self.translation
            .process_response_json(payload, &context)
            .await
            .map_err(Into::into)
    }

    /// Look up or create the mapping of every media ID that translating
    /// `payload` maps, using one query per few hundred IDs rather than one
    /// per ID. Pass the result to [`Self::process_response_json_with`].
    pub(crate) async fn prepare_media_mappings(
        &self,
        payload: &serde_json::Value,
        server: &Server,
    ) -> Result<
        (
            crate::media::storage::PageMappings,
            std::collections::BTreeSet<String>,
        ),
        ApplicationError,
    > {
        let mut candidates = Vec::new();
        collect_id_like(payload, &mut candidates);
        let mut known = crate::media::storage::PageMappings::new();
        let missing = self
            .media_storage
            .lookup_media_mappings(candidates, server, &mut known)
            .await
            .map_err(ApplicationError::Storage)?;
        if missing.is_empty() {
            return Ok((known, Default::default()));
        }
        // New items. Only translation knows which strings are media IDs, so
        // let it name them on a copy before creating their mappings.
        let collected = std::sync::Arc::default();
        let context = ResponseProcessingContext {
            server: server.clone(),
            proxy_server_id: self.config.read().await.server_id.clone(),
            proxy_api_key: None,
            profile: ResponseProcessingProfile::Media,
            collected_media_ids: Some(std::sync::Arc::clone(&collected)),
            known_media_ids: None,
        };
        let mut copy = payload.clone();
        self.translation
            .process_response_json(&mut copy, &context)
            .await
            .map_err(ApplicationError::from)?;
        drop(context);
        let collected = std::sync::Arc::into_inner(collected)
            .map(|ids| {
                ids.into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .unwrap_or_default();
        let mapped = collected
            .iter()
            .map(|id| crate::domain::ids::normalize_media_id(id))
            .collect::<std::collections::BTreeSet<_>>();
        let (created, unmapped): (std::collections::BTreeSet<_>, std::collections::BTreeSet<_>) =
            missing.into_iter().partition(|id| mapped.contains(id));
        self.media_storage
            .remember_unmapped_ids(unmapped, server)
            .await;
        let inserted = self
            .media_storage
            .create_media_mappings_into(&created, server, &mut known)
            .await
            .map_err(ApplicationError::Storage)?;
        Ok((known, inserted))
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

/// Every string in `value`, key or value, shaped like a backend media ID.
fn collect_id_like<'a>(value: &'a serde_json::Value, ids: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(text) => {
            if crate::protocol::url::is_id_like(text) {
                ids.push(text);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_id_like(item, ids);
            }
        }
        serde_json::Value::Object(fields) => {
            for (key, field) in fields {
                if crate::protocol::url::is_id_like(key) {
                    ids.push(key);
                }
                collect_id_like(field, ids);
            }
        }
        _ => {}
    }
}
