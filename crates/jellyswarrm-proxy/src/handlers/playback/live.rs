//! Open, refresh and close live TV streams. The play session or live stream the
//! request names decides the backend; there is no default.
use std::sync::Arc;

use axum::{
    extract::State,
    response::{IntoResponse, Response},
    Json,
};
use jellyswarrm_media::{MediaSource, VirtualItemId};
use serde_json::Value;

use crate::{
    details::sources::record_playback_sources,
    domain::user_id::UserId,
    error::ApplicationError,
    handlers::playback::{negotiation::publish, target},
    playback::{PlaybackRegistry, PreparedLiveStream},
    protocol::{
        body::{id_field, set_json_body},
        url::{matches_case_insensitive, play_session_id, query_values, remove_query, single},
    },
    request::{ClientRequest, SignedIn},
    servers::Server,
    services::Services,
    upstream::{execute_json_request, execute_status},
};

/// Replace a source's live stream ID by the proxy's own, also in its URLs. It
/// works for the client once the returned stream is published.
pub(super) async fn prepare_live_source(
    registry: &PlaybackRegistry,
    source: &mut Value,
    user: &str,
    server: &Server,
) -> Option<Arc<PreparedLiveStream>> {
    let (_, original) = source
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("LiveStreamId"))?;
    let original = original.as_str().filter(|id| !id.is_empty())?;
    let live = registry
        .prepare_live_binding(&original.into(), &user.into(), server.id)
        .await;
    rewrite_live_id(source, live.virtual_id());
    Some(live)
}

fn rewrite_live_id(value: &mut Value, id: &str) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if key.eq_ignore_ascii_case("LiveStreamId") {
                    *value = id.into();
                } else if matches_case_insensitive(
                    key,
                    &["TranscodingUrl", "StreamUrl", "DeliveryUrl"],
                ) {
                    if let Some(url) = value.as_str().and_then(|url| url_with_live_id(url, id)) {
                        *value = url.into();
                    }
                } else {
                    rewrite_live_id(value, id);
                }
            }
        }
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| rewrite_live_id(value, id)),
        _ => {}
    }
}

fn url_with_live_id(url: &str, id: &str) -> Option<String> {
    let (path, query) = url.split_once('?')?;
    let mut pairs = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let is_live_id = key.eq_ignore_ascii_case("LiveStreamId");
        pairs.append_pair(&key, if is_live_id { id } else { &value });
    }
    Some(format!("{path}?{}", pairs.finish()))
}

/// A signed-in viewer's request with its JSON body.
struct LiveRequest {
    inner: ClientRequest,
    viewer: UserId,
    body: Value,
}

impl LiveRequest {
    async fn read(state: &Services, inner: ClientRequest) -> Result<Self, ApplicationError> {
        inner.validate_access(state, inner.http.url()).await?;
        let scope = inner.context.access_scope();
        let scope = scope.ok_or(ApplicationError::Unauthenticated("live viewer"))?;
        let body = inner.http.body().and_then(|body| body.as_bytes());
        let body: Value = match body.filter(|bytes| !bytes.is_empty()) {
            Some(bytes) => {
                serde_json::from_slice(bytes).map_err(ApplicationError::InvalidRequestJson)?
            }
            None => serde_json::json!({}),
        };
        if !body.is_object() {
            return Err(ApplicationError::InvalidInput(
                "live body must be an object",
            ));
        }
        Ok(Self {
            viewer: scope.user_id().into(),
            inner,
            body,
        })
    }

    fn field(&self, name: &str) -> Result<Option<String>, ApplicationError> {
        field(self.inner.http.url(), &self.body, name)
    }

    /// Name the identities in both places Jellyfin reads them from.
    fn set_fields(&mut self, ids: &[(&str, &str)]) -> Result<(), ApplicationError> {
        let names: Vec<_> = ids.iter().map(|(name, _)| *name).collect();
        let url = self.inner.http.url_mut();
        remove_query(url, &names);
        url.query_pairs_mut().extend_pairs(ids);
        if let Some(body) = self.body.as_object_mut() {
            body.retain(|key, _| !matches_case_insensitive(key, &names));
            let ids = ids.iter();
            body.extend(ids.map(|(name, id)| ((*name).to_owned(), (*id).into())));
        }
        set_json_body(&mut self.inner.http, &self.body)
    }
}

/// Jellyfin reads the query before the field of the same name in the body.
fn field(url: &url::Url, body: &Value, name: &str) -> Result<Option<String>, ApplicationError> {
    match single(query_values(url, name), "conflicting live query fields")? {
        Some(id) => Ok(Some(id.into_owned())),
        None => id_field(body, name),
    }
}

