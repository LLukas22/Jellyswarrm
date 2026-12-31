//! Signing in, the caller's own profile and API keys.
//!
//! A sign-in tries the user's backends side by side ([`BackendLogins`]), stores
//! the accepted logins under one new token ([`store_login`]) and answers with one
//! backend's response in the proxy's name ([`present_login`]). `quick_connect.rs`
//! shares these steps.
use std::{collections::HashMap, time::Duration};

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use hyper::HeaderMap;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::{task::JoinSet, time::Instant};
use tracing::{debug, error, info, warn};

use crate::{
    auth::{
        mapping_authentication::{BackendLogin, MappingAuthenticationError},
        service::{LocalCredential, LocalUser, ServerMapping},
        UserAuthorizationService,
    },
    domain::{security::Password, user_id::UserId},
    error::ApplicationError,
    index,
    libraries::view_preferences::ViewPreferences,
    protocol::{
        authorization::Authorization,
        body::{payload_from_request, set_json_body},
        caller::JellyfinAuthorization,
        models::{
            AuthenticateRequest, AuthenticateResponse, ChangePasswordRequest, PublicUser,
            SyncPlayUserAccessType, User,
        },
        url::query_values,
    },
    request::{caller::AuthorizedTarget, ClientRequest, LoginUser, SignedIn},
    response::{authentication_response, AuthenticationResponse},
    servers::Server,
    services::Services,
    upstream::execute_json_request,
};

/// Users shown as profile tiles on client login screens. Every user is hidden
/// unless an administrator opts them in; hidden users still use manual login.
pub(crate) async fn public_users(State(state): State<Services>) -> Json<Vec<PublicUser>> {
    // The login screen must keep working (with manual login) if this lookup fails.
    let users = list_public_users(&state)
        .await
        .inspect_err(|error| error!("Failed to list login screen users: {error}"));
    Json(users.unwrap_or_default())
}

