//! Backend fallback for requests left after local catalog and session handling.
//! Prepare the authorized target, translate once in each direction and commit
//! playback bindings only after a successful, validated response.
use hyper::{
    body::Bytes,
    header::{self, HeaderMap, HeaderValue},
    Method, Response, StatusCode,
};
use serde_json::Value;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tracing::{debug, info, warn, Level};

use crate::{
    application::{
        error::{ApplicationError, FailureStage},
        media_services::MediaServices,
        playback::{
            continuity::EpisodeContinuity, lifecycle::PendingPlaybackSessionUpdate, reports,
            watch_sync,
        },
        request::{
            context::AuthorizedTarget,
            input::{routing_error, OperationRequest},
        },
    },
    protocol::media::MediaResource,
    protocol::routes::PlaybackSessionAction,
    protocol::url::{decoded_path_segments, replace_path_id},
    translation::{
        request_processor::RequestProcessingContext, response_processor::ResponseProcessingProfile,
    },
    upstream::headers::remove_hop_by_hop_headers,
};

/// A request with its backend chosen and authorized, not yet sent.
struct PreparedForward {
    input: OperationRequest,
    /// Request path without the proxy URL prefix.
    path: String,
    target: AuthorizedTarget,
    report: Option<PlaybackReport>,
}

/// `POST /Sessions/Playing[/Progress|/Stopped]`: parsed once in `prepare`.
struct PlaybackReport {
    member: crate::domain::ids::VirtualItemId,
    action: PlaybackSessionAction,
    /// The body as the client sent it.
    body: Value,
    /// Binding change to commit once the backend accepted the report.
    pending_update: Option<PendingPlaybackSessionUpdate>,
}

impl PlaybackReport {
    fn field(&self, name: &str) -> Option<&Value> {
        self.body
            .as_object()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }

    fn resume_ticks(&self) -> Option<i64> {
        if self.field("Failed").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let ticks = self.field("PositionTicks")?.as_i64()?;
        (ticks > 0 || self.action == PlaybackSessionAction::Remove).then_some(ticks)
    }
}

/// Choose and authorize the backend. Sends nothing and changes no state.
async fn prepare(
    state: &MediaServices,
    mut input: OperationRequest,
    action: Option<PlaybackSessionAction>,
) -> Result<PreparedForward, ApplicationError> {
    let path = state
        .remove_prefix(input.original_request.url().path())
        .to_owned();
    let (target, report) = match action {
        None => (input.resolve_target(state).await?.target, None),
        Some(action) => {
            let (target, report) = prepare_report(state, &mut input, action).await?;
            (target, Some(report))
        }
    };
    Ok(PreparedForward {
        input,
        path,
        target,
        report,
    })
}

/// Reports never use the generic best-server fallback: a wrong destination
/// would update another copy's playback state.
async fn prepare_report(
    state: &MediaServices,
    input: &mut OperationRequest,
    action: PlaybackSessionAction,
) -> Result<(AuthorizedTarget, PlaybackReport), ApplicationError> {
    let invalid = |reason: &str| ApplicationError::InvalidRouting(anyhow::anyhow!("{reason}"));
    let analysis = input
        .body_analysis
        .as_ref()
        .ok_or_else(|| invalid("missing playback report"))?;
    let owner = reports::resolve_server(
        &input.context.backends().sessions,
        analysis,
        &state.media_storage,
    )
    .await
    .map_err(routing_error)?;
    let member = reports::resolve_member(analysis, &state.media_storage, &owner.server)
        .await
        .map_err(routing_error)?;

    // Point the report at the owner's member item. Body translation then maps
    // that member ID to the backend's own item ID.
    let request = &mut input.original_request;
    let body: Value = request
        .body()
        .and_then(|body| body.as_bytes())
        .and_then(|bytes| serde_json::from_slice(bytes).ok())
        .ok_or_else(|| invalid("missing playback body"))?;
    state
        .bandwidth
        .progress(&owner.session, &owner.server, action, &body);
    let mut rewritten = body.clone();
    if let Some(object) = rewritten.as_object_mut() {
        for (key, value) in object.iter_mut() {
            if key.eq_ignore_ascii_case("ItemId") {
                *value = Value::String(member.virtual_media_id.as_str().to_owned());
            }
        }
    }
    *request.body_mut() = Some(
        serde_json::to_vec(&rewritten)
            .map_err(ApplicationError::Serialization)?
            .into(),
    );

    let pending_update = PendingPlaybackSessionUpdate::plan(
        Some(action),
        Some(analysis),
        input.context.user().map(|user| user.id.as_str()),
        owner.server.id,
        Some(&member.original_media_id),
    );
    let target = input
        .authorize_target(state, owner.server, Some(owner.session))
        .await?;
    Ok((
        target,
        PlaybackReport {
            member: member.virtual_media_id,
            action,
            body,
            pending_update,
        },
    ))
}

