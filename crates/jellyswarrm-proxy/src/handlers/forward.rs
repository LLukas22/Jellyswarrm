//! Requests without a handler of their own in `router.rs` go to one backend:
//! pick it, translate the IDs on the way there and back, and pass the rest
//! through unchanged.
use axum::{
    body::Body,
    extract::{Request, State},
    response::{IntoResponse, Response},
    Json,
};
use hyper::{
    body::Bytes,
    header::{self, HeaderValue},
    Method, StatusCode,
};
use jellyswarrm_catalog::Projection;
use serde_json::Value;
use tracing::{debug, info, warn, Level};

use crate::{
    config::MediaStreamingMode,
    error::ApplicationError,
    handlers::{
        playback::{
            reports::{self, PlaybackReport},
            resources::refuse_segment_relay,
        },
        system,
    },
    index::{self, snapshots::DocumentIdentity},
    protocol::{
        media::MediaResource,
        url::{contains_id, is_id_like, query_list, replace_path_id},
    },
    request::{
        caller::AuthorizedTarget,
        route::{IndexRead, RouteKind, WriteEffect},
        ClientRequest, Incoming, SignedIn,
    },
    response::json_response,
    services::Services,
    upstream::{delivery::is_media_body, execute_json_request, remove_hop_by_hop_headers},
};

/// The fallback of the route table.
#[axum::debug_handler(state = crate::services::Services)]
pub(crate) async fn forward(
    State(state): State<Services>,
    incoming: Incoming,
    req: Request,
) -> Result<Response, ApplicationError> {
    if incoming.route.kind == RouteKind::LocalSession {
        return Ok(StatusCode::NOT_IMPLEMENTED.into_response());
    }
    if let Some(asset) = system::asset(req.uri().path()) {
        return Ok(asset);
    }
    if let Some(status) = incoming.refusal() {
        let path = req.uri().path();
        debug!(path, %status, "Not forwarding a request without a known token");
        return Ok(status.into_response());
    }
    let request = ClientRequest::collect(req, incoming, &state).await?;
    let read = request.route.index.as_ref();
    let counts = matches!(read, Some(IndexRead::Projection(Projection::Counts)));
    if counts && request.can_reuse_read() {
        // The item route only knows the usual spellings.
        let counts = index::get_item_counts(&state, request).await?;
        return Ok(Json(counts).into_response());
    }
    if let (Some(IndexRead::Listing(listing)), true) = (read, request.can_reuse_read()) {
        let listing = *listing;
        let listing = index::get_named_listing(&state, request, listing).await?;
        return Ok(listing.into_response());
    }
    if let Some(read) = read {
        if let Some(value) = index::try_index(&state, &request, read).await? {
            return Ok(Json(value).into_response());
        }
    }
    if let Some(nothing) = &request.route.without_items {
        if index::exceeds_limits(&state, &request).await? {
            return Ok(Json(nothing).into_response());
        }
    }
    let response = relay(&state, request).await?;
    Ok(response.map(Body::from))
}

/// Clients derive their automatic quality from this test. The backend has to
/// answer it, or a slow backend behind a fast proxy would get requests for
/// bitrates it cannot deliver. Only the reply to the client is timed here.
pub(crate) async fn bitrate_test(
    State(state): State<Services>,
    SignedIn(request): SignedIn,
) -> Result<Response, ApplicationError> {
    let get = request.http.method() == Method::GET;
    let size = request
        .http
        .url()
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("size"))
        .and_then(|(_, value)| value.parse().ok());
    let session = request.context.sessions().first();
    let session = session.map(|(session, _)| session.clone());
    // The previous reply ended when this request arrived, not when the backend
    // has answered it.
    if let Some(session) = &session {
        state.bandwidth.test_requested(session, size);
    }
    let mut response = relay(&state, request).await?;
    let Some(session) = session.filter(|_| get && response.status().is_success()) else {
        return Ok(response.map(Body::from));
    };
    let length = response.body().len().into();
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, length);
    Ok(response.map(|body| Body::from_stream(state.bandwidth.test_reply(session, size, body))))
}

/// A request with its backend chosen and authorized, not yet sent.
struct Prepared {
    request: ClientRequest,
    target: AuthorizedTarget,
    report: Option<PlaybackReport>,
}

