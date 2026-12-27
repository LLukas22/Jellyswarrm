//! Delivery/resource selection before target-bound request construction.
use axum::extract::State;
use jellyswarrm_media::VirtualItemId;
use tracing::debug;

use crate::{
    config::MediaStreamingMode,
    domain::ids::{BackendItemId, PlaybackSessionId},
    error::ApplicationError,
    handlers::playback::target::{self, PlaybackIntent},
    playback::PlaybackSession,
    protocol::{
        caller::JellyfinAuthorization,
        media::MediaResource,
        url::{play_session_id, replace_path_id, selected_media_source},
    },
    request::{
        caller::{AuthorizedTarget, RequestContext},
        ClientRequest,
    },
    servers::Server,
    services::Services,
    translation::delivery_urls::Viewer,
    upstream::{
        delivery::{self, DeliveryBody, DeliveryResponse},
        hls::HlsContext,
    },
};

pub(crate) fn extract_stream_item_id(path: &str) -> Option<&str> {
    let mut segments = path.trim_matches('/').split('/');

    while let Some(segment) = segments.next() {
        if segment.eq_ignore_ascii_case("Videos") || segment.eq_ignore_ascii_case("Audio") {
            return segments.next().filter(|segment| !segment.is_empty());
        }
    }

    None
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
/// the selected copy, so translation cannot choose a different one. `known_owner`
/// refuses media whose backend the URL does not identify, or that is offline.
async fn bind_media(
    state: &Services,
    operation: &mut ClientRequest,
    known_owner: bool,
) -> Result<BoundMedia, ApplicationError> {
    let selected = operation.select_backend(state).await?;
    let named = selected.named;
    let initial = operation
        .authorize_target(state, selected.server, selected.session)
        .await?;
    let url = operation.http.url();
    let item = extract_stream_item_id(url.path()).map(VirtualItemId::from);
    let session = play_session_id(url)?;
    let source = selected_media_source(url)?;
    let binding = match (&item, operation.context.user()) {
        (Some(item), Some(user)) => {
            let registry = &state.playback_registry;
            target::play_session(registry, item, session.as_ref(), &user.id, source.is_some())
                .await?
        }
        _ => None,
    };
    // A resource needs a bound session, or an item on the server the URL names.
    let owner_known = binding.is_some() || (item.is_some() && named);
    if known_owner && !owner_known {
        return Err(ApplicationError::NotFound("resource owner"));
    }

    // Live TV files name no library item.
    let unnamed = VirtualItemId::from("");
    let intent = PlaybackIntent {
        item: item.as_ref().unwrap_or(&unnamed),
        source: source.as_ref(),
        binding: binding.as_ref(),
    };
    let context = &operation.context;
    let selected = intent.select(state, context, initial, known_owner).await;
    let selected = selected.map_err(|error| match error {
        // Players keep repeating a request that got a 503.
        ApplicationError::Unavailable => ApplicationError::NotFound("media owner"),
        error => error,
    })?;
    if let Some(member) = selected.member {
        let (url, member) = (operation.http.url(), member.virtual_media_id.as_str());
        let url = ["Videos", "Audio"]
            .iter()
            .find_map(|tag| replace_path_id(url, tag, member));
        if let Some(url) = url {
            *operation.http.url_mut() = url;
        }
    }
    Ok(BoundMedia {
        item,
        session,
        binding,
        target: selected.backend,
    })
}

/// Deliver a playback resource and measure the media bytes the proxy relays.
async fn deliver_media(
    state: &Services,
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
    state: &Services,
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
                return delivery::redirect(url, token.as_deref());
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
            delivery::proxy(client, &hls, request).await
        }
    }
}

/// Playlist links carry the caller's proxy token. An unrecognized or
/// passthrough backend token is not a proxy credential.
async fn hls_context<'a>(
    state: &'a Services,
    server: &'a Server,
    caller: &'a RequestContext,
) -> HlsContext<'a> {
    let viewer = caller.user().zip(caller.token());
    let viewer = viewer.map(|(user, token)| Viewer {
        user_id: user.id.as_str(),
        token,
    });
    let timeout = state.config.read().await.timeout;
    HlsContext::new(&state.translation, server, viewer, timeout)
}

