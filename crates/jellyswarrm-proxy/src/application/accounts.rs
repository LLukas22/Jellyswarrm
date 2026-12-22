//! Account, authentication, and server identity application workflows.
//! HTTP adapters own extraction and rendering; backend requests are built once.
use crate::application::error::{ApplicationError, FailureStage};
use hyper::HeaderMap;
use tracing::{debug, error, info, warn};

use std::{sync::Arc, time::Duration};

use crate::{
    application::media_services::MediaServices,
    application::request::input::OperationRequest,
    application::request::response::execute_json_request,
    auth::{
        mapping_authentication::{BackendLogin, MappingAuthenticationError, MappingAuthenticator},
        service::{CallerCredential, LocalCredential, LocalUser},
        UserAuthorizationService,
    },
    client_sessions::ClientSessionService,
    config::SettingsView,
    domain::security::Password,
    protocol::models::{
        AuthenticateRequest, AuthenticateResponse, ChangePasswordRequest, SyncPlayUserAccessType,
    },
    protocol::{
        authorization::Authorization,
        caller::{request_device, JellyfinAuthorization},
        device::Device,
    },
    servers::ServerStorageService,
};

use anyhow::Result;

/// Owned account capabilities allow login workers to outlive an individual poll,
/// without granting access to writable configuration or unrelated workflows.
#[derive(Clone)]
pub(crate) struct AuthenticationService {
    pub(crate) user_authorization: Arc<UserAuthorizationService>,
    pub(crate) server_storage: Arc<ServerStorageService>,
    pub(crate) settings: SettingsView,
    pub(crate) client_sessions: Arc<ClientSessionService>,
    pub(crate) mapping_authenticator: MappingAuthenticator,
}

/// A parsed caller credential, resolved without incoming-adapter or startup state.
pub(crate) struct RequestIdentity {
    pub(crate) credential: Option<CallerCredential>,
    pub(crate) auth: Option<JellyfinAuthorization>,
    pub(crate) user: Option<LocalUser>,
    pub(crate) device: Option<Device>,
}

pub(crate) async fn resolve_identity(
    headers: &http::HeaderMap,
    url: &url::Url,
    authorization: &UserAuthorizationService,
) -> Result<RequestIdentity, sqlx::Error> {
    let auth = JellyfinAuthorization::from_headers_url(headers, url);
    let device = request_device(headers, url, auth.as_ref());
    let (user, credential) = match auth.as_ref().and_then(JellyfinAuthorization::token_ref) {
        Some(token) => authorization.resolve_credential(token).await?.unzip(),
        None => (None, None),
    };
    Ok(RequestIdentity {
        auth,
        user,
        credential,
        device,
    })
}

async fn process_user(
    mut server_user: crate::protocol::models::User,
    user: &crate::auth::service::LocalUser,
    state: &MediaServices,
) -> crate::protocol::models::User {
    server_user.id = user.id.to_string();
    server_user.name = user.original_username.clone();
    server_user.policy.is_administrator = false;
    server_user.server_id = state.config.read().await.server_id.clone();
    server_user
}

/// Change the caller's password on their backends and locally.
pub(crate) async fn change_password(
    state: &AuthenticationService,
    user: LocalUser,
    payload: ChangePasswordRequest,
) -> Result<(), ApplicationError> {
    let [current, new] = [payload.current_pw, payload.new_pw]
        .map(|password| password.unwrap_or_else(|| Password::from("")));
    // A reset would drop the password without checking the current one.
    if payload.reset_password
        || !user
            .local_credential
            .verify_async(&current)
            .await
            .map_err(ApplicationError::Storage)?
    {
        return Err(ApplicationError::AccessDenied);
    }
    // Detached: a client that disconnects must not leave the change half done.
    let (authenticator, servers) = (
        state.mapping_authenticator.clone(),
        state.server_storage.clone(),
    );
    let changed = tokio::spawn(async move {
        authenticator
            .change_password(&user, &servers, &current, &new)
            .await
    })
    .await
    .map_err(|error| ApplicationError::Internal(error.into()))?;
    match changed {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApplicationError::AccessDenied),
        Err(MappingAuthenticationError::Storage(error)) => Err(ApplicationError::Storage(error)),
        Err(error) => {
            warn!(
                error = &error as &dyn std::error::Error,
                "A mapped server did not change the password"
            );
            Err(ApplicationError::UnavailableOwner)
        }
    }
}

