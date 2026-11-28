//! Moonfin's Seerr integration (`SeerrProxyController`), originally ported
//! from the `moonfin-seerr` branch of asenmitrev/Jellyswarrm.
//!
//! A user signs in to Seerr once with their Jellyswarrm credentials (Seerr
//! must use Jellyswarrm as its Jellyfin server). The Seerr session cookie is
//! kept by Jellyswarrm, encrypted, so every Moonfin client of that user can
//! make Seerr requests through `/Moonfin/Seerr/Api/*`.
//!
//! Each request runs in a fresh instance, so the Seerr configuration is read
//! from the settings per request. Outgoing requests only reach the hosts the
//! admin allowed (by default, the host of `seerr_url`), and redirects are not
//! followed.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    body::Bytes,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::Response,
    routing::{delete, get, post},
    Json, Router,
};
use jellyswarrm_plugin_sdk::{
    log,
    secrets::{self, Revision},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use wstd::http::{Body as OutgoingBody, Client, Request as OutgoingRequest};

use crate::{error, Failure, LoginUser, User};

/// The stored value holding a user's [`Session`].
const SESSION_KEY: &str = "seerr_session";
/// Seerr gets rechecked at most this often when a client asks for status.
const SESSION_FRESHNESS_MS: i64 = 5 * 60 * 1000;
const CSRF_COOKIES: [&str; 2] = ["XSRF-TOKEN", "_csrf"];

pub(crate) fn routes() -> Router {
    let methods = get(api_proxy)
        .post(api_proxy)
        .put(api_proxy)
        .delete(api_proxy)
        .head(|| async { StatusCode::METHOD_NOT_ALLOWED });
    jellyswarrm_plugin_sdk::lowercase_routes! {
        Router::new()
            .route("/Config", get(config))
            .route("/Login", post(login))
            .route("/Status", get(status))
            .route("/Validate", get(validate))
            .route("/Logout", delete(logout))
            .nest("/Api", Router::new().route("/{*path}", methods.clone()))
    }
}

/// `[plugins.moonfin]`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    seerr_url: Option<String>,
    seerr_display_name: Option<String>,
}

/// The configured Seerr instance.
pub(crate) struct Seerr {
    /// The configured base URL; [`Seerr::url`] gives it without a trailing slash.
    url: url::Url,
    display_name: String,
    client: Client,
}

impl Seerr {
    /// The Seerr from `[plugins.moonfin]`; a logged failure when it is
    /// missing or invalid.
    pub(crate) fn configured() -> Result<Self, Failure> {
        let settings = match jellyswarrm_plugin_sdk::settings::<Settings>() {
            Ok(settings) => settings.unwrap_or_default(),
            Err(cause) => {
                log::error(&format!(
                    "invalid [plugins.moonfin] settings: {cause}; Moonfin is not mounted"
                ));
                return Err(StatusCode::SERVICE_UNAVAILABLE.into());
            }
        };
        Self::new(&settings).ok_or_else(|| StatusCode::SERVICE_UNAVAILABLE.into())
    }

    /// `None`, logged, when `seerr_url` is missing or not an http(s) base URL.
    fn new(settings: &Settings) -> Option<Self> {
        let trimmed = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let Some(configured) = trimmed(&settings.seerr_url) else {
            log::info("plugins.moonfin.seerr_url is not set; /Moonfin requests use normal routing");
            return None;
        };
        let url = match url::Url::parse(&configured) {
            Ok(url)
                if matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none() =>
            {
                url
            }
            // Don't echo the value: a URL can carry credentials.
            _ => {
                log::error(
                    "plugins.moonfin.seerr_url must be an HTTP(S) base URL without credentials, query or fragment; Moonfin is not mounted",
                );
                return None;
            }
        };
        let mut client = Client::new();
        client.set_connect_timeout(Duration::from_secs(10));
        client.set_first_byte_timeout(Duration::from_secs(30));
        Some(Self {
            url,
            display_name: trimmed(&settings.seerr_display_name)
                .unwrap_or_else(|| "Seerr".to_owned()),
            client,
        })
    }

    pub(crate) fn url(&self) -> &str {
        self.url.as_str().trim_end_matches('/')
    }