pub(super) async fn relay(
    state: &Services,
    request: ClientRequest,
) -> Result<Response<Bytes>, ApplicationError> {
    let prepared = prepare(state, request).await?;
    send(state, prepared).await
}

async fn prepare(
    state: &Services,
    mut request: ClientRequest,
) -> Result<Prepared, ApplicationError> {
    let mut report = None;
    let target = match request.route.kind {
        RouteKind::PlaybackReport(action) => {
            let (target, prepared) = PlaybackReport::prepare(state, &mut request, action).await?;
            report = Some(prepared);
            target
        }
        RouteKind::StopTranscode => {
            let registry = &state.playback_registry;
            reports::cancellation_target(&request.context, request.http.url(), registry).await?
        }
        _ => request.resolve_target(state).await?,
    };
    Ok(Prepared {
        request,
        target,
        report,
    })
}

async fn send(state: &Services, prepared: Prepared) -> Result<Response<Bytes>, ApplicationError> {
    let request = &prepared.request;
    let target = &prepared.target;
    if let RouteKind::ItemState { tag, item } = &request.route.kind {
        if let Some(data) = update_all_copies(state, request, tag, item).await? {
            let json = serde_json::to_vec(&data).map_err(ApplicationError::Serialization)?;
            return Ok(json_response(json.into()));
        }
    }

    let upstream = request.build_for(state, target).await?;
    let direct = target.server().media_streaming_mode == MediaStreamingMode::Redirect;
    if direct {
        refuse_segment_relay(MediaResource::classify(
            &target.server().url,
            upstream.url(),
        ))?;
    }
    let snapshots = &state.catalog_snapshots;
    let mut page = None;
    if request.route.reusable && request.can_reuse_read() {
        page = snapshots.document_identity(&state.indexer, &upstream, target);
    }
    let mut response = match page.and_then(|page| snapshots.source_page(page)) {
        Some(body) => {
            page = None;
            json_response(body)
        }
        None => fetch(state, &prepared, upstream, direct).await?,
    };
    translate_response(state, &prepared, &mut response, page).await?;
    remove_hop_by_hop_headers(response.headers_mut());
    if response.status().is_success() {
        if let Some(report) = prepared.report {
            report.commit(&state.playback_registry, target).await;
        }
    }
    Ok(response)
}

async fn fetch(
    state: &Services,
    prepared: &Prepared,
    upstream: reqwest::Request,
    direct: bool,
) -> Result<Response<Bytes>, ApplicationError> {
    let url = upstream.url().clone();
    let answer = state.reqwest_client.execute(upstream).await;
    let answer = answer.map_err(ApplicationError::transport)?;
    if direct && is_media_body(answer.headers()) {
        return Err(ApplicationError::InvalidUpstreamPayload(
            "unexpected media on API route",
        ));
    }
    let status = answer.status();
    if status.is_success() {
        observe_success(state, prepared, &url).await;
    } else {
        match upstream_status_level(status) {
            Level::DEBUG => debug!("Upstream server returned {}", status),
            Level::INFO => info!("Upstream server returned {}", status),
            _ => warn!("Upstream server returned error status: {}", status),
        }
    }
    let headers = answer.headers().clone();
    let body = answer.bytes().await.map_err(ApplicationError::transport)?;
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response)
}

/// Log level for a non-success upstream status. A 304 answers a conditional
/// request from the client's cache and only matters when debugging. A 404 is
/// usually routine (an item without that artwork, for example) but can also
/// point to a real problem, so it stays visible at info. Everything else is a
/// warning.
fn upstream_status_level(status: StatusCode) -> Level {
    match status {
        StatusCode::NOT_MODIFIED => Level::DEBUG,
        StatusCode::NOT_FOUND => Level::INFO,
        _ => Level::WARN,
    }
}