/// Users shown as profile tiles on client login screens. Every user is hidden
/// unless an administrator opts them in; hidden users still use manual login.
pub(crate) async fn public_users(
    state: &AuthenticationService,
) -> Result<Vec<crate::protocol::models::PublicUser>, sqlx::Error> {
    let users = state.user_authorization.list_login_screen_users().await?;
    let server_id = state.settings.read().await.server_id.clone();
    Ok(users
        .into_iter()
        .map(|user| {
            let has_password = !matches!(user.local_credential, LocalCredential::Passwordless);
            crate::protocol::models::PublicUser {
                name: user.original_username,
                server_id: server_id.clone(),
                id: user.id.to_string(),
                has_password,
                has_configured_password: has_password,
                has_configured_easy_password: false,
                enable_auto_login: false,
            }
        })
        .collect())
}

pub(crate) async fn get_me(
    state: &MediaServices,
    input: OperationRequest,
) -> Result<crate::protocol::models::User, ApplicationError> {
    // Preserve routing failures before the legacy RequireUser rejection.
    let resolved = input.resolve_target(state).await?;
    let user = input.context.user().ok_or_else(unauthenticated)?;
    let request = input.build_for(state, &resolved.target).await?;
    // Execute request and parse JSON response
    let server_user: crate::protocol::models::User =
        execute_json_request(&state.reqwest_client, request).await?;

    Ok(process_user(server_user, user, state).await)
}

pub(crate) async fn get_user_by_id(
    state: &MediaServices,
    mut input: OperationRequest,
) -> Result<crate::protocol::models::User, ApplicationError> {
    let resolved = input.resolve_target(state).await?;
    let user = input.context.user().ok_or_else(unauthenticated)?;
    resolved.target.session().ok_or_else(unauthenticated)?;
    // This endpoint always addresses the caller, not the requested path ID.
    // Normalize virtual input before translation; the old URL replacement also
    // deliberately discarded the incoming query.
    normalize_user_path(&mut input.original_request, &user.id);
    let request = input.build_for(state, &resolved.target).await?;

    // Execute request and parse JSON response
    let server_user: crate::protocol::models::User =
        execute_json_request(&state.reqwest_client, request).await?;

    Ok(process_user(server_user, user, state).await)
}

fn normalize_user_path(request: &mut reqwest::Request, user_id: &str) {
    request.url_mut().set_path(&format!("/Users/{user_id}"));
    request.url_mut().set_query(None);
}

fn reported_server_version(ui_version: &str) -> String {
    // Jellyfin Web refuses empty/unknown versions ("Update Required").
    let version = ui_version.trim();
    if version.is_empty() || version.eq_ignore_ascii_case("unknown") {
        "12.0.0".to_string()
    } else {
        version.to_string()
    }
}

pub(crate) async fn public_server_info(
    state: &AuthenticationService,
    ui_version: &str,
) -> crate::protocol::models::PublicServerInfo {
    let cfg = state.settings.read().await;
    crate::protocol::models::PublicServerInfo {
        id: cfg.server_id.clone(),
        server_name: cfg.server_name.clone(),
        local_address: cfg.public_address.clone(),
        version: reported_server_version(ui_version),
        product_name: "Jellyfin Server".to_string(),
        operating_system: std::env::consts::OS.to_string(),
        startup_wizard_completed: true,
    }
}

