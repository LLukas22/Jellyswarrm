//! Quick Connect: a new client shows a code, a signed-in user approves it, and
//! the client redeems the approval for a login on the user's backends.
use axum::{
    extract::{Query, State},
    http::HeaderMap,
    Json,
};
use hyper::StatusCode;
use jellyswarrm_macros::multi_case_struct;
use serde::Deserialize;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    auth::quick_connect::{QuickConnectSession, Redemption, RedemptionError},
    domain::user_id::UserId,
    error::ApplicationError,
    handlers::accounts::{
        login_servers, mapped_servers, present_login, store_login, unauthenticated, Account,
        BackendLogins,
    },
    protocol::{authorization::Authorization, models::AuthenticateResponse},
    request::{caller::Caller, Incoming},
    response::{authentication_response, AuthenticationResponse},
    services::Services,
};

#[multi_case_struct(pascal, camel)]
#[derive(Debug, Deserialize)]
pub(crate) struct AuthorizeQuery {
    pub(crate) code: String,
    pub(crate) user_id: Option<UserId>,
}

/// The secret that polls and redeems a session, in a query or a JSON body.
#[multi_case_struct(pascal, camel)]
#[derive(Debug, Deserialize)]
pub(crate) struct Secret {
    pub(crate) secret: String,
}

pub(crate) async fn enabled() -> Json<bool> {
    Json(true)
}

pub(crate) async fn initiate(
    State(state): State<Services>,
    headers: HeaderMap,
) -> Json<QuickConnectSession> {
    let client = Authorization::from_headers(&headers).unwrap_or_else(|| Authorization {
        client: "Unknown App".to_string(),
        device: "Unknown Device".to_string(),
        device_id: Uuid::new_v4().to_string(),
        version: "1.0.0".to_string(),
        token: None,
    });
    let name = client.to_redacted_header_value();
    info!("Initiating Quick Connect session for {name}");
    Json(state.quick_connect.initiate(
        client.device_id,
        client.device,
        client.client,
        client.version,
    ))
}

pub(crate) async fn authorize(
    Query(AuthorizeQuery { code, user_id }): Query<AuthorizeQuery>,
    State(state): State<Services>,
    Incoming { caller, .. }: Incoming,
) -> Result<Json<bool>, StatusCode> {
    let user_id = approving_user(caller, user_id)?;
    if !state
        .quick_connect
        .approve(&code.as_str().into(), user_id.clone())
    {
        return Err(StatusCode::NOT_FOUND);
    }
    info!("Authorized Quick Connect code {code} for user {user_id}");
    Ok(Json(true))
}

/// Callers approve for themselves only: a userId parameter grants nothing.
fn approving_user(caller: Caller, requested: Option<UserId>) -> Result<UserId, StatusCode> {
    if caller.token().is_none() {
        warn!("Quick Connect authorize called without a virtual token");
        return Err(StatusCode::BAD_REQUEST);
    }
    let is_key = caller.is_read_only();
    let user = caller.user.filter(|_| !is_key);
    let user = user.ok_or(StatusCode::UNAUTHORIZED)?;
    if requested.is_some_and(|requested| requested != user.id) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(user.id)
}

pub(crate) async fn connect(
    Query(Secret { secret }): Query<Secret>,
    State(state): State<Services>,
) -> Result<Json<QuickConnectSession>, StatusCode> {
    let session = state.quick_connect.poll(&secret.as_str().into());
    session.map(Json).ok_or(StatusCode::NOT_FOUND)
}

pub(crate) async fn authenticate(
    State(state): State<Services>,
    headers: HeaderMap,
    Json(Secret { secret }): Json<Secret>,
) -> Result<AuthenticationResponse, ApplicationError> {
    let redemption = state
        .quick_connect
        .begin_redemption(&secret.as_str().into())
        .map_err(|error| match error {
            RedemptionError::NotFound => ApplicationError::NotFound("Quick Connect secret"),
            RedemptionError::NotApproved => unauthenticated(),
        })?;
    let client = Authorization::from_headers(&headers);
    let client = redeeming_client(client, redemption.session());
    let hooks = RegistrationHooks::default();
    let response = redeem(&state, redemption, client, hooks).await?;
    Ok(authentication_response(response))
}

