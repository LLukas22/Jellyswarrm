//! Manage local users and backend federation from the administrative UI.
use askama::Template;
use axum::{
    extract::{Path, State},
    http::{header::HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Form,
};
use jellyfin_api::error::Error as BackendError;
use serde::Deserialize;
use std::collections::HashMap;
use tracing::{error, info};

use crate::{
    application::{admin::users::DiscoveredBackendUser, server_mappings::ServerMappingError},
    auth::federation::ServerSyncResult,
    auth::service::{LocalUser, LoginScreenError, ServerMapping},
    domain::security::Password,
    servers::storage::Server,
    ui::{render, state::ManagementState, UiError, UiResult},
};
use jellyswarrm_media::ServerId;

#[derive(Template)]
#[template(path = "admin/users.html")]
pub(crate) struct UsersPageTemplate {
    servers: Vec<Server>,
    can_browse_accounts: bool,
    pub(crate) ui_route: String,
}

pub(crate) struct UserWithMappings {
    pub(crate) user: LocalUser,
    pub(crate) mappings: Vec<(ServerMapping, Server, i64)>, // per mapping session count
    pub(crate) available_servers: Vec<Server>,              // servers not yet mapped
    can_choose_account: bool,
    pub(crate) total_sessions: i64,
    pub(crate) show_on_login_screen: Option<bool>,
}

#[derive(Template)]
#[template(path = "admin/user_list.html")]
pub(crate) struct UserListTemplate {
    pub(crate) users: Vec<UserWithMappings>,
    pub(crate) ui_route: String,
    pub(crate) sync_report: Option<Vec<ServerSyncResult>>,
}

#[derive(Template)]
#[template(path = "admin/user_item.html")]
pub(crate) struct UserItemTemplate {
    pub(crate) uwm: UserWithMappings,
    pub(crate) ui_route: String,
}

#[derive(Template)]
#[template(path = "admin/discovered_users.html")]
pub(crate) struct DiscoveredUsersTemplate {
    result: Result<Vec<DiscoveredBackendUser>, &'static str>,
}

#[derive(Deserialize)]
pub(crate) struct AddUserForm {
    pub(crate) username: String,
    pub(crate) password: Password,
    #[serde(default)]
    pub(crate) enable_federation: bool,
}

#[derive(Deserialize)]
pub(crate) struct AddMappingForm {
    pub(crate) user_id: String,
    pub(crate) server_id: ServerId,
    pub(crate) mapped_username: String,
    pub(crate) mapped_password: Password,
}

async fn discovery_servers(state: &ManagementState) -> Vec<ServerId> {
    state
        .server_storage
        .server_ids_with_admin()
        .await
        .unwrap_or_else(|e| {
            error!(
                error = &e as &dyn std::error::Error,
                "Failed to check server admin configuration"
            );
            Vec::new()
        })
}

pub(crate) async fn create_user_with_mappings(
    state: &ManagementState,
    user: LocalUser,
    servers: &[Server],
    discovery_servers: &[ServerId],
) -> UserWithMappings {
    // Session counts keyed by canonical server URL for template display.
    let mut session_counts: HashMap<String, i64> = HashMap::new();
    if let Ok(rows) = state
        .user_authorization
        .session_counts_by_server(&user.id)
        .await
    {
        for (url, cnt) in rows {
            session_counts.insert(url, cnt);
        }
    }

    let mappings_fetch = state
        .user_authorization
        .list_server_mappings(&user.id)
        .await;
    let mut mappings_vec: Vec<(ServerMapping, Server, i64)> = Vec::new();
    let mut mapped_server_ids: Vec<ServerId> = Vec::new();
    match mappings_fetch {
        Ok(mappings) => {
            for mapping in mappings {
                if let Some(server) = servers.iter().find(|srv| srv.id == mapping.server_id) {
                    let count = session_counts
                        .get(server.url.as_str())
                        .cloned()
                        .unwrap_or(0);
                    mappings_vec.push((mapping, server.clone(), count));
                    mapped_server_ids.push(server.id);
                }
            }
        }
        Err(e) => {
            error!("Failed to list mappings: {}", e);
        }
    }
    let available_servers: Vec<Server> = servers
        .iter()
        .filter(|srv| !mapped_server_ids.contains(&srv.id))
        .cloned()
        .collect();
    let user_total_sessions: i64 = mappings_vec.iter().map(|(_, _, c)| *c).sum();
    let show_on_login_screen = state
        .user_authorization
        .is_shown_on_login_screen(&user.id)
        .await
        .inspect_err(|e| error!("Failed to read login screen visibility: {}", e))
        .ok();
    UserWithMappings {
        user,
        mappings: mappings_vec,
        can_choose_account: available_servers
            .iter()
            .any(|server| discovery_servers.contains(&server.id)),
        available_servers,
        total_sessions: user_total_sessions,
        show_on_login_screen,
    }
}

/// Main users page
pub(crate) async fn users_page(State(state): State<ManagementState>) -> UiResult {
    let servers = state.server_storage.list_servers().await?;
    let configured = discovery_servers(&state).await;
    Ok(render(UsersPageTemplate {
        can_browse_accounts: servers.iter().any(|server| configured.contains(&server.id)),
        servers,
        ui_route: state.paths.ui_route(),
    }))
}

const USER_NOT_FOUND: &str = "User not found";

pub(crate) async fn get_user_item(state: &ManagementState, user_id: &str) -> UiResult {
    let servers = state.server_storage.list_servers().await?;
    let user = state.user_authorization.get_user_by_id(user_id).await?;
    let user = user.ok_or(UiError::not_found(USER_NOT_FOUND))?;
    let configured = discovery_servers(state).await;
    Ok(render(UserItemTemplate {
        uwm: create_user_with_mappings(state, user, &servers, &configured).await,
        ui_route: state.paths.ui_route(),
    }))
}

fn with_popup(mut response: Response, message: String) -> Response {
    let payload = serde_json::json!({
        "admin-popup": {
            "message": message,
        }
    })
    .to_string();

    match HeaderValue::from_str(&payload) {
        Ok(value) => {
            response.headers_mut().insert("HX-Trigger", value);
        }
        Err(e) => {
            error!("Failed to set HX-Trigger popup header: {}", e);
        }
    }

    response
}

async fn user_list(
    state: &ManagementState,
    sync_report: Option<Vec<ServerSyncResult>>,
) -> UiResult {
    // Fetch servers once for mapping lookup
    let servers = state.server_storage.list_servers().await?;
    let configured = discovery_servers(state).await;
    let mut users = Vec::new();
    for user in state.user_authorization.list_users().await? {
        users.push(create_user_with_mappings(state, user, &servers, &configured).await);
    }
    Ok(render(UserListTemplate {
        users,
        ui_route: state.paths.ui_route(),
        sync_report,
    }))
}

/// List users with mappings
pub(crate) async fn get_user_list(State(state): State<ManagementState>) -> UiResult {
    user_list(&state, None).await
}

pub(crate) async fn get_discovered_users(
    State(state): State<ManagementState>,
    Path(id): Path<ServerId>,
) -> impl IntoResponse {
    let result = state.user_administration.discover_backend_users(id).await;
    (
        [("Cache-Control", "no-store")],
        render(DiscoveredUsersTemplate { result }),
    )
}

/// Add user
pub(crate) async fn add_user(
    State(state): State<ManagementState>,
    Form(form): Form<AddUserForm>,
) -> UiResult {
    if form.username.trim().is_empty() {
        return Err(UiError::invalid("Username required"));
    }
    let user = state
        .user_authorization
        .create_user(&form.username, &form.password)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(error) if error.is_unique_violation() => {
                UiError::new(StatusCode::CONFLICT, "User already exists")
            }
            error => UiError::failed("Failed to create user")(error),
        })?;
    info!("Created user {}", form.username);
    let mut report = None;
    if form.enable_federation {
        let synced = state
            .federated_users
            .sync_user_to_all_servers(&form.username, &form.password, &user.id)
            .await;
        report = Some(synced);
    }
    user_list(&state, report).await
}