pub(crate) async fn server_info(
    state: &MediaServices,
    input: OperationRequest,
    ui_version: &str,
) -> Result<crate::protocol::models::ServerInfo, ApplicationError> {
    let resolved = input.resolve_target(state).await?;
    input.context.user().ok_or_else(unauthenticated)?;
    // Match the legacy original authorization: only the Authorization variant
    // enabled this response, not X-Emby-Authorization after remapping.
    let is_seerr = matches!(
        input.context.authorization(),
        Some(crate::protocol::caller::JellyfinAuthorization::Authorization(authorization))
            if is_seerr_client(authorization)
    );
    if !is_seerr {
        let request = input.build_for(state, &resolved.target).await?;
        let mut server_info = execute_json_request::<crate::protocol::models::ServerInfo>(
            &state.reqwest_client,
            request,
        )
        .await
        .inspect_err(|status| {
            error!("Failed to get upstream server info: {status}");
        })?;
        let cfg = state.config.read().await;
        server_info.id = cfg.server_id.clone();
        server_info.server_name = cfg.server_name.clone();
        server_info.local_address = cfg.public_address.clone();
        server_info.version = Some(reported_server_version(ui_version));
        return Ok(server_info);
    }

    let cfg = state.config.read().await;
    Ok(crate::protocol::models::ServerInfo {
        operating_system_display_name: Some(std::env::consts::OS.to_string()),
        has_pending_restart: Some(false),
        is_shutting_down: Some(false),
        supports_library_monitor: Some(false),
        web_socket_port_number: None,
        completed_installations: None,
        can_self_restart: Some(false),
        can_launch_web_browser: Some(false),
        program_data_path: None,
        web_path: None,
        items_by_name_path: None,
        cache_path: None,
        log_path: None,
        internal_metadata_path: None,
        transcoding_temp_path: None,
        cast_receiver_applications: None,
        has_update_available: Some(false),
        encoder_location: None,
        system_architecture: Some(std::env::consts::ARCH.to_string()),
        local_address: cfg.public_address.clone(),
        server_name: cfg.server_name.clone(),
        version: Some(reported_server_version(ui_version)),
        operating_system: Some(std::env::consts::OS.to_string()),
        id: cfg.server_id.clone(),
        startup_wizard_completed: Some(true),
    })
}

/// Once one server accepted a login, how long it still waits for the others.
/// Later logins are added to the stored login when they arrive.
const SLOW_SERVER_GRACE: Duration = Duration::from_secs(3);

