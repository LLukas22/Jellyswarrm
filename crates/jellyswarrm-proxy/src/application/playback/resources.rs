//! Delivery/resource selection before target-bound request construction.

use super::target::{MediaTargetResolver, PlaybackIntent, ResolutionError, SelectionPolicy};
use crate::application::error::{ApplicationError, FailureStage};
use crate::application::media_services::MediaServices;
use tracing::debug;

use crate::{
    application::request::{
        context::{AuthorizedTarget, RequestContext},
        input::OperationRequest,
    },
    config::MediaStreamingMode,
    domain::ids::{BackendItemId, PlaybackSessionId, ViewerId, VirtualItemId},
    playback::PlaybackSession,
    protocol::caller::JellyfinAuthorization,
    upstream::{
        delivery::{self, DeliveryBody, DeliveryResponse, MediaResource},
        hls::HlsContext,
    },
};

fn extract_stream_item_id(path: &str) -> Option<&str> {
    let mut segments = path.trim_matches('/').split('/');

    while let Some(segment) = segments.next() {
        if segment.eq_ignore_ascii_case("Videos") || segment.eq_ignore_ascii_case("Audio") {
            return segments.next().filter(|segment| !segment.is_empty());
        }
    }

    None
}

fn extract_play_session_id(url: &url::Url) -> Result<Option<PlaybackSessionId>, ApplicationError> {
    crate::translation::url_processor::play_session_id(url)
        .map(|id| id.map(PlaybackSessionId::from))
        .map_err(ApplicationError::InvalidRouting)
}

async fn selected_play_session(
    state: &MediaServices,
    operation: &OperationRequest,
    item_id: &VirtualItemId,
    session_id: Option<&PlaybackSessionId>,
) -> Result<Option<PlaybackSession>, ApplicationError> {
    let Some(user_id) = request_user_id(&operation.context) else {
        return Ok(None);
    };
    let explicit_source =
        crate::translation::url_processor::selected_media_source(operation.original_request.url())
            .map_err(ApplicationError::InvalidRouting)?
            .is_some();
    (MediaTargetResolver {
        media: &state.media_storage,
    })
    .session(
        &state.playback_registry,
        item_id,
        session_id,
        &user_id.into(),
        explicit_source,
    )
    .await
    .map_err(resource_resolution_status)
}

fn resource_resolution_status(error: ResolutionError) -> ApplicationError {
    ApplicationError::PlaybackResolution(error).at(FailureStage::DeliverySelection)
}

async fn delivery_target(
    state: &MediaServices,
    operation: &mut OperationRequest,
    initial: AuthorizedTarget,
    item: &VirtualItemId,
    binding: Option<&PlaybackSession>,
    policy: SelectionPolicy,
) -> Result<AuthorizedTarget, ApplicationError> {
    let source =
        crate::translation::url_processor::selected_media_source(operation.original_request.url())
            .map_err(ApplicationError::InvalidRouting)?
            .map(VirtualItemId::from);
    let plan = (MediaTargetResolver {
        media: &state.media_storage,
    })
    .plan(
        &operation.context,
        initial,
        PlaybackIntent {
            item,
            source: source.as_ref(),
            binding,
        },
        &state.server_storage,
        policy,
    )
    .await;
    if matches!(plan, Err(ResolutionError::MissingOwner)) {
        if let Some(binding) = binding {
            super::lifecycle::PlaybackLifecycle::new(&state.playback_registry)
                .remove_server(binding.server_id)
                .await;
        }
    }
    let plan = plan.map_err(resource_resolution_status)?;
    tracing::debug!(reason = ?plan.reason, "Playback delivery planned");
    if let Some(member) = plan.target.member {
        for tag in ["Videos", "Audio"] {
            if let Some(url) = crate::protocol::url::replace_path_id(
                operation.original_request.url(),
                tag,
                member.virtual_media_id.as_str(),
            ) {
                *operation.original_request.url_mut() = url;
                break;
            }
        }
    }
    Ok(plan.target.backend)
}