    fn api(&self, path: &str) -> url::Url {
        let mut target = self.url.clone();
        target.set_path(&format!(
            "{}/api/v1/{path}",
            self.url.path().trim_end_matches('/')
        ));
        target
    }

    fn request(&self, method: Method, url: &url::Url) -> axum::http::request::Builder {
        OutgoingRequest::builder()
            .method(method)
            .uri(url.as_str())
            .header(header::USER_AGENT, "Jellyswarrm-Moonfin")
    }

    async fn send(
        &self,
        request: axum::http::request::Builder,
        body: impl Into<OutgoingBody>,
    ) -> Result<wstd::http::Response<OutgoingBody>, String> {
        let request = request
            .body(body.into())
            .map_err(|cause| cause.to_string())?;
        self.client
            .send(request)
            .await
            .map_err(|cause| cause.to_string())
    }
}

/// A user's Seerr sign-in, stored as one encrypted record.
#[derive(Clone, Serialize, Deserialize)]
struct Session {
    /// The Seerr the cookie belongs to; it is never sent anywhere else.
    seerr_url: String,
    cookie_name: String,
    cookie_value: String,
    seerr_user_id: i64,
    display_name: Option<String>,
    avatar: Option<String>,
    permissions: i64,
    /// Unix milliseconds.
    created_at: i64,
    last_validated: i64,
}

