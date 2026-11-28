//! The Moonfin companion plugin API (`/Moonfin/*`), served by Jellyswarrm.
//!
//! Moonfin clients look for the plugin with `GET /Moonfin/Ping` and only enable
//! features it advertises. Its data is per user, so forwarding to one backend
//! would be wrong; Jellyswarrm answers itself. Contract:
//! <https://github.com/Moonfin-Client/Plugin> (`Jellyfin/backend/Api`).
//!
//! Served: Ping, Discovery, and the Seerr integration (`/Moonfin/Seerr/*` and
//! its legacy `/Moonfin/Jellyseerr/*` alias), which needs Seerr to use
//! Jellyswarrm as its Jellyfin server. Moonfin serves nothing unless
//! `[plugins.moonfin] seerr_url` is set; every `/Moonfin/*` request then takes
//! normal routing. Paths not listed here always take normal routing.
use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use jellyswarrm_plugin_sdk::{export_plugin, lowercase_routes, Caller, Manifest, Plugin};
use serde_json::{json, Value};

mod seerr;

use seerr::Seerr;

struct Moonfin;

impl Plugin for Moonfin {
    fn describe() -> Manifest {
        let manifest = Manifest::new("moonfin", "Moonfin");
        match Seerr::configured() {
            // Only what Moonfin serves: other /Moonfin paths (Settings,
            // MediaBar, …) keep normal routing.
            Ok(_) => manifest
                .handle("/Moonfin/Ping")
                .handle("/Moonfin/Discovery")
                .handle("/Moonfin/Seerr")
                .handle("/Moonfin/Jellyseerr"),
            // Not configured or misconfigured: serve nothing.
            Err(_) => manifest,
        }
    }
}

export_plugin!(Moonfin);

#[wstd_axum::http_server]
fn main() -> Router {
    lowercase_routes! {
        Router::new().nest("/Moonfin", Router::new()
            .route("/Ping", get(ping))
            .route("/Discovery", get(discovery))
            .route("/Discovery/discover", get(discovery))
            .nest("/Seerr", seerr::routes())
            .nest("/Jellyseerr", seerr::routes()))
    }
}

/// The signed-in caller. Moonfin only shows a reason for a failed request when
/// the body carries `error`, so this rejects with one.
struct User(Caller);

impl<S: Send + Sync> FromRequestParts<S> for User {
    type Rejection = Failure;

    async fn from_request_parts(_parts: &mut Parts, _state: &S) -> Result<Self, Failure> {
        jellyswarrm_plugin_sdk::caller().map(Self).ok_or_else(|| {
            error(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "User not authenticated", "success": false }),
            )
        })
    }
}

/// Routes that act on a user's stored Seerr session require their Jellyswarrm
/// login, not a read-only API key.
struct LoginUser(Caller);

impl<S: Send + Sync> FromRequestParts<S> for LoginUser {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Failure> {
        let User(caller) = User::from_request_parts(parts, state).await?;
        if caller.is_login() {
            Ok(Self(caller))
        } else {
            Err(error(
                StatusCode::FORBIDDEN,
                json!({ "error": "A user login is required", "success": false }),
            ))
        }
    }
}

/// A failed request: a status and, for Moonfin to show, an optional JSON body.
struct Failure {
    status: StatusCode,
    body: Option<Value>,
}

impl From<StatusCode> for Failure {
    fn from(status: StatusCode) -> Self {
        Self { status, body: None }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self.body {
            Some(body) => (self.status, Json(body)).into_response(),
            None => self.status.into_response(),
        }
    }
}

fn error(status: StatusCode, body: Value) -> Failure {
    Failure {
        status,
        body: Some(body),
    }
}

/// `MoonfinController.Ping`.
async fn ping(_user: User) -> Result<Json<Value>, Failure> {
    let seerr = Seerr::configured()?;
    // `settingsSyncEnabled` is deliberately absent: clients treat an explicit
    // `false` as "plugin unavailable" and switch every Moonfin feature off.
    Ok(Json(json!({
        "installed": true,
        "version": env!("CARGO_PKG_VERSION"),
        "serverName": jellyswarrm_plugin_sdk::server_name(),
        "seerrEnabled": true,
        "seerrUrl": seerr.url(),
        "mdblistAvailable": false,
        "tmdbAvailable": false,
        "messagesSupported": false,
        "recommendationsSupported": false,
    })))
}

/// `MoonfinDiscoveryController`: the address this server was reached at, for
/// Moonfin Web. Anonymous, like the Jellyfin plugin.
async fn discovery(headers: HeaderMap, uri: Uri) -> impl IntoResponse {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let scheme = header("x-forwarded-proto").unwrap_or("http");
    let authority = header("x-forwarded-host")
        .or_else(|| header(header::HOST.as_str()))
        .or_else(|| uri.authority().map(|authority| authority.as_str()));
    let prefix = jellyswarrm_plugin_sdk::url_prefix()
        .map(|prefix| format!("/{prefix}"))
        .unwrap_or_default();
    let address = authority.map(|authority| format!("{scheme}://{authority}{prefix}"));
    (
        [
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
            (header::PRAGMA, "no-cache"),
            (header::EXPIRES, "0"),
        ],
        Json(json!([{
            "id": "jellyfin-local",
            "name": jellyswarrm_plugin_sdk::server_name(),
            "address": address,
            "type": "Jellyfin",
        }])),
    )
}