async fn forward_media_request(
    state: &MediaServices,
    target: &AuthorizedTarget,
    mut request: reqwest::Request,
    log_label: &str,
    proxy_api_key: Option<&str>,
    viewer: Option<&str>,
) -> Result<DeliveryResponse, ApplicationError> {
    let server = target.server();
    let kind = MediaResource::take_from(request.url_mut());
    let url = request.url().clone();
    let mode = server.media_streaming_mode;
    // Redirect mode is hybrid: progressive files still get a 307, but HLS
    // never does (Apple HLS authoring spec §8.18). Playlists are rewritten
    // here with direct links, so the proxy never handles media chunks.
    let backend_token = JellyfinAuthorization::from_headers_url(request.headers(), request.url())
        .and_then(|auth| auth.token());
    if mode == MediaStreamingMode::Redirect && kind == MediaResource::Progressive {
        // Debug, not info: this runs for every range request.
        debug!(
            "Redirecting {} via {}: {}",
            log_label,
            server.name,
            url.path()
        );
        return delivery::redirect(&request, backend_token.as_deref())
            .map_err(ApplicationError::from);
    }
    if mode == MediaStreamingMode::Redirect && crate::upstream::hls::media_path(server, &url) {
        // Old cached manifests must not turn this server into a media relay.
        return Err(
            ApplicationError::InvalidInput("direct HLS segment required")
                .at(FailureStage::ResourceLookup),
        );
    }
    debug!(
        "Proxying {} from {} ({:?}): {}",
        log_label,
        server.name,
        mode,
        url.path()
    );
    let timeout = state.config.read().await.timeout;
    let context = delivery::DeliveryContext::new(
        match kind {
            MediaResource::Hls => &state.hls_client,
            MediaResource::Progressive => &state.streaming_reqwest_client,
        },
        HlsContext::new(
            &state.translation.url_processor,
            server,
            proxy_api_key,
            viewer,
            timeout,
        )
        .with_backend_token(backend_token.as_deref()),
    );
    let mut response = delivery::proxy(&context, request).await?;
    if mode == MediaStreamingMode::Redirect {
        if matches!(response.body, DeliveryBody::Stream(_)) {
            // Universal audio may negotiate a progressive file even when the
            // client offers HLS. Drop its unconsumed body and send the player
            // to Jellyfin for that file.
            if response.status.is_success()
                && url.path().to_ascii_lowercase().ends_with("/universal")
                && delivery::is_media_body(&response.headers)
            {
                return delivery::redirect_url(url, backend_token.as_deref())
                    .map_err(ApplicationError::from);
            }
            // Only non-media sidecars can be returned through Redirect mode.
            let path = url.path().to_ascii_lowercase();
            let sidecar = path.contains("/subtitles/")
                || path.contains("/attachments/")
                || [".vtt", ".srt", ".ass", ".key", "/key", "/key.bin"]
                    .iter()
                    .any(|suffix| path.ends_with(suffix));
            if !sidecar || delivery::is_media_body(&response.headers) {
                return Err(ApplicationError::InvalidUpstreamPayload(
                    "unexpected HLS media body",
                ));
            }
        }
        return Ok(response);
    }
    if let Some(session) = target.session().filter(|_| response.status.is_success()) {
        if let DeliveryBody::Stream(body) = response.body {
            let length = response.headers.get(hyper::header::CONTENT_LENGTH);
            let length = length.and_then(|length| length.to_str().ok()?.parse().ok());
            let body = state.bandwidth.metered(session, server, length, body);
            response.body = DeliveryBody::Stream(Box::pin(body));
        }
    }
    Ok(response)
}

fn proxy_api_key(context: &RequestContext) -> Option<String> {
    // An unrecognized/passthrough backend token is not a proxy credential.
    context.user()?;
    context.authorization()?.token()
}