impl Session {
    fn cookie(&self) -> String {
        format!("{}={}", self.cookie_name, self.cookie_value)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeerrUser {
    id: i64,
    display_name: Option<String>,
    avatar: Option<String>,
    permissions: Option<i64>,
}

impl SeerrUser {
    async fn from_response(response: &mut wstd::http::Response<OutgoingBody>) -> Option<Self> {
        response
            .body_mut()
            .json::<Self>()
            .await
            .ok()
            .filter(|user| user.id > 0)
    }
}

/// A session and the revision it was read at, for conditional updates.
struct Stored {
    revision: Revision,
    session: Session,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Jellyswarrm has already logged the cause.
fn storage_error(_: secrets::Error) -> Failure {
    StatusCode::INTERNAL_SERVER_ERROR.into()
}

fn encode(session: &Session) -> String {
    serde_json::to_string(session).expect("a session always serializes")
}

impl Seerr {
    fn decode_session(&self, value: &str) -> Option<Session> {
        let session: Session = serde_json::from_str(value).ok()?;
        (session.seerr_url == self.url()).then_some(session)
    }

    fn load(&self) -> Result<Option<Stored>, Failure> {
        let Some(secret) = secrets::get(SESSION_KEY).map_err(storage_error)? else {
            return Ok(None);
        };
        Ok(self.decode_session(&secret.value).map(|session| Stored {
            revision: secret.revision,
            session,
        }))
    }

    /// Replace (`Some`) or remove (`None`) `stored`, unless another request
    /// changed it since it was read. Returns whether it applied.
    fn update(&self, stored: &Stored, next: Option<&Session>) -> Result<bool, Failure> {
        let next = next.map(encode);
        secrets::replace(SESSION_KEY, &stored.revision, next.as_deref()).map_err(storage_error)
    }

    /// The stored session, confirmed with Seerr when it was last validated
    /// more than `max_age_ms` ago (always when `None`). A dead session is
    /// removed. If a login or logout happened meanwhile, that result wins.
    async fn current(&self, max_age_ms: Option<i64>) -> Result<Option<Session>, Failure> {
        let Some(stored) = self.load()? else {
            return Ok(None);
        };
        let now = now_ms();
        if max_age_ms.is_some_and(|max_age| now - stored.session.last_validated < max_age) {
            return Ok(Some(stored.session));
        }
        let next = match self.check(&stored.session).await {
            SessionCheck::Alive(me) => {
                let mut session = stored.session.clone();
                session.seerr_user_id = me.id;
                session.display_name = me.display_name.or(session.display_name);
                session.avatar = me.avatar.or(session.avatar);
                session.permissions = me.permissions.unwrap_or(session.permissions);
                session.last_validated = now;
                Some(session)
            }
            SessionCheck::Dead => None,
            // Seerr being unreachable says nothing about the session itself.
            SessionCheck::Unknown if max_age_ms.is_some() => return Ok(Some(stored.session)),
            SessionCheck::Unknown => return Err(StatusCode::BAD_GATEWAY.into()),
        };
        if self.update(&stored, next.as_ref())? {
            Ok(next)
        } else {
            Ok(self.load()?.map(|stored| stored.session))
        }
    }

    async fn check(&self, session: &Session) -> SessionCheck {
        let request = self
            .request(Method::GET, &self.api("auth/me"))
            .header(header::COOKIE, session.cookie());
        match self.send(request, ()).await {
            Ok(mut response) if response.status().is_success() => {
                SeerrUser::from_response(&mut response)
                    .await
                    .map_or(SessionCheck::Unknown, SessionCheck::Alive)
            }
            Ok(response)
                if matches!(
                    response.status(),
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) =>
            {
                SessionCheck::Dead
            }
            _ => SessionCheck::Unknown,
        }
    }

    /// Seerr's optional CSRF protection: the token pair comes from cookies set
    /// on any API response and must be echoed back as cookies plus a header.
    async fn csrf(&self) -> CsrfTokens {
        // auth/me answers 403 without a session but still issues the cookies.
        let Ok(response) = self
            .send(self.request(Method::GET, &self.api("auth/me")), ())
            .await
        else {
            return CsrfTokens::default();
        };
        let cookies: Vec<(String, String)> = set_cookies(response.headers())
            .into_iter()
            .filter(|(name, _)| CSRF_COOKIES.contains(&name.as_str()))
            .collect();
        let token = cookies
            .iter()
            .find(|(name, _)| name == "XSRF-TOKEN")
            .map(|(_, value)| {
                percent_encoding::percent_decode_str(value)
                    .decode_utf8_lossy()
                    .into_owned()
            });
        CsrfTokens { cookies, token }
    }
}

enum SessionCheck {
    Alive(SeerrUser),
    Dead,
    Unknown,
}

#[derive(Default)]
struct CsrfTokens {
    cookies: Vec<(String, String)>,
    token: Option<String>,
}

impl CsrfTokens {
    fn apply(
        &self,
        mut builder: axum::http::request::Builder,
        session: Option<&Session>,
    ) -> axum::http::request::Builder {
        if let Some(token) = &self.token {
            builder = builder
                .header("X-XSRF-TOKEN", token)
                .header("X-CSRF-Token", token);
        }
        let cookie = self
            .cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .chain(session.map(Session::cookie))
            .collect::<Vec<_>>()
            .join("; ");
        if !cookie.is_empty() {
            builder = builder.header(header::COOKIE, cookie);
        }
        builder
    }
}

/// `(name, value)` pairs from `Set-Cookie`, values kept verbatim.
fn set_cookies(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| {
            let (name, value) = value.split(';').next()?.trim().split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| (name.to_owned(), value.trim().to_owned()))
        })
        .collect()
}

/// Stock Seerr names its session cookie `connect.sid`; rebranded builds may
/// rename it, so fall back to the first cookie that is not a CSRF cookie.
fn session_cookie(headers: &HeaderMap) -> Option<(String, String)> {
    let cookies: Vec<_> = set_cookies(headers)
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .collect();
    cookies
        .iter()
        .find(|(name, _)| name == "connect.sid")
        .or_else(|| {
            cookies
                .iter()
                .find(|(name, _)| !CSRF_COOKIES.contains(&name.as_str()))
        })
        .cloned()
}

/// `MoonfinController.GetSeerrConfig`.
async fn config(_user: User) -> Result<Json<Value>, Failure> {
    let seerr = Seerr::configured()?;
    Ok(Json(json!({
        "enabled": true,
        "url": seerr.url(),
        "displayName": seerr.display_name,
        "variant": "seerr",
        "userEnabled": true,
    })))
}

#[derive(Deserialize)]
struct LoginRequest {
    #[serde(alias = "Username")]
    username: Option<String>,
    #[serde(alias = "Password")]
    password: Option<String>,
    #[serde(alias = "AuthType", rename = "authType")]
    auth_type: Option<String>,
}

/// `SeerrProxyController.Login`. A failed login keeps any earlier session.
async fn login(
    LoginUser(caller): LoginUser,
    Json(request): Json<LoginRequest>,
) -> Result<Json<Value>, Failure> {
    let seerr = Seerr::configured()?;
    let unauthorized = |message: String| {
        error(
            StatusCode::UNAUTHORIZED,
            json!({ "error": message, "success": false }),
        )
    };
    let auth_type = request.auth_type.as_deref().unwrap_or("jellyfin");
    if auth_type.eq_ignore_ascii_case("quickconnect") {
        return Err(error(
            StatusCode::UNAUTHORIZED,
            json!({
                "error": "Quick Connect sign in to Seerr is not supported by Jellyswarrm. Sign in with your password.",
                "errorCode": "sso_unsupported",
                "success": false,
            }),
        ));
    }
    let Some(username) = request.username.filter(|name| !name.trim().is_empty()) else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Username is required" }),
        ));
    };
    let password = request.password.unwrap_or_default();
    let (endpoint, payload) = if auth_type.eq_ignore_ascii_case("local") {
        (
            "auth/local",
            json!({ "email": username, "password": password }),
        )
    } else {
        (
            "auth/jellyfin",
            json!({ "username": username, "password": password }),
        )
    };

    let csrf = seerr.csrf().await;
    let builder = seerr
        .request(Method::POST, &seerr.api(endpoint))
        .header(header::ORIGIN, seerr.url.origin().ascii_serialization())
        .header(header::REFERER, format!("{}/", seerr.url()))
        .header(header::CONTENT_TYPE, "application/json");
    let mut response = match seerr
        .send(csrf.apply(builder, None), payload.to_string())
        .await
    {
        Ok(response) => response,
        Err(cause) => {
            log::warn(&format!("cannot reach Seerr: {cause}"));
            return Err(unauthorized(format!("Cannot reach Seerr: {cause}")));
        }
    };
    let status = response.status();
    if status.is_redirection() {
        return Err(unauthorized(
            "Seerr redirected the login request. Verify the Seerr URL in Jellyswarrm matches its public address (https and any sub-path).".into(),
        ));
    }
    if !status.is_success() {
        log::warn(&format!("Seerr login failed for {username}: {status}"));
        return Err(unauthorized(if status == StatusCode::FORBIDDEN {
            "Access denied. Make sure you have a Seerr account.".into()
        } else {
            format!("Authentication failed: {status}")
        }));
    }
    let Some((cookie_name, cookie_value)) = session_cookie(response.headers()) else {
        return Err(unauthorized("No session cookie received from Seerr".into()));
    };
    let user = SeerrUser::from_response(&mut response)
        .await
        .ok_or_else(|| {
            error(
                StatusCode::BAD_GATEWAY,
                json!({ "error": "Invalid user in Seerr login response", "success": false }),
            )
        })?;
    let now = now_ms();
    let session = Session {
        seerr_url: seerr.url().to_owned(),
        cookie_name,
        cookie_value,
        seerr_user_id: user.id,
        display_name: user.display_name.or(Some(username)),
        avatar: user.avatar,
        permissions: user.permissions.unwrap_or_default(),
        created_at: now,
        last_validated: now,
    };
    secrets::set(SESSION_KEY, &encode(&session)).map_err(storage_error)?;
    log::info(&format!(
        "Seerr session created for {} (Seerr user {})",
        caller.user_name, session.seerr_user_id
    ));
    Ok(Json(json!({
        "success": true,
        "seerrUserId": session.seerr_user_id,
        "jellyseerrUserId": session.seerr_user_id,
        "displayName": session.display_name,
        "avatar": session.avatar,
        "permissions": session.permissions,
    })))
}

