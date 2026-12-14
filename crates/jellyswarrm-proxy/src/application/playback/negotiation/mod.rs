//! PlaybackInfo workflow: resolve owner → fetch sources → translate/reconcile → commit bindings.
//! Start with `playback_info`; delivery is handled separately in `resources`.
use crate::application::error::FailureStage;
use crate::application::media_services::MediaServices;
use crate::domain::ids::{BackendItemId, PlaybackSessionId, ViewerId, VirtualItemId};
use crate::media::storage::MediaStorageService;
use tracing::{debug, error, warn};

use crate::{
    application::{
        error::ApplicationError,
        playback::{
            lifecycle::record_playback_sources,
            response::{
                process_playback_response, remap_playback_request, track_play_session,
                track_playback_alias,
            },
            target::{MediaTargetResolver, PlaybackIntent, SelectionPolicy},
        },
        request::input::OperationRequest,
    },
    protocol::body::{payload_from_request, set_json_body},
    protocol::models::{PlaybackRequest, PlaybackResponse},
    protocol::url::{contains_id, replace_path_id},
};

pub(crate) async fn playback_info(
    state: &MediaServices,
    mut input: OperationRequest,
) -> Result<PlaybackResponse, ApplicationError> {
    // An aggregate ID means "use the member's default source", not a recorded
    // source route. Normalize this query sentinel before the initial policy
    // checks, which otherwise reject it as an unknown explicit source.
    let query_sources = input
        .original_request
        .url()
        .query_pairs()
        .filter(|(key, _)| key.eq_ignore_ascii_case("MediaSourceId"))
        .map(|(_, value)| VirtualItemId::from(value.as_ref()))
        .collect::<Vec<_>>();
    let mut default_aggregate_query = false;
    if let (Some(item), false) = (
        contains_id(input.original_request.url(), "Items"),
        query_sources.is_empty(),
    ) {
        let item = VirtualItemId::from(item);
        default_aggregate_query = true;
        for source in &query_sources {
            if !names_aggregate_default(&state.media_storage, &item, source)
                .await
                .map_err(ApplicationError::Storage)?
            {
                default_aggregate_query = false;
                break;
            }
        }
    }
    if default_aggregate_query {
        remove_source_query(&mut input.original_request);
    }
    // Keep the old early routing errors and RequireSession boundary, including
    // rejection of backend-token passthrough without a proxy device session.
    let initial = input.resolve_target(state).await?;
    if initial.target.session().is_none() {
        return Err(ApplicationError::MissingIdentity("proxy playback session")
            .at(FailureStage::CallerAuthentication));
    }
    let proxy_api_key = input
        .context
        .authorization()
        .and_then(|auth| auth.token_ref())
        .map(str::to_string);
    let is_get = input.original_request.method() == reqwest::Method::GET;
    let payload: PlaybackRequest = if is_get {
        PlaybackRequest::default()
    } else {
        payload_from_request(&input.original_request)?
    };
    let requested_item_id = VirtualItemId::from(
        contains_id(input.original_request.url(), "Items")
            .ok_or(ApplicationError::InvalidInput("missing playback item"))?,
    );
    let source_generation = state
        .media_storage
        .begin_media_reconciliation()
        .await
        .map_err(ApplicationError::Storage)?;

    if !is_get && payload.device_profile.is_none() {
        warn!("Got playback request from client without device profile. Transcoding will be enforced!")
    }
    let mut payload = payload;
    let mut selected_source = selected_source(&input.original_request, &payload);

    // Jellyfin Web uses item.Id as the default source when carrying track
    // preferences into the next queued item. An aggregate has no source of
    // its own: let the already selected member negotiate its default sources.
    let default_aggregate_source = default_aggregate_query
        || match &selected_source {
            Some(source) => {
                names_aggregate_default(&state.media_storage, &requested_item_id, source)
                    .await
                    .map_err(ApplicationError::Storage)?
            }
            None => false,
        };
    if default_aggregate_source {
        payload.media_source_id = None;
        selected_source = None;
    }

    let continuity = super::continuity::EpisodeContinuity::prepare(
        &state.media_storage,
        &state.client_sessions,
        &input.context,
        &requested_item_id,
    )
    .await?;
    // Only a version the client named counts as the viewer's choice; a
    // source picked from a resume point below does not.
    let explicit_source = selected_source
        .as_ref()
        .is_some_and(|source| !source.as_str().trim().is_empty());
    let viewer_key = initial
        .target
        .session()
        .map(|session| session.user_id.as_str().to_owned())
        .unwrap_or_default();
    let mut initial_target = initial.target;
    if !explicit_source {
        let ticks = input
            .original_request
            .url()
            .query_pairs()
            .find(|(key, _)| key.eq_ignore_ascii_case("StartTimeTicks"))
            .and_then(|(_, v)| v.parse::<i64>().ok())
            .or(payload.start_time_ticks)
            .unwrap_or(0);
        let resume = if ticks > 0 {
            super::resume::selection(state, &input.context, &requested_item_id, ticks).await?
        } else {
            None
        };
        // A resume point names its copy. Otherwise successive episodes keep
        // the server of the previous one, then the viewer's earlier choice or
        // the preselected best version wins.
        let mut preferred = None;
        if let Some((target, source)) = resume {
            initial_target = target;
            payload.media_source_id = source.as_ref().map(|id| id.as_str().to_owned());
            selected_source = source;
        } else {
            if let Some(continuity) = &continuity {
                preferred = continuity
                    .preferred_target(state, &input.context, &requested_item_id)
                    .await?;
            }
            if preferred.is_none() {
                preferred = super::best_version::preferred_target(
                    state,
                    &input.context,
                    &requested_item_id,
                    &viewer_key,
                )
                .await?;
            }
        }
        if let Some(preferred) = preferred {
            initial_target = preferred;
        }
    }
    // Explicit false is a preview, not a change to the client's playing server.
    // Clients omitting IsPlayback establish continuity via successful reports.
    let is_playback = input
        .original_request
        .url()
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("IsPlayback"))
        .and_then(|(_, value)| value.to_ascii_lowercase().parse::<bool>().ok())
        .or(payload.is_playback)
        == Some(true);

    let plan = (MediaTargetResolver {
        media: &state.media_storage,
    })
    .plan(
        &input.context,
        initial_target,
        PlaybackIntent {
            item: &requested_item_id,
            source: selected_source.as_ref(),
            binding: None,
        },
        &state.server_storage,
        SelectionPolicy::Negotiation,
    )
    .await
    .map_err(|error| {
        ApplicationError::PlaybackResolution(error).at(FailureStage::NegotiationSelection)
    })?;
    let mut request = input.original_request;
    debug!(reason = ?plan.reason, "Playback selection planned");
    if let Some(member) = plan.target.member {
        *request.url_mut() =
            replace_path_id(request.url(), "Items", member.virtual_media_id.as_str())
                .ok_or(ApplicationError::InvalidInput("missing playback item path"))?;
    }
    let target = plan.target.backend;
    if default_aggregate_source {
        remove_source_query(&mut request);
    }
    let server = target.server();
    let session = target.session().ok_or_else(|| {
        ApplicationError::MissingIdentity("selected playback session")
            .at(FailureStage::CallerAuthentication)
    })?;
    remap_playback_request(&mut payload, state, session, server).await?;
    debug!(server_id = %server.id, "Forwarding playback negotiation");
    if is_get {
        *request.body_mut() = None;
        request
            .headers_mut()
            .remove(reqwest::header::CONTENT_LENGTH);
    } else {
        set_json_body(&mut request, &payload)?;
    }

    let request = state.request_builder().build(&target, &request).await?;

    let original_item_id = BackendItemId::from(contains_id(request.url(), "Items").ok_or(
        ApplicationError::InvalidInput("missing upstream playback item"),
    )?);
    match crate::application::request::response::execute_json_request::<PlaybackResponse>(
        &state.reqwest_client,
        request,
    )
    .await
    {
        Ok(mut response) => {
            // Jellyfin reports NotAllowed or NoCompatibleStream with status 200
            // and no play session. Pass it to the client, which shows the
            // reason, without reconciling or publishing any bindings.
            if response.media_sources.is_empty()
                && response
                    .extra
                    .get("ErrorCode")
                    .is_some_and(|code| code.is_string())
            {
                return Ok(response);
            }
            let play_session = PlaybackSessionId::from(response.play_session_id.as_deref().ok_or(
                ApplicationError::InvalidUpstreamPayload("missing playback session ID"),
            )?);
            // Preserve the client's intent to use the member's own source.
            // Web otherwise may select a different version with other tracks.
            if default_aggregate_source && !response.media_sources.is_empty() {
                let index = response
                    .media_sources
                    .iter()
                    .position(|source| {
                        MediaStorageService::normalize_uuid(&source.id)
                            == original_item_id.normalized().as_str()
                    })
                    .unwrap_or(0);
                let source = response.media_sources.remove(index);
                response.media_sources = vec![source];
            }
            let mut live_plans = process_playback_response(
                &mut response,
                state,
                server,
                session,
                proxy_api_key.as_deref(),
            )
            .await?;
            record_playback_sources(
                &state.media_storage,
                &requested_item_id,
                server,
                &original_item_id,
                source_generation,
                &mut response.media_sources,
            )
            .await?;
            let final_payload =
                serde_json::to_value(&response).map_err(ApplicationError::Serialization)?;
            serde_json::to_vec(&final_payload).map_err(ApplicationError::Serialization)?;
            // Reconciliation can discard stale sources. Publish only IDs actually
            // advertised, and validate the whole batch before touching any binding.
            live_plans.retain(|plan| {
                final_payload["MediaSources"]
                    .as_array()
                    .is_some_and(|sources| {
                        sources.iter().any(|source| {
                            source.as_object().is_some_and(|source| {
                                source.iter().any(|(key, value)| {
                                    key.eq_ignore_ascii_case("LiveStreamId")
                                        && value.as_str() == Some(plan.virtual_id())
                                })
                            })
                        })
                    })
            });
            super::lifecycle::PlaybackLifecycle::new(&state.playback_registry)
                .commit_live(&live_plans)
                .await
                .map_err(|error| {
                    ApplicationError::Internal(error.into()).at(FailureStage::PlaybackCommit)
                })?;
            // Register routable identities before publishing playback bindings.
            // A stale reconciliation may have removed unadvertisable sources.
            let viewer = ViewerId::from(session.user_id.as_str());
            for source in &response.media_sources {
                track_play_session(source, &play_session, &viewer, server, state).await;
            }
            track_playback_alias(&requested_item_id, &play_session, &viewer, server, state).await;
            super::lifecycle::PlaybackLifecycle::new(&state.playback_registry)
                .bind_original(&play_session, &viewer, server.id, &original_item_id)
                .await;
            if is_playback && !response.media_sources.is_empty() {
                if let Some(continuity) = &continuity {
                    continuity.remember(&state.client_sessions, server.id).await;
                }
                if explicit_source {
                    super::best_version::remember_choice(
                        state,
                        &requested_item_id,
                        &viewer_key,
                        server.id,
                    )
                    .await;
                }
            }
            debug!(server_id = %server.id, source_count = response.media_sources.len(), "Playback negotiation completed");
            if let Some(token) = proxy_api_key.as_deref() {
                state
                    .client_sessions
                    .cache_media_response(token, &final_payload)
                    .await;
            }
            Ok(response)
        }
        Err(e) => {
            error!("Failed to get playback info: {:?}", e);
            Err(e)
        }
    }
}

