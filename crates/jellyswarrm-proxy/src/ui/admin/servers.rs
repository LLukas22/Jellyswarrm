//! Render and mutate configured backend servers from the administrative UI.
use askama::Template;
use axum::{
    extract::{Path, State},
    http::{header::HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    Form,
};
use jellyfin_api::error::Error as BackendError;
use jellyswarrm_media::ServerId;
use serde::Deserialize;
use tracing::{error, info};

use crate::{
    auth::{service::LocalUser, temporary_login::SaveAdminError},
    config::MediaStreamingMode,
    domain::security::Password,
    error::{diagnostic, ApplicationError},
    servers::Server,
    ui::{admin::protection::ProtectionError, render, state::ManagementState, UiError, UiResult},
};

#[derive(Template)]
#[template(path = "admin/servers.html")]
pub(crate) struct ServersPageTemplate {
    /// Choices for the connection speeds.
    users: Vec<LocalUser>,
    pub(crate) ui_route: String,
}

pub(crate) struct ServerWithAdmin {
    pub(crate) server: Server,
    pub(crate) has_admin: bool,
    pub(crate) is_redirect: bool,
    pub(crate) is_proxy: bool,
    pub(crate) admin_prompt_label: String,
}

#[derive(Template)]
#[template(path = "admin/server_list.html")]
pub(crate) struct ServerListTemplate {
    pub(crate) servers: Vec<ServerWithAdmin>,
    pub(crate) ui_route: String,
}

#[derive(Deserialize)]
pub(crate) struct AddServerForm {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) priority: i32,
    pub(crate) media_streaming_mode: String,
}

