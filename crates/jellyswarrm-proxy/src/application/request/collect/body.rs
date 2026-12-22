//! A JSON body in two steps: `parse` reads what the client claims without any
//! lookup, `resolve` finds the backends and play sessions behind those claims.
//! Neither decides access.
use anyhow::{anyhow, Result};

use crate::{
    application::{
        media_services::MediaServices,
        request::input::{BodyAnalysis, BodyKind},
    },
    auth::service::LocalUser,
    domain::user_id::UserId,
    protocol::{body::json_body, routes::PlaybackSessionAction},
    servers::storage::Server,
    translation::request_analyzer::{body_claims, BodyClaims},
};

/// Bodies that are absent, empty or not JSON are opaque and yield `None`.
pub(super) fn parse(
    request: &reqwest::Request,
    playback_session_action: Option<PlaybackSessionAction>,
) -> Result<Option<(serde_json::Value, BodyClaims)>> {
    let Some(mut json) = json_body(request) else {
        if playback_session_action.is_some() {
            return Err(anyhow!("playback session report requires a JSON body"));
        }
        return Ok(None);
    };
    let claims = body_claims(&mut json, playback_session_action)?;
    if playback_session_action.is_some() && claims.requested_play_item_id.is_none() {
        return Err(anyhow!("playback report requires an item"));
    }
    Ok(Some((json, claims)))
}

pub(super) async fn resolve(
    state: &MediaServices,
    json: serde_json::Value,
    claims: BodyClaims,
    viewer: Option<&UserId>,
    playback_session_action: Option<PlaybackSessionAction>,
) -> Result<BodyAnalysis> {
    let kind = if playback_session_action.is_some() {
        let viewer =
            viewer.ok_or_else(|| anyhow!("playback report requires an authenticated user"))?;
        let play_session = match &claims.requested_play_session_id {
            Some(session_id) => {
                state
                    .playback_registry
                    .resolve_report_binding(session_id, &viewer.as_str().into())
                    .await?
            }
            None => None,
        };
        BodyKind::Report { json, play_session }
    } else {
        BodyKind::Other {
            server: claimed_server(state, &claims, viewer).await?,
        }
    };
    Ok(BodyAnalysis { claims, kind })
}

/// The backend that owns most of the claimed items and play sessions.
async fn claimed_server(
    state: &MediaServices,
    claims: &BodyClaims,
    viewer: Option<&UserId>,
) -> Result<Option<Server>, sqlx::Error> {
    let mut owners = Vec::new();
    for id in &claims.found_ids {
        let id = id.as_str().into();
        let mapped = state
            .media_storage
            .get_media_mapping_with_server(&id)
            .await?;
        owners.extend(match mapped {
            Some((_, server)) => Some(server),
            None => state
                .url_selection
                .media_version_member(&id, None, None)
                .await?
                .map(|member| member.server),
        });
    }
    if let Some(viewer) = viewer {
        for id in &claims.found_session_ids {
            let Some(session) = state
                .playback_registry
                .get_session_for_user(&id.as_str().into(), &viewer.as_str().into())
                .await
            else {
                continue;
            };
            match state
                .server_storage
                .get_server_by_id(session.server_id)
                .await?
            {
                Some(server) => owners.push(server),
                None => {
                    state
                        .playback_registry
                        .remove_sessions_for_server(session.server_id)
                        .await
                }
            }
        }
    }
    Ok(most_common(owners))
}

/// The user an unauthenticated body names. Legacy metadata only: it never
/// authenticates the caller.
pub(super) async fn claimed_user(
    state: &MediaServices,
    claims: &BodyClaims,
) -> Result<Option<LocalUser>, sqlx::Error> {
    let mut users = Vec::new();
    for id in &claims.found_user_ids {
        users.extend(state.user_authorization.get_user_by_id(id).await?);
    }
    Ok(most_common(users))
}

fn most_common<T: Eq + std::hash::Hash>(values: Vec<T>) -> Option<T> {
    let mut counts = std::collections::HashMap::new();
    for value in values {
        *counts.entry(value).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .map(|(value, _)| value)
}
