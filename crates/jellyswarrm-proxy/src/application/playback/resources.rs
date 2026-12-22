//! Delivery/resource selection before target-bound request construction.

use super::lifecycle::PlaybackLifecycle;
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
    domain::ids::{BackendItemId, PlaybackSessionId, ViewerId},
    playback::PlaybackSession,
    protocol::{caller::JellyfinAuthorization, media::MediaResource},
    servers::Server,
    translation::url_processor::{play_session_id, selected_media_source},
    upstream::{
        delivery::{self, DeliveryBody, DeliveryResponse},
        hls::HlsContext,
    },
};
use jellyswarrm_media::VirtualItemId;

pub(super) fn extract_stream_item_id(path: &str) -> Option<&str> {
    let mut segments = path.trim_matches('/').split('/');

    while let Some(segment) = segments.next() {
        if segment.eq_ignore_ascii_case("Videos") || segment.eq_ignore_ascii_case("Audio") {
            return segments.next().filter(|segment| !segment.is_empty());
        }
    }

    None
}

fn resource_resolution_status(error: ResolutionError) -> ApplicationError {
    ApplicationError::PlaybackResolution(error).at(FailureStage::DeliverySelection)
}

/// The identities one media URL names and the backend that serves them.
struct BoundMedia {
    item: Option<VirtualItemId>,
    session: Option<PlaybackSessionId>,
    binding: Option<PlaybackSession>,
    target: AuthorizedTarget,
}

/// Select the copy a media URL refers to: a known playback session first, then
/// an explicit source, then the default mapping. The request path is pointed at
/// the selected copy, so translation cannot choose a different one.
async fn bind_media(
    state: &MediaServices,
    operation: &mut OperationRequest,
    policy: SelectionPolicy,
) -> Result<BoundMedia, ApplicationError> {
    let resolved = operation.resolve_target(state).await?;
    let url = operation.original_request.url();
    let item = extract_stream_item_id(url.path()).map(VirtualItemId::from);
    let session = play_session_id(url)
        .map_err(ApplicationError::InvalidRouting)?
        .map(PlaybackSessionId::from);
    let source = selected_media_source(url)
        .map_err(ApplicationError::InvalidRouting)?
        .map(VirtualItemId::from);
    let resolver = MediaTargetResolver {
        media: &state.media_storage,
    };
    let binding = match (&item, operation.context.user().map(|user| user.id.as_str())) {
        (Some(item), Some(viewer)) => resolver
            .session(
                &state.playback_registry,
                item,
                session.as_ref(),
                &viewer.into(),
                source.is_some(),
            )
            .await
            .map_err(resource_resolution_status)?,
        _ => None,
    };
    // A resource needs a bound session, or an item on the server the URL names.
    let owner_known = binding.is_some() || (item.is_some() && resolved.server_matched_request);
    if matches!(policy, SelectionPolicy::Resource) && !owner_known {
        return Err(
            ApplicationError::MissingIdentity("resource owner").at(FailureStage::ResourceLookup)
        );
    }

    // Live TV files name no library item.
    let unnamed = VirtualItemId::from("");
    let plan = resolver
        .plan(
            &operation.context,
            resolved.target,
            PlaybackIntent {
                item: item.as_ref().unwrap_or(&unnamed),
                source: source.as_ref(),
                binding: binding.as_ref(),
            },
            &state.server_storage,
            policy,
        )
        .await;
    if let (Err(ResolutionError::MissingOwner), Some(binding)) = (&plan, &binding) {
        PlaybackLifecycle::new(&state.playback_registry)
            .remove_server(binding.server_id)
            .await;
    }
    let plan = plan.map_err(resource_resolution_status)?;
    debug!(reason = ?plan.reason, "Playback delivery planned");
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
    Ok(BoundMedia {
        item,
        session,
        binding,
        target: plan.target.backend,
    })
}

/// Deliver a playback resource and measure the media bytes the proxy relays.
async fn deliver_media(
    state: &MediaServices,
    target: &AuthorizedTarget,
    request: reqwest::Request,
    caller: &RequestContext,
) -> Result<DeliveryResponse, ApplicationError> {
    let server = target.server();
    let kind = MediaResource::classify(&server.url, request.url());
    let mut response = deliver(state, target, kind, request, caller).await?;
    let measured =
        server.media_streaming_mode == MediaStreamingMode::Proxy && response.status.is_success();
    if let Some(session) = target.session().filter(|_| measured) {
        if let DeliveryBody::Stream(body) = response.body {
            let length = response.headers.get(hyper::header::CONTENT_LENGTH);
            let length = length.and_then(|length| length.to_str().ok()?.parse().ok());
            let body = state.bandwidth.metered(session, server, length, body);
            response.body = DeliveryBody::Stream(Box::pin(body));
        }
    }
    Ok(response)
}