async fn list_public_users(state: &Services) -> Result<Vec<PublicUser>, sqlx::Error> {
    let users = state.user_authorization.list_login_screen_users().await?;
    let server_id = state.config.read().await.server_id;
    Ok(users
        .into_iter()
        .map(|user| {
            let has_password = !matches!(user.local_credential, LocalCredential::Passwordless);
            PublicUser {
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

pub(crate) async fn me(
    State(state): State<Services>,
    input: ClientRequest,
) -> Result<Json<User>, ApplicationError> {
    // Report an unusable backend before a missing login.
    let target = input.resolve_target(&state).await?;
    caller_profile(&state, &input, &target).await
}

/// Always the caller, whoever the path names.
pub(crate) async fn user_by_id(
    State(state): State<Services>,
    mut input: ClientRequest,
) -> Result<Json<User>, ApplicationError> {
    let target = input.resolve_target(&state).await?;
    let user = input.context.user().ok_or_else(unauthenticated)?;
    target.session().ok_or_else(unauthenticated)?;
    normalize_user_path(&mut input.http, &user.id, input.context.authorization());
    caller_profile(&state, &input, &target).await
}

/// The caller's user on `target`, presented as the proxy's own user.
async fn caller_profile(
    state: &Services,
    input: &ClientRequest,
    target: &AuthorizedTarget,
) -> Result<Json<User>, ApplicationError> {
    let user = input.context.user().ok_or_else(unauthenticated)?;
    let request = input.build_for(state, target).await?;
    let mut profile: User = execute_json_request(&state.reqwest_client, request).await?;
    profile.id = user.id.to_string();
    profile.name = user.original_username.clone();
    profile.policy.is_administrator = false;
    profile.server_id = state.config.read().await.server_id;
    let libraries = &state.virtual_library_service;
    libraries
        .personalize_profile(&user.id, &mut profile)
        .await?;
    let saved = libraries.view_preferences(&user.id).await?;
    if saved.is_none_or(|saved| saved.my_media_excludes.is_none()) {
        // One backend's own list says nothing about the combined views. Clients
        // tick the boxes in the Home settings by this one.
        if let Some(hidden) = index::hidden_views(state, input).await {
            let defaults = ViewPreferences {
                my_media_excludes: Some(hidden),
                ..Default::default()
            };
            defaults.apply_to_profile(&mut profile);
        }
    }
    Ok(Json(profile))
}

fn normalize_user_path(
    request: &mut reqwest::Request,
    user_id: &str,
    auth: Option<&JellyfinAuthorization>,
) {
    let url = request.url_mut();
    url.set_path(&format!("/Users/{user_id}"));
    url.set_query(None);
    // Keep only the selected credential for the target-bound translation.
    if let Some(JellyfinAuthorization::ApiKey(token)) = auth {
        url.query_pairs_mut().append_pair("api_key", token);
    }
}

/// The caller's profile on the backend that gets their other settings.
async fn backend_profile(
    state: &Services,
    input: &ClientRequest,
    user_id: &UserId,
) -> Result<HashMap<String, Value>, ApplicationError> {
    let target = input.resolve_target(state).await?;
    let mut request = reqwest::Request::new(Method::GET, input.http.url().clone());
    normalize_user_path(&mut request, user_id, input.context.authorization());
    let request = state.translation.to_backend(&target, &request).await?;
    execute_json_request(&state.reqwest_client, request).await
}

/// Keep cross-server view preferences local. Other settings still belong to Jellyfin.
pub(crate) async fn update_configuration(
    State(state): State<Services>,
    path: Option<Path<UserId>>,
    SignedIn(mut input): SignedIn,
) -> Result<Response, ApplicationError> {
    let user = input.context.user().ok_or_else(unauthenticated)?;
    let user_id = user.id.clone();
    let in_query = query_values(input.http.url(), "UserId").map(UserId::new);
    let named: Vec<_> = path
        .map(|Path(id)| id)
        .into_iter()
        .chain(in_query)
        .collect();
    if named.iter().any(|id| *id != user_id) {
        return Err(ApplicationError::AccessDenied);
    }
    let mut configuration: Map<String, Value> = payload_from_request(&input.http)?;
    let mut preferences = ViewPreferences::take_update(&mut configuration)
        .map_err(ApplicationError::InvalidRequestJson)?;
    if preferences.is_empty() {
        return super::forward::relay(&state, input)
            .await
            .map(|response| response.map(Body::from));
    }

    let response = if configuration.is_empty() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        let profile = backend_profile(&state, &input, &user_id).await?;
        let upstream = ViewPreferences::preserve_upstream(&mut configuration, profile)
            .map_err(ApplicationError::Serialization)?;
        let libraries = &state.virtual_library_service;
        let saved = libraries.view_preferences(&user_id).await?;
        let hidden = match &saved {
            Some(saved) if saved.my_media_excludes.is_some() => None,
            _ => index::hidden_views(&state, &input).await,
        };
        preferences.drop_defaults(saved.as_deref(), &upstream, hidden.as_deref());
        set_json_body(&mut input.http, &configuration)?;
        super::forward::relay(&state, input).await?.map(Body::from)
    };
    if response.status().is_success() && !preferences.is_empty() {
        state
            .virtual_library_service
            .save_view_preferences(&user_id, preferences)
            .await?;
    }
    Ok(response)
}

#[derive(Deserialize)]
pub(crate) struct PasswordOwner {
    #[serde(rename = "userId", alias = "UserId")]
    user_id: Option<UserId>,
}

/// `POST /Users/Password`, for the caller on their backends and locally. Clients
/// name the user in the query, older ones in the path.
pub(crate) async fn change_password(
    State(state): State<Services>,
    LoginUser(user): LoginUser,
    path: Option<Path<UserId>>,
    Query(query): Query<PasswordOwner>,
    Json(payload): Json<ChangePasswordRequest>,
) -> Result<StatusCode, ApplicationError> {
    let owner = path.map(|Path(id)| id).or(query.user_id);
    // A reset would drop the password without checking the current one.
    if owner.is_some_and(|id| id != user.id) || payload.reset_password {
        return Err(ApplicationError::AccessDenied);
    }
    let new = payload.new_pw.ok_or(ApplicationError::InvalidInput(
        "the new password is missing",
    ))?;
    let current = payload.current_pw.unwrap_or_else(|| "".into());
    let authenticator = &state.mapping_authenticator;
    let changed = authenticator.change_password(&user.id, &state.server_storage, current, new);
    match changed.await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(ApplicationError::AccessDenied),
        Err(MappingAuthenticationError::Storage(error)) => Err(error.into()),
        Err(error) => {
            let error = &error as &dyn std::error::Error;
            warn!(error, "A mapped server did not change the password");
            Err(ApplicationError::Unavailable)
        }
    }
}

/// Once one server accepted a login, how long it still waits for the others.
/// Later logins are added to the stored login when they arrive.
const SLOW_SERVER_GRACE: Duration = Duration::from_secs(3);

/// `POST /Users/AuthenticateByName`. A known user signs in on their mapped
/// servers. A new name is tried on every server and mapped where it is accepted.
pub(crate) async fn authenticate_by_name(
    State(state): State<Services>,
    headers: HeaderMap,
    Json(AuthenticateRequest { username, password }): Json<AuthenticateRequest>,
) -> Result<AuthenticationResponse, ApplicationError> {
    let servers = login_servers(&state).await?;
    let client = login_client(&headers).ok_or(ApplicationError::InvalidInput(
        "missing or invalid login authorization",
    ))?;
    let header = client.to_redacted_header_value();
    info!("Login of '{username}' from {header}");

    let users = &state.user_authorization;
    let known = users.get_user_by_username(&username).await?;
    let allowed = match &known {
        Some(user) => user.local_credential.verify_async(&password).await?,
        None => state.config.read().await.auto_create_users_on_login,
    };
    if !allowed {
        warn!("Rejecting login of '{username}': wrong password, or new users are disabled");
        return Err(unauthenticated());
    }

    let device_guard = users.lock_preserved_device(&client).await;
    let upstream_client = users.upstream_login_device(&client);
    let mut logins = BackendLogins::default();
    let mut mapping_locks = Vec::new();
    if known.is_some() {
        // Read again: a sign-in that held the lock may have replaced the credential.
        let user = users.get_user_by_username(&username).await?;
        let user = user.ok_or_else(unauthenticated)?;
        for (server, mapping) in mapped_servers(&state, &user, servers).await? {
            // Automatic logins wait until this attempt is stored instead of
            // starting another one in the same stall.
            let lock = state.mapping_authenticator.try_lock_mapping(mapping.id);
            mapping_locks.extend(lock.await);
            let password = Some(password.clone());
            let account = Account::Mapped(Box::new((user.clone(), mapping)), password);
            logins.start(&state, server, account, &upstream_client);
        }
    } else {
        for server in servers {
            let account = Account::New(username.clone(), password.clone());
            logins.start(&state, server, account, &upstream_client);
        }
    }

    // Dropping `logins` before the login is stored aborts unfinished attempts
    // instead of detaching backend logins.
    let accepted = logins.accepted(Some(SLOW_SERVER_GRACE)).await?;
    let mut user = users
        .resolve_or_create_login_user(&username, &password)
        .await?
        .ok_or_else(unauthenticated)?;
    let device_id = upstream_client.device_id;
    let (token, first) = store_login(&state, &mut user, &client, &device_id, &accepted).await?;
    let count = accepted.len();
    info!("User '{username}' signed in on {count} servers");
    if logins.are_pending() {
        info!("Not waiting for slow servers during login of '{username}'");
        let (users, user) = (users.clone(), user.clone());
        tokio::spawn(async move {
            // A late login must not overtake a newer one from the same device.
            let _locks = (device_guard, mapping_locks);
            logins.attach_late(&users, &user, &device_id).await;
        });
    }

    let response = accepted[first].login.response.clone();
    let mut response = present_login(&state, &user, &username, &client, response, token).await?;
    // Seerr requires this flag to finish setup. Authorization remains enforced by
    // Jellyswarrm and the user's real upstream sessions.
    response.user.policy.is_administrator = is_seerr_client(&client);
    Ok(authentication_response(response))
}

/// The client signing in. An unreadable `Authorization` header is not made up
/// for by the legacy one.
fn login_client(headers: &HeaderMap) -> Option<Authorization> {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    match header("authorization") {
        Some(raw) => Authorization::parse(raw),
        None => Authorization::parse_with_legacy(header("x-emby-authorization")?, true),
    }
    .inspect_err(|error| warn!("Invalid authorization header in login request: {error}"))
    .ok()
}

pub(crate) fn is_seerr_client(authorization: &Authorization) -> bool {
    authorization.client.eq_ignore_ascii_case("Seerr")
        && authorization.device.eq_ignore_ascii_case("Seerr")
}

pub(crate) fn unauthenticated() -> ApplicationError {
    ApplicationError::Unauthenticated("local account")
}

/// Every configured server. A sign-in needs at least one.
pub(crate) async fn login_servers(state: &Services) -> Result<Vec<Server>, ApplicationError> {
    let servers = state.server_storage.list_servers().await?;
    if servers.is_empty() {
        warn!("No servers configured for authentication");
        return Err(ApplicationError::NotFound("authentication servers"));
    }
    Ok(servers)
}

/// The servers `user` has an account on, in the order they were mapped.
pub(crate) async fn mapped_servers(
    state: &Services,
    user: &LocalUser,
    mut servers: Vec<Server>,
) -> Result<Vec<(Server, ServerMapping)>, ApplicationError> {
    let users = &state.user_authorization;
    let mappings = users.list_server_mappings(&user.id).await?;
    let mapped = mappings.into_iter().filter_map(|mapping| {
        let index = servers.iter().position(|s| s.id == mapping.server_id)?;
        Some((servers.swap_remove(index), mapping))
    });
    Ok(mapped.collect())
}

/// Store the accepted logins as one login of `user`. Returns its token and
/// which of them speaks for the proxy.
pub(crate) async fn store_login(
    state: &Services,
    user: &mut LocalUser,
    client: &Authorization,
    upstream_device_id: &str,
    accepted: &[BackendLogin],
) -> Result<(String, usize), ApplicationError> {
    let users = &state.user_authorization;
    let (token, first, login_id) = users
        .create_login(user, client, upstream_device_id, accepted)
        .await
        .map_err(|error| match error {
            sqlx::Error::RowNotFound => unauthenticated(),
            error => error.into(),
        })?;
    user.login_id = Some(login_id);
    Ok((token, first))
}

/// A backend's login response in the proxy's name.
pub(crate) async fn present_login(
    state: &Services,
    user: &LocalUser,
    name: &str,
    client: &Authorization,
    mut response: AuthenticateResponse,
    token: String,
) -> Result<AuthenticateResponse, ApplicationError> {
    state
        .virtual_library_service
        .personalize_profile(&user.id, &mut response.user)
        .await?;
    let server_id = state.config.read().await.server_id;
    response.access_token = token;
    response.server_id = server_id.clone();
    response.user.id = user.id.to_string();
    response.user.name = name.to_owned();
    response.user.server_id = server_id.clone();
    response.user.policy.is_administrator = false;
    response.user.policy.sync_play_access = SyncPlayUserAccessType::CreateAndJoinGroups;
    response.session_info.user_id = user.id.to_string();
    response.session_info.user_name = name.to_owned();
    response.session_info.server_id = server_id.clone();
    let sessions = &state.client_sessions;
    let id = sessions
        .ensure(user, &response.access_token, Some(&client.device()))
        .await;
    if let Some(session) = sessions.get(&id).await {
        let session = session.dto(&server_id, &sessions.connections);
        response.session_info = serde_json::from_value(session).expect("local SessionInfo DTO");
    }
    Ok(response)
}

/// Whom to sign in on a server.
pub(crate) enum Account {
    /// The mapped account, with the local password if the caller just proved it.
    Mapped(Box<(LocalUser, ServerMapping)>, Option<Password>),
    /// A name and password not seen before.
    New(String, Password),
}

/// The attempts of one sign-in, side by side. Dropping them aborts what is
/// unfinished; a login that is never stored retires its own token.
#[derive(Default)]
pub(crate) struct BackendLogins(JoinSet<(usize, Result<BackendLogin, MappingAuthenticationError>)>);

impl BackendLogins {
    pub(crate) fn start(
        &mut self,
        state: &Services,
        server: Server,
        account: Account,
        client: &Authorization,
    ) {
        let order = self.0.len();
        let authenticator = state.mapping_authenticator.clone();
        let client = client.client_info();
        self.0.spawn(async move {
            let (login, mapping) = match account {
                Account::Mapped(account, password) => {
                    let (user, mapping) = *account;
                    let password = password.as_ref();
                    let login = authenticator
                        .authenticate_login(&user, &server, &mapping, password, client)
                        .await;
                    (login, Some(mapping))
                }
                Account::New(name, password) => {
                    let login = authenticator
                        .authenticate_password(&server, &name, &password, client)
                        .await;
                    (login, None)
                }
            };
            let login = login.map(|login| BackendLogin {
                server,
                mapping,
                login,
            });
            (order, login)
        });
    }

    /// The accepted logins in starting order, since completion order must not
    /// change which backend answers. With `grace`, attempts still running that
    /// long after the first success stay pending.
    pub(crate) async fn accepted(
        &mut self,
        grace: Option<Duration>,
    ) -> Result<Vec<BackendLogin>, ApplicationError> {
        let mut accepted = Vec::new();
        let mut storage_failure = None;
        let mut deadline = None;
        loop {
            let next = self.0.join_next();
            let next = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, next).await.ok().flatten(),
                None => next.await,
            };
            match next {
                None => break,
                Some(Ok((order, Ok(login)))) => {
                    accepted.push((order, login));
                    deadline = deadline.or(grace.map(|grace| Instant::now() + grace));
                }
                Some(Ok((_, Err(MappingAuthenticationError::Storage(error))))) => {
                    storage_failure = Some(error);
                }
                Some(Ok((_, Err(error)))) => {
                    debug!(
                        error = &error as &dyn std::error::Error,
                        "Backend login failed"
                    );
                }
                Some(Err(error)) => {
                    error!("Backend login task failed: {error}");
                }
            }
        }
        if let Some(error) = storage_failure {
            return Err(error.into());
        }
        if accepted.is_empty() {
            warn!("Every backend rejected the login");
            return Err(ApplicationError::Unauthenticated("no backend accepted it"));
        }
        accepted.sort_by_key(|(order, _)| *order);
        Ok(accepted.into_iter().map(|(_, login)| login).collect())
    }

    fn are_pending(&self) -> bool {
        !self.0.is_empty()
    }

    /// Add the attempts that are still running to the login stored without them.
    async fn attach_late(
        &mut self,
        users: &UserAuthorizationService,
        user: &LocalUser,
        device_id: &str,
    ) {
        let Some(login_id) = user.login_id else {
            return;
        };
        while let Some(task) = self.0.join_next().await {
            let Ok((_, Ok(backend))) = task else { continue };
            let attached = users
                .attach_backend(user, login_id, device_id, &backend)
                .await;
            if let Err(error) = attached {
                warn!(%error, server = %backend.server.name, "Could not add a slow server to the login");
            }
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CreateApiKeyQuery {
    #[serde(rename = "App")]
    app: String,
}

pub(crate) async fn create_api_key(
    State(state): State<Services>,
    Query(CreateApiKeyQuery { app }): Query<CreateApiKeyQuery>,
    LoginUser(user): LoginUser,
) -> Result<StatusCode, ApplicationError> {
    if app.trim().is_empty() || app.trim().len() > 128 {
        return Err(ApplicationError::InvalidInput("API key name"));
    }
    let (_, login_id) = state
        .user_authorization
        .create_api_key(&user, &app)
        .await
        .map_err(|error| match error {
            sqlx::Error::RowNotFound => unauthenticated(),
            error => error.into(),
        })?;
    // The key is already committed. A later request retries missing bindings.
    if let Err(error) = state
        .mapping_authenticator
        .ensure_sessions(&user, login_id, &state.server_storage, false)
        .await
    {
        let error = &error as &dyn std::error::Error;
        error!(error, "Failed to initialize API key sessions");
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn list_api_keys(
    State(state): State<Services>,
    LoginUser(user): LoginUser,
) -> Result<Json<Value>, ApplicationError> {
    let keys = state.user_authorization.list_api_keys(&user.id).await?;
    let items: Vec<_> = keys
        .iter()
        .map(|key| json!({"AppName": key.app_name, "AccessToken": key.access_token}))
        .collect();
    Ok(Json(
        json!({"TotalRecordCount": items.len(), "Items": items, "StartIndex": 0}),
    ))
}

pub(crate) async fn delete_api_key(
    State(state): State<Services>,
    Path(token): Path<String>,
    LoginUser(user): LoginUser,
) -> Result<StatusCode, ApplicationError> {
    Ok(
        if state
            .user_authorization
            .delete_api_key(&user.id, &token)
            .await?
        {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::NOT_FOUND
        },
    )
}

#[cfg(test)]
mod tests {
    use crate::protocol::authorization::Authorization;

    use super::{is_seerr_client, login_client, normalize_user_path};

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
        use crate::config::AppConfig;
        use crate::persistence::MIGRATOR;
        use crate::test_support::MediaFixture;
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

        let users = super::list_public_users(&state).await.unwrap();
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
        let auth = super::JellyfinAuthorization::from_headers_url(request.headers(), request.url());
        normalize_user_path(&mut request, "caller", auth.as_ref());
        assert_eq!(request.url().path(), "/Users/caller");
        assert_eq!(request.url().query(), None);
        // Credentials stay untouched until the single target-bound build.
        assert_eq!(request.headers()["x-emby-token"], "virtual");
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
        assert!(login_client(&headers).is_none());
        headers.remove("authorization");
        assert!(is_seerr_client(&login_client(&headers).unwrap()));
    }

    #[test]
    fn login_rejects_missing_authorization() {
        assert!(login_client(&hyper::HeaderMap::new()).is_none());
    }
}
