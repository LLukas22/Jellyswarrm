//! Reference and test plugin: every part of the Jellyswarrm plugin interface
//! (`wit/jellyswarrm-plugin.wit`), used through `jellyswarrm-plugin-sdk`.
use axum::{
    extract::{Query, Request},
    http::StatusCode,
    routing::get,
    Router,
};
use jellyswarrm_plugin_sdk::{export_plugin, lowercase_routes, secrets, Caller, Manifest, Plugin};
use serde::Deserialize;
use wstd::http::{Client, Request as OutgoingRequest};

/// `[plugins.hello]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Mount nothing, as an unconfigured plugin would.
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    greeting: Option<String>,
}

struct Hello;

impl Plugin for Hello {
    fn describe() -> Manifest {
        let manifest = Manifest::new("hello", "Hello");
        match jellyswarrm_plugin_sdk::settings::<Settings>() {
            Ok(Some(Settings { disabled: true, .. })) => manifest,
            Ok(_) => manifest.handle("/Hello"),
            // Misconfigured: serve nothing rather than guess.
            Err(_) => manifest,
        }
    }
}

export_plugin!(Hello);

#[wstd_axum::http_server]
fn main() -> Router {
    lowercase_routes! {
        Router::new().nest("/Hello", Router::new()
            .route("/", get(|| async { "hello from wasm" }))
            .route("/Me", get(|caller: Caller| async move { caller.user_name }))
            .route("/Settings", get(settings))
            .route("/Server", get(server))
            .route("/Counter", get(counter))
            .route("/Request", get(received))
            .route("/Fetch", get(fetch))
            .route("/Spin", get(spin)))
    }
}

async fn settings() -> Result<String, StatusCode> {
    let settings = jellyswarrm_plugin_sdk::settings::<Settings>()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .unwrap_or_default();
    Ok(settings.greeting.unwrap_or_default())
}

async fn server() -> String {
    format!(
        "{} {:?}",
        jellyswarrm_plugin_sdk::server_name(),
        jellyswarrm_plugin_sdk::url_prefix()
    )
}

/// A per-user counter, updated with a conditional write.
async fn counter(_caller: Caller) -> Result<String, (StatusCode, String)> {
    let failed = |error: secrets::Error| (StatusCode::INTERNAL_SERVER_ERROR, error.0);
    loop {
        let current = secrets::get("counter").map_err(failed)?;
        let next = current
            .as_ref()
            .and_then(|secret| secret.value.parse::<u64>().ok())
            .unwrap_or(0)
            + 1;
        let stored = match &current {
            Some(secret) => secrets::replace("counter", &secret.revision, Some(&next.to_string()))
                .map_err(failed)?,
            None => secrets::set("counter", &next.to_string())
                .map(|()| true)
                .map_err(failed)?,
        };
        if stored {
            return Ok(next.to_string());
        }
    }
}

/// What reached the plugin: credential headers and the query string.
async fn received(request: Request) -> String {
    let headers = request.headers();
    let present: Vec<&str> = [
        "authorization",
        "x-emby-authorization",
        "x-emby-token",
        "x-mediabrowser-token",
        "cookie",
    ]
    .into_iter()
    .filter(|name| headers.contains_key(*name))
    .collect();
    format!(
        "headers={} query={}",
        present.join(","),
        request.uri().query().unwrap_or_default()
    )
}

/// Never yields: only the host's epoch deadline can stop it.
async fn spin() -> &'static str {
    let mut n: u64 = 0;
    loop {
        n = std::hint::black_box(n.wrapping_add(1));
    }
}

#[derive(Deserialize)]
struct Fetch {
    url: String,
}

/// `GET /Hello/Fetch?url=…`: the status and body of an outgoing GET, or the
/// error the host returned (e.g. a refused host).
async fn fetch(Query(Fetch { url }): Query<Fetch>) -> String {
    let request = match OutgoingRequest::get(url.as_str()).body(()) {
        Ok(request) => request,
        Err(error) => return format!("bad url: {error}"),
    };
    match Client::new().send(request).await {
        Ok(mut response) => {
            let status = response.status();
            let body = response
                .body_mut()
                .str_contents()
                .await
                .unwrap_or_default()
                .to_owned();
            format!("{status} {body}")
        }
        Err(error) => format!("refused: {error}"),
    }
}