#[derive(Deserialize)]
pub(crate) struct DeleteUserForm {
    #[serde(default)]
    pub(crate) delete_federated: bool,
}

/// Delete user
pub(crate) async fn delete_user(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
    Form(form): Form<DeleteUserForm>,
) -> UiResult {
    let user = state.user_authorization.get_user_by_id(&user_id).await?;
    let user = user.ok_or(UiError::not_found(USER_NOT_FOUND))?;
    let mut report = None;
    if form.delete_federated {
        let deleted = state
            .federated_users
            .delete_user_from_all_servers(&user.original_username)
            .await;
        report = Some(deleted);
    }
    let deleted = state.user_authorization.delete_user(&user_id).await;
    let deleted = deleted.map_err(UiError::failed("Failed to delete user"))?;
    UiError::ensure_found(deleted, USER_NOT_FOUND)?;
    state.sessions.end_user_sessions(&user_id).await;
    user_list(&state, report).await
}

/// Add mapping
pub(crate) async fn add_mapping(
    State(state): State<ManagementState>,
    Form(form): Form<AddMappingForm>,
) -> UiResult {
    let popup = if form.mapped_username.trim().is_empty() {
        Some("Mapping username is required.".to_string())
    } else {
        let connected = state
            .server_mappings
            .connect(
                &form.user_id,
                form.server_id,
                &form.mapped_username,
                &form.mapped_password,
                &(&state.credentials.password()).into(),
            )
            .await;
        match connected {
            Ok(server) => {
                info!(
                    "Mapped local user '{}' to '{}' on server '{}'",
                    form.user_id, form.mapped_username, server.name
                );
                None
            }
            Err(ServerMappingError::MissingServer) => {
                Some("Selected server was not found. Please refresh and try again.".into())
            }
            Err(ServerMappingError::Backend(BackendError::AuthenticationFailed(_))) => {
                Some("Validation failed: username or password is incorrect.".into())
            }
            Err(ServerMappingError::Backend(error)) => {
                error!("Failed to validate mapping credentials: {error}");
                Some(format!("Could not validate these credentials: {error}"))
            }
            Err(error) => return Err(UiError::failed("Failed to add mapping")(error)),
        }
    };
    let item = get_user_item(&state, &form.user_id).await?;
    Ok(match popup {
        Some(message) => with_popup(item, message),
        None => item,
    })
}