// Authenticates a user by trying all configured servers in parallel
pub(crate) async fn authenticate_by_name(
    state: &AuthenticationService,
    headers: HeaderMap,
    payload: AuthenticateRequest,
) -> Result<AuthenticateResponse, ApplicationError> {
    let mut servers = state
        .server_storage
        .list_servers()
        .await
        .map_err(ApplicationError::Storage)?;

    if servers.is_empty() {
        tracing::warn!("No servers configured for authentication");
        return Err(ApplicationError::InvalidInput("no authentication servers")
            .at(FailureStage::ResourceLookup));
    }

    let authentication = extract_auth_header(&headers).map_err(|_| {
        error!("No valid authorization header found in authentication request");
        ApplicationError::InvalidInput("missing or invalid login authorization")
    })?;

    info!(
        "Got login request with authentication header: {}",
        authentication.to_redacted_header_value()
    );

    info!(
        "Attempting authentication for user '{}' across {} servers",
        payload.username,
        servers.len()
    );

    // The operation owns all attempts until the login is stored. Cancellation
    // before that aborts unfinished work instead of detaching backend logins.
    let mut auth_tasks = tokio::task::JoinSet::new();

    let existing_user = state
        .user_authorization
        .get_user_by_username(&payload.username)
        .await
        .map_err(ApplicationError::Storage)?;

    if existing_user.is_none() && !state.settings.read().await.auto_create_users_on_login {
        warn!(
            "Auto user creation disabled; rejecting login for non-existing local user '{}'",
            payload.username
        );
        return Err(unauthenticated());
    }

    if !local_credential_allows_login(
        existing_user.as_ref().map(|user| &user.local_credential),
        &payload.password,
    )
    .await
    .map_err(ApplicationError::Storage)?
    {
        warn!(
            "Rejecting login for existing local user '{}' with invalid credentials",
            payload.username
        );
        return Err(unauthenticated());
    }

    let device_guard = state
        .user_authorization
        .lock_preserved_device(&authentication)
        .await;
    let upstream_auth = state
        .user_authorization
        .upstream_login_device(&authentication);
    let is_existing_user = existing_user.is_some();
    let mut mapping_locks = Vec::new();

    if let Some(user) = existing_user {
        let server_mappings = state
            .user_authorization
            .list_server_mappings(&user.id)
            .await
            .map_err(ApplicationError::Storage)?;

        if !server_mappings.is_empty() {
            for server_mapping in server_mappings {
                if let Some(pos) = servers
                    .iter()
                    .position(|s| s.id == server_mapping.server_id)
                {
                    let server = servers.remove(pos);
                    info!(
                        "Using server mapping for user '{}' on server '{}'",
                        &payload.username, server.name
                    );
                    // Automatic logins wait until this attempt is stored
                    // instead of starting another one in the same stall.
                    mapping_locks.extend(
                        state
                            .mapping_authenticator
                            .try_lock_mapping(server_mapping.id)
                            .await,
                    );
                    {
                        let state = state.clone();
                        let authentication = upstream_auth.clone();
                        let payload = payload.clone();
                        let order = auth_tasks.len();
                        auth_tasks.spawn(async move {
                            (
                                order,
                                authenticate_on_server(
                                    state.clone(),
                                    authentication.clone(),
                                    payload.clone(),
                                    server,
                                    Some(server_mapping),
                                )
                                .await,
                            )
                        });
                    }
                }
            }
        }
    }

    if is_existing_user {
        if !servers.is_empty() {
            info!(
                "Skipping {} unmapped servers for existing user '{}' during login",
                servers.len(),
                payload.username
            );
        }
    } else {
        // For first-time users we still probe all configured servers so mappings can be created.
        for server in servers {
            let state = state.clone();
            let authentication = upstream_auth.clone();
            let payload = payload.clone();
            info!(
                "No server mapping found for user '{}' on server '{}'",
                payload.username, server.name
            );

            let order = auth_tasks.len();
            auth_tasks.spawn(async move {
                (
                    order,
                    authenticate_on_server(state, authentication, payload, server, None).await,
                )
            });
        }
    }

    // Wait for every attempt, or for the grace period after the first success.
    let mut successful_auths = Vec::new();
    let mut storage_failure = None;
    let mut failures = Vec::new();
    let total_servers = auth_tasks.len();
    let mut deadline = None;

    loop {
        let next = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, auth_tasks.join_next())
                .await
                .ok()
                .flatten(),
            None => auth_tasks.join_next().await,
        };
        let Some(task) = next else { break };
        match task {
            Ok((order, Ok(auth_response))) => {
                info!("Successfully authenticated user: {}", payload.username);
                successful_auths.push((order, auth_response));
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + SLOW_SERVER_GRACE);
            }
            Ok((
                _,
                Err(
                    AuthError::Storage(error)
                    | AuthError::Mapping(
                        crate::auth::mapping_authentication::MappingAuthenticationError::Storage(
                            error,
                        ),
                    ),
                ),
            )) => {
                storage_failure = Some(error);
            }
            Ok((_, Err(e))) => {
                tracing::debug!("Authentication attempt failed: {:?}", e);
                failures.push(ApplicationError::Internal(e.into()));
            }
            Err(join_err) => {
                tracing::error!("Authentication task failed: {}", join_err);
                failures.push(ApplicationError::Internal(join_err.into()));
            }
        }
    }

    if let Some(error) = storage_failure {
        return Err(ApplicationError::Storage(error));
    }
    if successful_auths.is_empty() {
        tracing::warn!(
            "All authentication attempts failed for user: {}",
            payload.username
        );
        Err(ApplicationError::SourcesFailed(failures).at(FailureStage::CallerAuthentication))
    } else {
        // Completion order must not change which backend supplies the response.
        successful_auths.sort_by_key(|(order, _)| *order);
        let successful_auths: Vec<_> = successful_auths.into_iter().map(|(_, auth)| auth).collect();
        let mut user =
            resolve_or_create_login_user(state, &payload.username, &payload.password).await?;

        let (token, first, login_id) = state
            .user_authorization
            .create_login(
                &user,
                &authentication,
                &upstream_auth.device_id,
                &successful_auths,
            )
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => unauthenticated(),
                e => ApplicationError::Storage(e),
            })?;
        user.login_id = Some(login_id);
        if !auth_tasks.is_empty() {
            info!(
                "Not waiting for {} slow servers during login of user '{}'",
                auth_tasks.len(),
                payload.username
            );
            let authorization = state.user_authorization.clone();
            let user = user.clone();
            let device_id = upstream_auth.device_id.clone();
            tokio::spawn(async move {
                // A late login must not overtake a newer one from the same device.
                let _locks = (device_guard, mapping_locks);
                while let Some(task) = auth_tasks.join_next().await {
                    let Ok((_, Ok(backend))) = task else { continue };
                    // A login that is not added retires its token when dropped.
                    if let Err(error) = authorization
                        .attach_backend(&user, login_id, &device_id, &backend)
                        .await
                    {
                        warn!(%error, server = %backend.server.name, "Could not add a slow server to the login");
                    }
                }
            });
        }
        let auth_response = decorate_auth_response(
            state,
            &user,
            &payload.username,
            &authentication,
            &successful_auths[first],
            token,
        )
        .await;

        info!(
            "User '{}' successfully authenticated on {} out of {} servers and stored in authorization storage",
            payload.username,
            successful_auths.len(),
            total_servers
        );
        Ok(auth_response)
    }
}