fn request_user_id(context: &RequestContext) -> Option<&str> {
    context.user().map(|user| user.id.as_str()).or_else(|| {
        context
            .backends()
            .sessions
            .as_ref()
            .and_then(|sessions| sessions.first())
            .map(|(session, _)| session.user_id.as_str())
    })
}

/// Resolve file ownership and apply the same delivery policy as progressive playback.
pub(crate) async fn get_download(
    state: &MediaServices,
    operation: OperationRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let resolved = operation.resolve_target(state).await?;
    let request = operation.build_for(state, &resolved.target).await?;
    if resolved.target.server().media_streaming_mode == MediaStreamingMode::Redirect {
        let token = JellyfinAuthorization::from_headers_url(request.headers(), request.url())
            .and_then(|auth| auth.token());
        return delivery::redirect(&request, token.as_deref()).map_err(ApplicationError::from);
    }
    let timeout = state.config.read().await.timeout;
    let proxy_api_key = proxy_api_key(&operation.context);
    let context = delivery::DeliveryContext::new(
        &state.streaming_reqwest_client,
        HlsContext::new(
            &state.translation.url_processor,
            resolved.target.server(),
            proxy_api_key.as_deref(),
            request_user_id(&operation.context),
            timeout,
        ),
    );
    delivery::proxy(&context, request)
        .await
        .map_err(ApplicationError::from)
}

pub(crate) async fn get_video_resource(
    state: &MediaServices,
    mut operation: OperationRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let resolved = operation.resolve_target(state).await?;
    let proxy_api_key = proxy_api_key(&operation.context);
    let id = extract_stream_item_id(operation.original_request.url().path())
        .ok_or_else(|| {
            ApplicationError::InvalidInput("missing stream item").at(FailureStage::ResourceLookup)
        })?
        .into();
    let session_id = extract_play_session_id(operation.original_request.url())?;
    let binding = selected_play_session(state, &operation, &id, session_id.as_ref()).await?;
    if binding.is_none() && !resolved.server_matched_request {
        return Err(
            ApplicationError::MissingIdentity("resource owner").at(FailureStage::ResourceLookup)
        );
    }
    let target = delivery_target(
        state,
        &mut operation,
        resolved.target,
        &id,
        binding.as_ref(),
        SelectionPolicy::Resource,
    )
    .await?;
    let request = operation.build_for(state, &target).await?;
    forward_media_request(
        state,
        &target,
        request,
        "media resource",
        proxy_api_key.as_deref(),
        operation
            .context
            .user()
            .filter(|_| proxy_api_key.is_some())
            .map(|user| user.id.as_str()),
    )
    .await
}

