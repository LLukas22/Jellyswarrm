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
    ui::{render, server_mappings::ServerMappingError, state::ManagementState, UiError, UiResult},
};

pub(crate) struct MergeServerOption {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) has_admin: bool,
}

#[derive(Template)]
#[template(path = "admin/users.html")]
pub(crate) struct UsersPageTemplate {
    servers: Vec<MergeServerOption>,
    can_browse_accounts: bool,
    pub(crate) ui_route: String,
}

pub(crate) struct MergeTargetOption {
    pub(crate) id: String,
    pub(crate) username: String,
}

pub(crate) struct UserWithMappings {
    pub(crate) user: LocalUser,
    pub(crate) mappings: Vec<(ServerMapping, Server, i64)>, // per mapping session count
    pub(crate) available_servers: Vec<Server>,              // servers not yet mapped
    can_choose_account: bool,
    pub(crate) other_users: Vec<MergeTargetOption>,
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
    all_users: &[LocalUser],
    discovery_servers: &[ServerId],
) -> UserWithMappings {
    let users = &state.user_authorization;
    let sessions = users.session_counts_by_server(&user.id).await;
    let sessions = sessions
        .inspect_err(|error| error!("Failed to count sessions: {error}"))
        .unwrap_or_default();
    let mappings = users.list_server_mappings(&user.id).await;
    let mappings: Vec<_> = mappings
        .inspect_err(|error| error!("Failed to list mappings: {error}"))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|mapping| {
            let id = mapping.server_id;
            let server = servers.iter().find(|server| server.id == id)?.clone();
            let count = sessions.get(&id.as_i64()).copied().unwrap_or(0);
            Some((mapping, server, count))
        })
        .collect();
    let available_servers: Vec<_> = servers
        .iter()
        .filter(|server| mappings.iter().all(|(_, mapped, _)| mapped.id != server.id))
        .cloned()
        .collect();
    let show_on_login_screen = users
        .is_shown_on_login_screen(&user.id)
        .await
        .inspect_err(|error| error!("Failed to read login screen visibility: {error}"))
        .ok();
    let other_users = all_users
        .iter()
        .filter(|other| other.id != user.id)
        .map(|other| MergeTargetOption {
            id: other.id.to_string(),
            username: other.original_username.clone(),
        })
        .collect();
    UserWithMappings {
        user,
        can_choose_account: available_servers
            .iter()
            .any(|server| discovery_servers.contains(&server.id)),
        available_servers,
        other_users,
        total_sessions: mappings.iter().map(|(_, _, count)| count).sum(),
        mappings,
        show_on_login_screen,
    }
}

/// Main users page
pub(crate) async fn users_page(State(state): State<ManagementState>) -> UiResult {
    let servers = state.server_storage.list_servers().await?;
    let configured = discovery_servers(&state).await;
    let servers: Vec<MergeServerOption> = servers
        .into_iter()
        .map(|server| MergeServerOption {
            id: server.id.as_i64(),
            name: server.name,
            has_admin: configured.contains(&server.id),
        })
        .collect();
    Ok(render(UsersPageTemplate {
        can_browse_accounts: servers.iter().any(|server| server.has_admin),
        servers,
        ui_route: state.paths.ui_route(),
    }))
}

const USER_NOT_FOUND: &str = "User not found";

pub(crate) async fn get_user_item(state: &ManagementState, user_id: &str) -> UiResult {
    let servers = state.server_storage.list_servers().await?;
    let user = state.user_authorization.get_user_by_id(user_id).await?;
    let user = user.ok_or(UiError::not_found(USER_NOT_FOUND))?;
    let all_users = state.user_authorization.list_users().await?;
    let configured = discovery_servers(state).await;
    Ok(render(UserItemTemplate {
        uwm: create_user_with_mappings(state, user, &servers, &all_users, &configured).await,
        ui_route: state.paths.ui_route(),
    }))
}

fn with_popup(mut response: Response, message: String) -> Response {
    let payload = serde_json::json!({"admin-popup": {"message": message}}).to_string();
    match HeaderValue::from_str(&payload) {
        Ok(value) => {
            response.headers_mut().insert("HX-Trigger", value);
        }
        Err(error) => error!("Failed to set HX-Trigger popup header: {error}"),
    }
    response
}