async fn local_credential_allows_login(
    local_credential: Option<&LocalCredential>,
    password: &Password,
) -> Result<bool, sqlx::Error> {
    match local_credential {
        Some(credential) => credential.verify_async(password).await,
        None => Ok(true),
    }
}

async fn resolve_or_create_login_user(
    state: &AuthenticationService,
    username: &str,
    password: &Password,
) -> Result<crate::auth::service::LocalUser, ApplicationError> {
    state
        .user_authorization
        .resolve_or_create_login_user(username, password)
        .await
        .map_err(|e| {
            tracing::error!("Error resolving local user for login: {}", e);
            ApplicationError::Storage(e)
        })?
        .ok_or_else(unauthenticated)
}

async fn decorate_auth_response(
    state: &AuthenticationService,
    user: &crate::auth::service::LocalUser,
    login_username: &str,
    login_authorization: &Authorization,
    successful_auth: &BackendLogin,
    token: String,
) -> AuthenticateResponse {
    let mut auth_response = successful_auth.login.response.clone();
    let server_id = state.settings.read().await.server_id.clone();
    auth_response.server_id = server_id.clone();
    auth_response.user.server_id = server_id.clone();
    auth_response.session_info.server_id = server_id;
    auth_response.session_info.user_id = user.id.to_string();
    auth_response.user.name = login_username.to_string();
    auth_response.session_info.user_name = login_username.to_string();
    // Seerr requires this flag to finish setup. Authorization remains enforced by
    // Jellyswarrm and the user's real upstream sessions.
    auth_response.user.policy.is_administrator = is_seerr_client(login_authorization);
    auth_response.user.policy.sync_play_access = SyncPlayUserAccessType::CreateAndJoinGroups;
    auth_response.access_token = token;
    auth_response.user.id = user.id.to_string();
    crate::application::client_sessions::decorate_authentication(
        &state.client_sessions,
        &state.settings.read().await.server_id,
        user,
        login_authorization,
        &mut auth_response,
    )
    .await;
    auth_response
}

fn is_seerr_client(authorization: &Authorization) -> bool {
    authorization.client.eq_ignore_ascii_case("Seerr")
        && authorization.device.eq_ignore_ascii_case("Seerr")
}

