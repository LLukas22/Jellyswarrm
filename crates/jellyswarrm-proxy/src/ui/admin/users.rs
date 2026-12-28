//! Manage local users and backend federation from the administrative UI.
use std::collections::HashMap;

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
    auth::{
        federation::ServerSyncResult,
        service::{AdminUpdateUserError, LocalUser, LoginScreenError, ServerMapping},
        temporary_login::{AdminLoginError, AdminLogins},
    },
    domain::security::Password,
    handlers::sessions::operations::end_user_sessions,
    servers::Server,
    services::Services,
    ui::{
        admin::protection::{
            prompts_from_mapping_protection, MappingProtectionRequirement, PasswordPromptView,
            ProtectionError,
        },
        render,
        server_mappings::ServerMappingError,
        state::ManagementState,
    },
};

pub(crate) struct MergeServerOption {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) has_admin: bool,
}

#[derive(Template)]
#[template(path = "admin/users.html")]
pub(crate) struct UsersPageTemplate {
    pub(crate) ui_route: String,
    pub(crate) servers: Vec<MergeServerOption>,
    can_browse_accounts: bool,
}

pub(crate) struct MergeTargetOption {
    pub(crate) id: String,
    pub(crate) username: String,
}

pub(crate) struct ServerMappingView {
    pub(crate) mapping: ServerMapping,
    pub(crate) server: Server,
    pub(crate) session_count: i64,
    pub(crate) is_backend_admin: bool,
    pub(crate) action_password_prompts: Vec<PasswordPromptView>,
}

pub(crate) struct ProtectedAdminView {
    pub(crate) server_name: String,
    pub(crate) username: String,
    pub(crate) field_name: String,
}