async fn user_item_with_popup(state: &ManagementState, user_id: &str, message: String) -> Response {
    match get_user_item(state, user_id).await {
        Ok(response) => with_popup(response, message),
        Err(error) => error.into_response(),
    }
}

fn parse_form_params(body: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

async fn user_list(
    state: &ManagementState,
    sync_report: Option<Vec<ServerSyncResult>>,
) -> UiResult {
    let servers = state.server_storage.list_servers().await?;
    let configured = discovery_servers(state).await;
    let all_users = state.user_authorization.list_users().await?;
    let mut users = Vec::new();
    for user in &all_users {
        users.push(
            create_user_with_mappings(state, user.clone(), &servers, &all_users, &configured).await,
        );
    }
    Ok(render(UserListTemplate {
        users,
        ui_route: state.paths.ui_route(),
        sync_report,
    }))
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

    user_list(&state, (!report.is_empty()).then_some(report))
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

    match state
        .user_authorization
        .merge_local_users(&target_user_id, &source_user_id)
        .await
    {
        Ok(Some(report)) => {
            end_user_sessions(&state.services, &source_user_id).await;
            end_user_sessions(&state.services, &target_user_id).await;
            state.catalog_snapshots.invalidate_all();
            let response = user_list(&state, None).await.into_response();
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
pub(crate) async fn get_user_list(State(state): State<ManagementState>) -> UiResult {
    user_list(&state, None).await
}

pub(crate) async fn get_discovered_users(
    State(state): State<ManagementState>,
    Path(id): Path<ServerId>,
) -> impl IntoResponse {
    let result = discover_backend_users(&state.services, &state.admins, id).await;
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
            .admins
            .sync_user_to_all_servers(
                &state.user_authorization,
                &form.username,
                &form.password,
                &user.id,
            )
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
            .admins
            .delete_user_from_all_servers(&user.original_username)
            .await;
        report = Some(deleted);
    }
    let deleted = state.user_authorization.delete_user(&user_id).await;
    let deleted = deleted.map_err(UiError::failed("Failed to delete user"))?;
    UiError::ensure_found(deleted, USER_NOT_FOUND)?;
    end_user_sessions(&state.services, &user_id).await;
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
    end_user_sessions(&state.services, &user_id).await;
    get_user_item(&state, &user_id).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredBackendUser {
    pub(crate) username: String,
    pub(crate) is_administrator: bool,
    pub(crate) linked_local_users: Vec<String>,
}

/// The accounts on one server, read with its saved administrator. The page asks
/// for each server on its own, so an offline one cannot block the others.
async fn discover_backend_users(
    services: &Services,
    admins: &AdminLogins,
    id: ServerId,
) -> Result<Vec<DiscoveredBackendUser>, &'static str> {
    let server = services
        .server_storage
        .get_server_by_id(id)
        .await
        .map_err(|_| "Could not load server settings.")?
        .ok_or("Server removed. Reload the Users page.")?;
    let remote = fetch_server_users(admins, &server).await?;
    let mapped = services.user_authorization.mapped_usernames(id).await;
    let mut links = HashMap::<String, Vec<String>>::new();
    for (mapped, local) in mapped.map_err(|_| "Could not check local mappings.")? {
        let mapped = mapped.trim().to_ascii_lowercase();
        links.entry(mapped).or_default().push(local);
    }

    let mut users: Vec<_> = remote
        .into_iter()
        .map(|user| DiscoveredBackendUser {
            linked_local_users: links
                .get(&user.name.trim().to_ascii_lowercase())
                .cloned()
                .unwrap_or_default(),
            username: user.name,
            is_administrator: user.policy.is_some_and(|p| p.is_administrator),
        })
        .collect();
    users.sort_by_cached_key(|user| user.username.to_lowercase());
    Ok(users)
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
        matchers::{method, path},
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
        let a = discover(s1_id).await.unwrap();
        let b = discover(s2_id).await.unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].username, "alice");
        assert!(a[0].linked_local_users.is_empty());
        assert!(a[0].is_administrator);
        assert_eq!(a[1].username, "Dave");
        assert_eq!(a[1].linked_local_users, ["David"]);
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