/// Apply the selected server's delivery mode to one classified resource.
async fn deliver(
    state: &MediaServices,
    target: &AuthorizedTarget,
    kind: MediaResource,
    request: reqwest::Request,
    caller: &RequestContext,
) -> Result<DeliveryResponse, ApplicationError> {
    let server = target.server();
    let mode = server.media_streaming_mode;
    debug!(?kind, ?mode, server = %server.name, path = request.url().path(), "Delivering media");
    match mode {
        MediaStreamingMode::Redirect => {
            refuse_segment_relay(kind)?;
            let url = request.url().clone();
            let token = JellyfinAuthorization::token_from_request(&request);
            if kind.is_progressive() {
                return Ok(delivery::redirect(url, token.as_deref())?);
            }
            let hls = hls_context(state, server, caller)
                .await
                .direct_media(token.as_deref());
            let response = delivery::proxy(&state.hls_client, &hls, request).await?;
            direct_response(kind, url, token.as_deref(), response)
        }
        MediaStreamingMode::Proxy => {
            let client = if kind.is_progressive() {
                &state.streaming_reqwest_client
            } else {
                &state.hls_client
            };
            let hls = hls_context(state, server, caller).await;
            Ok(delivery::proxy(client, &hls, request).await?)
        }
    }
}

/// Playlist links carry the caller's proxy token. An unrecognized or
/// passthrough backend token is not a proxy credential.
async fn hls_context<'a>(
    state: &'a MediaServices,
    server: &'a Server,
    caller: &'a RequestContext,
) -> HlsContext<'a> {
    let user = caller.user();
    let proxy_key = user
        .and(caller.authorization())
        .and_then(|auth| auth.token_ref());
    HlsContext::new(
        &state.translation.url_processor,
        server,
        proxy_key,
        user.filter(|_| proxy_key.is_some())
            .map(|user| user.id.as_str()),
        state.config.read().await.timeout,
    )
}

/// Redirect mode never relays an HLS segment. Current playlists link segments to
/// the backend, so only a player with a stale playlist asks the proxy for one.
pub(crate) fn refuse_segment_relay(kind: MediaResource) -> Result<(), ApplicationError> {
    if kind != MediaResource::Segment {
        return Ok(());
    }
    Err(
        ApplicationError::InvalidInput("direct HLS segment required")
            .at(FailureStage::ResourceLookup),
    )
}

/// Never relay a binary media body in Redirect mode. Universal audio may
/// negotiate a progressive file even when the player requested HLS.
fn direct_response(
    kind: MediaResource,
    url: url::Url,
    token: Option<&str>,
    response: DeliveryResponse,
) -> Result<DeliveryResponse, ApplicationError> {
    if !matches!(response.body, DeliveryBody::Stream(_)) {
        return Ok(response);
    }
    let media = delivery::is_media_body(&response.headers);
    match kind {
        MediaResource::Universal if media && response.status.is_success() => {
            Ok(delivery::redirect(url, token)?)
        }
        MediaResource::Subtitle | MediaResource::Sidecar if !media => Ok(response),
        _ => Err(ApplicationError::InvalidUpstreamPayload(
            "unexpected HLS media body",
        )),
    }
}

/// Resolve file ownership and apply the same delivery policy as progressive playback.
/// Downloads stay out of the connection speed estimates.
pub(crate) async fn get_download(
    state: &MediaServices,
    operation: OperationRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let target = operation.resolve_target(state).await?.target;
    let request = operation.build_for(state, &target).await?;
    let kind = MediaResource::Progressive;
    deliver(state, &target, kind, request, &operation.context).await
}

pub(crate) async fn get_video_resource(
    state: &MediaServices,
    mut operation: OperationRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let media = bind_media(state, &mut operation, SelectionPolicy::Resource).await?;
    let request = operation.build_for(state, &media.target).await?;
    deliver_media(state, &media.target, request, &operation.context).await
}

pub(crate) async fn get_stream(
    state: &MediaServices,
    mut operation: OperationRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let media = bind_media(state, &mut operation, SelectionPolicy::Direct).await?;
    let request = operation.build_for(state, &media.target).await?;
    let original_item_id = extract_stream_item_id(request.url().path()).map(BackendItemId::from);
    let response = deliver_media(state, &media.target, request, &operation.context).await?;
    if media.binding.is_none() {
        PlaybackLifecycle::new(&state.playback_registry)
            .direct_stream(
                response.status,
                media.session.as_ref(),
                media.item.as_ref(),
                operation
                    .context
                    .user()
                    .map(|user| ViewerId::from(user.id.as_str()))
                    .as_ref(),
                media.target.server().id,
                original_item_id,
            )
            .await;
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::playback::target::matching_session as matching_play_session;
    use crate::servers::storage::Server;
    use crate::test_support::MediaFixture;
    use hyper::StatusCode;
    use jellyswarrm_media::ServerId;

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
        let hls = HlsContext::new(&state.translation.url_processor, &server, None, None, 5);
        let request = reqwest::Request::new(
            reqwest::Method::GET,
            "ftp://upstream/Videos/item/stream?ApiKey=private-credential"
                .parse()
                .unwrap(),
        );
        let error = match delivery::proxy(&client, &hls, request).await {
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
