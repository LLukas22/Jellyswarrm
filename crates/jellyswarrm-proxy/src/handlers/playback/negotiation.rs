//! `Items/{id}/PlaybackInfo`: which versions of an item can play, and how.
//!
//! `choose` picks the backend and copy, the backend negotiates, and `publish`
//! remembers what the answer named, so `resources` can serve it.
use std::{borrow::Cow, sync::Arc};

use axum::{extract::State, Json};
use jellyswarrm_media::{MediaSource, VirtualItemId};
use serde_json::Value;
use tracing::{debug, error, info, warn};

use crate::{
    auth::service::AuthorizationSession,
    details::sources::record_playback_sources,
    domain::ids::{BackendItemId, PlaybackSessionId},
    error::ApplicationError,
    handlers::playback::{
        live::prepare_live_source,
        preference::{self, EpisodeSeries},
        resources::extract_stream_item_id,
        target::PlaybackIntent,
    },
    media::storage::MediaStorageService,
    playback::{PlaybackRegistry, PlaybackSession, PreparedLiveStream},
    protocol::{
        body::{payload_from_request, set_json_body},
        models::{PlaybackRequest, PlaybackResponse},
        url::{contains_id, matches_case_insensitive, query_values, remove_query, replace_path_id},
    },
    request::{caller::AuthorizedTarget, ClientRequest},
    servers::Server,
    services::Services,
    translation::delivery_urls::parse_delivery_url,
    upstream::{execute_json_request, response_json_to_payload},
};

pub(crate) async fn playback_info(
    State(state): State<Services>,
    mut input: ClientRequest,
) -> Result<Json<PlaybackResponse>, ApplicationError> {
    let state = &state;
    let own_version = drop_merged_sources(state, &mut input).await?;
    let default = input.resolve_target(state).await?;
    if default.session().is_none() {
        return Err(ApplicationError::Unauthenticated("playback"));
    }
    let has_body = input.http.method() != reqwest::Method::GET;
    let mut payload = PlaybackRequest::default();
    if has_body {
        payload = payload_from_request(&input.http)?;
        if payload.device_profile.is_none() {
            warn!("Got playback request from client without device profile. Transcoding will be enforced!");
        }
    }
    let item = contains_id(input.http.url(), "Items")
        .map(VirtualItemId::from)
        .ok_or(ApplicationError::InvalidInput("missing playback item"))?;
    let generation = state.media_storage.begin_media_reconciliation().await?;
    let choice = choose(state, &mut input, &mut payload, &item, default, own_version).await?;

    let server = choice.target.server();
    let session = choice.target.session();
    let session = session.ok_or(ApplicationError::Unauthenticated("playback"))?;
    if has_body {
        // Whoever the client names, it plays with this session.
        payload.user_id = payload.user_id.map(|_| session.user_id.clone().into());
        set_json_body(&mut input.http, &payload)?;
    } else {
        *input.http.body_mut() = None;
        let headers = input.http.headers_mut();
        headers.remove(reqwest::header::CONTENT_LENGTH);
    }
    debug!(server_id = %server.id, "Forwarding playback negotiation");
    let request = input.build_for(state, &choice.target).await?;
    let original_item = contains_id(request.url(), "Items")
        .map(BackendItemId::from)
        .ok_or(ApplicationError::InvalidInput(
            "missing upstream playback item",
        ))?;
    let mut response: PlaybackResponse = execute_json_request(&state.reqwest_client, request)
        .await
        .inspect_err(|error| error!("Failed to get playback info: {error:?}"))?;
    // Jellyfin reports NotAllowed or NoCompatibleStream with status 200 and no
    // play session. The client shows the reason, nothing can be played.
    let refused = response
        .extra
        .get("ErrorCode")
        .is_some_and(Value::is_string);
    if refused && response.media_sources.is_empty() {
        return Ok(Json(response));
    }
    let session_id =
        response
            .play_session_id
            .as_deref()
            .ok_or(ApplicationError::InvalidUpstreamPayload(
                "missing playback session ID",
            ))?;
    let playing = PlaybackSession {
        session_id: session_id.into(),
        item_id: item.clone(),
        user_id: session.user_id.clone(),
        server_id: server.id,
        original_item_id: Some(original_item.clone()),
    };
    if choice.own_version {
        keep_own_source(&mut response.media_sources, &original_item);
    }
    let token = input.context.token();
    let mut live = to_proxy_ids(&mut response, state, server, session, token).await?;
    record_playback_sources(
        &state.media_storage,
        &item,
        server,
        &original_item,
        generation,
        &mut response.media_sources,
    )
    .await?;
    let answer = serde_json::to_value(&response).map_err(ApplicationError::Serialization)?;
    // Recording can drop outdated versions. Only publish what the client sees.
    live.retain(|stream| advertises_live_stream(&answer, stream.virtual_id()));
    let sources = &response.media_sources;
    publish(&state.playback_registry, &playing, sources, &live).await?;

    let bandwidth = &state.bandwidth;
    bandwidth.negotiated(session, server, &playing.session_id, sources);
    if choice.starts_playback && !sources.is_empty() {
        if let Some(series) = &choice.series {
            series.remember(state, server.id).await;
        }
        if choice.named_version {
            preference::remember_choice(state, &input.context, &item, server.id).await;
        }
    }
    debug!(server_id = %server.id, source_count = sources.len(), "Playback negotiation completed");
    if let Some(token) = token {
        let sessions = &state.client_sessions;
        sessions.cache_media_response(token, &answer).await;
    }
    Ok(Json(response))
}

