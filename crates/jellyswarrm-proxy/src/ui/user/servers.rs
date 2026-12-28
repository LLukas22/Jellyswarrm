//! Manage the current user’s backend server mappings and authentication methods.
use askama::Template;
use axum::{
    extract::{Path, State},
    Form, Json,
};
use hyper::StatusCode;
use jellyfin_api::error::Error as BackendError;
use jellyswarrm_media::ServerId;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use crate::{
    auth::mapping_authentication::MappingAuthenticationError,
    domain::security::Password,
    servers::storage::Server,
    ui::{
        auth::AuthenticatedUser, redirect_home, render, server_mappings::ServerMappingError,
        state::ManagementState, user::require_server, UiError, UiResult,
    },
};

#[derive(Template)]
#[template(path = "user/user_server_list.html")]
pub(crate) struct UserServerListTemplate {
    pub(crate) username: String,
    pub(crate) servers: Vec<Server>,
    pub(crate) unmapped_servers: Vec<Server>,
    pub(crate) ui_route: String,
}

#[derive(Deserialize)]
pub(crate) struct ConnectServerForm {
    pub(crate) username: String,
    pub(crate) password: Password,
}

#[derive(Serialize)]
pub(crate) struct QuickConnectProgress {
    status: &'static str,
    code: Option<String>,
    request_id: Option<String>,
}

pub(crate) async fn initiate_quick_connect(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(server_id): Path<ServerId>,
) -> Result<Json<QuickConnectProgress>, StatusCode> {
    let request = state
        .server_mappings
        .initiate(user.id, server_id)
        .await
        .map_err(quick_connect_error)?;
    Ok(Json(QuickConnectProgress {
        status: "pending",
        code: Some(request.code),
        request_id: Some(request.id),
    }))
}

pub(crate) async fn finish_quick_connect(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path((server_id, request_id)): Path<(ServerId, String)>,
) -> Result<Json<QuickConnectProgress>, StatusCode> {
    let connected = state
        .server_mappings
        .finish(&user.id, server_id, &request_id)
        .await
        .map_err(quick_connect_error)?;
    Ok(Json(QuickConnectProgress {
        status: if connected { "connected" } else { "pending" },
        code: None,
        request_id: None,
    }))
}

fn quick_connect_error(error: ServerMappingError) -> StatusCode {
    use ServerMappingError::*;
    match error {
        NotLocalUser => StatusCode::FORBIDDEN,
        MissingServer | MissingRequest => StatusCode::NOT_FOUND,
        Disabled => StatusCode::CONFLICT,
        Backend(_) | IncompleteLogin => StatusCode::BAD_GATEWAY,
        Storage(error) => {
            error!("Quick Connect mapping storage failed: {}", error);
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

#[derive(Template)]
#[template(path = "user/user_server_status.html")]
struct UserServerStatusTemplate {
    /// Who is signed in and the server's version, or why that failed.
    status: Result<String, String>,
}

pub(crate) async fn get_user_servers(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
) -> UiResult {
    let servers = state
        .user_authorization
        .get_mapped_servers(&user.id)
        .await?;
    let mut unmapped_servers = state.server_storage.list_servers().await?;
    unmapped_servers.retain(|server| !servers.iter().any(|mapped| mapped.id == server.id));
    Ok(render(UserServerListTemplate {
        username: user.username,
        servers,
        unmapped_servers,
        ui_route: state.paths.ui_route(),
    }))
}

pub(crate) async fn connect_server(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(server_id): Path<ServerId>,
    Form(form): Form<ConnectServerForm>,
) -> UiResult {
    let server = state
        .server_mappings
        .connect(&user.id, server_id, &form.username, &form.password)
        .await
        .map_err(|error| match error {
            ServerMappingError::MissingServer => UiError::not_found("Server not found"),
            ServerMappingError::Backend(BackendError::AuthenticationFailed(_)) => {
                UiError::banner("Invalid credentials")
            }
            ServerMappingError::Backend(error) => {
                error!("Failed to authenticate with upstream: {error}");
                UiError::banner(format!("Connection error: {error}"))
            }
            error => {
                error!("Failed to create mapping: {error:?}");
                UiError::banner("Database error")
            }
        })?;
    info!(
        "Created mapping for user {} to server {}",
        user.username, server.name
    );
    Ok(redirect_home(&state))
}

pub(crate) async fn delete_server_mapping(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(server_id): Path<ServerId>,
) -> UiResult {
    let users = &state.user_authorization;
    let mapping = users.get_server_mapping(&user.id, server_id).await?;
    let mapping = mapping.ok_or(UiError::not_found("Mapping not found"))?;
    if mapping.is_backend_admin {
        return Err(UiError::new(
            StatusCode::FORBIDDEN,
            "Protected backend administrator mappings cannot be removed from self-service.",
        ));
    }
    users.delete_server_mapping(mapping.id).await?;
    info!(
        "Deleted mapping for user {} to server {server_id}",
        user.username
    );
    Ok(redirect_home(&state))
}

pub(crate) async fn check_user_server_status(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(server_id): Path<ServerId>,
) -> UiResult {
    let server = require_server(&state, server_id).await?;
    let status = async {
        let login = state.mapping_authenticator.sign_in(&user.id, &server);
        let login = login.await?;
        let info = login.client.get_public_system_info().await;
        let name = login.user.name.clone();
        login.close().await;
        let version = info?.version;
        let version = version.as_deref().unwrap_or("unknown");
        Ok(format!("{name} - ({version})"))
    };
    let status = status
        .await
        .map_err(|error: MappingAuthenticationError| error.to_string());
    Ok(render(UserServerStatusTemplate { status }))
}
