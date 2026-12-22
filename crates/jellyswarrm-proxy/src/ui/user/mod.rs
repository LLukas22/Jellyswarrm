//! Compose authenticated user profile, backend mapping, and media management routes.
pub(crate) mod media;
pub(crate) mod profile;
pub(crate) mod servers;

use crate::{
    servers::storage::Server,
    ui::{state::ManagementState, UiError},
};
use jellyswarrm_media::ServerId;

pub(crate) async fn require_server(
    state: &ManagementState,
    server_id: ServerId,
) -> Result<Server, UiError> {
    let server = state.server_storage.get_server_by_id(server_id).await?;
    server.ok_or(UiError::not_found("Server not found"))
}

/// Authenticate the caller's saved mapping on one server, for pages that query it live.
pub(crate) async fn authenticate_user_on_server(
    state: &ManagementState,
    user: &crate::ui::auth::UiUser,
    server: &Server,
) -> Result<crate::auth::mapping_authentication::AuthenticatedMapping, String> {
    let mapping = state
        .user_authorization
        .get_server_mapping(&user.id, server)
        .await
        .map_err(|error| format!("Database error: {error}"))?
        .ok_or("No mapping found for user on this server")?;
    let local_user = state
        .user_authorization
        .get_user_by_id(&user.id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("Local user not found")?;
    state
        .mapping_authenticator
        .authenticate(&local_user, server, &mapping)
        .await
        .map_err(|error| error.to_string())
}