#[derive(Deserialize)]
pub(crate) struct UpdatePriorityForm {
    pub(crate) priority: i32,
    #[serde(default)]
    pub(crate) admin_password: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct UpdateMediaStreamingModeForm {
    pub(crate) media_streaming_mode: String,
    #[serde(default)]
    pub(crate) admin_password: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct UpdateServerSettingsForm {
    pub(crate) priority: i32,
    pub(crate) media_streaming_mode: String,
    #[serde(default)]
    pub(crate) admin_password: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ServerAdminConfirmForm {
    #[serde(default)]
    pub(crate) admin_password: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct AddServerAdminForm {
    pub(crate) username: String,
    pub(crate) password: Password,
    #[serde(default)]
    pub(crate) current_admin_password: Option<String>,
}

fn protection_error_response(err: ProtectionError) -> Response {
    let status = err.status_code();
    let msg = err.to_string();
    let escaped = msg
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    let mut response = (
        status,
        Html(format!(
            "<div style=\"background-color: #e74c3c; color: white; padding: 0.75rem; border-radius: 0.25rem; margin-bottom: 1rem;\">{escaped}</div>"
        )),
    )
        .into_response();
    response
        .headers_mut()
        .insert("X-Jellyswarrm-Swap-Error", HeaderValue::from_static("true"));
    let payload = serde_json::json!({
        "admin-popup": {
            "message": msg,
        }
    })
    .to_string();
    if let Ok(value) = HeaderValue::from_str(&payload) {
        response.headers_mut().insert("HX-Trigger", value);
    }
    response
}

fn swap_error(status: StatusCode, message: &str) -> Response {
    let mut response = (
        status,
        Html(format!("<div class=\"alert alert-error\">{message}</div>")),
    )
        .into_response();
    response
        .headers_mut()
        .insert("X-Jellyswarrm-Swap-Error", HeaderValue::from_static("true"));
    response
}

async fn server_list(state: &ManagementState) -> Result<ServerListTemplate, sqlx::Error> {
    let with_admin = state.server_storage.server_ids_with_admin().await?;
    let servers = state.server_storage.list_servers().await?;
    let mut views = Vec::with_capacity(servers.len());
    for server in servers {
        let admin_prompt_label = state
            .admin_protection
            .server_admin_prompt_label(server.id, &server.name)
            .await;
        views.push(ServerWithAdmin {
            has_admin: with_admin.contains(&server.id),
            is_redirect: server.media_streaming_mode == MediaStreamingMode::Redirect,
            is_proxy: server.media_streaming_mode == MediaStreamingMode::Proxy,
            admin_prompt_label,
            server,
        });
    }
    Ok(ServerListTemplate {
        servers: views,
        ui_route: state.paths.ui_route(),
    })
}

/// Main servers management page
pub(crate) async fn servers_page(State(state): State<ManagementState>) -> impl IntoResponse {
    let users = state.user_authorization.list_users().await;
    let template = ServersPageTemplate {
        users: users.unwrap_or_else(|error| {
            error!(
                error = &error as &dyn std::error::Error,
                "Could not load users for the connection speeds"
            );
            Vec::new()
        }),
        ui_route: state.paths.ui_route(),
    };

    render(template)
}

/// Get server list partial (for HTMX)
pub(crate) async fn get_server_list(State(state): State<ManagementState>) -> UiResult {
    Ok(render(server_list(&state).await?))
}

fn valid_priority(priority: i32) -> Result<i32, UiError> {
    if (1..=999).contains(&priority) {
        Ok(priority)
    } else {
        Err(UiError::invalid("Priority must be between 1 and 999"))
    }
}

fn valid_streaming_mode(mode: &str) -> Result<MediaStreamingMode, UiError> {
    mode.parse()
        .map_err(|_| UiError::invalid("Invalid streaming mode"))
}

/// Add a new server
pub(crate) async fn add_server(
    State(state): State<ManagementState>,
    Form(form): Form<AddServerForm>,
) -> UiResult {
    let (name, url) = (form.name.trim(), form.url.trim());
    if name.is_empty() {
        return Err(UiError::invalid("Server name cannot be empty"));
    }
    if url.is_empty() {
        return Err(UiError::invalid("Server URL cannot be empty"));
    }
    let priority = valid_priority(form.priority)?;
    let mode = valid_streaming_mode(&form.media_streaming_mode)?;
    let servers = &state.server_storage;
    let added = servers.add_server(name, url, priority, mode).await;
    let server_id = added.map_err(|error| {
        error!("Failed to add server: {}", diagnostic(&error));
        UiError::invalid(add_server_problem(&error))
    })?;
    state.catalog_snapshots.invalidate_all();
    servers.check_servers_health().await;
    info!("Added new server: {name} ({url}) with ID: {server_id}");
    get_server_list(State(state)).await
}

fn add_server_problem(error: &ApplicationError) -> &'static str {
    match error {
        ApplicationError::InvalidRequest(_) => "Invalid URL format",
        ApplicationError::Storage(sqlx::Error::Database(cause)) if cause.is_unique_violation() => {
            let message = cause.message();
            if message.contains("idx_servers_url_unique") || message.contains("servers.url") {
                "A server with that URL already exists"
            } else {
                "A server with that name already exists"
            }
        }
        _ => "Failed to add server",
    }
}

/// Update server media streaming mode
pub(crate) async fn update_server_media_streaming_mode(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
    Form(form): Form<UpdateMediaStreamingModeForm>,
) -> Response {
    if let Err(err) = state
        .admin_protection
        .verify_server_admin_password(server_id, form.admin_password.as_deref())
        .await
    {
        return protection_error_response(err);
    }
    let mode = match valid_streaming_mode(&form.media_streaming_mode) {
        Ok(mode) => mode,
        Err(err) => return err.into_response(),
    };
    let updated = match state
        .server_storage
        .update_server_media_streaming_mode(server_id, mode)
        .await
    {
        Ok(updated) => updated,
        Err(error) => {
            return UiError::failed("Failed to update streaming mode")(error).into_response()
        }
    };
    if let Err(err) = UiError::ensure_found(updated, "Server not found") {
        return err.into_response();
    }
    state.catalog_snapshots.invalidate_all();
    info!("Set server {server_id} media streaming mode to {mode}");
    get_server_list(State(state)).await.into_response()
}

/// Update server priority and streaming mode together (used by password-gated modal)
pub(crate) async fn update_server_settings(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
    Form(form): Form<UpdateServerSettingsForm>,
) -> Response {
    if let Err(err) = state
        .admin_protection
        .verify_server_admin_password(server_id, form.admin_password.as_deref())
        .await
    {
        return protection_error_response(err);
    }
    let priority = match valid_priority(form.priority) {
        Ok(priority) => priority,
        Err(_) => {
            return swap_error(
                StatusCode::BAD_REQUEST,
                "Priority must be between 1 and 999",
            )
        }
    };
    let mode = match valid_streaming_mode(&form.media_streaming_mode) {
        Ok(mode) => mode,
        Err(_) => return swap_error(StatusCode::BAD_REQUEST, "Invalid streaming mode"),
    };
    let updated = match state
        .server_storage
        .update_server_priority(server_id, priority)
        .await
    {
        Ok(updated) => updated,
        Err(error) => {
            error!("Failed to update server priority: {error}");
            return swap_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update priority",
            );
        }
    };
    if !updated {
        return swap_error(StatusCode::NOT_FOUND, "Server not found");
    }
    if let Err(error) = state
        .server_storage
        .update_server_media_streaming_mode(server_id, mode)
        .await
    {
        error!("Failed to update server media streaming mode: {error}");
        return swap_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update streaming mode",
        );
    }
    state.catalog_snapshots.invalidate_all();
    match server_list(&state).await.and_then(|list| {
        list.render()
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))
    }) {
        Ok(html) => Html(format!(
            r#"<div id="server-list" hx-swap-oob="innerHTML">{html}</div>"#
        ))
        .into_response(),
        Err(error) => UiError::failed("Failed to render server list")(error).into_response(),
    }
}

