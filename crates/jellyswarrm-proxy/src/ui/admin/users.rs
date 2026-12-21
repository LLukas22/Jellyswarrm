//! Manage local users and backend federation from the administrative UI.
use askama::Template;
use axum::{
    extract::{Path, State},
    http::{header::HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    Form,
};
use jellyfin_api::JellyfinClient;
use serde::Deserialize;
use std::collections::HashMap;
use tracing::{error, info};

use crate::{
    application::admin::users::DiscoveredBackendUser,
    auth::federation::ServerSyncResult,
    auth::service::{LocalUser, LoginScreenError, ServerMapping},
    domain::ids::ServerId,
    domain::security::Password,
    http::state::ManagementState,
    libraries::service::normalize_library_id,
    servers::storage::Server,
};

#[derive(Template)]
#[template(path = "admin/users.html")]
pub(crate) struct UsersPageTemplate {
    servers: Vec<Server>,
    can_browse_accounts: bool,
    pub(crate) ui_route: String,
}

pub(crate) struct LibraryAccessOptionView {
    pub(crate) library_id: String,
    pub(crate) name: String,
    pub(crate) collection_type: String,
    pub(crate) allowed: bool,
}

pub(crate) struct ServerMappingView {
    pub(crate) mapping: ServerMapping,
    pub(crate) server: Server,
    pub(crate) session_count: i64,
    pub(crate) allow_all_libraries: bool,
    pub(crate) allowed_count: usize,
    pub(crate) total_libraries: usize,
    pub(crate) libraries: Vec<LibraryAccessOptionView>,
}

pub(crate) struct UserWithMappings {
    pub(crate) user: LocalUser,
    pub(crate) mappings: Vec<ServerMappingView>,
    pub(crate) available_servers: Vec<Server>, // servers not yet mapped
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

    let policies = state
        .virtual_library_service
        .list_user_library_policies(&user.id)
        .await
        .unwrap_or_default();
    let discovered_libraries = state
        .virtual_library_service
        .list_discovered_libraries()
        .await
        .unwrap_or_default();

    let mappings_fetch = state
        .user_authorization
        .list_server_mappings(&user.id)
        .await;
    let mut mappings_vec: Vec<ServerMappingView> = Vec::new();
    let mut mapped_server_ids: Vec<ServerId> = Vec::new();
    match mappings_fetch {
        Ok(mappings) => {
            for mapping in mappings {
                if let Some(server) = servers.iter().find(|srv| srv.id == mapping.server_id) {
                    let count = session_counts
                        .get(server.url.as_str())
                        .cloned()
                        .unwrap_or(0);
                    let policy = policies.get(&server.id).cloned().unwrap_or_default();
                    let server_libs: Vec<LibraryAccessOptionView> = discovered_libraries
                        .iter()
                        .filter(|lib| lib.server_id == server.id)
                        .map(|lib| {
                            let norm_id = normalize_library_id(&lib.original_library_id);
                            let allowed = policy.allow_all_libraries
                                || policy.allowed_library_ids.contains(&norm_id);
                            LibraryAccessOptionView {
                                library_id: norm_id,
                                name: lib.name.clone(),
                                collection_type: if lib.collection_type.trim().is_empty() {
                                    "mixed".to_string()
                                } else {
                                    lib.collection_type.clone()
                                },
                                allowed,
                            }
                        })
                        .collect();
                    let total_libraries = server_libs.len();
                    let allowed_count = server_libs.iter().filter(|l| l.allowed).count();
                    mappings_vec.push(ServerMappingView {
                        mapping,
                        server: server.clone(),
                        session_count: count,
                        allow_all_libraries: policy.allow_all_libraries,
                        allowed_count,
                        total_libraries,
                        libraries: server_libs,
                    });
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
    let user_total_sessions: i64 = mappings_vec.iter().map(|m| m.session_count).sum();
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
pub(crate) async fn users_page(State(state): State<ManagementState>) -> impl IntoResponse {
    let servers = match state.server_storage.list_servers().await {
        Ok(servers) => servers,
        Err(e) => {
            error!(
                error = &e as &dyn std::error::Error,
                "Failed to list servers for account discovery"
            );
            return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response();
        }
    };
    let configured = discovery_servers(&state).await;
    let template = UsersPageTemplate {
        can_browse_accounts: servers.iter().any(|server| configured.contains(&server.id)),
        servers,
        ui_route: state.paths.ui_route(),
    };
    crate::ui::render(template)
}

pub(crate) async fn get_user_item(state: &ManagementState, user_id: &str) -> impl IntoResponse {
    let servers = match state.server_storage.list_servers().await {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to list servers: {}", e);
            return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response();
        }
    };

    let user = match state.user_authorization.get_user_by_id(user_id).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Html("<div class=\"alert alert-error\">User not found</div>"),
            )
                .into_response();
        }
        Err(e) => {
            error!("Failed to fetch user by id {}: {}", user_id, e);
            return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response();
        }
    };

    // Build UserWithMappings and render single item template
    let configured = discovery_servers(state).await;
    let uwm = create_user_with_mappings(state, user, &servers, &configured).await;
    let template = UserItemTemplate {
        uwm,
        ui_route: state.paths.ui_route(),
    };
    crate::ui::render(template)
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

async fn user_item_with_popup(state: &ManagementState, user_id: &str, message: String) -> Response {
    let response = get_user_item(state, user_id).await.into_response();
    with_popup(response, message)
}

async fn get_user_list_impl(
    state: &ManagementState,
    report: Option<Vec<ServerSyncResult>>,
) -> impl IntoResponse {
    // Fetch servers once for mapping lookup
    let servers = match state.server_storage.list_servers().await {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to list servers: {}", e);
            return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response();
        }
    };

    match state.user_authorization.list_users().await {
        Ok(users) => {
            let configured = discovery_servers(state).await;
            let mut result = Vec::new();
            for user in users {
                result.push(create_user_with_mappings(state, user, &servers, &configured).await);
            }

            let template = UserListTemplate {
                users: result,
                ui_route: state.paths.ui_route(),
                sync_report: report,
            };
            crate::ui::render(template)
        }
        Err(e) => {
            error!("Failed to list users: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response()
        }
    }
}

/// List users with mappings
pub(crate) async fn get_user_list(State(state): State<ManagementState>) -> impl IntoResponse {
    get_user_list_impl(&state, None).await
}

pub(crate) async fn get_discovered_users(
    State(state): State<ManagementState>,
    Path(id): Path<ServerId>,
) -> impl IntoResponse {
    let result = state.user_administration.discover_backend_users(id).await;
    (
        [("Cache-Control", "no-store")],
        crate::ui::render(DiscoveredUsersTemplate { result }),
    )
}

/// Add user
pub(crate) async fn add_user(
    State(state): State<ManagementState>,
    Form(form): Form<AddUserForm>,
) -> Response {
    if form.username.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html("<div class=\"alert alert-error\">Username required</div>"),
        )
            .into_response();
    }
    match state
        .user_authorization
        .create_user(&form.username, &form.password)
        .await
    {
        Ok(user) => {
            info!("Created user {}", form.username);

            // Sync to all servers if enabled
            let report = if form.enable_federation {
                Some(
                    state
                        .federated_users
                        .sync_user_to_all_servers(&form.username, &form.password, &user.id)
                        .await,
                )
            } else {
                None
            };

            get_user_list_impl(&state, report).await.into_response()
        }
        Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => (
            StatusCode::CONFLICT,
            Html("<div class=\"alert alert-error\">User already exists</div>"),
        )
            .into_response(),
        Err(e) => {
            error!("Failed to create user: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to create user</div>"),
            )
                .into_response()
        }
    }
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
) -> Response {
    // 1. Get user to get username for remote deletion
    let username = match state.user_authorization.get_user_by_id(&user_id).await {
        Ok(Some(u)) => u.original_username,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Html("<div class=\"alert alert-error\">User not found</div>"),
            )
                .into_response()
        }
        Err(e) => {
            error!("Failed to fetch user by id {}: {}", user_id, e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Database error</div>"),
            )
                .into_response();
        }
    };

    // 2. Delete from federated servers if requested
    let report = if form.delete_federated {
        Some(
            state
                .federated_users
                .delete_user_from_all_servers(&username)
                .await,
        )
    } else {
        None
    };

    // 3. Delete locally
    match state.user_authorization.delete_user(&user_id).await {
        Ok(true) => {
            state.sessions.end_user_sessions(&user_id).await;
            get_user_list_impl(&state, report).await.into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Html("<div class=\"alert alert-error\">User not found</div>"),
        )
            .into_response(),
        Err(e) => {
            error!("Delete user error: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to delete user</div>"),
            )
                .into_response()
        }
    }
}