/// The redeeming request's client metadata, or the initiating request's when
/// absent, and never a caller-supplied token.
fn redeeming_client(
    request: Option<Authorization>,
    session: &QuickConnectSession,
) -> Authorization {
    let client = request.unwrap_or_else(|| {
        warn!("Quick Connect redeemed without an authorization header, using initiate metadata");
        Authorization {
            client: session.app_name.clone(),
            device: session.device_name.clone(),
            device_id: session.device_id.clone(),
            version: session.app_version.clone(),
            token: None,
        }
    });
    Authorization {
        token: None,
        ..client
    }
}

// The request owns only the reply receiver, never the worker/reservation
// lifetime. Cancellation lets the coordinator drain (not abort) every worker,
// including already-submitted SQL writes, before restoring the approval.
async fn redeem(
    state: &Services,
    redemption: Redemption,
    client: Authorization,
    hooks: RegistrationHooks,
) -> Result<AuthenticateResponse, ApplicationError> {
    let (reply, receiver) = tokio::sync::oneshot::channel();
    let state = state.clone();
    tokio::spawn(async move {
        let result = sign_in(&state, &redemption, client, &hooks).await;
        let success = result.is_ok();
        match reply.send(result) {
            Ok(()) if success => redemption.complete(),
            Err(Ok(response)) => {
                // The receiver disappeared during registration. Retire the undelivered
                // token before releasing the approval for a retry.
                let token = &response.access_token;
                if let Err(error) = state.user_authorization.revoke_login(token).await {
                    let error = &error as &dyn std::error::Error;
                    error!(error, "Could not retire undelivered Quick Connect login");
                }
                drop(redemption);
            }
            _ => drop(redemption),
        }
        #[cfg(test)]
        if let Some(finished) = hooks.finished {
            finished.notify_one();
        }
    });
    receiver
        .await
        .map_err(|error| ApplicationError::Internal(error.into()))?
}

/// The approving user's login on every backend they are mapped to.
async fn sign_in(
    state: &Services,
    redemption: &Redemption,
    client: Authorization,
    hooks: &RegistrationHooks,
) -> Result<AuthenticateResponse, ApplicationError> {
    let users = &state.user_authorization;
    let user = users.get_user_by_id(redemption.user_id()).await?;
    let mut user = user.ok_or_else(unauthenticated)?;
    let servers = login_servers(state).await?;
    let servers = mapped_servers(state, &user, servers).await?;

    let _device_guard = users.lock_preserved_device(&client).await;
    let upstream_client = users.upstream_login_device(&client);
    let mut logins = BackendLogins::default();
    for (server, mapping) in servers {
        let account = Account::Mapped(Box::new((user.clone(), mapping)), None);
        logins.start(state, server, account, &upstream_client);
    }
    let accepted = logins.accepted(None).await?;
    hooks.before_registration().await;
    let (token, first) = store_login(
        state,
        &mut user,
        &client,
        &upstream_client.device_id,
        &accepted,
    )
    .await?;
    hooks.after_registration().await;
    let response = accepted[first].login.response.clone();
    let name = &user.original_username;
    Ok(present_login(state, &user, name, &client, response, token).await)
}