/// Where an item will play, and what the client said about it.
struct Choice {
    target: AuthorizedTarget,
    series: Option<EpisodeSeries>,
    /// The viewer picked this version, not the proxy.
    named_version: bool,
    /// The client asked for the item's own version, not for all of them.
    own_version: bool,
    /// Not a preview. Clients that leave `IsPlayback` out report it later.
    starts_playback: bool,
}

/// Pick the backend and point the request at its copy of the item.
async fn choose(
    state: &Services,
    input: &mut ClientRequest,
    payload: &mut PlaybackRequest,
    item: &VirtualItemId,
    mut default: AuthorizedTarget,
    mut own_version: bool,
) -> Result<Choice, ApplicationError> {
    let mut source = selected_source(&input.http, payload);
    if let Some(source) = &source {
        own_version |= is_merged(&state.media_storage, source).await?;
    }
    if own_version {
        source = None;
        payload.media_source_id = None;
        remove_query(input.http.url_mut(), &["MediaSourceId"]);
    }
    let named_version = source
        .as_ref()
        .is_some_and(|source| !source.as_str().trim().is_empty());
    let first = |name| query_values(input.http.url(), name).next();
    let starts_playback = first("IsPlayback")
        .and_then(|value| value.to_ascii_lowercase().parse().ok())
        .or(payload.is_playback)
        == Some(true);

    let context = &input.context;
    let series = EpisodeSeries::of(state, context, item).await?;
    if !named_version {
        let ticks = first("StartTimeTicks")
            .and_then(|value| value.parse().ok())
            .or(payload.start_time_ticks)
            .unwrap_or(0);
        let start = preference::preferred_start(state, context, item, ticks, series.as_ref());
        if let Some((target, version)) = start.await? {
            default = target;
            payload.media_source_id = version.as_ref().map(|id| id.as_str().to_owned());
            source = version;
        }
    }
    let intent = PlaybackIntent {
        item,
        source: source.as_ref(),
        binding: None,
    };
    let selected = intent.select(state, context, default, false).await?;
    if let Some(copy) = selected.member {
        let url = replace_path_id(input.http.url(), "Items", copy.virtual_media_id.as_str());
        *input.http.url_mut() =
            url.ok_or(ApplicationError::InvalidInput("missing playback item path"))?;
    }
    Ok(Choice {
        target: selected.backend,
        series,
        named_version,
        own_version,
        starts_playback,
    })
}

/// Jellyfin Web names an item's own ID as the version when it carries track
/// preferences into the next queued item, and the started card's ID when it
/// plays a Continue Watching episode from the series' episode list. For a merged
/// item that means the default version of whichever copy plays, not a version of
/// its own. Drop such an ID before routing, which would reject it as unknown.
async fn drop_merged_sources(
    state: &Services,
    input: &mut ClientRequest,
) -> Result<bool, ApplicationError> {
    let url = input.http.url();
    let sources: Vec<_> = query_values(url, "MediaSourceId")
        .map(|value| VirtualItemId::from(value.as_ref()))
        .collect();
    for source in &sources {
        if !is_merged(&state.media_storage, source).await? {
            return Ok(false);
        }
    }
    if !sources.is_empty() {
        remove_query(input.http.url_mut(), &["MediaSourceId"]);
    }
    Ok(!sources.is_empty())
}