pub(crate) async fn forward(
    state: &MediaServices,
    input: OperationRequest,
    action: Option<PlaybackSessionAction>,
    profile: ResponseProcessingProfile,
) -> Result<Response<Bytes>, ApplicationError> {
    let prepared = prepare(state, input, action).await?;
    send(state, prepared, profile).await
}

/// Like [`forward`], but a playback report is answered once prepared (`None`)
/// and sent to its backend in the background (`background_playback_reports`).
/// Clients only need to know the report arrived, while some backends take
/// longer than the API timeout to accept one (plugins hooked to playback
/// events), which turned every report into a 502 for the client.
///
/// Reports from one viewer are sent one at a time, in arrival order, so a
/// stop never overtakes its start. A progress report still waiting when a
/// newer progress report arrives is dropped: the newer one carries a later
/// position.
pub(crate) async fn forward_report_in_background(
    state: &MediaServices,
    input: OperationRequest,
    action: Option<PlaybackSessionAction>,
    profile: ResponseProcessingProfile,
) -> Result<Option<Response<Bytes>>, ApplicationError> {
    let prepared = prepare(state, input, action).await?;
    let Some(viewer) = prepared
        .report
        .as_ref()
        .and(prepared.input.context.user())
        .map(|user| user.id.as_str().to_owned())
    else {
        return send(state, prepared, profile).await.map(Some);
    };
    let progress = prepared
        .report
        .as_ref()
        .is_some_and(|report| report.action == PlaybackSessionAction::Refresh);
    let state = state.clone();
    let job = ReportJob {
        progress,
        run: Box::pin(async move {
            if let Err(error) = send(&state, prepared, profile).await {
                warn!(
                    "Playback report was not accepted: {}",
                    crate::http::error::failure_summary(&error)
                );
            }
        }),
    };
    let mut queues = report_queues().lock().expect("report queues poisoned");
    let queue = queues.entry(viewer).or_insert_with(ReportQueue::start);
    // A queue whose worker stopped (its runtime ended) cannot send anymore.
    if queue.sender.is_closed() {
        *queue = ReportQueue::start();
    }
    queue.pending.fetch_add(1, Ordering::SeqCst);
    if progress {
        queue.queued_progress.fetch_add(1, Ordering::SeqCst);
    }
    if let Err(tokio::sync::mpsc::error::SendError(job)) = queue.sender.send(job) {
        let pending = queue.pending.clone();
        drop(queues);
        tokio::spawn(async move {
            job.run.await;
            pending.fetch_sub(1, Ordering::SeqCst);
        });
    }
    Ok(None)
}

/// Wait until every queued playback report of `viewer` has been sent (tests).
#[cfg(test)]
pub(crate) async fn wait_for_playback_reports(viewer: &str) {
    for _ in 0..3_000 {
        let pending = report_queues()
            .lock()
            .expect("report queues poisoned")
            .get(viewer)
            .map_or(0, |queue| queue.pending.load(Ordering::SeqCst));
        if pending == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("playback reports still pending");
}

struct ReportJob {
    progress: bool,
    run: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
}

struct ReportQueue {
    sender: tokio::sync::mpsc::UnboundedSender<ReportJob>,
    /// Progress reports queued but not yet taken by the worker.
    queued_progress: Arc<AtomicUsize>,
    /// Reports queued or being sent.
    pending: Arc<AtomicUsize>,
}

impl ReportQueue {
    fn start() -> Self {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<ReportJob>();
        let queued_progress = Arc::new(AtomicUsize::new(0));
        let progress = queued_progress.clone();
        let pending = Arc::new(AtomicUsize::new(0));
        let sent = pending.clone();
        tokio::spawn(async move {
            while let Some(job) = receiver.recv().await {
                let superseded = job.progress && progress.fetch_sub(1, Ordering::SeqCst) > 1;
                if superseded {
                    debug!("Skipped a progress report superseded by a newer one");
                } else {
                    job.run.await;
                }
                sent.fetch_sub(1, Ordering::SeqCst);
            }
        });
        Self {
            sender,
            queued_progress,
            pending,
        }
    }
}

fn report_queues() -> &'static std::sync::Mutex<std::collections::HashMap<String, ReportQueue>> {
    static QUEUES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, ReportQueue>>,
    > = std::sync::OnceLock::new();
    QUEUES.get_or_init(Default::default)
}