/// Test-only scheduling points around the real registration call. Production
/// carries no gates and executes the same coordinator/worker code.
#[derive(Clone, Default)]
struct RegistrationHooks {
    #[cfg(test)]
    before: Option<std::sync::Arc<RegistrationPause>>,
    #[cfg(test)]
    after: Option<std::sync::Arc<RegistrationPause>>,
    #[cfg(test)]
    finished: Option<std::sync::Arc<tokio::sync::Notify>>,
}
impl RegistrationHooks {
    async fn before_registration(&self) {
        #[cfg(test)]
        if let Some(pause) = &self.before {
            pause.wait().await;
        }
    }
    async fn after_registration(&self) {
        #[cfg(test)]
        if let Some(pause) = &self.after {
            pause.wait().await;
        }
    }
}
#[cfg(test)]
#[derive(Default)]
struct RegistrationPause {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}
#[cfg(test)]
impl RegistrationPause {
    async fn wait(&self) {
        self.entered.notify_one();
        self.resume.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use crate::auth::UserAuthorizationService;
    use std::{collections::HashMap, sync::Arc};

    use axum::{extract::Query, Json};
    use hyper::http::HeaderValue;
    use sqlx::SqlitePool;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use crate::{
        auth::quick_connect::{QuickConnectStorage, RedemptionError},
        config::{AppConfig, MediaStreamingMode},
        persistence::MIGRATOR,
        protocol::models::{
            AuthenticateResponse, SessionInfo, SyncPlayUserAccessType, User, UserPolicy,
        },
        servers::ServerStorageService,
        test_support::{adapters::AdapterFixture, MediaFixture},
    };

    use super::*;

    #[tokio::test]
    async fn cancelled_caller_cannot_retry_until_registration_workers_finish() {
        let backend = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let config = AppConfig::default();
        let authorization =
            crate::auth::UserAuthorizationService::from_config(pool.clone(), &config)
                .await
                .unwrap();
        let user = authorization
            .create_user("local", &"password".into())
            .await
            .unwrap();
        let servers = ServerStorageService::new(pool.clone());
        let id = servers
            .add_server("Backend", &backend.uri(), 100, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let server = servers.get_server_by_id(id).await.unwrap().unwrap();
        authorization
            .add_quick_connect_mapping(&user.id, &server, "Remote", "remote-id", "saved-token")
            .await
            .unwrap();
        let state = MediaFixture::with_authorization(pool.clone(), config, authorization).services;
        let quick_connect = &state.quick_connect;
        Mock::given(method("GET"))
            .and(path("/Users/Me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Id":"remote-id", "Name":"Remote", "ServerId":"backend",
                "Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"}
            })))
            .expect(2)
            .mount(&backend)
            .await;
        let view = quick_connect.initiate("device".into(), "TV".into(), "App".into(), "1".into());
        let secret = view.secret.as_str().into();
        assert!(quick_connect.approve(&view.code.as_str().into(), user.id.clone()));
        let reservation = quick_connect.begin_redemption(&secret).unwrap();
        let before = Arc::new(RegistrationPause::default());
        let after = Arc::new(RegistrationPause::default());
        let finished = Arc::new(tokio::sync::Notify::new());
        let hooks = RegistrationHooks {
            before: Some(before.clone()),
            after: Some(after.clone()),
            finished: Some(finished.clone()),
        };
        let client = Authorization {
            client: "App".into(),
            device: "TV".into(),
            device_id: "device".into(),
            version: "1".into(),
            token: None,
        };
        let caller = {
            let state = state.clone();
            let client = client.clone();
            tokio::spawn(async move { redeem(&state, reservation, client, hooks).await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), before.entered.notified())
            .await
            .unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM login_sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
        assert!(matches!(
            quick_connect.begin_redemption(&secret),
            Err(RedemptionError::NotApproved)
        ));
        before.resume.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), after.entered.notified())
            .await
            .unwrap();
        // Real registration has committed, but its worker has not returned.
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM login_sessions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        assert!(matches!(
            quick_connect.begin_redemption(&secret),
            Err(RedemptionError::NotApproved)
        ));
        after.resume.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), finished.notified())
            .await
            .unwrap();
        let retry = quick_connect.begin_redemption(&secret).unwrap();
        let response = redeem(&state, retry, client, RegistrationHooks::default())
            .await
            .unwrap();
        assert_ne!(response.access_token, user.fixture_token);
        assert!(matches!(
            quick_connect.begin_redemption(&secret),
            Err(RedemptionError::NotFound)
        ));
        let sessions = state
            .user_authorization
            .sessions(&user.id, None)
            .await
            .unwrap();
        assert_eq!(sessions.len(), 1); // Only the delivered login survives the retry.
        assert_eq!(sessions[0].0.jellyfin_token, "saved-token");
        backend.verify().await;
    }

    #[test]
    fn quick_connect_preserves_the_redeeming_players_device_id() {
        let session = QuickConnectStorage::new().initiate(
            "session-device".to_string(),
            "Android TV".to_string(),
            "Jellyfin Android TV".to_string(),
            "1.0.0".to_string(),
        );

        let request = Authorization::parse(
            "MediaBrowser Client=\"Jellyfin Android TV\", Device=\"Chromecast\", DeviceId=\"androidtv-device-123\", Version=\"0.18.0\"",
        )
        .ok();

        let auth = redeeming_client(request, &session);

        assert_eq!(auth.client, "Jellyfin Android TV");
        assert_eq!(auth.device, "Chromecast");
        assert_eq!(auth.version, "0.18.0");
        assert_eq!(auth.device_id, "androidtv-device-123");
        assert!(auth.token.is_none());
    }

    #[test]
    fn quick_connect_falls_back_to_session_metadata_without_headers() {
        let session = QuickConnectStorage::new().initiate(
            "session-device".to_string(),
            "Fallback Device".to_string(),
            "Unknown App".to_string(),
            "1.0.0".to_string(),
        );

        let auth = redeeming_client(None, &session);

        assert_eq!(auth.device_id, "session-device");
        assert_eq!(auth.device, "Fallback Device");
        assert_eq!(auth.client, "Unknown App");
    }

    #[test]
    fn authorize_query_normalizes_user_uuid_on_deserialization() {
        for key in ["userId", "UserId"] {
            let uri = format!(
                "/QuickConnect/Authorize?code=123456&{key}=550E8400-E29B-41D4-A716-446655440000"
            )
            .parse()
            .unwrap();
            let Query(query) = Query::<AuthorizeQuery>::try_from_uri(&uri).unwrap();
            assert_eq!(
                query.user_id.unwrap(),
                UserId::new("550e8400e29b41d4a716446655440000")
            );
        }
    }

    async fn adapter_fixture() -> AdapterFixture {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let config = AppConfig::default();
        let authorization = UserAuthorizationService::from_config(pool.clone(), &config)
            .await
            .unwrap();
        AdapterFixture::from_media(crate::test_support::MediaFixture::with_authorization(
            pool,
            config,
            authorization,
        ))
        .await
    }

    #[tokio::test]
    async fn authorize_cannot_use_user_id_as_a_substitute_for_caller_authentication() {
        let state = adapter_fixture().await;
        let user = state
            .user_authorization
            .fixture_user("caller", &"password".into())
            .await
            .unwrap();
        let approve = async |token: Option<&str>, requested: &str| {
            let mut headers = HeaderMap::new();
            if let Some(token) = token {
                headers.insert("x-emby-token", token.parse().unwrap());
            }
            let uri = "/QuickConnect/Authorize".parse().unwrap();
            let caller = Caller::identify(&headers, &uri, &state.user_authorization)
                .await
                .unwrap();
            approving_user(caller, Some(requested.into()))
        };
        let token = Some(user.fixture_token.as_str());
        for (token, requested, expected) in [
            (None, "victim", Err(StatusCode::BAD_REQUEST)),
            (Some("unknown"), "victim", Err(StatusCode::UNAUTHORIZED)),
            (token, "victim", Err(StatusCode::FORBIDDEN)),
            (token, &user.id, Ok(user.id.clone())),
        ] {
            assert_eq!(approve(token, requested).await, expected, "{requested}");
        }
    }

    #[test]
    fn quick_connect_session_serializes_to_jellyfin_shape() {
        let session = QuickConnectStorage::new().initiate(
            "device-1".to_string(),
            "Test Device".to_string(),
            "Test App".to_string(),
            "1.2.3".to_string(),
        );

        let value = serde_json::to_value(session).unwrap();
        let obj = value.as_object().unwrap();

        assert!(obj.contains_key("Authenticated"));
        assert!(obj.contains_key("Secret"));
        assert!(obj.contains_key("Code"));
        assert!(obj.contains_key("DeviceId"));
        assert!(obj.contains_key("DeviceName"));
        assert!(obj.contains_key("AppName"));
        assert!(obj.contains_key("AppVersion"));
        assert!(obj.contains_key("DateAdded"));

        assert!(!obj.contains_key("UserId"));
        assert!(!obj.contains_key("ExpiresAt"));
    }

    #[test]
    fn quick_connect_dto_accepts_pascal_and_camel_secret() {
        let pascal: Secret = serde_json::from_str(r#"{"Secret":"abc"}"#).unwrap();
        let camel: Secret = serde_json::from_str(r#"{"secret":"xyz"}"#).unwrap();

        assert_eq!(pascal.secret, "abc");
        assert_eq!(camel.secret, "xyz");
    }

    #[test]
    fn authorize_query_accepts_pascal_and_camel_user_id() {
        let camel: AuthorizeQuery =
            serde_json::from_str(r#"{"code":"123456","userId":"user-1"}"#).unwrap();
        let pascal: AuthorizeQuery =
            serde_json::from_str(r#"{"Code":"123456","UserId":"user-2"}"#).unwrap();
        let missing: AuthorizeQuery = serde_json::from_str(r#"{"code":"123456"}"#).unwrap();

        assert_eq!(camel.code, "123456");
        assert_eq!(camel.user_id.as_deref(), Some("user-1"));
        assert_eq!(pascal.user_id.as_deref(), Some("user-2"));
        assert!(missing.user_id.is_none());
    }

    #[tokio::test]
    async fn quick_connect_authentication_preserves_existing_web_session() {
        let state = adapter_fixture().await;
        let upstream = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(AuthenticateResponse {
                    user: User {
                        name: "mappeduser".to_string(),
                        server_id: "upstream-server".to_string(),
                        id: "upstream-user-id".to_string(),
                        policy: UserPolicy {
                            is_administrator: false,
                            sync_play_access: SyncPlayUserAccessType::None,
                            extra: HashMap::new(),
                        },
                        extra: HashMap::new(),
                    },
                    session_info: SessionInfo {
                        user_id: "upstream-user-id".to_string(),
                        user_name: "mappeduser".to_string(),
                        server_id: "upstream-server".to_string(),
                        extra: HashMap::new(),
                    },
                    access_token: "tv-upstream-token".to_string(),
                    server_id: "upstream-server".to_string(),
                }),
            )
            .mount(&upstream)
            .await;

        let upstream_server_id = state
            .server_storage
            .add_server("Upstream", &upstream.uri(), 100, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let upstream_server = state
            .server_storage
            .get_server_by_id(upstream_server_id)
            .await
            .unwrap()
            .unwrap();

        let user = state
            .user_authorization
            .get_or_create_user("MyUser", &"local-pass".into())
            .await
            .unwrap();

        state
            .user_authorization
            .add_server_mapping(
                &user.id,
                &upstream_server,
                "mappeduser",
                &"mappedpass".into(),
            )
            .await
            .unwrap();

        let existing_web_auth = Authorization {
            client: "Jellyfin Web".to_string(),
            device: "Firefox".to_string(),
            device_id: "web-device-id".to_string(),
            version: "10.10.7".to_string(),
            token: None,
        };

        state
            .user_authorization
            .bind_fixture_login(
                &user.id,
                &upstream_server,
                &existing_web_auth,
                "web-upstream-token".to_string(),
                "upstream-user-id".to_string(),
                None,
            )
            .await
            .unwrap();

        let quick_connect_session = state.quick_connect.initiate(
            "androidtv-base-device-id".to_string(),
            "Chromecast".to_string(),
            "Jellyfin Android TV".to_string(),
            "0.19.7".to_string(),
        );

        assert!(state
            .quick_connect
            .approve(&quick_connect_session.code.as_str().into(), user.id.clone()));

        let mut tv_headers = HeaderMap::new();
        tv_headers.insert(
            "authorization",
            HeaderValue::from_static(
                "MediaBrowser Client=\"Jellyfin Android TV\", Device=\"Chromecast\", DeviceId=\"androidtv-base-device-id\", Version=\"0.19.7\"",
            ),
        );

        let auth_response = authenticate(
            axum::extract::State(state.services.clone()),
            tv_headers,
            Json(Secret {
                secret: quick_connect_session.secret.clone(),
            }),
        )
        .await
        .unwrap()
        .1
         .0;

        assert_ne!(auth_response.access_token, user.fixture_token);

        let all_sessions = state
            .user_authorization
            .sessions(&user.id, None)
            .await
            .unwrap();
        assert_eq!(all_sessions.len(), 2, "web and TV sessions should coexist");

        let users = &state.user_authorization;
        let known = users.resolve_credential(&user.fixture_token).await;
        let (_, web_login) = known.unwrap().unwrap();
        let web_sessions = users
            .sessions(&user.id, Some(web_login.login_id()))
            .await
            .unwrap();
        assert_eq!(
            web_sessions.len(),
            1,
            "existing web session should remain available"
        );
        assert_eq!(web_sessions[0].0.jellyfin_token, "web-upstream-token");
    }
}