async fn is_merged(
    media: &MediaStorageService,
    id: &VirtualItemId,
) -> Result<bool, ApplicationError> {
    Ok(media.get_media_version_group(id).await?.is_some())
}

/// Jellyfin reads the query before the field of the same name in the body.
pub(super) fn selected_source(
    request: &reqwest::Request,
    payload: &PlaybackRequest,
) -> Option<VirtualItemId> {
    query_values(request.url(), "MediaSourceId")
        .next()
        .map(Cow::into_owned)
        .or_else(|| payload.media_source_id.clone())
        .map(VirtualItemId::from)
}

/// Returns the live streams in the answer. `publish` makes them usable.
async fn to_proxy_ids(
    response: &mut PlaybackResponse,
    state: &Services,
    server: &Server,
    session: &AuthorizationSession,
    token: Option<&str>,
) -> Result<Vec<Arc<PreparedLiveStream>>, ApplicationError> {
    let mut json = serde_json::to_value(&*response).map_err(ApplicationError::Serialization)?;
    let mut live = Vec::new();
    for source in json["MediaSources"].as_array_mut().into_iter().flatten() {
        let registry = &state.playback_registry;
        live.extend(prepare_live_source(registry, source, &session.user_id, server).await);
    }
    state
        .translation
        .to_client(&mut json, server, token)
        .await?;
    *response = response_json_to_payload(json)?;
    Ok(live)
}

/// Keep only the source the item itself plays by default. Otherwise Jellyfin Web
/// may select a different version with other tracks.
fn keep_own_source(sources: &mut Vec<MediaSource>, item: &BackendItemId) {
    let item = item.normalized();
    let own = sources
        .iter()
        .position(|source| jellyswarrm_media::normalize_media_id(&source.id) == item.as_str())
        .unwrap_or(0);
    if own < sources.len() {
        sources.swap(0, own);
        sources.truncate(1);
    }
}

fn advertises_live_stream(response: &Value, id: &str) -> bool {
    let sources = response["MediaSources"].as_array().into_iter().flatten();
    sources
        .filter_map(Value::as_object)
        .flatten()
        .any(|(key, value)| key.eq_ignore_ascii_case("LiveStreamId") && value == id)
}

/// The client may now request everything `sources` names. Point its live streams,
/// and every session and item ID in it, at the backend that plays them.
pub(super) async fn publish(
    registry: &PlaybackRegistry,
    playing: &PlaybackSession,
    sources: &[MediaSource],
    live: &[Arc<PreparedLiveStream>],
) -> Result<(), ApplicationError> {
    if !registry.commit_live_streams(live).await {
        // The client closed one of them in the meantime.
        return Err(ApplicationError::Unavailable);
    }
    info!(item = %playing.item_id.as_str(), server_id = %playing.server_id, "Tracking play session");
    for source in sources {
        let (session_ids, item_ids) = named_ids(source, playing);
        for session_id in &session_ids {
            for item_id in &item_ids {
                let alias = PlaybackSession {
                    session_id: session_id.clone(),
                    item_id: item_id.clone(),
                    original_item_id: None,
                    ..playing.clone()
                };
                registry.add_session(alias).await;
            }
        }
    }
    registry.add_session(playing.clone()).await;
    if let Some(original) = &playing.original_item_id {
        let (session, viewer) = (&playing.session_id, &playing.user_id);
        registry
            .bind_original_item(session, viewer, playing.server_id, original)
            .await;
    }
    Ok(())
}