/// Add mapping
pub(crate) async fn add_mapping(
    State(state): State<ManagementState>,
    Form(form): Form<AddMappingForm>,
) -> Response {
    if form.mapped_username.trim().is_empty() {
        return user_item_with_popup(
            &state,
            &form.user_id,
            "Mapping username is required.".to_string(),
        )
        .await;
    }

    info!(
        "Validating mapping credentials for local user '{}' on '{}' as mapped user '{}'.",
        form.user_id, form.server_id, form.mapped_username
    );

    let all_servers = match state.server_storage.list_servers().await {
        Ok(servers) => servers,
        Err(e) => {
            error!("Failed to list servers while adding mapping: {}", e);
            return user_item_with_popup(
                &state,
                &form.user_id,
                "Could not load servers while validating this mapping.".to_string(),
            )
            .await;
        }
    };

    let server = match all_servers.into_iter().find(|s| s.id == form.server_id) {
        Some(server) => server,
        None => {
            return user_item_with_popup(
                &state,
                &form.user_id,
                "Selected server was not found. Please refresh and try again.".to_string(),
            )
            .await;
        }
    };

    let client = match JellyfinClient::new(server.url.as_str(), crate::config::CLIENT_INFO.clone())
    {
        Ok(client) => client,
        Err(e) => {
            error!(
                "Failed to create jellyfin client for {}: {}",
                server.name, e
            );
            return user_item_with_popup(
                &state,
                &form.user_id,
                format!("Failed to connect to selected server '{}'.", server.name),
            )
            .await;
        }
    };

    match client
        .authenticate_by_name(&form.mapped_username, form.mapped_password.as_str())
        .await
    {
        Ok(_) => {
            info!(
                "Mapping credentials validated for local user '{}' on server '{}' as mapped user '{}'.",
                form.user_id, server.name, form.mapped_username
            );
        }
        Err(jellyfin_api::error::Error::AuthenticationFailed(_)) => {
            info!(
                "Mapping validation failed for local user '{}' on server '{}' as mapped user '{}': invalid credentials.",
                form.user_id, server.name, form.mapped_username
            );
            return user_item_with_popup(
                &state,
                &form.user_id,
                format!(
                    "Validation failed on server '{}': username or password is incorrect.",
                    server.name
                ),
            )
            .await;
        }
        Err(e) => {
            error!(
                "Failed to validate mapping credentials for user '{}' on server '{}': {}",
                form.user_id, server.name, e
            );
            return user_item_with_popup(
                &state,
                &form.user_id,
                format!(
                    "Could not validate credentials on server '{}': {}",
                    server.name, e
                ),
            )
            .await;
        }
    }

    let admin_password = { (&state.credentials.password()).into() };

    match state
        .user_authorization
        .add_server_mapping(
            &form.user_id,
            &server,
            &form.mapped_username,
            &form.mapped_password,
            Some(&admin_password),
        )
        .await
    {
        Ok(mapping_id) => {
            info!(
                "Saved mapping {} for local user '{}' to server '{}' as mapped user '{}'.",
                mapping_id, form.user_id, server.name, form.mapped_username
            );
            get_user_item(&state, &form.user_id).await.into_response()
        }
        Err(e) => {
            error!(
                "Failed to save mapping for local user '{}' to server '{}': {}",
                form.user_id, server.name, e
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to add mapping</div>"),
            )
                .into_response()
        }
    }
}