/// `SeerrProxyController.Status`.
async fn status(_user: LoginUser) -> Result<Json<Value>, Failure> {
    let seerr = Seerr::configured()?;
    let session = seerr.current(Some(SESSION_FRESHNESS_MS)).await?;
    Ok(Json(json!({
        "enabled": true,
        "authenticated": session.is_some(),
        "url": seerr.url(),
        "seerrUserId": session.as_ref().map(|s| s.seerr_user_id),
        "jellyseerrUserId": session.as_ref().map(|s| s.seerr_user_id),
        "displayName": session.as_ref().and_then(|s| s.display_name.clone()),
        "avatar": session.as_ref().and_then(|s| s.avatar.clone()),
        "permissions": session.as_ref().map_or(0, |s| s.permissions),
        "sessionCreated": session.as_ref().map(|s| s.created_at),
        "lastValidated": session.as_ref().map(|s| s.last_validated),
    })))
}

/// `SeerrProxyController.Validate`: always asks Seerr.
async fn validate(_user: LoginUser) -> Result<Json<Value>, Failure> {
    let seerr = Seerr::configured()?;
    let session = seerr.current(None).await?;
    Ok(Json(json!({
        "valid": session.is_some(),
        "lastValidated": session.map(|s| s.last_validated),
    })))
}