/// Delete mapping
pub(crate) async fn delete_mapping(
    State(state): State<ManagementState>,
    Path((user_id, mapping_id)): Path<(String, i64)>,
) -> UiResult {
    let deleted = state
        .user_authorization
        .delete_server_mapping(mapping_id)
        .await
        .map_err(UiError::failed("Failed to delete mapping"))?;
    UiError::ensure_found(deleted, "Mapping not found")?;
    get_user_item(&state, &user_id).await
}

#[derive(Deserialize)]
pub(crate) struct LoginScreenForm {
    /// Unchecked checkboxes are omitted from the form body, so absent means hidden.
    #[serde(default)]
    pub(crate) show_on_login_screen: bool,
}

/// Show or hide a user's profile tile on client login screens.
pub(crate) async fn set_login_screen_visibility(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
    Form(form): Form<LoginScreenForm>,
) -> UiResult {
    let known = state
        .user_authorization
        .set_shown_on_login_screen(&user_id, form.show_on_login_screen)
        .await
        .map_err(|error| match error {
            LoginScreenError::UnsafeName => UiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "This username cannot be displayed safely on client login screens",
            ),
            LoginScreenError::Database(error) => {
                UiError::failed("Failed to update login screen visibility")(error)
            }
        })?;
    UiError::ensure_found(known, USER_NOT_FOUND)?;
    // The switch itself shows the new state, so no popup is needed.
    get_user_item(&state, &user_id).await
}

/// Delete sessions
pub(crate) async fn delete_sessions(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
) -> UiResult {
    state
        .user_authorization
        .delete_all_sessions_for_user(&user_id)
        .await
        .map_err(UiError::failed("Failed to delete user sessions"))?;
    state.sessions.end_user_sessions(&user_id).await;
    get_user_item(&state, &user_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{AppConfig, MediaStreamingMode},
        domain::security::encrypt_password,
        persistence::MIGRATOR,
        test_support::adapters::AdapterFixture,
    };

    async fn html(response: impl IntoResponse) -> String {
        let response = response.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn discovery_controls_require_an_eligible_server_and_preserve_manual_entry() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let config = AppConfig::default();
        let password = encrypt_password(&"secret".into(), &(&config.password).into()).unwrap();
        let state = AdapterFixture::new(pool, config).await.management;
        let servers = &state.server_storage;
        let id = servers
            .add_server("Home", "http://home.test", 100, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        servers
            .add_server(
                "Archive",
                "http://archive.test",
                50,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let user = state
            .user_authorization
            .create_user("David", &"local".into())
            .await
            .unwrap();

        let page = async || html(users_page(State(state.clone())).await).await;
        let list = async || html(get_user_list(State(state.clone())).await).await;
        assert!(!page().await.contains("Browse server accounts"));
        let manual = list().await;
        assert!(!manual.contains("Choose server account"));
        assert!(manual.contains("name=\"mapped_username\""));

        servers
            .add_server_admin(id, "admin", &password)
            .await
            .unwrap();
        assert!(page().await.contains("Browse server accounts"));
        assert!(list().await.contains("Choose server account"));

        let server = servers.get_server_by_id(id).await.unwrap().unwrap();
        state
            .user_authorization
            .add_server_mapping(&user.id, &server, "Dave", &"remote".into(), None)
            .await
            .unwrap();
        let item = html(get_user_item(&state, &user.id).await).await;
        assert!(!item.contains("Choose server account"));
        assert!(item.contains("Archive"));
        assert!(page().await.contains("Browse server accounts"));
        servers.delete_server_admin(id).await.unwrap();
        assert!(!page().await.contains("Browse server accounts"));
    }
}