pub(crate) struct UserWithMappings {
    pub(crate) user: LocalUser,
    pub(crate) mappings: Vec<ServerMappingView>,
    pub(crate) available_servers: Vec<Server>, // servers not yet mapped
    can_choose_account: bool,
    pub(crate) other_users: Vec<MergeTargetOption>,
    pub(crate) total_sessions: i64,
    pub(crate) show_on_login_screen: Option<bool>,
    pub(crate) protected_admins: Vec<ProtectedAdminView>,
    pub(crate) is_protected_admin: bool,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredBackendUser {
    pub(crate) username: String,
    pub(crate) is_administrator: bool,
    pub(crate) linked_local_users: Vec<String>,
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
    all_users: &[LocalUser],
    discovery_servers: &[ServerId],
) -> UserWithMappings {
    let sessions = state
        .user_authorization
        .session_counts_by_server(&user.id)
        .await
        .inspect_err(|error| error!("Failed to count sessions: {error}"))
        .unwrap_or_default();

    let protected_reqs = state
        .admin_protection
        .protected_admins_for_user(&user.id, false)
        .await
        .unwrap_or_default();
    let protected_admins: Vec<ProtectedAdminView> = protected_reqs
        .iter()
        .map(|req| ProtectedAdminView {
            server_name: req.server_name.clone(),
            username: req.username.clone(),
            field_name: req.field_name.clone(),
        })
        .collect();
    let is_protected_admin = !protected_admins.is_empty();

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
                    let count = sessions.get(&server.id.as_i64()).copied().unwrap_or(0);
                    let is_backend_admin = mapping.is_backend_admin;
                    let mapping_req = state
                        .admin_protection
                        .mapping_protection_for_user_server(&user.id, server.id, false)
                        .await
                        .unwrap_or_else(|_| {
                            if protected_reqs.is_empty() {
                                MappingProtectionRequirement::None
                            } else {
                                MappingProtectionRequirement::FallbackUserAdmins(
                                    protected_reqs.clone(),
                                )
                            }
                        });
                    let action_password_prompts = prompts_from_mapping_protection(mapping_req);
                    mappings_vec.push(ServerMappingView {
                        mapping,
                        server: server.clone(),
                        session_count: count,
                        is_backend_admin,
                        action_password_prompts,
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
    let user_total_sessions: i64 = mappings_vec.iter().map(|mv| mv.session_count).sum();
    let show_on_login_screen = state
        .user_authorization
        .is_shown_on_login_screen(&user.id)
        .await
        .inspect_err(|e| error!("Failed to read login screen visibility: {}", e))
        .ok();

    let mut other_users = Vec::new();
    for other in all_users {
        if other.id == user.id {
            continue;
        }
        // Only offer non-protected users in the simple merge dropdown on
        // unprotected target cards; backend protection still enforces both.
        if !is_protected_admin
            && !state
                .admin_protection
                .protected_admins_for_user(&other.id, false)
                .await
                .unwrap_or_default()
                .is_empty()
        {
            continue;
        }
        other_users.push(MergeTargetOption {
            id: other.id.to_string(),
            username: other.original_username.clone(),
        });
    }
    UserWithMappings {
        user,
        mappings: mappings_vec,
        can_choose_account: available_servers
            .iter()
            .any(|server| discovery_servers.contains(&server.id)),
        available_servers,
        other_users,
        total_sessions: user_total_sessions,
        show_on_login_screen,
        protected_admins,
        is_protected_admin,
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
    let servers: Vec<MergeServerOption> = servers
        .into_iter()
        .map(|server| MergeServerOption {
            id: server.id.as_i64(),
            name: server.name,
            has_admin: configured.contains(&server.id),
        })
        .collect();
    let can_browse_accounts = servers.iter().any(|server| server.has_admin);
    let template = UsersPageTemplate {
        can_browse_accounts,
        ui_route: state.paths.ui_route(),
        servers,
    };
    render(template)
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

    let all_users = state
        .user_authorization
        .list_users()
        .await
        .unwrap_or_default();
    let configured = discovery_servers(state).await;
    let uwm = create_user_with_mappings(state, user, &servers, &all_users, &configured).await;
    let template = UserItemTemplate {
        uwm,
        ui_route: state.paths.ui_route(),
    };
    render(template)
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

fn parse_form_params(body: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(body.as_bytes()) {
        params.insert(k.into_owned(), v.into_owned());
    }
    params
}

fn protection_error_popup(err: ProtectionError) -> Response {
    let status = err.status_code();
    let msg = err.to_string();
    let escaped = msg
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    let response = (
        status,
        Html(format!("<div class=\"alert alert-error\">{escaped}</div>")),
    )
        .into_response();
    with_popup(response, msg)
}

async fn get_user_list_impl(
    state: &ManagementState,
    report: Option<Vec<ServerSyncResult>>,
) -> impl IntoResponse {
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
            for user in &users {
                result.push(
                    create_user_with_mappings(state, user.clone(), &servers, &users, &configured)
                        .await,
                );
            }

            let template = UserListTemplate {
                users: result,
                ui_route: state.paths.ui_route(),
                sync_report: report,
            };
            render(template)
        }
        Err(e) => {
            error!("Failed to list users: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response()
        }
    }
}

/// Create one unified local user and map it across selected servers with
/// per-server backend usernames and passwords (scaling to any number of servers).
pub(crate) async fn merge_create_user(
    State(state): State<ManagementState>,
    body: String,
) -> Response {
    let params = parse_form_params(&body);

    let username = params
        .get("username")
        .map(|s| s.trim())
        .unwrap_or_default()
        .to_string();
    if username.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html("<div class=\"alert alert-error\">Unified username is required</div>"),
        )
            .into_response();
    }
    let password = Password::from(params.get("password").cloned().unwrap_or_default());

    let user = match state
        .user_authorization
        .create_user(&username, &password)
        .await
    {
        Ok(user) => user,
        Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => {
            return (
                StatusCode::CONFLICT,
                Html("<div class=\"alert alert-error\">A user with that unified username already exists</div>"),
            )
                .into_response();
        }
        Err(e) => {
            error!("Failed to create merged user: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to create user</div>"),
            )
                .into_response();
        }
    };

    let servers = state
        .server_storage
        .list_servers()
        .await
        .unwrap_or_default();
    let mut report = Vec::new();
    for server in servers {
        let sid = server.id.as_i64();
        let include_key = format!("include_server_{sid}");
        if !params.contains_key(&include_key) {
            continue;
        }
        let mapped_username = params
            .get(&format!("mapped_username_{sid}"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| username.clone());
        let use_local_pw = params.contains_key(&format!("use_local_password_{sid}"));
        let mapped_password = if use_local_pw {
            password.clone()
        } else {
            Password::from(
                params
                    .get(&format!("mapped_password_{sid}"))
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let create_if_missing = params.contains_key(&format!("create_if_missing_{sid}"));
        let res = state
            .admins
            .sync_user_to_server(
                &state.user_authorization,
                &server,
                &mapped_username,
                &mapped_password,
                &user.id,
                create_if_missing,
            )
            .await;
        report.push(res);
    }

    get_user_list_impl(&state, (!report.is_empty()).then_some(report))
        .await
        .into_response()
}

/// Rename a local user and/or update their local Jellyswarrm password.
pub(crate) async fn update_user_account(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
    body: String,
) -> Response {
    let params = parse_form_params(&body);
    if let Err(err) = state
        .admin_protection
        .verify_user_admin_passwords(&[&user_id], &params)
        .await
    {
        return protection_error_popup(err);
    }

    let username = params.get("username").cloned().unwrap_or_default();
    let new_password = params.get("new_password").cloned().unwrap_or_default();
    let new_pw = (!new_password.is_empty()).then(|| Password::from(new_password));
    match state
        .user_authorization
        .admin_update_user_account(&user_id, Some(&username), new_pw.as_ref())
        .await
    {
        Ok(password_changed) => {
            if password_changed {
                let _ = state
                    .user_authorization
                    .delete_all_sessions_for_user(&user_id)
                    .await;
                end_user_sessions(&state.services, &user_id).await;
            }
            user_item_with_popup(
                &state,
                &user_id,
                if password_changed {
                    "Updated username and Jellyswarrm password (active sessions reset).".to_string()
                } else {
                    "Updated username (password kept unchanged).".to_string()
                },
            )
            .await
        }
        Err(AdminUpdateUserError::NotFound) => (
            StatusCode::NOT_FOUND,
            Html("<div class=\"alert alert-error\">User not found</div>"),
        )
            .into_response(),
        Err(err) => user_item_with_popup(&state, &user_id, err.to_string()).await,
    }
}

/// Merge another local Jellyswarrm user's mappings into `target_user_id`.
pub(crate) async fn merge_from_user(
    State(state): State<ManagementState>,
    Path(target_user_id): Path<String>,
    body: String,
) -> Response {
    let params = parse_form_params(&body);
    let source_user_id = params.get("source_user_id").cloned().unwrap_or_default();
    if source_user_id.trim().is_empty() {
        return user_item_with_popup(
            &state,
            &target_user_id,
            "Select a different valid user to merge.".to_string(),
        )
        .await;
    }

    if let Err(err) = state
        .admin_protection
        .verify_user_admin_passwords(&[&target_user_id, &source_user_id], &params)
        .await
    {
        return protection_error_popup(err);
    }

    match state
        .user_authorization
        .merge_local_users(&target_user_id, &source_user_id)
        .await
    {
        Ok(Some(report)) => {
            end_user_sessions(&state.services, &source_user_id).await;
            end_user_sessions(&state.services, &target_user_id).await;
            state.catalog_snapshots.invalidate_all();
            let response = get_user_list_impl(&state, None).await.into_response();
            with_popup(
                response,
                format!(
                    "Merged user: moved {} server mapping(s), skipped {} duplicate server(s).",
                    report.moved_mappings, report.skipped_conflicts
                ),
            )
        }
        Ok(None) => {
            user_item_with_popup(
                &state,
                &target_user_id,
                "Select a different valid user to merge.".to_string(),
            )
            .await
        }
        Err(e) => {
            error!("Failed to merge users: {}", e);
            user_item_with_popup(
                &state,
                &target_user_id,
                "Failed to merge user mappings.".to_string(),
            )
            .await
        }
    }
}

/// List users with mappings
pub(crate) async fn get_user_list(State(state): State<ManagementState>) -> impl IntoResponse {
    get_user_list_impl(&state, None).await
}

/// Discover users on a single configured backend server for the account browser modal.
pub(crate) async fn get_discovered_users(
    State(state): State<ManagementState>,
    Path(id): Path<ServerId>,
) -> impl IntoResponse {
    let outcome = discover_backend_users(&state.services, &state.admins, id).await;
    let (result, admin_flags_updated) = match outcome {
        Ok((users, updated)) => (Ok(users), updated),
        Err(message) => (Err(message), 0),
    };
    let mut response = render(DiscoveredUsersTemplate { result });
    response
        .headers_mut()
        .insert("Cache-Control", HeaderValue::from_static("no-store"));
    if admin_flags_updated > 0 {
        response
            .headers_mut()
            .insert("HX-Trigger", HeaderValue::from_static("refreshUserList"));
    }
    response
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
            let report = if form.enable_federation {
                Some(
                    state
                        .admins
                        .sync_user_to_all_servers(
                            &state.user_authorization,
                            &form.username,
                            &form.password,
                            &user.id,
                        )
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

/// Delete user
pub(crate) async fn delete_user(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
    body: String,
) -> Response {
    let params = parse_form_params(&body);
    let delete_federated = params
        .get("delete_federated")
        .is_some_and(|v| v == "true" || v == "1" || v == "on");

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

    if let Err(err) = state
        .admin_protection
        .verify_user_admin_passwords(&[&user_id], &params)
        .await
    {
        return protection_error_popup(err);
    }

    let report = if delete_federated {
        Some(state.admins.delete_user_from_all_servers(&username).await)
    } else {
        None
    };

    match state.user_authorization.delete_user(&user_id).await {
        Ok(true) => {
            end_user_sessions(&state.services, &user_id).await;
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
pub(crate) async fn add_mapping(State(state): State<ManagementState>, body: String) -> Response {
    let params = parse_form_params(&body);
    let user_id = params.get("user_id").cloned().unwrap_or_default();
    let server_id_raw = params.get("server_id").cloned().unwrap_or_default();
    let mapped_username = params.get("mapped_username").cloned().unwrap_or_default();
    let mapped_password =
        Password::from(params.get("mapped_password").cloned().unwrap_or_default());

    if let Err(err) = state
        .admin_protection
        .verify_user_admin_passwords(&[&user_id], &params)
        .await
    {
        return protection_error_popup(err);
    }

    let Ok(server_id_num) = server_id_raw.trim().parse::<i64>() else {
        return user_item_with_popup(
            &state,
            &user_id,
            "Selected server was not found. Please refresh and try again.".to_string(),
        )
        .await;
    };
    let server_id = ServerId::new(server_id_num);

    if mapped_username.trim().is_empty() {
        return user_item_with_popup(
            &state,
            &user_id,
            "Mapping username is required.".to_string(),
        )
        .await;
    }

    let popup = match state
        .server_mappings
        .connect(&user_id, server_id, &mapped_username, &mapped_password)
        .await
    {
        Ok(server) => {
            info!(
                "Mapped local user '{}' to '{}' on server '{}'",
                user_id, mapped_username, server.name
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
        Err(error) => {
            error!("Failed to save mapping: {error}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to add mapping</div>"),
            )
                .into_response();
        }
    };

    let item = get_user_item(&state, &user_id).await.into_response();
    match popup {
        Some(message) => with_popup(item, message),
        None => item,
    }
}

/// Delete mapping
pub(crate) async fn delete_mapping(
    State(state): State<ManagementState>,
    Path((user_id, mapping_id)): Path<(String, i64)>,
) -> Response {
    delete_mapping_with_params(&state, &user_id, mapping_id, &HashMap::new()).await
}

/// Delete mapping with admin password confirmation via POST modal
pub(crate) async fn delete_mapping_confirmed(
    State(state): State<ManagementState>,
    Path((user_id, mapping_id)): Path<(String, i64)>,
    body: String,
) -> Response {
    let params = parse_form_params(&body);
    delete_mapping_with_params(&state, &user_id, mapping_id, &params).await
}

async fn delete_mapping_with_params(
    state: &ManagementState,
    user_id: &str,
    mapping_id: i64,
    params: &HashMap<String, String>,
) -> Response {
    let mapping = match state
        .user_authorization
        .get_server_mapping_by_id(mapping_id)
        .await
    {
        Ok(Some(mapping)) if mapping.user_id.as_str() == user_id => mapping,
        Ok(Some(_)) | Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Html("<div class=\"alert alert-error\">Mapping not found</div>"),
            )
                .into_response();
        }
        Err(e) => {
            error!("Lookup mapping error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Database error</div>"),
            )
                .into_response();
        }
    };

    if let Err(err) = state
        .admin_protection
        .verify_user_server_action_password(user_id, mapping.server_id, params)
        .await
    {
        return protection_error_popup(err);
    }

    match state
        .user_authorization
        .delete_server_mapping(mapping_id)
        .await
    {
        Ok(true) => get_user_item(state, user_id).await.into_response(),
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

/// Show or hide a user's profile tile on client login screens.
pub(crate) async fn set_login_screen_visibility(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
    body: String,
) -> Response {
    let params = parse_form_params(&body);
    if let Err(err) = state
        .admin_protection
        .verify_user_admin_passwords(&[&user_id], &params)
        .await
    {
        return protection_error_popup(err);
    }
    let show_on_login_screen = params
        .get("show_on_login_screen")
        .is_some_and(|v| v == "true" || v == "1" || v == "on");

    match state
        .user_authorization
        .set_shown_on_login_screen(&user_id, show_on_login_screen)
        .await
    {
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
    delete_sessions_with_params(&state, &user_id, &HashMap::new()).await
}

/// Delete sessions with admin password confirmation via POST modal
pub(crate) async fn delete_sessions_confirmed(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
    body: String,
) -> Response {
    let params = parse_form_params(&body);
    delete_sessions_with_params(&state, &user_id, &params).await
}

async fn delete_sessions_with_params(
    state: &ManagementState,
    user_id: &str,
    params: &HashMap<String, String>,
) -> Response {
    if let Err(err) = state
        .admin_protection
        .verify_user_admin_passwords(&[user_id], params)
        .await
    {
        return protection_error_popup(err);
    }

    match state
        .user_authorization
        .delete_all_sessions_for_user(user_id)
        .await
    {
        Ok(_) => {
            end_user_sessions(&state.services, user_id).await;
            get_user_item(state, user_id).await.into_response()
        }
        Err(e) => {
            error!("Delete user error: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<div class=\"alert alert-error\">Failed to delete user sessions</div>"),
            )
                .into_response()
        }
    }
}

/// The accounts on one server, read with its saved administrator. The page asks
/// for each server on its own, so an offline one cannot block the others.
async fn discover_backend_users(
    services: &Services,
    admins: &AdminLogins,
    id: ServerId,
) -> Result<(Vec<DiscoveredBackendUser>, usize), &'static str> {
    let server = services
        .server_storage
        .get_server_by_id(id)
        .await
        .map_err(|_| "Could not load server settings.")?
        .ok_or("Server removed. Reload the Users page.")?;
    let remote = fetch_server_users(admins, &server).await?;
    let admin_name = services
        .server_storage
        .get_server_admin(id)
        .await
        .ok()
        .flatten()
        .map(|a| a.username);
    let mut admin_usernames = Vec::new();
    let mut non_admin_usernames = Vec::new();
    let mut visible_remote = Vec::new();
    for user in remote {
        let is_admin = user.policy.as_ref().is_some_and(|p| p.is_administrator)
            || admin_name
                .as_deref()
                .is_some_and(|name| user.name.trim().eq_ignore_ascii_case(name.trim()));
        if is_admin {
            admin_usernames.push(user.name);
            continue;
        }
        non_admin_usernames.push(user.name.clone());
        visible_remote.push(user);
    }
    if let Some(name) = admin_name {
        if !admin_usernames
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(name.trim()))
        {
            admin_usernames.push(name);
        }
    }
    let admin_flags_updated = services
        .user_authorization
        .sync_backend_admin_flags(id, &admin_usernames, &non_admin_usernames)
        .await
        .unwrap_or(0);

    let mapped = services.user_authorization.mapped_usernames(id).await;
    let mut links = HashMap::<String, Vec<String>>::new();
    for (mapped, local) in mapped.map_err(|_| "Could not check local mappings.")? {
        let mapped = mapped.trim().to_ascii_lowercase();
        links.entry(mapped).or_default().push(local);
    }

    let mut users: Vec<_> = visible_remote
        .into_iter()
        .map(|user| DiscoveredBackendUser {
            linked_local_users: links
                .get(&user.name.trim().to_ascii_lowercase())
                .cloned()
                .unwrap_or_default(),
            username: user.name,
            is_administrator: false,
        })
        .collect();
    users.sort_by_cached_key(|user| user.username.to_lowercase());
    Ok((users, admin_flags_updated))
}

async fn fetch_server_users(
    admins: &AdminLogins,
    server: &Server,
) -> Result<Vec<jellyfin_api::models::User>, &'static str> {
    let login = admins.open(server, "discovery").await;
    let login = login.map_err(|error| match error {
        AdminLoginError::Storage(_) => "Could not load admin credentials.",
        AdminLoginError::NotConfigured => {
            "Set up admin credentials in Servers to browse these accounts."
        }
        AdminLoginError::Decryption(_) => "Could not decrypt server admin credentials.",
        AdminLoginError::Backend(_) => {
            "Could not sign in. Check server availability and admin credentials."
        }
    })?;
    let users = if login.is_administrator() {
        let users = login.client.get_users().await;
        users.map_err(|_| "Could not load accounts. Check admin permissions.")
    } else {
        Err("The saved account needs administrator access.")
    };
    login.close().await;
    users
}

#[cfg(test)]
mod tests {
    use wiremock::{
        matchers::{body_partial_json, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use crate::{
        config::{AppConfig, MediaStreamingMode},
        persistence::MIGRATOR,
        test_support::{adapters::AdapterFixture, MediaFixture},
    };

    use super::*;

    #[tokio::test]
    async fn discovers_users_across_servers_and_matches_different_local_usernames() {
        let upstream_a = MockServer::start().await;
        let upstream_b = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();

        let services = MediaFixture::new(pool, AppConfig::default());
        let servers = services.server_storage.clone();
        let users = &services.user_authorization;
        let session_key = [7; 64];
        let key = AdminLogins::key(&session_key);

        let s1_id = servers
            .add_server(
                "CasaVault",
                &upstream_a.uri(),
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let s2_id = servers
            .add_server(
                "Apollo",
                &upstream_b.uri(),
                50,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let s3_id = servers
            .add_server(
                "NoAdmin",
                "http://127.0.0.1:9999",
                10,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();

        assert!(servers.server_ids_with_admin().await.unwrap().is_empty());
        servers
            .add_server_admin(s1_id, "admin", &key.encrypt(&"secret1".into()).unwrap())
            .await
            .unwrap();
        servers
            .add_server_admin(s2_id, "admin", &key.encrypt(&"secret2".into()).unwrap())
            .await
            .unwrap();

        let configured = servers.server_ids_with_admin().await.unwrap();
        assert_eq!(configured.len(), 2);
        assert!(configured.contains(&s1_id) && configured.contains(&s2_id));
        let s1 = servers.get_server_by_id(s1_id).await.unwrap().unwrap();
        let s2 = servers.get_server_by_id(s2_id).await.unwrap().unwrap();

        let dave = users.create_user("David", &"pw".into()).await.unwrap();
        users
            .add_server_mapping(&dave.id, &s1, "dave", &"p1".into())
            .await
            .unwrap();
        users
            .add_server_mapping(&dave.id, &s2, "Dav", &"p2".into())
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok-a",
                "User": {"Id": "adm-a", "Name": "admin", "Policy": {"IsAdministrator": true, "IsDisabled": false}}
            })))
            .mount(&upstream_a)
            .await;
        Mock::given(method("GET"))
            .and(path("/Users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"Id": "u1", "Name": "Dave", "Policy": {"IsAdministrator": false, "IsDisabled": false}},
                {"Id": "u2", "Name": "alice", "Policy": {"IsAdministrator": true, "IsDisabled": false}}
            ])))
            .mount(&upstream_a)
            .await;

        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok-b",
                "User": {"Id": "adm-b", "Name": "admin", "Policy": {"IsAdministrator": true, "IsDisabled": false}}
            })))
            .mount(&upstream_b)
            .await;
        Mock::given(method("GET"))
            .and(path("/Users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"Id": "u3", "Name": "Dav"},
                {"Id": "u4", "Name": "Dave"}
            ])))
            .mount(&upstream_b)
            .await;

        for server in [&upstream_a, &upstream_b] {
            Mock::given(method("POST"))
                .and(path("/Sessions/Logout"))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(server)
                .await;
        }
        let admins = AdminLogins::new(servers, &session_key, reqwest::Client::new());
        let discover = |id| discover_backend_users(&services, &admins, id);
        let (a, _) = discover(s1_id).await.unwrap();
        let (b, _) = discover(s2_id).await.unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].username, "Dave");
        assert_eq!(a[0].linked_local_users, ["David"]);
        assert!(!a[0].is_administrator);
        assert_eq!(b.len(), 2);
        assert!(b[1].linked_local_users.is_empty());
        assert_eq!(b[0].username, "Dav");
        assert_eq!(b[0].linked_local_users, ["David"]);
        assert!(discover(s3_id)
            .await
            .unwrap_err()
            .contains("admin credentials"));
    }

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
        let password = AdminLogins::key(&config.session_key)
            .encrypt(&"secret".into())
            .unwrap();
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
            .add_server_mapping(&user.id, &server, "Dave", &"remote".into())
            .await
            .unwrap();
        let item = html(get_user_item(&state, &user.id).await).await;
        assert!(!item.contains("Choose server account"));
        assert!(item.contains("Archive"));
        assert!(page().await.contains("Browse server accounts"));
        servers.delete_server_admin(id).await.unwrap();
        assert!(!page().await.contains("Browse server accounts"));
    }

    #[tokio::test]
    async fn protected_user_mutations_and_idor_are_gated_while_regular_users_need_no_password() {
        let backend = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let fixture = AdapterFixture::new(pool, AppConfig::default()).await;
        let state = fixture.management.clone();

        let server_id = state
            .server_storage
            .add_server("Apollo", &backend.uri(), 100, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let server = state
            .server_storage
            .get_server_by_id(server_id)
            .await
            .unwrap()
            .unwrap();

        let regular = state
            .user_authorization
            .create_user("Sid", &"pw".into())
            .await
            .unwrap();
        let reg_mapping = state
            .user_authorization
            .add_server_mapping(&regular.id, &server, "Sid", &"p1".into())
            .await
            .unwrap();

        let protected = state
            .user_authorization
            .create_user("aceofstades", &"pw".into())
            .await
            .unwrap();
        let prot_mapping = state
            .user_authorization
            .add_server_mapping(&protected.id, &server, "aceofstades", &"p2".into())
            .await
            .unwrap();
        state
            .user_authorization
            .set_mapping_backend_admin(prot_mapping, true)
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .and(body_partial_json(
                serde_json::json!({"Username": "aceofstades", "Pw": "ace-secret"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok",
                "User": {"Id": "adm", "Name": "aceofstades", "Policy": {"IsAdministrator": true}}
            })))
            .mount(&backend)
            .await;
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .and(body_partial_json(serde_json::json!({"Pw": "wrong"})))
            .respond_with(ResponseTemplate::new(401))
            .mount(&backend)
            .await;
        Mock::given(method("POST"))
            .and(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&backend)
            .await;

        // IDOR check: deleting protected user's mapping via regular user's path returns 404.
        assert_eq!(
            delete_mapping(
                State(state.clone()),
                Path((regular.id.to_string(), prot_mapping)),
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );

        // Regular user mutations succeed without extra passwords.
        assert_eq!(
            delete_mapping(
                State(state.clone()),
                Path((regular.id.to_string(), reg_mapping)),
            )
            .await
            .status(),
            StatusCode::OK
        );

        // Protected user mutation rejects missing or wrong password with 403.
        assert_eq!(
            delete_mapping(
                State(state.clone()),
                Path((protected.id.to_string(), prot_mapping)),
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        let field = crate::ui::admin::protection::ProtectedAdminRequirement::field_name_for_server(
            server_id,
        );
        assert_eq!(
            delete_mapping_confirmed(
                State(state.clone()),
                Path((protected.id.to_string(), prot_mapping)),
                format!("{field}=wrong"),
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );

        // Protected user mutation succeeds with verified backend admin password.
        assert_eq!(
            delete_mapping_confirmed(
                State(state),
                Path((protected.id.to_string(), prot_mapping)),
                format!("{field}=ace-secret"),
            )
            .await
            .status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn per_server_library_access_and_mapping_removal_use_respective_server_admin_passwords() {
        let casavault_mock = MockServer::start().await;
        let apollo_mock = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let fixture = AdapterFixture::new(pool, AppConfig::default()).await;
        let state = fixture.management.clone();
        let admin_key = state.admins.encryption_key().clone();

        let casavault_id = state
            .server_storage
            .add_server(
                "CasaVault",
                &casavault_mock.uri(),
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let apollo_id = state
            .server_storage
            .add_server(
                "Apollo",
                &apollo_mock.uri(),
                50,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();

        state
            .server_storage
            .add_server_admin(
                apollo_id,
                "jellyswarrm",
                &admin_key.encrypt(&"apollo-admin-pw".into()).unwrap(),
            )
            .await
            .unwrap();

        let casavault = state
            .server_storage
            .get_server_by_id(casavault_id)
            .await
            .unwrap()
            .unwrap();
        let apollo = state
            .server_storage
            .get_server_by_id(apollo_id)
            .await
            .unwrap()
            .unwrap();

        let ansh = state
            .user_authorization
            .create_user("ansh", &"pw".into())
            .await
            .unwrap();
        let m_cv = state
            .user_authorization
            .add_server_mapping(&ansh.id, &casavault, "ajprox", &"p1".into())
            .await
            .unwrap();
        let m_ap = state
            .user_authorization
            .add_server_mapping(&ansh.id, &apollo, "ansh", &"p2".into())
            .await
            .unwrap();
        state
            .user_authorization
            .set_mapping_backend_admin(m_cv, true)
            .await
            .unwrap();

        let sid = state
            .user_authorization
            .create_user("Sid", &"pw".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&sid.id, &apollo, "Sid", &"p3".into())
            .await
            .unwrap();

        // Mock CasaVault auth for ajprox.
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .and(body_partial_json(
                serde_json::json!({"Username": "ajprox", "Pw": "ajprox-pw"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok-cv",
                "User": {"Id": "u-cv", "Name": "ajprox", "Policy": {"IsAdministrator": true}}
            })))
            .mount(&casavault_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&casavault_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&casavault_mock)
            .await;

        // Mock Apollo auth for jellyswarrm server admin.
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .and(body_partial_json(
                serde_json::json!({"Username": "jellyswarrm", "Pw": "apollo-admin-pw"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok-ap",
                "User": {"Id": "u-ap", "Name": "jellyswarrm", "Policy": {"IsAdministrator": true}}
            })))
            .mount(&apollo_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&apollo_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&apollo_mock)
            .await;

        let all_users = state.user_authorization.list_users().await.unwrap();
        let all_servers = state.server_storage.list_servers().await.unwrap();

        let ansh_html = UserItemTemplate {
            uwm: create_user_with_mappings(&state, ansh.clone(), &all_servers, &all_users, &[])
                .await,
            ui_route: "ui".to_string(),
        }
        .render()
        .unwrap();
        let ansh_html_unescaped = ansh_html.replace("&#x27;", "'").replace("&#39;", "'");
        assert!(
            ansh_html_unescaped.contains("Admin password for 'ajprox' on CasaVault"),
            "missing CasaVault admin prompt in:\n{ansh_html_unescaped}"
        );
        assert!(
            ansh_html_unescaped.contains("Server admin password for 'jellyswarrm' on Apollo"),
            "missing Apollo server admin prompt in:\n{ansh_html_unescaped}"
        );

        let sid_html = UserItemTemplate {
            uwm: create_user_with_mappings(&state, sid.clone(), &all_servers, &all_users, &[])
                .await,
            ui_route: "ui".to_string(),
        }
        .render()
        .unwrap();
        assert!(!sid_html.contains("Admin password for"));
        assert!(!sid_html.contains("Server admin password for"));

        let cv_field =
            crate::ui::admin::protection::ProtectedAdminRequirement::field_name_for_server(
                casavault_id,
            );
        let ap_field = crate::ui::admin::protection::SERVER_ADMIN_PASSWORD_FIELD;

        // Removing Apollo mapping for ansh rejects ajprox's password, accepts Apollo server admin
        // (when no owner admin is mapped on Apollo).
        assert_eq!(
            delete_mapping_confirmed(
                State(state.clone()),
                Path((ansh.id.to_string(), m_ap)),
                format!("{cv_field}=ajprox-pw"),
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            delete_mapping_confirmed(
                State(state.clone()),
                Path((ansh.id.to_string(), m_ap)),
                format!("{ap_field}=apollo-admin-pw"),
            )
            .await
            .status(),
            StatusCode::OK
        );

        // Ordinary user Sid mapping removal succeeds with no password.
        let sid_mapping = state
            .user_authorization
            .list_server_mappings(&sid.id)
            .await
            .unwrap()[0]
            .id;
        assert_eq!(
            delete_mapping(State(state), Path((sid.id.to_string(), sid_mapping)))
                .await
                .status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn merge_section_stays_outside_add_user_and_account_edits_and_merges_work() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let state = AdapterFixture::new(pool, AppConfig::default())
            .await
            .management;

        let s1_id = state
            .server_storage
            .add_server(
                "HomeBox",
                "http://home.test",
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let s2_id = state
            .server_storage
            .add_server(
                "FriendVault",
                "http://friend.test",
                50,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let s1 = state
            .server_storage
            .get_server_by_id(s1_id)
            .await
            .unwrap()
            .unwrap();
        let s2 = state
            .server_storage
            .get_server_by_id(s2_id)
            .await
            .unwrap()
            .unwrap();

        let page_html = html(users_page(State(state.clone())).await).await;
        let add_start = page_html.find("<section id=\"add-user\"").unwrap();
        let add_end = add_start + page_html[add_start..].find("</section>").unwrap();
        let add_section = &page_html[add_start..add_end];
        assert_eq!(add_section.matches("name=\"username\"").count(), 1);
        assert!(page_html.contains("<section id=\"merge-users\""));
        assert!(!add_section.contains("merge-users"));

        let dave = state
            .user_authorization
            .create_user("dave", &"old-pw".into())
            .await
            .unwrap();
        let dav = state
            .user_authorization
            .create_user("Dav", &"other-pw".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&dave.id, &s1, "dave_home", &"p1".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&dav.id, &s2, "Dav_friend", &"p2".into())
            .await
            .unwrap();

        let updated = html(
            update_user_account(
                State(state.clone()),
                Path(dave.id.to_string()),
                "username=David&new_password=new-pw".to_string(),
            )
            .await,
        )
        .await;
        assert!(updated.contains("David"));
        assert!(state
            .user_authorization
            .get_user_by_credentials("David", &"new-pw".into())
            .await
            .unwrap()
            .is_some());

        let merged = html(
            merge_from_user(
                State(state.clone()),
                Path(dave.id.to_string()),
                format!("source_user_id={}", dav.id),
            )
            .await,
        )
        .await;
        assert!(merged.contains("HomeBox"));
        assert!(merged.contains("FriendVault"));
        assert!(merged.contains("dave_home"));
        assert!(merged.contains("Dav_friend"));
        assert!(state
            .user_authorization
            .get_user_by_id(&dav.id)
            .await
            .unwrap()
            .is_none());
    }
}