/// The backend accepted the request. Its answer is not read or checked yet.
async fn observe_success(state: &Services, prepared: &Prepared, upstream: &url::Url) {
    let request = &prepared.request;
    let read = matches!(*request.http.method(), Method::GET | Method::HEAD);
    if let (false, Some(user)) = (read, request.context.user()) {
        match request.route.writes {
            WriteEffect::None => {}
            WriteEffect::Playback => state.catalog_snapshots.playback_changed(&user.id),
            WriteEffect::UserData => state.catalog_snapshots.user_data_changed(&user.id),
            WriteEffect::Accounts | WriteEffect::Inventory => {
                state.catalog_snapshots.invalidate_viewer(&user.id)
            }
        }
        tell_indexer(state, prepared, upstream).await;
    }
    if let Some(report) = &prepared.report {
        let server = prepared.target.server().id;
        report.accepted(state, request, server).await;
    }
}

/// The backend may take a moment to announce a change. Listings read before
/// that would not show what the client just did.
async fn tell_indexer(state: &Services, prepared: &Prepared, upstream: &url::Url) {
    let (indexer, target) = (&state.indexer, &prepared.target);
    let (server, Some(session)) = (target.server(), target.session()) else {
        return;
    };
    match prepared.request.route.writes {
        WriteEffect::None => {}
        WriteEffect::Playback | WriteEffect::UserData => {
            let item = match &prepared.report {
                Some(report) => report.backend_item(state).await,
                None => written_item(upstream),
            };
            // Jellyfin does not announce progress during playback.
            if is_progress(upstream.path()) {
                let ticks = prepared
                    .report
                    .as_ref()
                    .and_then(|report| report.resume_ticks);
                if let (Some(item), Some(ticks)) = (item, ticks) {
                    indexer.progress_reported(session, server, &item, ticks);
                }
            } else {
                indexer.watched_state_written(session, server, item.as_deref());
            }
        }
        WriteEffect::Accounts => indexer.accounts_written(session, server),
        WriteEffect::Inventory => {
            let deletes = prepared.request.http.method() == Method::DELETE;
            let removed = deletes.then(|| deleted_items(upstream));
            indexer.library_written(session, server, &removed.unwrap_or_default());
        }
    }
}

/// The item whose watched state a path is about. It is the last ID in there.
fn written_item(url: &url::Url) -> Option<String> {
    let mut parts = url.path().rsplit('/');
    parts.find(|part| is_id_like(part)).map(str::to_owned)
}

/// The items a `DELETE` removes from the server. Others only take an item out
/// of a playlist or collection, or remove a picture of it.
fn deleted_items(url: &url::Url) -> Vec<String> {
    let path = url.path().trim_end_matches('/');
    let within = |name| contains_id(url, name).is_some();
    match contains_id(url, "Items") {
        Some(id) if path.ends_with(&id) => vec![id],
        None if path.ends_with("/Items") && !within("Collections") && !within("Playlists") => {
            query_list(url, "ids")
        }
        _ => Vec::new(),
    }
}

fn is_progress(path: &str) -> bool {
    let last = path.trim_end_matches('/').rsplit('/').next();
    last.is_some_and(|last| last.eq_ignore_ascii_case("Progress"))
}

/// Backend→virtual IDs in a JSON response. Other bodies pass through. `save`
/// names the reusable page this response is.
async fn translate_response(
    state: &Services,
    prepared: &Prepared,
    response: &mut Response<Bytes>,
    save: Option<DocumentIdentity>,
) -> Result<(), ApplicationError> {
    let status = response.status();
    let headers = response.headers();
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    // Whom a playlist is shared with. Clients save the list back, so they must not
    // get one that could not be translated.
    let shares =
        status.is_success() && prepared.request.route.kind == RouteKind::PlaylistPermissions;
    if !content_type.contains("application/json") || response.body().is_empty() {
        if shares {
            return Err(ApplicationError::InvalidUpstreamPayload(
                "required JSON response is empty or has wrong content type",
            ));
        }
        return Ok(());
    }
    let mut value = match serde_json::from_slice::<Value>(response.body()) {
        Ok(value) => value,
        Err(error) if shares => {
            return Err(ApplicationError::InvalidUpstreamJson(error));
        }
        Err(error) => {
            debug!("Skipping response JSON processing because parsing failed: {error}");
            return Ok(());
        }
    };
    // Keep the untranslated bytes: cached and live pages share everything below.
    if let Some(page) = save.filter(|_| {
        status == StatusCode::OK
            && !headers.contains_key(header::SET_COOKIE)
            && !headers.contains_key(header::CACHE_CONTROL)
            && content_type.starts_with("application/json")
            && (value.is_array() || value["Items"].is_array() || value["SearchHints"].is_array())
    }) {
        let snapshots = &state.catalog_snapshots;
        snapshots.remember_source_page(page, response.body());
    }
    let server = prepared.target.server();
    let token = prepared.request.context.token();
    // Grouped libraries are recognised by their backend IDs.
    let backend_ancestors = (status.is_success()
        && prepared.request.route.kind == RouteKind::Ancestors)
        .then(|| value.clone());
    if shares {
        let translation = &state.translation;
        translation.playlist_users(&mut value, server).await?;
    }
    let translated = state.translation.to_client(&mut value, server, token);
    let translated = translated.await?;
    if let (true, Some(token)) = (status.is_success(), token) {
        let sessions = &state.client_sessions;
        sessions.cache_media_response(token, &value).await;
    }
    let mut modified = translated.modified || shares;
    // After the session cache, which needs the IDs of the backend's own items.
    if let Some(backend) = backend_ancestors {
        let scope = prepared.request.context.access_scope();
        modified |= index::publish_ancestors(state, server.id, scope, &backend, &mut value).await?;
    }
    if modified {
        let json = serde_json::to_vec(&value).map_err(ApplicationError::Serialization)?;
        let length = HeaderValue::from(json.len());
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, length);
        *response.body_mut() = json.into();
    }
    Ok(())
}