// Jellyfin binds the query parameter before the corresponding request DTO field.
/// Whether `source` names no particular version of the aggregate `item`.
/// That is the case for the aggregate's own ID, and for an aggregate ID that
/// another catalog scope published for the same copies: starting an episode
/// from Continue Watching, Jellyfin Web plays it from the series' episode list
/// but keeps the ID of the item it started as the source.
async fn names_aggregate_default(
    media: &MediaStorageService,
    item: &VirtualItemId,
    source: &VirtualItemId,
) -> Result<bool, sqlx::Error> {
    let Some(group) = media.get_media_version_group(item).await? else {
        return Ok(false);
    };
    if source.normalized() == item.normalized() {
        return Ok(true);
    }
    let Some(source_group) = media.get_media_version_group(source).await? else {
        return Ok(false);
    };
    if source_group.id == group.id {
        return Ok(true);
    }
    let members = media.get_media_version_members(group.id).await?;
    Ok(media
        .get_media_version_members(source_group.id)
        .await?
        .iter()
        .any(|source_member| {
            members
                .iter()
                .any(|member| member.mapping.id == source_member.mapping.id)
        }))
}

fn selected_source(request: &reqwest::Request, payload: &PlaybackRequest) -> Option<VirtualItemId> {
    request
        .url()
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("MediaSourceId"))
        .map(|(_, value)| value.into_owned())
        .or_else(|| payload.media_source_id.clone())
        .map(VirtualItemId::from)
}

fn remove_source_query(request: &mut reqwest::Request) {
    let pairs = request
        .url()
        .query_pairs()
        .filter(|(key, _)| !key.eq_ignore_ascii_case("MediaSourceId"))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    request
        .url_mut()
        .query_pairs_mut()
        .clear()
        .extend_pairs(pairs);
}

#[cfg(test)]
mod tests;