fn unauthenticated() -> ApplicationError {
    ApplicationError::MissingIdentity("local authentication").at(FailureStage::CallerAuthentication)
}

#[cfg(test)]
mod tests {
    use super::{
        extract_auth_header, is_seerr_client, local_credential_allows_login, normalize_user_path,
        reported_server_version,
    };
    use crate::{
        auth::service::LocalCredential,
        domain::security::{HashedPassword, Password},
        protocol::authorization::Authorization,
    };

    fn authorization(client: &str, device: &str) -> Authorization {
        Authorization {
            client: client.to_string(),
            device: device.to_string(),
            device_id: "device-id".to_string(),
            version: "1.0.0".to_string(),
            token: None,
        }
    }

    #[tokio::test]
    async fn public_users_lists_only_opted_in_users_with_password_state() {
        use crate::{config::AppConfig, persistence::MIGRATOR, test_support::MediaFixture};
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let state = MediaFixture::new(pool, AppConfig::default());
        let accounts = state.user_authorization.clone();
        let open = accounts.create_user("kids", &"".into()).await.unwrap();
        let locked = accounts
            .create_user("parent", &"secret".into())
            .await
            .unwrap();
        accounts
            .create_user("admin", &"secret".into())
            .await
            .unwrap();
        for user in [&open, &locked] {
            accounts
                .set_shown_on_login_screen(&user.id, true)
                .await
                .unwrap();
        }

        let auth = state.authentication_service().await;
        let users = super::public_users(&auth).await.unwrap();
        let json = serde_json::to_value(&users).unwrap();
        let server_id = state.config.read().await.server_id.clone();
        assert_eq!(
            json,
            serde_json::json!([
                {
                    "Name": "kids", "ServerId": server_id, "Id": open.id.to_string(),
                    "HasPassword": false, "HasConfiguredPassword": false,
                    "HasConfiguredEasyPassword": false, "EnableAutoLogin": false,
                },
                {
                    "Name": "parent", "ServerId": server_id, "Id": locked.id.to_string(),
                    "HasPassword": true, "HasConfiguredPassword": true,
                    "HasConfiguredEasyPassword": false, "EnableAutoLogin": false,
                },
            ])
        );
    }

    #[test]
    fn seerr_client_requires_matching_client_and_device() {
        assert!(is_seerr_client(&authorization("Seerr", "Seerr")));
    }

    #[test]
    fn seerr_client_rejects_spoofed_device_from_other_client() {
        assert!(!is_seerr_client(&authorization("Jellyfin Web", "Seerr")));
    }

    #[test]
    fn user_by_id_normalizes_virtual_input_and_drops_query() {
        let mut request = reqwest::Request::new(
            hyper::Method::GET,
            "http://proxy.example/prefix/Users/requested?Fields=Policy&api_key=virtual"
                .parse()
                .unwrap(),
        );
        request.headers_mut().insert(
            "x-emby-token",
            hyper::header::HeaderValue::from_static("virtual"),
        );
        normalize_user_path(&mut request, "caller");
        assert_eq!(request.url().path(), "/Users/caller");
        assert_eq!(request.url().query(), None);
        // Credentials stay untouched until the single target-bound build.
        assert_eq!(request.headers()["x-emby-token"], "virtual");
    }

    #[test]
    fn reported_version_keeps_ui_compatible_fallback() {
        assert_eq!(reported_server_version(""), "12.0.0");
        assert_eq!(reported_server_version(" UNKNOWN "), "12.0.0");
        assert_eq!(reported_server_version(" 10.11.2 "), "10.11.2");
    }

    #[test]
    fn login_header_prefers_authorization_and_does_not_fall_back_if_invalid() {
        let mut headers = hyper::HeaderMap::new();
        headers.insert("authorization", "invalid".parse().unwrap());
        headers.insert(
            "x-emby-authorization",
            authorization("Seerr", "Seerr")
                .to_header_value()
                .parse()
                .unwrap(),
        );
        assert!(extract_auth_header(&headers).is_err());
        headers.remove("authorization");
        assert!(is_seerr_client(&extract_auth_header(&headers).unwrap()));
    }