async fn send(
    state: &MediaServices,
    prepared: PreparedForward,
    profile: ResponseProcessingProfile,
) -> Result<Response<Bytes>, ApplicationError> {
    if let Some(response) = update_aggregate(state, &prepared).await? {
        let bytes = serde_json::to_vec(&response).map_err(ApplicationError::Serialization)?;
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(bytes.into())
            .map_err(|error| ApplicationError::Internal(error.into()));
    }

    let upstream = build_upstream_request(state, &prepared).await?;
    let server = prepared.target.server();
    let direct = server.media_streaming_mode == crate::config::MediaStreamingMode::Redirect;
    if direct && MediaResource::classify(&server.url, upstream.url()) == MediaResource::Segment {
        return Err(
            ApplicationError::InvalidInput("direct HLS segment required")
                .at(FailureStage::ResourceLookup),
        );
    }
    let page = if prepared.input.can_reuse_read() && cacheable_page(&prepared.path) {
        state
            .catalog_snapshots
            .document_identity(&upstream, &prepared.target)
    } else {
        None
    };
    let (status, mut headers, body, save) =
        match page.and_then(|key| state.catalog_snapshots.source_page(key)) {
            Some(body) => {
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                (StatusCode::OK, headers, body, None)
            }
            None => {
                let response = state
                    .reqwest_client
                    .execute(upstream)
                    .await
                    .map_err(|error| ApplicationError::UpstreamTransport(error.without_url()))?;
                if direct && crate::upstream::delivery::is_media_body(response.headers()) {
                    return Err(ApplicationError::InvalidUpstreamPayload(
                        "unexpected media on API route",
                    ));
                }
                let status = response.status();
                if status.is_success() {
                    observe_success(state, &prepared).await;
                } else {
                    match upstream_status_level(status) {
                        Level::DEBUG => debug!("Upstream server returned {}", status),
                        Level::INFO => info!("Upstream server returned {}", status),
                        _ => warn!("Upstream server returned error status: {}", status),
                    }
                }
                let headers = response.headers().clone();
                let body = response
                    .bytes()
                    .await
                    .map_err(|error| ApplicationError::UpstreamTransport(error.without_url()))?;
                (status, headers, body, page)
            }
        };
    let body =
        translate_response(state, &prepared, status, &mut headers, body, profile, save).await?;
    remove_hop_by_hop_headers(&mut headers);
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;

    if status.is_success() {
        if let Some(report) = prepared.report.as_ref() {
            start_watch_sync(state, &prepared, report).await;
        }
        if let Some(report) = prepared.report {
            if let (Some(session), Some(ticks)) = (prepared.target.session(), report.resume_ticks())
            {
                let source = prepared
                    .input
                    .body_analysis
                    .and_then(|a| a.requested_play_source_id);
                state
                    .playback_registry
                    .remember_resume(session, &report.member, ticks, source)
                    .await;
            }
            if let Some(update) = report.pending_update {
                update.commit(&state.playback_registry).await;
            }
        }
    }
    Ok(response)
}

/// Copy the accepted report's watch state to the item's other copies
/// (`sync_watch_state`). Runs after the response, never delaying it.
async fn start_watch_sync(
    state: &MediaServices,
    prepared: &PreparedForward,
    report: &PlaybackReport,
) {
    let member = match state
        .media_storage
        .get_media_mapping_by_virtual(&report.member)
        .await
    {
        Ok(Some(member)) => member,
        Ok(None) => return,
        Err(error) => {
            warn!("Watch state sync could not load the played copy: {error}");
            return;
        }
    };
    if let Some(sync) = watch_sync::plan(
        state,
        &prepared.input,
        &prepared.path,
        report.action,
        &member,
        &prepared.target,
    )
    .await
    {
        tokio::spawn(sync.run(
            state.reqwest_client.clone(),
            state.catalog_snapshots.clone(),
        ));
    }
}