/// Delete a server
pub(crate) async fn delete_server(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
) -> Response {
    if let Err(err) = state
        .admin_protection
        .verify_server_admin_password(server_id, None)
        .await
    {
        return protection_error_response(err);
    }
    let deleted = match state.server_storage.delete_server(server_id).await {
        Ok(deleted) => deleted,
        Err(error) => return UiError::failed("Failed to delete server")(error).into_response(),
    };
    if let Err(err) = UiError::ensure_found(deleted, "Server not found") {
        return err.into_response();
    }
    state.catalog_snapshots.invalidate_all();
    let playback = &state.playback_registry;
    playback.remove_sessions_for_server(server_id).await;
    info!("Deleted server with ID: {server_id}");
    get_server_list(State(state)).await.into_response()
}

/// Delete a server with admin password confirmation via POST modal
pub(crate) async fn delete_server_confirmed(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
    Form(form): Form<ServerAdminConfirmForm>,
) -> Response {
    if let Err(err) = state
        .admin_protection
        .verify_server_admin_password(server_id, form.admin_password.as_deref())
        .await
    {
        return protection_error_response(err);
    }
    let deleted = match state.server_storage.delete_server(server_id).await {
        Ok(deleted) => deleted,
        Err(error) => return UiError::failed("Failed to delete server")(error).into_response(),
    };
    if !deleted {
        return swap_error(StatusCode::NOT_FOUND, "Server not found");
    }
    state.catalog_snapshots.invalidate_all();
    state
        .playback_registry
        .remove_sessions_for_server(server_id)
        .await;
    info!("Deleted server with ID: {server_id}");
    match server_list(&state).await.and_then(|list| {
        list.render()
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))
    }) {
        Ok(html) => Html(format!(
            r#"<div id="server-list" hx-swap-oob="innerHTML">{html}</div>"#
        ))
        .into_response(),
        Err(error) => UiError::failed("Failed to render server list")(error).into_response(),
    }
}

/// Update server priority
pub(crate) async fn update_server_priority(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
    Form(form): Form<UpdatePriorityForm>,
) -> Response {
    if let Err(err) = state
        .admin_protection
        .verify_server_admin_password(server_id, form.admin_password.as_deref())
        .await
    {
        return protection_error_response(err);
    }
    let priority = match valid_priority(form.priority) {
        Ok(priority) => priority,
        Err(err) => return err.into_response(),
    };
    let updated = match state
        .server_storage
        .update_server_priority(server_id, priority)
        .await
    {
        Ok(updated) => updated,
        Err(error) => return UiError::failed("Failed to update priority")(error).into_response(),
    };
    if let Err(err) = UiError::ensure_found(updated, "Server not found") {
        return err.into_response();
    }
    state.catalog_snapshots.invalidate_all();
    info!("Set server {server_id} priority to {priority}");
    get_server_list(State(state)).await.into_response()
}

/// Add server admin
pub(crate) async fn add_server_admin(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
    Form(form): Form<AddServerAdminForm>,
) -> Response {
    if let Ok(Some(_)) = state.server_storage.get_server_admin(server_id).await {
        if let Err(err) = state
            .admin_protection
            .verify_server_admin_password(server_id, form.current_admin_password.as_deref())
            .await
        {
            return protection_error_response(err);
        }
    }
    if let Err(error) = state
        .admins
        .save(server_id, &form.username, &form.password)
        .await
    {
        return UiError::from(error).into_response();
    }
    match server_list(&state).await.and_then(|list| {
        list.render()
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))
    }) {
        Ok(html) => Html(format!(
            r#"<div id="server-list" hx-swap-oob="innerHTML">{html}</div>"#
        ))
        .into_response(),
        Err(error) => UiError::failed("Template error")(error).into_response(),
    }
}