    #[test]
    fn login_rejects_missing_authorization() {
        assert!(extract_auth_header(&hyper::HeaderMap::new()).is_err());
    }

    #[tokio::test]
    async fn existing_local_credential_must_match_before_upstream_login() {
        let passwordless = LocalCredential::Passwordless;
        assert!(
            local_credential_allows_login(Some(&passwordless), &Password::from(""))
                .await
                .unwrap()
        );
        assert!(
            !local_credential_allows_login(Some(&passwordless), &Password::from("anything"))
                .await
                .unwrap()
        );

        let protected = LocalCredential::Password(HashedPassword::from_password("correct"));
        assert!(
            local_credential_allows_login(Some(&protected), &Password::from("correct"))
                .await
                .unwrap()
        );
        assert!(
            !local_credential_allows_login(Some(&protected), &Password::from("wrong"))
                .await
                .unwrap()
        );
        assert!(
            local_credential_allows_login(None, &Password::from("upstream-password"))
                .await
                .unwrap()
        );
    }
}

/// Authenticates a user on a specific server
async fn authenticate_on_server(
    state: AuthenticationService,
    authorization: Authorization,
    payload: AuthenticateRequest,
    server: crate::servers::storage::Server,
    server_mapping: Option<crate::auth::service::ServerMapping>,
) -> Result<BackendLogin, AuthError> {
    let client_info = jellyfin_api::ClientInfo {
        client: authorization.client,
        device: authorization.device,
        device_id: authorization.device_id,
        version: authorization.version,
    };
    let authenticator = &state.mapping_authenticator;
    let login = if let Some(mapping) = &server_mapping {
        let user = state
            .user_authorization
            .get_user_by_username(&payload.username)
            .await
            .map_err(AuthError::Storage)?
            .ok_or(AuthError::InvalidCredentials)?;
        authenticator
            .authenticate_login(
                &user,
                &server,
                mapping,
                Some(&payload.password),
                client_info,
            )
            .await
    } else {
        authenticator
            .authenticate_password(&server, &payload.username, &payload.password, client_info)
            .await
    }
    .map_err(AuthError::Mapping)?;
    Ok(BackendLogin {
        server,
        mapping: server_mapping,
        login,
    })
}

/// Extracts authorization header
fn extract_auth_header(headers: &HeaderMap) -> Result<Authorization, AuthError> {
    if let Some(raw_auth) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
    {
        if let Ok(auth) = Authorization::parse(raw_auth) {
            debug!("Extracted 'Authorization' header: {}", auth);
            Ok(auth)
        } else {
            warn!("Invalid 'Authorization' header format");
            Err(AuthError::ParseError(
                "Invalid 'Authorization' header format",
            ))
        }
    } else if let Some(raw_auth) = headers
        .get("x-emby-authorization")
        .and_then(|value| value.to_str().ok())
    {
        if let Ok(auth) = Authorization::parse_with_legacy(raw_auth, true) {
            debug!("Extracted 'X-Emby-Authorization' header: {}", auth);
            Ok(auth)
        } else {
            warn!("Invalid 'X-Emby-Authorization' header format");
            Err(AuthError::ParseError(
                "Invalid 'X-Emby-Authorization' header format",
            ))
        }
    } else {
        error!("No 'Authorization' header found in login request");

        Err(AuthError::ParseError(
            "No 'Authorization' header found in login request!",
        ))
    }
}

/// Custom error type for authentication operations
#[derive(Debug, thiserror::Error)]
enum AuthError {
    #[error("mapped backend authentication failed")]
    Mapping(#[from] crate::auth::mapping_authentication::MappingAuthenticationError),
    #[error("invalid local credentials")]
    InvalidCredentials,
    #[error("{0}")]
    ParseError(&'static str),
    #[error("authentication storage failed")]
    Storage(#[from] sqlx::Error),
}