/// `/LiveStreams/MediaInfo` and `/LiveStreams/Close`.
pub(crate) async fn refresh_or_close(
    State(state): State<Services>,
    SignedIn(request): SignedIn,
) -> Result<Response, ApplicationError> {
    let mut request = LiveRequest::read(&state, request).await?;
    let id = request.field("LiveStreamId")?;
    let id = id.ok_or(ApplicationError::InvalidInput("missing live stream ID"))?;
    let registry = &state.playback_registry;
    let live = registry
        .live_binding(&id.as_str().into(), &request.viewer)
        .await
        .ok_or(ApplicationError::InvalidInput("unknown live stream"))?;
    let target = request.inner.context.target(live.server_id)?;
    request.set_fields(&[("LiveStreamId", &id)])?;
    let upstream = request.inner.build_for(&state, &target).await?;
    let path = request.inner.http.url().path().trim_end_matches('/');
    if path.to_ascii_lowercase().ends_with("/close") {
        let status = execute_status(&state.reqwest_client, upstream).await?;
        if status.is_success() {
            registry
                .close_live_binding(&id.as_str().into(), &request.viewer)
                .await;
        }
        return Ok(status.into_response());
    }
    let mut response = execute_json_request(&state.reqwest_client, upstream).await?;
    let token = request.inner.context.token();
    let translation = &state.translation;
    translation
        .to_client(&mut response, target.server(), token)
        .await?;
    rewrite_live_id(&mut response, &id);
    Ok(Json(response).into_response())
}

/// `/LiveStreams/Open`. The open token only means something to the backend that
/// negotiated it, and to the copy it was negotiated for.
pub(crate) async fn open(
    State(state): State<Services>,
    SignedIn(request): SignedIn,
) -> Result<Json<Value>, ApplicationError> {
    let mut request = LiveRequest::read(&state, request).await?;
    let session_id = match play_session_id(request.inner.http.url())? {
        Some(id) => Some(id),
        None => request.field("PlaySessionId")?.map(Into::into),
    };
    let session_id = session_id.ok_or(ApplicationError::InvalidInput(
        "missing live playback session",
    ))?;
    let item = request.field("ItemId")?;
    let item = item.ok_or(ApplicationError::InvalidInput("missing live item"))?;
    let item = VirtualItemId::from(item).normalized();
    let registry = &state.playback_registry;
    let playing = target::play_session(registry, &item, Some(&session_id), &request.viewer, false);
    let playing = playing.await?.ok_or(ApplicationError::InvalidInput(
        "unknown live playback session",
    ))?;
    let target = request.inner.context.target(playing.server_id)?;
    let server = target.server();
    let original_item = playing.original_item_id.as_ref();
    let original_item = original_item.ok_or(ApplicationError::InvalidInput(
        "missing bound upstream item",
    ))?;
    let media = &state.media_storage;
    let copy = media
        .get_media_mapping_by_original(original_item, server.id)
        .await?
        .ok_or(ApplicationError::InvalidInput("unknown bound member"))?;
    let generation = media.begin_media_reconciliation().await?;

    remove_query(request.inner.http.url_mut(), &["SessionId"]);
    let viewer = request.viewer.clone();
    request.set_fields(&[
        ("ItemId", copy.virtual_media_id.as_str()),
        ("PlaySessionId", session_id.as_str()),
        ("UserId", viewer.as_str()),
    ])?;
    let upstream = request.inner.build_for(&state, &target).await?;
    let mut response: Value = execute_json_request(&state.reqwest_client, upstream).await?;
    let token = request.inner.context.token();
    let translation = &state.translation;
    translation.to_client(&mut response, server, token).await?;

    // One source, where PlaybackInfo has a list.
    let mut source = response
        .get_mut("MediaSource")
        .map(Value::take)
        .unwrap_or_default();
    let live = prepare_live_source(registry, &mut source, request.viewer.as_str(), server).await;
    let source: MediaSource =
        serde_json::from_value(source).map_err(ApplicationError::InvalidUpstreamJson)?;
    let mut sources = vec![source];
    record_playback_sources(
        media,
        &item,
        server,
        original_item,
        generation,
        &mut sources,
    )
    .await?;
    let source = sources.first().ok_or(ApplicationError::Unavailable)?;
    response["MediaSource"] =
        serde_json::to_value(source).map_err(ApplicationError::Serialization)?;
    publish(registry, &playing, &sources, live.as_slice()).await?;
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(query: &str) -> reqwest::Request {
        reqwest::Request::new(
            reqwest::Method::POST,
            format!("http://localhost/LiveStreams/Open{query}")
                .parse()
                .unwrap(),
        )
    }

    #[test]
    fn query_field_takes_precedence_over_conflicting_body_fields() {
        let request = request("?LiveStreamId=query&livestreamid=query");
        assert_eq!(
            field(
                request.url(),
                &json!({"LiveStreamId": "body", "livestreamid": "other"}),
                "LiveStreamId",
            )
            .unwrap(),
            Some("query".into()),
        );
    }

    #[test]
    fn conflicting_query_values_are_rejected_before_body_fallback() {
        assert!(matches!(
            field(
                request("?LiveStreamId=one&livestreamid=two").url(),
                &json!({"LiveStreamId": "body"}),
                "LiveStreamId",
            )
            .unwrap_err(),
            ApplicationError::InvalidInput(_)
        ));
    }

    #[test]
    fn body_fields_are_case_insensitive_and_ignore_null_but_reject_conflicts() {
        let request = request("");
        assert_eq!(
            field(
                request.url(),
                &json!({"LiveStreamId": null, "livestreamid": "body"}),
                "LiveStreamId",
            )
            .unwrap(),
            Some("body".into()),
        );
        assert!(matches!(
            field(
                request.url(),
                &json!({"LiveStreamId": "one", "livestreamid": "two"}),
                "LiveStreamId",
            )
            .unwrap_err(),
            ApplicationError::InvalidInput(_)
        ));
    }
}
