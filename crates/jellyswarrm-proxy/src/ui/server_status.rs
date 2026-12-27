//! Present backend registry health and availability to the management UI.
use askama::Template;
use axum::extract::{Path, State};
use jellyswarrm_media::ServerId;

use crate::{
    servers::storage::ServerHealthStatus,
    ui::{render, state::ManagementState, user::require_server, UiResult},
};

#[derive(Template)]
#[template(path = "admin/server_status.html")]
pub(crate) struct ServerStatusTemplate {
    pub(crate) error_message: Option<String>,
    pub(crate) server_version: Option<String>,
}

/// Check server status
pub(crate) async fn check_server_status(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
) -> UiResult {
    require_server(&state, server_id).await?;
    let template = match state.server_storage.server_status(server_id).await {
        ServerHealthStatus::Healthy(info) => ServerStatusTemplate {
            error_message: None,
            server_version: info.version,
        },
        ServerHealthStatus::Unhealthy(error) => ServerStatusTemplate {
            error_message: Some(format!("Error: {error}")),
            server_version: None,
        },
    };
    Ok(render(template))
}