/// Marking a merged item as played or a favorite, or rating it, applies to every
/// copy the viewer may use. `None` for an item that is not merged: it is forwarded like any other.
///
/// All requests are built before the first is sent, and a failed one is an
/// error: never acknowledge a partial update as success.
async fn update_all_copies(
    state: &Services,
    request: &ClientRequest,
    tag: &str,
    item: &str,
) -> Result<Option<Value>, ApplicationError> {
    let media = &state.media_storage;
    let Some(group) = media.get_media_version_group(&item.into()).await? else {
        return Ok(None);
    };
    let scope = request.context.access_scope();
    let scope = scope.ok_or(ApplicationError::Unauthenticated("watched state"))?;
    let copies = media.get_media_version_members(group.id, Some(scope.user_id()));
    let copies = copies.await?;
    let mut copies: Vec<_> = copies.iter().collect();
    copies.retain(|copy| scope.allows(copy.server.id));
    if copies.is_empty() {
        return Err(ApplicationError::NotFound("merged item"));
    }
    copies.sort_by(|left, right| right.compare_route(left));
    let mut updates = Vec::new();
    for copy in copies {
        let target = request.context.target(copy.server.id)?;
        let client = &request.http;
        let mut upstream = client.try_clone().ok_or(ApplicationError::MissingIdentity(
            "buffered aggregate request",
        ))?;
        let id = copy.mapping.virtual_media_id.as_str();
        *upstream.url_mut() = replace_path_id(upstream.url(), tag, id)
            .ok_or(ApplicationError::InvalidInput("aggregate path identity"))?;
        let upstream = state.translation.to_backend(&target, &upstream).await?;
        updates.push((upstream, target));
    }
    let mut result = None;
    for (upstream, target) in updates {
        let written = written_item(upstream.url());
        let mut data: Value = execute_json_request(&state.reqwest_client, upstream).await?;
        // Also invalidate after a partial write if a later member rejects it.
        match request.route.writes {
            WriteEffect::UserData => state.catalog_snapshots.user_data_changed(scope.user_id()),
            _ => state.catalog_snapshots.playback_changed(scope.user_id()),
        }
        let server = target.server();
        if let Some(session) = target.session() {
            let indexer = &state.indexer;
            indexer.watched_state_written(session, server, written.as_deref());
        }
        if result.is_some() {
            continue;
        }
        let token = request.context.token();
        state
            .translation
            .to_client(&mut data, server, token)
            .await?;
        let object = data
            .as_object_mut()
            .ok_or(ApplicationError::InvalidUpstreamPayload(
                "aggregate response must be an object",
            ))?;
        let id = group.virtual_media_id.as_str().to_owned();
        object.insert("ItemId".into(), Value::String(id));
        result = Some(data);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use hyper::StatusCode;

    use crate::{
        libraries::service::VirtualLibraryAccessScope,
        request::caller::RequestContext,
        test_support::{client_request, session_on, viewer, MediaFixture},
    };

    use super::*;

    #[test]
    fn only_deleting_an_item_removes_it() {
        const ID: &str = "11111111111111111111111111111111";
        for (path, expected) in [
            (&*format!("/Items/{ID}"), &[ID][..]),
            ("/jellyfin/Items?ids=a,b", &["a", "b"]),
            (&*format!("/Items/{ID}/Images/Primary"), &[]),
            (&*format!("/Collections/{ID}/Items?ids=a"), &[]),
            (&*format!("/Playlists/{ID}/Items?entryIds=a"), &[]),
        ] {
            let url = format!("http://backend{path}").parse().unwrap();
            assert_eq!(deleted_items(&url), expected, "{path}");
        }
    }

    #[test]
    fn upstream_status_log_levels() {
        assert_eq!(
            upstream_status_level(StatusCode::NOT_MODIFIED),
            Level::DEBUG
        );
        assert_eq!(upstream_status_level(StatusCode::NOT_FOUND), Level::INFO);
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
        ] {
            assert_eq!(upstream_status_level(status), Level::WARN, "{status}");
        }
    }

    async fn report_fixture() -> (MediaFixture, ClientRequest, wiremock::MockServer) {
        let upstream = wiremock::MockServer::start().await;
        let state = MediaFixture::in_memory().await;
        let server = state.add_server("Report owner", &upstream.uri(), 100).await;
        let item = state.add_item("upstream-item", &server).await;
        let http = reqwest::Client::new()
            .post("http://proxy.example/Sessions/Playing")
            .json(&serde_json::json!({
                "ItemId": item, "PlaySessionId": "report-session", "Extension": {"opaque": true},
            }))
            .build()
            .unwrap();
        let scope = VirtualLibraryAccessScope::new("viewer", [server.id]);
        let sessions = vec![session_on(&server)];
        let context = RequestContext::new(&http, None, Some(viewer()), Some(sessions), Some(scope));
        (state, client_request(http, context), upstream)
    }

    #[tokio::test]
    async fn report_prepare_does_not_send_or_commit_and_failure_does_not_commit() {
        let (state, input, upstream) = report_fixture().await;
        let prepared = prepare(&state, input).await.unwrap();
        assert_eq!(
            prepared.request.http.url().host_str(),
            Some("proxy.example")
        );
        assert!(upstream.received_requests().await.unwrap().is_empty());
        assert!(state
            .playback_registry
            .resolve_report_session("report-session", "viewer")
            .await
            .unwrap()
            .is_none());
        wiremock::Mock::given(wiremock::matchers::path("/Sessions/Playing"))
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&upstream)
            .await;
        let response = send(&state, prepared).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(state
            .playback_registry
            .resolve_report_session("report-session", "viewer")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn report_success_with_invalid_required_response_does_not_commit() {
        let (state, input, upstream) = report_fixture().await;
        wiremock::Mock::given(wiremock::matchers::path("/Sessions/Playing"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw("invalid json", "application/json"),
            )
            .mount(&upstream)
            .await;
        let mut prepared = prepare(&state, input).await.unwrap();
        prepared.request.route.kind = RouteKind::PlaylistPermissions;
        let error = send(&state, prepared).await.unwrap_err();
        assert!(matches!(error, ApplicationError::InvalidUpstreamJson(_)));
        assert!(state
            .playback_registry
            .resolve_report_session("report-session", "viewer")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn successful_report_commits_after_forward_and_translates_body_once() {
        let (state, input, upstream) = report_fixture().await;
        let report = input.body.as_ref().unwrap().report.as_ref();
        let item = report.unwrap().item.clone();
        wiremock::Mock::given(wiremock::matchers::path("/Sessions/Playing"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "ItemId":"upstream-item", "Extension":{"opaque":true},
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&upstream)
            .await;
        let prepared = prepare(&state, input).await.unwrap();
        let response = send(&state, prepared).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let (binding, _) = state
            .playback_registry
            .resolve_report_session("report-session", "viewer")
            .await
            .unwrap()
            .unwrap()
            .into_parts();
        assert_eq!(binding.item_id, item);
        assert_eq!(
            binding.original_item_id.as_ref().map(|id| id.as_str()),
            Some("upstream-item")
        );
    }
}