pub(crate) async fn get_stream(
    state: &MediaServices,
    mut operation: OperationRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let resolved = operation.resolve_target(state).await?;
    let proxy_api_key = proxy_api_key(&operation.context);
    let item_id =
        extract_stream_item_id(operation.original_request.url().path()).map(VirtualItemId::from);
    let session_id = extract_play_session_id(operation.original_request.url())?;
    let user_id = request_user_id(&operation.context).map(ViewerId::from);
    let delivery_item = item_id.clone().unwrap_or_else(|| "".into());
    let play_session = if let Some(item_id) = item_id.as_ref() {
        selected_play_session(state, &operation, item_id, session_id.as_ref()).await?
    } else {
        None
    };

    let Some(play_session) = play_session else {
        let target = delivery_target(
            state,
            &mut operation,
            resolved.target,
            &delivery_item,
            None,
            SelectionPolicy::Direct,
        )
        .await?;
        let server = target.server().clone();
        let request = operation.build_for(state, &target).await?;
        let original_item_id =
            extract_stream_item_id(request.url().path()).map(BackendItemId::from);
        let response = forward_media_request(
            state,
            &target,
            request,
            "media stream",
            proxy_api_key.as_deref(),
            operation
                .context
                .user()
                .filter(|_| proxy_api_key.is_some())
                .map(|user| user.id.as_str()),
        )
        .await?;
        super::lifecycle::PlaybackLifecycle::new(&state.playback_registry)
            .direct_stream(
                response.status,
                session_id.as_ref(),
                item_id.as_ref(),
                user_id.as_ref(),
                server.id,
                original_item_id,
            )
            .await;
        return Ok(response);
    };
    let target = delivery_target(
        state,
        &mut operation,
        resolved.target,
        &delivery_item,
        Some(&play_session),
        SelectionPolicy::Direct,
    )
    .await?;
    let request = operation.build_for(state, &target).await?;
    forward_media_request(
        state,
        &target,
        request,
        "media stream",
        proxy_api_key.as_deref(),
        operation
            .context
            .user()
            .filter(|_| proxy_api_key.is_some())
            .map(|user| user.id.as_str()),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::playback::target::matching_session as matching_play_session;
    use crate::domain::ids::ServerId;
    use crate::servers::storage::Server;
    use crate::test_support::MediaFixture;
    use hyper::StatusCode;

    async fn direct_fixture(
        mode: MediaStreamingMode,
    ) -> (
        MediaFixture,
        Server,
        RequestContext,
        String,
        wiremock::MockServer,
    ) {
        use crate::{
            auth::service::{LocalCredential, LocalUser},
            config::AppConfig,
            media::storage::MediaStorageService,
            persistence::MIGRATOR,
            servers::storage::ServerStorageService,
        };
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let upstream = wiremock::MockServer::start().await;
        let servers = ServerStorageService::new(pool.clone());
        let id = servers
            .add_server("Owner", &upstream.uri(), 100, mode)
            .await
            .unwrap();
        let server = servers.get_server_by_id(id).await.unwrap().unwrap();
        wiremock::Mock::given(wiremock::matchers::path("/System/Info/Public"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ServerName":"Owner"})),
            )
            .mount(&upstream)
            .await;
        servers.check_servers_health().await;
        upstream.reset().await;
        let media = MediaStorageService::new(pool.clone());
        let item = media
            .get_or_create_media_mapping(&"upstream-item".into(), &server)
            .await
            .unwrap();
        let state = MediaFixture::new(pool, AppConfig::default());
        let original = reqwest::Request::new(
            reqwest::Method::GET,
            "http://proxy.example/".parse().unwrap(),
        );
        let context = RequestContext::new(
            &original,
            None,
            Some(LocalUser {
                id: "viewer".into(),
                login_id: None,
                fixture_token: "proxy-token".into(),
                original_username: "Viewer".into(),
                local_credential: LocalCredential::Passwordless,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }),
            None,
            None,
        );
        (
            state,
            server,
            context,
            item.virtual_media_id.into_string(),
            upstream,
        )
    }

    #[tokio::test]
    async fn delivery_transport_retains_cause_without_authenticated_url() {
        let (state, server, _, _, _) = direct_fixture(MediaStreamingMode::Proxy).await;
        let client = reqwest::Client::new();
        let context = delivery::DeliveryContext::new(
            &client,
            HlsContext::new(&state.translation.url_processor, &server, None, None, 5),
        );
        let request = reqwest::Request::new(
            reqwest::Method::GET,
            "ftp://upstream/Videos/item/stream?ApiKey=private-credential"
                .parse()
                .unwrap(),
        );
        let error = match delivery::proxy(&context, request).await {
            Ok(_) => panic!("unsupported scheme must fail transport"),
            Err(error) => ApplicationError::from(error),
        };
        use std::error::Error;

        assert!(matches!(error, ApplicationError::UpstreamTransport(_)));
        assert!(error
            .source()
            .unwrap()
            .downcast_ref::<reqwest::Error>()
            .unwrap()
            .url()
            .is_none());
        assert!(!format!("{error:?}").contains("private-credential"));
    }

    #[tokio::test]
    async fn unknown_direct_session_binds_only_after_success() {
        let (state, server, context, item, upstream) =
            direct_fixture(MediaStreamingMode::Proxy).await;
        let operation = |session: &str| OperationRequest {
            original_request: reqwest::Request::new(
                reqwest::Method::GET,
                format!("http://proxy.example/Videos/{item}/stream?PlaySessionId={session}")
                    .parse()
                    .unwrap(),
            ),
            context: RequestContext::new(
                &reqwest::Request::new(
                    reqwest::Method::GET,
                    "http://proxy.example/".parse().unwrap(),
                ),
                None,
                context.user().cloned(),
                None,
                None,
            ),
            body_analysis: None,
        };
        wiremock::Mock::given(wiremock::matchers::path("/Videos/upstream-item/stream"))
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&upstream)
            .await;
        let failed = get_stream(&state, operation("direct")).await.unwrap();
        assert_eq!(failed.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(state
            .playback_registry
            .resolve_report_session("direct", "viewer")
            .await
            .unwrap()
            .is_none());
        upstream.reset().await;
        wiremock::Mock::given(wiremock::matchers::path("/Videos/upstream-item/stream"))
            .respond_with(
                wiremock::ResponseTemplate::new(206)
                    .insert_header("Content-Range", "bytes 0-2/3")
                    .set_body_bytes(b"abc".to_vec()),
            )
            .mount(&upstream)
            .await;
        let delivered = get_stream(&state, operation("direct")).await.unwrap();
        assert_eq!(delivered.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            delivered.headers[hyper::header::CONTENT_RANGE],
            "bytes 0-2/3"
        );
        assert!(matches!(delivered.body, delivery::DeliveryBody::Stream(_)));
        let (binding, _) = state
            .playback_registry
            .resolve_report_session("direct", "viewer")
            .await
            .unwrap()
            .unwrap()
            .into_parts();
        assert_eq!(binding.server_id, server.id);
        assert_eq!(binding.item_id.as_str(), item);
        assert_eq!(
            binding.original_item_id.as_ref().map(|id| id.as_str()),
            Some("upstream-item")
        );
    }

    #[tokio::test]
    async fn unknown_direct_session_binds_on_redirect() {
        let (state, server, context, item, upstream) =
            direct_fixture(MediaStreamingMode::Redirect).await;
        let response = get_stream(&state, OperationRequest {
            original_request: reqwest::Request::new(reqwest::Method::HEAD,
                format!("http://proxy.example/Audio/{item}/universal?PlaySessionId=redirect&Extension=kept").parse().unwrap()),
            context, body_analysis: None,
        }).await.unwrap();
        assert_eq!(response.status, StatusCode::TEMPORARY_REDIRECT);
        assert!(matches!(response.body, delivery::DeliveryBody::Empty));
        assert!(response.headers[hyper::header::LOCATION]
            .to_str()
            .unwrap()
            .contains("/Audio/upstream-item/universal?PlaySessionId=redirect&Extension=kept"));
        let (binding, _) = state
            .playback_registry
            .resolve_report_session("redirect", "viewer")
            .await
            .unwrap()
            .unwrap()
            .into_parts();
        assert_eq!(binding.server_id, server.id);
        assert_eq!(
            binding.original_item_id.as_ref().map(|id| id.as_str()),
            Some("upstream-item")
        );
        assert!(upstream.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn redirect_mode_proxies_hls_universal_audio_instead_of_redirecting() {
        let (state, server, context, item, upstream) =
            direct_fixture(MediaStreamingMode::Redirect).await;
        wiremock::Mock::given(wiremock::matchers::path("/Audio/upstream-item/universal"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
                "#EXTM3U\n#EXTINF:4.0,\nhls1/main/0.aac?PlaySessionId=hls\n",
                "application/x-mpegURL",
            ))
            .expect(1)
            .mount(&upstream)
            .await;
        let response = get_stream(&state, OperationRequest {
            original_request: reqwest::Request::new(reqwest::Method::GET,
                format!("http://proxy.example/Audio/{item}/universal?PlaySessionId=hls&TranscodingProtocol=hls").parse().unwrap()),
            context, body_analysis: None,
        }).await.unwrap();
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(
            response.headers[hyper::header::CONTENT_TYPE],
            "application/vnd.apple.mpegurl"
        );
        let delivery::DeliveryBody::Playlist(text) = response.body else {
            panic!("expected a rewritten playlist");
        };
        // An unauthenticated backend still gets an absolute direct link.
        let segment = text.lines().nth(2).unwrap();
        assert!(segment.starts_with(&upstream.uri()), "{segment}");
        assert!(
            segment.contains("/hls1/main/0.aac?PlaySessionId=hls"),
            "{segment}"
        );
        // The universal request was answered once, and bound like a redirect.
        upstream.verify().await;
        let (binding, _) = state
            .playback_registry
            .resolve_report_session("hls", "viewer")
            .await
            .unwrap()
            .unwrap()
            .into_parts();
        assert_eq!(binding.server_id, server.id);
    }

    fn playback_session(session_id: &str, user_id: &str, server_id: i64) -> PlaybackSession {
        PlaybackSession {
            session_id: session_id.into(),
            item_id: "item-1".into(),
            user_id: user_id.into(),
            server_id: ServerId::new(server_id),
            original_item_id: None,
        }
    }

    #[test]
    fn extract_stream_item_id_from_videos_and_audio() {
        assert_eq!(
            extract_stream_item_id("/Videos/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/master.m3u8"),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
        );
        assert_eq!(
            extract_stream_item_id("/Audio/11111111111111111111111111111111/universal"),
            Some("11111111111111111111111111111111")
        );
        assert_eq!(
            extract_stream_item_id("/Audio/11111111111111111111111111111111/hls1/main/0.ts"),
            Some("11111111111111111111111111111111")
        );
        assert_eq!(extract_stream_item_id("/Items/abc/PlaybackInfo"), None);
    }

    #[test]
    fn matching_play_session_accepts_one_candidate() {
        let session = matching_play_session(
            vec![playback_session("session-1", "user-1", 1)],
            None,
            Some(&"user-1".into()),
        )
        .unwrap();

        assert_eq!(session.session_id.as_str(), "session-1");
        assert_eq!(session.server_id, ServerId::new(1));
    }

    #[test]
    fn matching_play_session_filters_by_user() {
        let session = matching_play_session(
            vec![
                playback_session("session-1", "user-1", 1),
                playback_session("session-2", "user-2", 2),
            ],
            None,
            Some(&"user-2".into()),
        )
        .unwrap();

        assert_eq!(session.session_id.as_str(), "session-2");
        assert_eq!(session.server_id, ServerId::new(2));
    }

    #[test]
    fn matching_play_session_rejects_ambiguous_matches() {
        let result = matching_play_session(
            vec![
                playback_session("session-1", "user-1", 1),
                playback_session("session-2", "user-1", 2),
            ],
            None,
            Some(&"user-1".into()),
        );

        assert!(matches!(result, Err(2)));
    }

    #[test]
    fn matching_play_session_rejects_missing_user_match() {
        let result = matching_play_session(
            vec![playback_session("session-1", "user-1", 1)],
            None,
            Some(&"user-2".into()),
        );

        assert!(matches!(result, Err(0)));
    }

    #[test]
    fn matching_play_session_does_not_replace_unknown_session() {
        let result = matching_play_session(
            vec![playback_session("session-1", "user-1", 1)],
            Some(&"unknown".into()),
            Some(&"user-1".into()),
        );

        assert!(matches!(result, Err(0)));
    }
}
