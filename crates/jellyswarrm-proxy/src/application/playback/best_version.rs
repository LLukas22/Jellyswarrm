//! Default owner for a merged item when `prefer_best_version` is enabled and a
//! client starts playback without naming a version. Explicit sources, playback
//! bindings and episode continuity remain authoritative, and a version the
//! viewer chose earlier wins over the best one.
use super::target::remembered_target;
use crate::application::{
    error::ApplicationError,
    media_services::MediaServices,
    request::context::{AuthorizedTarget, RequestContext},
};
use jellyswarrm_media::{ServerId, VirtualItemId};
use tracing::warn;

/// The server of the viewer's earlier choice, otherwise of the best version
/// the last default detail response preselected.
pub(crate) async fn preferred_target(
    state: &MediaServices,
    context: &RequestContext,
    item: &VirtualItemId,
    viewer: &str,
) -> Result<Option<AuthorizedTarget>, ApplicationError> {
    if !state.prefer_best_version_enabled().await {
        return Ok(None);
    }
    let Some(group) = state
        .media_storage
        .get_media_version_group(item)
        .await
        .map_err(ApplicationError::Storage)?
    else {
        return Ok(None);
    };
    let Some(server_id) = state.version_hints.preferred_server(viewer, group.id).await else {
        return Ok(None);
    };
    let members = state
        .media_storage
        .get_media_version_members(group.id)
        .await
        .map_err(ApplicationError::Storage)?;
    Ok(remembered_target(&state.server_storage, context, &members, server_id).await)
}

/// Remember the server of a version the viewer started by naming it, so a
/// later start without a version (for example resuming from the home screen)
/// stays on that copy instead of switching to the best one.
///
/// Playback already succeeded, so a lookup failure only skips the hint.
pub(crate) async fn remember_choice(
    state: &MediaServices,
    item: &VirtualItemId,
    viewer: &str,
    server_id: ServerId,
) {
    if !state.prefer_best_version_enabled().await {
        return;
    }
    match state.media_storage.get_media_version_group(item).await {
        Ok(Some(group)) => {
            state
                .version_hints
                .remember_choice(viewer, group.id, server_id)
                .await;
        }
        Ok(None) => {}
        Err(error) => warn!(
            error = &error as &dyn std::error::Error,
            "Could not remember the chosen media version"
        ),
    }
}