/// `SeerrProxyController.Logout`. The session is removed first, so a slow
/// Seerr can't leave the user signed in.
async fn logout(_user: LoginUser) -> Result<Json<Value>, Failure> {
    let seerr = Seerr::configured()?;
    let removed = secrets::take(SESSION_KEY).map_err(storage_error)?;
    if let Some(session) = removed.and_then(|secret| seerr.decode_session(&secret.value)) {
        let csrf = seerr.csrf().await;
        let builder = seerr.request(Method::POST, &seerr.api("auth/logout"));
        if let Err(cause) = seerr.send(csrf.apply(builder, Some(&session)), ()).await {
            log::warn(&format!("Seerr logout request failed: {cause}"));
        }
    }
    Ok(Json(
        json!({ "success": true, "message": "Logged out from Seerr" }),
    ))
}

/// `SeerrProxyController.Proxy*`: `/Api/{path}` → Seerr `/api/v1/{path}`
/// with the user's session.
async fn api_proxy(
    _user: LoginUser,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Failure> {
    let seerr = Seerr::configured()?;
    let Some(stored) = seerr.load()? else {
        return Err(error(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated with Seerr", "code": "NO_SESSION" }),
        ));
    };

    // Nesting strips the mount point while preserving the encoded resource path.
    let mut target = seerr.api(uri.path().trim_start_matches('/'));
    if !target.path().starts_with(seerr.api("").path()) {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    if let Some(query) = uri.query() {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            // Jellyswarrm's own credential is for Jellyswarrm, not Seerr.
            if !key.eq_ignore_ascii_case("api_key") && !key.eq_ignore_ascii_case("apikey") {
                target.query_pairs_mut().append_pair(&key, &value);
            }
        }
    }
    let csrf = if method == Method::GET {
        CsrfTokens::default()
    } else {
        seerr.csrf().await
    };
    let mut builder = seerr.request(method, &target);
    if !body.is_empty() {
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("application/json"));
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    if let Some(accept) = headers.get(header::ACCEPT) {
        builder = builder.header(header::ACCEPT, accept.clone());
    }
    let mut response = match seerr
        .send(csrf.apply(builder, Some(&stored.session)), body)
        .await
    {
        Ok(response) => response,
        Err(cause) => {
            log::warn(&format!("failed to proxy a Seerr request: {cause}"));
            return Err(error(
                StatusCode::BAD_GATEWAY,
                json!({ "error": format!("Cannot reach Seerr: {cause}") }),
            ));
        }
    };

    let status = response.status();
    // Seerr answers 403 both for permission denials and for sessions it no
    // longer knows; only drop the session once Seerr confirms it is dead.
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        && matches!(seerr.check(&stored.session).await, SessionCheck::Dead)
    {
        seerr.update(&stored, None)?;
        return Err(error(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Seerr session expired", "code": "SESSION_EXPIRED" }),
        ));
    }
    if status.is_success() {
        if let Some((name, value)) = session_cookie(response.headers()) {
            if name == stored.session.cookie_name && value != stored.session.cookie_value {
                let rotated = Session {
                    cookie_value: value,
                    ..stored.session.clone()
                };
                // Best effort: the request itself succeeded either way.
                let _ = seerr.update(&stored, Some(&rotated));
            }
        }
    }

    let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = response
        .body_mut()
        .bytes_contents()
        .await
        .map_err(|cause| {
            log::warn(&format!("failed to read a Seerr response: {cause}"));
            Failure::from(StatusCode::BAD_GATEWAY)
        })?;
    let mut proxied = Response::new(axum::body::Body::from(bytes));
    *proxied.status_mut() = status;
    if let Some(content_type) = content_type {
        proxied
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    Ok(proxied)
}