// Keep upstream failure details out of HTML (and credentials out of logs).
impl From<SaveAdminError> for UiError {
    fn from(error: SaveAdminError) -> Self {
        match error {
            SaveAdminError::NotFound => Self::not_found("Server not found"),
            SaveAdminError::NotAdministrator => {
                Self::banner("User is not an administrator on this server")
            }
            SaveAdminError::Authentication(BackendError::AuthenticationFailed(_)) => {
                Self::banner("Invalid credentials")
            }
            SaveAdminError::Authentication(_) => Self::banner("Connection error"),
            SaveAdminError::Encryption(error) => Self::failed("Encryption failed")(error),
            SaveAdminError::Storage(error) => error.into(),
        }
    }
}

/// Delete server admin
pub(crate) async fn delete_server_admin(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
) -> Response {
    if let Err(err) = state
        .admin_protection
        .verify_server_admin_password(server_id, None)
        .await
    {
        return protection_error_response(err);
    }
    let deleted = match state.server_storage.delete_server_admin(server_id).await {
        Ok(deleted) => deleted,
        Err(error) => return UiError::from(error).into_response(),
    };
    if let Err(err) = UiError::ensure_found(deleted, "Admin not found") {
        return err.into_response();
    }
    info!("Deleted admin for server ID: {server_id}");
    get_server_list(State(state)).await.into_response()
}

/// Delete server admin with admin password confirmation via POST modal
pub(crate) async fn delete_server_admin_confirmed(
    State(state): State<ManagementState>,
    Path(server_id): Path<ServerId>,
    Form(form): Form<ServerAdminConfirmForm>,
) -> Response {
    if let Err(err) = state
        .admin_protection
        .verify_server_admin_password(server_id, form.admin_password.as_deref())
        .await
    {
        return protection_error_response(err);
    }
    let deleted = match state.server_storage.delete_server_admin(server_id).await {
        Ok(deleted) => deleted,
        Err(error) => return UiError::from(error).into_response(),
    };
    if !deleted {
        return swap_error(StatusCode::NOT_FOUND, "Admin not found");
    }
    info!("Deleted admin for server ID: {server_id}");
    match server_list(&state).await.and_then(|list| {
        list.render()
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))
    }) {
        Ok(html) => Html(format!(
            r#"<div id="server-list" hx-swap-oob="innerHTML">{html}</div>"#
        ))
        .into_response(),
        Err(error) => UiError::failed("Template error")(error).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        config::AppConfig, persistence::MIGRATOR, playback::PlaybackSession,
        test_support::adapters::AdapterFixture,
    };

    use super::*;

    #[tokio::test]
    async fn registry_changes_are_visible_to_mapping_reads_and_deletion_releases_playback() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let state = AdapterFixture::new(pool, AppConfig::default())
            .await
            .management;
        let registry = &state.server_storage;
        let media = &state.media_storage;
        let playback = &state.playback_registry;
        let id = registry
            .add_server(
                "Backend",
                "http://backend.example",
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let server = registry.get_server_by_id(id).await.unwrap().unwrap();
        let mapping = media
            .get_or_create_media_mapping(&"item".into(), &server)
            .await
            .unwrap();
        assert_eq!(
            media
                .item(&mapping.virtual_media_id)
                .await
                .unwrap()
                .unwrap()
                .server
                .priority,
            100
        );
        playback
            .add_session(PlaybackSession {
                session_id: "play".into(),
                item_id: mapping.virtual_media_id.clone(),
                user_id: "viewer".into(),
                server_id: id,
                original_item_id: Some("item".into()),
            })
            .await;
        let priority = Form(UpdatePriorityForm {
            priority: 999,
            admin_password: None,
        });
        let updated = update_server_priority(State(state.clone()), Path(id), priority).await;
        assert_eq!(updated.status(), StatusCode::OK);
        let mode = Form(UpdateMediaStreamingModeForm {
            media_streaming_mode: "Redirect".into(),
            admin_password: None,
        });
        let updated =
            update_server_media_streaming_mode(State(state.clone()), Path(id), mode).await;
        assert_eq!(updated.status(), StatusCode::OK);
        let resolved = media
            .item(&mapping.virtual_media_id)
            .await
            .unwrap()
            .unwrap()
            .server;
        assert_eq!(resolved.priority, 999);
        assert_eq!(resolved.media_streaming_mode, MediaStreamingMode::Redirect);
        let delete = || delete_server(State(state.clone()), Path(id));
        assert_eq!(delete().await.status(), StatusCode::OK);
        assert!(media
            .item(&mapping.virtual_media_id)
            .await
            .unwrap()
            .is_none());
        assert!(playback.get_session("play").await.is_none());
        assert_eq!(delete().await.status(), StatusCode::NOT_FOUND);
    }
}