fn cacheable_page(path: &str) -> bool {
    let path = path.trim_end_matches('/').to_ascii_lowercase();
    matches!(
        path.as_str(),
        "/movies/recommendations"
            | "/shows/upcoming"
            | "/search/hints"
            | "/userviews/groupingoptions"
    ) || matches!(
        path.split('/').collect::<Vec<_>>().as_slice(),
        ["", "playlists", _, "items"] | ["", "items", _, "collections" | "ancestors"]
    )
}

/// Backend URL and credentials, plus virtual→backend IDs in the JSON body.
async fn build_upstream_request(
    state: &MediaServices,
    prepared: &PreparedForward,
) -> Result<reqwest::Request, ApplicationError> {
    let target = &prepared.target;
    let mut request = prepared.input.build_for(state, target).await?;
    if request
        .body()
        .is_none_or(|body| body.as_bytes() == Some(&[]))
    {
        return Ok(request);
    }
    let processing = RequestProcessingContext {
        server: target.server().clone(),
        session: target.session().cloned(),
    };
    let url = request.url().clone();
    state
        .translation
        .process_request_body(&mut request, &processing, &url)
        .await?;
    Ok(request)
}

/// Backend→virtual IDs in a JSON response. Non-JSON bodies pass through.
async fn translate_response(
    state: &MediaServices,
    prepared: &PreparedForward,
    status: StatusCode,
    headers: &mut HeaderMap,
    body: Bytes,
    profile: ResponseProcessingProfile,
    save: Option<crate::application::catalog::snapshots::DocumentIdentity>,
) -> Result<Bytes, ApplicationError> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"));
    if status.is_success() && profile.requires_json() && (!is_json || body.is_empty()) {
        return Err(ApplicationError::InvalidUpstreamPayload(
            "required JSON response is empty or has wrong content type",
        ));
    }
    if !is_json || body.is_empty() {
        return Ok(body);
    }
    let mut value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) => value,
        Err(error) if status.is_success() && profile.requires_json() => {
            return Err(ApplicationError::InvalidUpstreamJson(error));
        }
        Err(error) => {
            debug!("Skipping response JSON processing because parsing failed: {error}");
            return Ok(body);
        }
    };
    // Retain only the untranslated source bytes. Cached and live pages
    // share parsing, authorization-dependent translation and response framing.
    if let Some(key) = save.filter(|_| {
        status == StatusCode::OK
            && !headers.contains_key(header::SET_COOKIE)
            && !headers.contains_key(header::CACHE_CONTROL)
            && headers
                .get(header::CONTENT_TYPE)
                .is_some_and(|v| v.as_bytes().starts_with(b"application/json"))
            && (value.is_array() || value["Items"].is_array() || value["SearchHints"].is_array())
    }) {
        state.catalog_snapshots.remember_source_page(key, &body);
    }
    let token = prepared
        .input
        .context
        .authorization()
        .and_then(|auth| auth.token_ref());
    let modified = state
        .process_response_json(
            &mut value,
            prepared.target.server(),
            if status.is_success() {
                profile
            } else {
                ResponseProcessingProfile::BestEffortMedia
            },
            token,
        )
        .await?;
    if status.is_success() && profile != ResponseProcessingProfile::Disabled {
        if let Some(token) = token {
            state
                .client_sessions
                .cache_media_response(token, &value)
                .await;
        }
    }
    if !modified {
        return Ok(body);
    }
    let processed = serde_json::to_vec(&value).map_err(ApplicationError::Serialization)?;
    headers.remove(header::TRANSFER_ENCODING);
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&processed.len().to_string())
            .map_err(|error| ApplicationError::Internal(error.into()))?,
    );
    Ok(processed.into())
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