/// Delete mapping
pub(crate) async fn delete_mapping(
    State(state): State<ManagementState>,
    Path((user_id, mapping_id)): Path<(String, i64)>,
) -> Response {
    match state
        .user_authorization
        .delete_server_mapping(mapping_id)
        .await
    {
        Ok(true) => get_user_item(&state, &user_id).await.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Html("<div class=\"alert alert-error\">Mapping not found</div>"),
        )
            .into_response(),
        Err(e) => {
            error!("Delete mapping error: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to delete mapping</div>"),
            )
                .into_response()
        }
    }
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
) -> Response {
    match state
        .user_authorization
        .set_shown_on_login_screen(&user_id, form.show_on_login_screen)
        .await
    {
        // The switch itself shows the new state, so no popup is needed.
        Ok(true) => get_user_item(&state, &user_id).await.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Html("<div class=\"alert alert-error\">User not found</div>"),
        )
            .into_response(),
        Err(LoginScreenError::UnsafeName) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "This username cannot be displayed safely on client login screens",
        )
            .into_response(),
        Err(LoginScreenError::Database(e)) => {
            error!("Failed to update login screen visibility: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to update login screen visibility</div>"),
            )
                .into_response()
        }
    }
}

/// Delete sessions
pub(crate) async fn delete_sessions(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
) -> Response {
    match state
        .user_authorization
        .delete_all_sessions_for_user(&user_id)
        .await
    {
        Ok(_) => {
            state.sessions.end_user_sessions(&user_id).await;
            get_user_item(&state, &user_id).await.into_response()
        }
        Err(e) => {
            error!("Delete user error: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to delete usersessions</div>"),
            )
                .into_response()
        }
    }
}

/// Update per-user per-server library access allowlist.
pub(crate) async fn update_user_server_libraries(
    State(state): State<ManagementState>,
    Path((user_id, server_id)): Path<(String, ServerId)>,
    body: String,
) -> Response {
    let mut allow_all = false;
    let mut allowed_ids = Vec::new();
    for (k, v) in url::form_urlencoded::parse(body.as_bytes()) {
        if k == "allow_all_libraries" && (v == "true" || v == "1" || v == "on") {
            allow_all = true;
        } else if k == "library_id" {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                allowed_ids.push(trimmed.to_string());
            }
        }
    }

    match state
        .virtual_library_service
        .set_user_server_library_policy(&user_id, server_id, allow_all, &allowed_ids)
        .await
    {
        Ok(()) => get_user_item(&state, &user_id).await.into_response(),
        Err(e) => {
            error!(
                error = &e as &dyn std::error::Error,
                "Failed to update user library policy"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to update library access</div>"),
            )
                .into_response()
        }
    }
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
