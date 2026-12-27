//! Manage local users and backend federation from the administrative UI.
use std::collections::HashMap;

use askama::Template;
use axum::{
    extract::{Path, State},
    http::{header::HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Form,
};
use jellyfin_api::error::Error as BackendError;
use jellyswarrm_media::ServerId;
use serde::Deserialize;
use tracing::{error, info};

use crate::{
    auth::{
        federation::ServerSyncResult,
        service::{LocalUser, LoginScreenError, ServerMapping},
        temporary_login::{AdminLoginError, AdminLogins},
    },
    domain::security::Password,
    handlers::sessions::operations::end_user_sessions,
    servers::Server,
    services::Services,
    ui::{render, server_mappings::ServerMappingError, state::ManagementState, UiError, UiResult},
};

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
    UserWithMappings {
        user,
        can_choose_account: available_servers
            .iter()
            .any(|server| discovery_servers.contains(&server.id)),
        available_servers,
        total_sessions: mappings.iter().map(|(_, _, count)| count).sum(),
        mappings,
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
    let payload = serde_json::json!({"admin-popup": {"message": message}}).to_string();
    match HeaderValue::from_str(&payload) {
        Ok(value) => {
            response.headers_mut().insert("HX-Trigger", value);
        }
        Err(error) => error!("Failed to set HX-Trigger popup header: {error}"),
    }
    response
}

async fn user_list(
    state: &ManagementState,
    sync_report: Option<Vec<ServerSyncResult>>,
) -> UiResult {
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
        let admin_password = "proxy-admin".into();
        let session_key = [7u8; 64];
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
        let admins = AdminLogins::new(
            servers,
            &session_key,
            &admin_password,
            reqwest::Client::new(),
        );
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
}