/// Proxy-side effects of a request the backend accepted. Runs before the
/// response body is read; playback-binding commits wait for response validation.
async fn observe_success(state: &MediaServices, prepared: &PreparedForward) {
    let context = &prepared.input.context;
    if !matches!(
        *prepared.input.original_request.method(),
        Method::GET | Method::HEAD
    ) {
        if let Some(user) = context.user() {
            if is_user_data_write(&prepared.path) {
                state.catalog_snapshots.user_data_changed(&user.id);
            } else if !is_write_without_catalog_effect(&prepared.path) {
                state.catalog_snapshots.invalidate_viewer(&user.id);
            }
        }
    }
    let (Some(report), Some(user), Some(token)) = (
        prepared.report.as_ref(),
        context.user(),
        context.authorization().and_then(|auth| auth.token_ref()),
    ) else {
        return;
    };
    let client_session = state
        .client_sessions
        .ensure(user, token, context.device())
        .await;
    let stopped = report.action == PlaybackSessionAction::Remove;
    state
        .client_sessions
        .report(&client_session, stopped, &report.body)
        .await;
    if stopped {
        return;
    }
    let Some(item) = report.field("ItemId").and_then(Value::as_str) else {
        return;
    };
    match EpisodeContinuity::prepare(
        &state.media_storage,
        &state.client_sessions,
        context,
        &item.into(),
    )
    .await
    {
        Ok(Some(continuity)) => {
            continuity
                .remember(&state.client_sessions, prepared.target.server().id)
                .await
        }
        Ok(None) => {}
        Err(_) => warn!("Could not retain episode server preference after playback report"),
    }
}

/// Writes that cannot change any listing: client preferences, logs and
/// playback negotiation. Clients send some of these on every start or view
/// change, so treating them as inventory writes would discard every cached
/// listing of the caller.
fn is_write_without_catalog_effect(path: &str) -> bool {
    let segments = decoded_path_segments(path);
    let segments = segments.iter().map(String::as_str).collect::<Vec<_>>();
    let is = |segment: &str, name: &str| segment.eq_ignore_ascii_case(name);
    match segments.as_slice() {
        [first, ..]
            if [
                "DisplayPreferences",
                "ClientLog",
                "Sessions",
                "SyncPlay",
                "QuickConnect",
            ]
            .iter()
            .any(|name| is(first, name)) =>
        {
            true
        }
        [items, _, tag] if is(items, "Items") => is(tag, "PlaybackInfo"),
        [videos, tag, ..] if is(videos, "Videos") => is(tag, "ActiveEncodings"),
        _ => false,
    }
}

/// Writes that change only the caller's watched, favorite, rating or progress
/// state. Cached listings keep their inventory and refresh this state per page.
/// Every other write discards the caller's cached listings.
fn is_user_data_write(path: &str) -> bool {
    let segments = decoded_path_segments(path);
    let segments = segments.iter().map(String::as_str).collect::<Vec<_>>();
    let is = |segment: &str, name: &str| segment.eq_ignore_ascii_case(name);
    match segments.as_slice() {
        [sessions, playing] | [sessions, playing, _]
            if is(sessions, "Sessions") && is(playing, "Playing") =>
        {
            true
        }
        // Playback start, progress and stop reports by item.
        [playing, _] | [playing, _, _] if is(playing, "PlayingItems") => true,
        [users, _, playing, _] | [users, _, playing, _, _]
            if is(users, "Users") && is(playing, "PlayingItems") =>
        {
            true
        }
        [tag, _] if is(tag, "UserPlayedItems") || is(tag, "UserFavoriteItems") => true,
        [users, _, tag, _] if is(users, "Users") => {
            is(tag, "PlayedItems") || is(tag, "FavoriteItems")
        }
        [users, _, items, _, tag] if is(users, "Users") && is(items, "Items") => {
            is(tag, "Rating") || is(tag, "UserData")
        }
        [items, _, tag] if is(items, "UserItems") => is(tag, "Rating") || is(tag, "UserData"),
        _ => false,
    }
}