/// Redirect mode never relays an HLS segment. Current playlists link segments to
/// the backend, so only a player with a stale playlist asks the proxy for one.
pub(crate) fn refuse_segment_relay(kind: MediaResource) -> Result<(), ApplicationError> {
    if kind != MediaResource::Segment {
        return Ok(());
    }
    Err(ApplicationError::NotFound("relayed HLS segment"))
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
            delivery::redirect(url, token)
        }
        MediaResource::Subtitle | MediaResource::Sidecar if !media => Ok(response),
        _ => Err(ApplicationError::InvalidUpstreamPayload(
            "unexpected HLS media body",
        )),
    }
}

/// The original file. Downloads stay out of the connection speed estimates.
pub(crate) async fn download(
    State(state): State<Services>,
    request: ClientRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let target = request.resolve_target(&state).await?;
    let upstream = request.build_for(&state, &target).await?;
    let kind = MediaResource::Progressive;
    deliver(&state, &target, kind, upstream, &request.context).await
}

/// Playlists, segments, subtitles and other files that belong to a stream.
pub(crate) async fn resource(
    State(state): State<Services>,
    mut request: ClientRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let media = bind_media(&state, &mut request, true).await?;
    let upstream = request.build_for(&state, &media.target).await?;
    deliver_media(&state, &media.target, upstream, &request.context).await
}

/// The stream a player opens first.
pub(crate) async fn stream(
    State(state): State<Services>,
    mut operation: ClientRequest,
) -> Result<DeliveryResponse, ApplicationError> {
    let state = &state;
    let media = bind_media(state, &mut operation, false).await?;
    let request = operation.build_for(state, &media.target).await?;
    let original_item_id = extract_stream_item_id(request.url().path()).map(BackendItemId::from);
    let response = deliver_media(state, &media.target, request, &operation.context).await?;
    // Bind an accepted stream before the client sees it, not once it has ended.
    let accepted = response.status.is_success() || response.status.is_redirection();
    if let (true, None, Some(session_id), Some(item_id), Some(user)) = (
        accepted,
        media.binding,
        media.session,
        media.item,
        operation.context.user(),
    ) {
        let session = PlaybackSession {
            session_id,
            item_id,
            user_id: user.id.clone(),
            server_id: media.target.server().id,
            original_item_id,
        };
        state.playback_registry.add_session(session).await;
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use hyper::StatusCode;

    use crate::{servers::storage::Server, test_support::MediaFixture};

    use super::*;

    async fn direct_fixture(
        mode: MediaStreamingMode,
    ) -> (
        MediaFixture,
        Server,
        RequestContext,
        String,
        wiremock::MockServer,
    ) {
        use crate::config::AppConfig;
        use crate::media::storage::MediaStorageService;
        use crate::persistence::MIGRATOR;
        use crate::servers::storage::ServerStorageService;
        use crate::test_support::viewer;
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
        let context = RequestContext::new(&original, None, Some(viewer()), None, None);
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
        let hls = HlsContext::new(&state.translation, &server, None, 5);
        let request = reqwest::Request::new(
            reqwest::Method::GET,
            "ftp://upstream/Videos/item/stream?ApiKey=private-credential"
                .parse()
                .unwrap(),
        );
        let error = match delivery::proxy(&client, &hls, request).await {
            Ok(_) => panic!("unsupported scheme must fail transport"),
            Err(error) => error,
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
        let operation = |session: &str| {
            ClientRequest::new(
                reqwest::Request::new(
                    reqwest::Method::GET,
                    format!("http://proxy.example/Videos/{item}/stream?PlaySessionId={session}")
                        .parse()
                        .unwrap(),
                ),
                RequestContext::new(
                    &reqwest::Request::new(
                        reqwest::Method::GET,
                        "http://proxy.example/".parse().unwrap(),
                    ),
                    None,
                    context.user().cloned(),
                    None,
                    None,
                ),
            )
        };
        wiremock::Mock::given(wiremock::matchers::path("/Videos/upstream-item/stream"))
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&upstream)
            .await;
        let failed = stream(State(state.services.clone()), operation("direct"))
            .await
            .unwrap();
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
        let delivered = stream(State(state.services.clone()), operation("direct"))
            .await
            .unwrap();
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
        let response = stream(State(state.services.clone()), ClientRequest::new(reqwest::Request::new(reqwest::Method::HEAD,
                format!("http://proxy.example/Audio/{item}/universal?PlaySessionId=redirect&Extension=kept").parse().unwrap()), context)).await.unwrap();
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
        let response = stream(State(state.services.clone()), ClientRequest::new(reqwest::Request::new(reqwest::Method::GET,
                format!("http://proxy.example/Audio/{item}/universal?PlaySessionId=hls&TranscodingProtocol=hls").parse().unwrap()), context)).await.unwrap();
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
}
