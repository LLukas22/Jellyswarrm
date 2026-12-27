//! `/SyncPlay`: watch together. Handlers check that every member may play the
//! media before `syncplay/` changes the group.
use std::str::FromStr;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use tracing::{debug, info};
use uuid::Uuid;

use crate::{
    client_sessions::SessionCaller,
    error::ApplicationError,
    handlers::sessions::operations::may_play,
    services::Services,
    syncplay::{
        models::{GroupInfoDto, PlayRequestDto, QueueRequestDto, *},
        QueueAccessSnapshot,
    },
};

/// Group commands are fire-and-forget: the SyncPlay state machine decides the
/// effect and notifies members, so the caller always receives 204.
macro_rules! commands {
    (
        without_body: $($name:ident),* ;
        with_body: $($with_body:ident($payload:ty)),* $(,)?
    ) => {
        $(pub(crate) async fn $name(
            State(state): State<Services>,
            session: SessionCaller,
        ) -> StatusCode {
            state.syncplay.$name(&session).await;
            StatusCode::NO_CONTENT
        })*
        $(pub(crate) async fn $with_body(
            State(state): State<Services>,
            session: SessionCaller,
            Json(payload): Json<$payload>,
        ) -> StatusCode {
            state.syncplay.$with_body(&session, payload).await;
            StatusCode::NO_CONTENT
        })*
    };
}

commands! {
    without_body: unpause, pause, stop;
    with_body:
        set_playlist_item(SetPlaylistItemRequestDto),
        remove_from_playlist(RemoveFromPlaylistRequestDto),
        move_playlist_item(MovePlaylistItemRequestDto),
        seek(SeekRequestDto),
        buffering(BufferRequestDto),
        ready(BufferRequestDto),
        set_ignore_wait(IgnoreWaitRequestDto),
        set_repeat_mode(SetRepeatModeRequestDto),
        set_shuffle_mode(SetShuffleModeRequestDto),
        ping(PingRequestDto),
}

pub(crate) async fn create_group(
    State(state): State<Services>,
    session: SessionCaller,
    Json(payload): Json<NewGroupRequestDto>,
) -> Result<Json<GroupInfoDto>, StatusCode> {
    state
        .syncplay
        .create_group(&session, payload.group_name)
        .await
        .map(Json)
        .ok_or(StatusCode::CONFLICT)
}

pub(crate) async fn join_group(
    State(state): State<Services>,
    session: SessionCaller,
    Json(JoinGroupRequestDto { group_id }): Json<JoinGroupRequestDto>,
) -> Result<StatusCode, ApplicationError> {
    let mut expected = None;
    if let Some((_, items)) = state.syncplay.group_snapshot(group_id).await {
        if !may_play(&state, &session.user.id, &items, None).await? {
            state.syncplay.deny_library_access(&session).await;
            return Ok(StatusCode::NO_CONTENT);
        }
        expected = Some(items);
    }
    let joined = state.syncplay.join_group(&session, group_id, expected);
    Ok(if joined.await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CONFLICT
    })
}

pub(crate) async fn leave_group(
    State(state): State<Services>,
    session: SessionCaller,
) -> StatusCode {
    info!("SyncPlay leave requested");
    state.syncplay.leave_group(&session).await;
    StatusCode::NO_CONTENT
}

/// Only groups whose whole queue the caller may play.
pub(crate) async fn list_groups(
    State(state): State<Services>,
    session: SessionCaller,
) -> Result<Json<Vec<GroupInfoDto>>, ApplicationError> {
    let mut groups = Vec::new();
    for (group, items) in state.syncplay.list_group_snapshots().await {
        if may_play(&state, &session.user.id, &items, None).await? {
            groups.push(group);
        }
    }
    Ok(Json(groups))
}

pub(crate) async fn get_group(
    State(state): State<Services>,
    session: SessionCaller,
    Path(group_id): Path<String>,
) -> Result<Response, ApplicationError> {
    if let Ok(id) = Uuid::from_str(&group_id) {
        if let Some((group, items)) = state.syncplay.group_snapshot(id).await {
            if may_play(&state, &session.user.id, &items, None).await? {
                return Ok(Json(group).into_response());
            }
        }
    }
    Ok(StatusCode::NOT_FOUND.into_response())
}

pub(crate) async fn set_new_queue(
    State(state): State<Services>,
    session: SessionCaller,
    Json(payload): Json<PlayRequestDto>,
) -> Result<StatusCode, ApplicationError> {
    if let Some(checked) = queue_access(&state, &session, &payload.playing_queue).await? {
        let groups = &state.syncplay;
        groups
            .set_queue(&session, payload, checked, Utc::now())
            .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn queue_items(
    State(state): State<Services>,
    session: SessionCaller,
    Json(payload): Json<QueueRequestDto>,
) -> Result<StatusCode, ApplicationError> {
    if let Some(checked) = queue_access(&state, &session, &payload.item_ids).await? {
        let groups = &state.syncplay;
        groups.queue_items(&session, payload, checked).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The group's members, if all of them may play `items`. Tells the caller if not.
async fn queue_access(
    state: &Services,
    session: &SessionCaller,
    items: &[String],
) -> Result<Option<QueueAccessSnapshot>, sqlx::Error> {
    let Some(expected) = state.syncplay.queue_access(session).await else {
        return Ok(None);
    };
    for user in &expected.users {
        if !may_play(state, user, items, None).await? {
            state.syncplay.deny_library_access(session).await;
            return Ok(None);
        }
    }
    Ok(Some(expected))
}

pub(crate) async fn next_item(
    State(state): State<Services>,
    session: SessionCaller,
    payload: Option<Json<NextItemRequestDto>>,
) -> StatusCode {
    let item = payload.and_then(|Json(payload)| payload.playlist_item_id);
    state.syncplay.next_item(&session, item).await;
    StatusCode::NO_CONTENT
}

pub(crate) async fn previous_item(
    State(state): State<Services>,
    session: SessionCaller,
    payload: Option<Json<NextItemRequestDto>>,
) -> StatusCode {
    let item = payload.and_then(|Json(payload)| payload.playlist_item_id);
    state.syncplay.previous_item(&session, item).await;
    StatusCode::NO_CONTENT
}

pub(crate) async fn get_utc_time() -> Json<UtcTimeResponse> {
    let request_reception_time = Utc::now();
    let response_transmission_time = Utc::now();
    debug!("Handled local /GetUtcTime request");
    Json(UtcTimeResponse {
        request_reception_time,
        response_transmission_time,
    })
}
