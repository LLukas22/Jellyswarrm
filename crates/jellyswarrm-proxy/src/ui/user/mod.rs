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