/// The session and item IDs a player can use for `source`: its own, and those in
/// its stream, subtitle and attachment URLs.
fn named_ids(
    source: &MediaSource,
    playing: &PlaybackSession,
) -> (Vec<PlaybackSessionId>, Vec<VirtualItemId>) {
    let mut sessions = vec![playing.session_id.clone()];
    let mut items = vec![VirtualItemId::from(source.id.as_str())];
    let streams = source.media_streams.iter().flatten();
    let attachments = source.media_attachments.iter().flatten();
    let urls = [&source.transcoding_url, &source.stream_url]
        .into_iter()
        .map(Option::as_deref)
        .chain(streams.map(|stream| stream.delivery_url.as_deref()))
        .chain(attachments.map(|file| file.get("DeliveryUrl").and_then(Value::as_str)));
    for (url, _) in urls.flatten().filter_map(parse_delivery_url) {
        let session = url.query_pairs().find(|(key, id)| {
            matches_case_insensitive(key, &["PlaySessionId", "SessionId"]) && !id.is_empty()
        });
        if let Some((_, id)) = session {
            push_unique(&mut sessions, id.as_ref().into());
        }
        if let Some(id) = extract_stream_item_id(url.path()) {
            push_unique(&mut items, id.into());
        }
    }
    (sessions, items)
}

fn push_unique<T: PartialEq>(values: &mut Vec<T>, value: T) {
    if !values.contains(&value) {
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use jellyswarrm_media::ServerId;
    use serde_json::json;

    use super::*;

    fn playing() -> PlaybackSession {
        PlaybackSession {
            session_id: "session-1".into(),
            item_id: "item".into(),
            user_id: "user-1".into(),
            server_id: ServerId::new(1),
            original_item_id: Some("backend-item".into()),
        }
    }

    #[tokio::test]
    async fn live_commit_reports_invalidation_without_consuming_shared_reservations() {
        let registry = PlaybackRegistry::new();
        let server = ServerId::new(1);
        let first = registry
            .prepare_live_stream("backend-live", "viewer", server)
            .await;
        let shared = registry
            .prepare_live_stream("backend-live", "viewer", server)
            .await;
        assert!(Arc::ptr_eq(&first, &shared));
        for plan in [&first, &shared] {
            let published = publish(&registry, &playing(), &[], std::slice::from_ref(plan)).await;
            assert!(published.is_ok());
        }
        registry
            .close_live_binding(&first.virtual_id().into(), &"viewer".into())
            .await;
        let refused = publish(&registry, &playing(), &[], &[shared]).await;
        assert!(refused.is_err());
        let closed = registry.live_stream(first.virtual_id(), "viewer").await;
        assert!(closed.is_none());
    }

    #[tokio::test]
    async fn track_play_session_tracks_media_source_and_transcoding_url_ids() {
        let registry = PlaybackRegistry::new();
        let source: MediaSource = serde_json::from_value(json!({
            "Id": "media-source-id",
            "TranscodingUrl": "/Videos/video-resource-id/master.m3u8?PlaySessionId=session-1"
        }))
        .unwrap();

        publish(&registry, &playing(), &[source], &[])
            .await
            .unwrap();

        let source_session = registry
            .get_session_by_session_and_item_id("session-1", "media-source-id")
            .await
            .unwrap();
        let video_session = registry
            .get_session_by_session_and_item_id("session-1", "video-resource-id")
            .await
            .unwrap();

        assert_eq!(source_session.server_id, ServerId::new(1));
        assert_eq!(video_session.server_id, ServerId::new(1));
    }

    #[tokio::test]
    async fn track_play_session_tracks_embedded_url_session_ids_and_resource_ids() {
        let registry = PlaybackRegistry::new();
        let source: MediaSource = serde_json::from_value(json!({
            "Id": "media-source-id",
            "StreamUrl": "/Audio/audio-resource-id/universal?PlaySessionId=audio-session",
            "MediaStreams": [
                {
                    "Index": 3,
                    "Type": "Subtitle",
                    "DeliveryUrl": "/Videos/subtitle-resource-id/media-source-id/Subtitles/3/0/Stream.ass?PlaySessionId=subtitle-session"
                }
            ],
            "MediaAttachments": [
                {
                    "DeliveryUrl": "/Videos/attachment-resource-id/media-source-id/Attachments/5?SessionId=attachment-session"
                }
            ]
        }))
        .unwrap();

        publish(&registry, &playing(), &[source], &[])
            .await
            .unwrap();

        for session_id in [
            "session-1",
            "audio-session",
            "subtitle-session",
            "attachment-session",
        ] {
            for item_id in [
                "media-source-id",
                "audio-resource-id",
                "subtitle-resource-id",
                "attachment-resource-id",
            ] {
                assert!(
                    registry
                        .get_session_by_session_and_item_id(session_id, item_id)
                        .await
                        .is_some(),
                    "missing tracked session {session_id} for item {item_id}"
                );
            }
        }
    }
}
