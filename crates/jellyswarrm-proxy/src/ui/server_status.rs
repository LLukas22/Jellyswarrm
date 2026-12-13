//! Present backend registry health and availability to the management UI.
use askama::Template;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse},
};
use tracing::error;

use crate::{
    domain::ids::ServerId,
    servers::storage::{ServerHealthStatus, ServerStorageService},
};
use std::sync::Arc;

#[derive(Template)]
#[template(path = "admin/server_status.html")]
pub(crate) struct ServerStatusTemplate {
    pub(crate) error_message: Option<String>,
    pub(crate) server_version: Option<String>,
}

/// Check server status
pub(crate) async fn check_server_status(
    State(state): State<Arc<ServerStorageService>>,
    Path(server_id): Path<ServerId>,
) -> impl IntoResponse {
    // Get the server details first
    match state.get_server_by_id(server_id).await {
        Ok(Some(_)) => {
            let template = match state.server_status(server_id).await {
                ServerHealthStatus::Healthy(info) => ServerStatusTemplate {
                    error_message: None,
                    server_version: info.version,
                },
                ServerHealthStatus::Unhealthy(error) => ServerStatusTemplate {
                    error_message: Some(format!("Error: {error}")),
                    server_version: None,
                },
            };
            crate::ui::render(template)
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Html("<span style=\"color: #dc3545;\">Server not found</span>"),
        )
            .into_response(),
        Err(e) => {
            error!("Failed to get server: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<span style=\"color: #dc3545;\">Database error</span>"),
            )
                .into_response()
        }
    }
}