/// A watched-state action on a merged item applies to every authorized copy.
/// Preflight availability before writing; never acknowledge a partial update
/// as success. Explicit member IDs continue through the ordinary proxy.
async fn update_aggregate(
    state: &MediaServices,
    prepared: &PreparedForward,
) -> Result<Option<Value>, ApplicationError> {
    let request = &prepared.input;
    if !matches!(
        *request.original_request.method(),
        reqwest::Method::POST | reqwest::Method::DELETE
    ) {
        return Ok(None);
    }
    let segments = decoded_path_segments(&prepared.path);
    let (tag, id) = match segments.as_slice() {
        [users, _, tag, id]
            if users.eq_ignore_ascii_case("Users") && tag.eq_ignore_ascii_case("PlayedItems") =>
        {
            (tag, id)
        }
        [tag, id] if tag.eq_ignore_ascii_case("UserPlayedItems") => (tag, id),
        _ => return Ok(None),
    };
    let Some(group) = state
        .media_storage
        .get_media_version_group(&id.as_str().into())
        .await
        .map_err(ApplicationError::Storage)?
    else {
        return Ok(None);
    };
    let scope = request.context.access_scope().ok_or_else(|| {
        ApplicationError::MissingIdentity("aggregate viewer").at(FailureStage::CallerAuthentication)
    })?;
    let mut members = state
        .media_storage
        .get_media_version_members(group.id)
        .await
        .map_err(ApplicationError::Storage)?;
    members.retain(|member| scope.allows(member.server.id));
    if members.is_empty() {
        return Err(
            ApplicationError::InvalidInput("no authorized aggregate members")
                .at(FailureStage::ResourceLookup),
        );
    }
    members.sort_by(|left, right| right.compare_route(left));
    let mut targets = Vec::new();
    for member in members {
        let target = request
            .context
            .target(member.server.id)
            .map_err(ApplicationError::TargetSelection)?;
        let mut upstream =
            request
                .original_request
                .try_clone()
                .ok_or(ApplicationError::MissingIdentity(
                    "buffered aggregate request",
                ))?;
        *upstream.url_mut() = replace_path_id(
            upstream.url(),
            tag,
            member.mapping.virtual_media_id.as_str(),
        )
        .ok_or(ApplicationError::InvalidInput("aggregate path identity"))?;
        let upstream = state.request_builder().build(&target, &upstream).await?;
        targets.push((upstream, member.server));
    }
    let mut result = None;
    for (upstream, server) in targets {
        let mut data: Value = crate::application::request::response::execute_json_request(
            &state.reqwest_client,
            upstream,
        )
        .await?;
        // Also invalidate after a partial write if a later member rejects it.
        state.catalog_snapshots.user_data_changed(scope.user_id());
        if result.is_none() {
            state
                .process_response_json(
                    &mut data,
                    &server,
                    ResponseProcessingProfile::Media,
                    request
                        .context
                        .authorization()
                        .and_then(|auth| auth.token_ref()),
                )
                .await?;
            data.as_object_mut()
                .ok_or(ApplicationError::InvalidUpstreamPayload(
                    "aggregate response must be an object",
                ))?
                .insert(
                    "ItemId".into(),
                    Value::String(group.virtual_media_id.as_str().to_owned()),
                );
            result = Some(data);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_personal_state_writes_keep_cached_inventories() {
        for path in [
            "/Sessions/Playing",
            "/Sessions/Playing/Progress",
            "/sessions/playing/stopped",
            "/Users/u/PlayedItems/item",
            "/Users/u/FavoriteItems/item",
            "/UserPlayedItems/item",
            "/UserFavoriteItems/item",
            "/Users/u/Items/item/Rating",
            "/UserItems/item/Rating",
            "/UserItems/item/UserData",
            "/PlayingItems/item",
            "/PlayingItems/item/Progress",
            "/Users/u/PlayingItems/item",
            "/Users/u/PlayingItems/item/Progress",
        ] {
            assert!(super::is_user_data_write(path), "{path}");
        }
        for path in [
            "/Items/item",
            "/Items/item/Refresh",
            "/Collections",
            "/Playlists/list/Items",
            "/Library/Refresh",
            "/Users/u/Policy",
        ] {
            assert!(!super::is_user_data_write(path), "{path}");
        }
    }

    #[test]
    fn client_housekeeping_writes_keep_cached_listings() {
        for path in [
            "/DisplayPreferences/usersettings",
            "/ClientLog/Document",
            "/Sessions/Capabilities/Full",
            "/Items/item/PlaybackInfo",
            "/Videos/ActiveEncodings",
            "/SyncPlay/Join",
        ] {
            assert!(super::is_write_without_catalog_effect(path), "{path}");
        }
        for path in [
            "/Items/item",
            "/Items/item/Refresh",
            "/Users/u/Configuration",
            "/Playlists/list/Items",
            "/Collections",
        ] {
            assert!(!super::is_write_without_catalog_effect(path), "{path}");
        }
    }

    use super::*;
    use crate::{
        application::request::context::RequestContext,
        auth::service::{AuthorizationSession, LocalCredential, LocalUser},
        config::{AppConfig, MediaStreamingMode},
        libraries::service::VirtualLibraryAccessScope,
        media::storage::MediaStorageService,
        persistence::MIGRATOR,
        protocol::device::Device,
        servers::storage::ServerStorageService,
        test_support::MediaFixture,
        translation::request_analyzer::RequestBodyAnalysisResult,
    };
    use hyper::StatusCode;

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

    async fn report_fixture() -> (MediaFixture, OperationRequest, wiremock::MockServer) {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let upstream = wiremock::MockServer::start().await;
        let servers = ServerStorageService::new(pool.clone());
        let id = servers
            .add_server(
                "Report owner",
                &upstream.uri(),
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let server = servers.get_server_by_id(id).await.unwrap().unwrap();
        let media = MediaStorageService::new(pool.clone());
        let item = media
            .get_or_create_media_mapping(&"upstream-item".into(), &server)
            .await
            .unwrap();
        let state = MediaFixture::new(pool, AppConfig::default());
        let mut original = reqwest::Request::new(
            reqwest::Method::POST,
            "http://proxy.example/Sessions/Playing".parse().unwrap(),
        );
        original.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        *original.body_mut() = Some(
            serde_json::to_vec(&serde_json::json!({
                "ItemId": item.virtual_media_id.as_str(), "PlaySessionId": "report-session",
                "Extension": {"opaque":true},
            }))
            .unwrap()
            .into(),
        );
        let user = LocalUser {
            id: "viewer".into(),
            login_id: None,
            fixture_token: "proxy-token".into(),
            original_username: "Viewer".into(),
            local_credential: LocalCredential::Passwordless,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let session = AuthorizationSession {
            user_id: user.id.clone(),
            device: Device {
                client: "Test".into(),
                device: "Player".into(),
                device_id: "player".into(),
                version: "1".into(),
            },
            upstream_device_id: None,
            jellyfin_token: "backend-token".into(),
            original_user_id: "backend-viewer".into(),
        };
        let context = RequestContext::new(
            &original,
            None,
            Some(user),
            Some(vec![(session, server)]),
            Some(VirtualLibraryAccessScope::new("viewer", [id])),
        );
        let input = OperationRequest {
            original_request: original,
            context,
            body_analysis: Some(RequestBodyAnalysisResult {
                found_ids: vec![item.virtual_media_id.as_str().to_owned()],
                requested_play_item_id: Some(item.virtual_media_id),
                requested_play_session_id: Some("report-session".into()),
                ..Default::default()
            }),
        };
        (state, input, upstream)
    }

    #[tokio::test]
    async fn report_prepare_does_not_send_or_commit_and_failure_does_not_commit() {
        let (state, input, upstream) = report_fixture().await;
        let prepared = prepare(&state, input, Some(PlaybackSessionAction::Start))
            .await
            .unwrap();
        assert_eq!(
            prepared.input.original_request.url().host_str(),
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
        let response = send(&state, prepared, ResponseProcessingProfile::Disabled)
            .await
            .unwrap();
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
        let prepared = prepare(&state, input, Some(PlaybackSessionAction::Start))
            .await
            .unwrap();
        let error = send(
            &state,
            prepared,
            ResponseProcessingProfile::PlaylistPermissions,
        )
        .await
        .unwrap_err();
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
        let item = input
            .body_analysis
            .as_ref()
            .unwrap()
            .requested_play_item_id
            .clone()
            .unwrap();
        wiremock::Mock::given(wiremock::matchers::path("/Sessions/Playing"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "ItemId":"upstream-item", "Extension":{"opaque":true},
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&upstream)
            .await;
        let prepared = prepare(&state, input, Some(PlaybackSessionAction::Start))
            .await
            .unwrap();
        let response = send(&state, prepared, ResponseProcessingProfile::Disabled)
            .await
            .unwrap();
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
