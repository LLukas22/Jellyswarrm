//! What the proxy says about itself: server info, branding, health, and the
//! embedded web client.
use std::{sync::LazyLock, time::Duration};

use axum::{
    extract::State,
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Json, Router,
};
use hyper::{
    header::{HeaderValue, CONTENT_TYPE},
    StatusCode,
};
use percent_encoding::percent_decode_str;
use rust_embed::RustEmbed;
use sqlx::SqlitePool;
use tracing::error;

use crate::{
    error::ApplicationError,
    handlers::accounts::{is_seerr_client, unauthenticated},
    protocol::{
        caller::JellyfinAuthorization,
        models::{BrandingConfig, PublicServerInfo, ServerInfo},
    },
    request::ClientRequest,
    servers::{Server, ServerStorageService},
    services::Services,
    upstream::execute_json_request,
};

/// Clients check the version of the server they talk to, so report the one of
/// the embedded web client.
fn server_version() -> String {
    let ui = JELLYFIN_UI_VERSION.as_ref();
    reported_server_version(ui.map_or("", |ui| &ui.version))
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

pub(crate) async fn public_server_info(State(state): State<Services>) -> Json<PublicServerInfo> {
    let cfg = state.config.read().await;
    Json(PublicServerInfo {
        id: cfg.server_id,
        server_name: cfg.server_name,
        local_address: cfg.public_address,
        version: server_version(),
        product_name: "Jellyfin Server".to_string(),
        operating_system: std::env::consts::OS.to_string(),
        startup_wizard_completed: true,
    })
}

pub(crate) async fn server_info(
    State(state): State<Services>,
    input: ClientRequest,
) -> Result<Json<ServerInfo>, ApplicationError> {
    let target = input.resolve_target(&state).await?;
    input.context.user().ok_or_else(unauthenticated)?;
    // Match the legacy original authorization: only the Authorization variant
    // enabled this response, not X-Emby-Authorization after remapping.
    let is_seerr = matches!(
        input.context.authorization(),
        Some(JellyfinAuthorization::Authorization(authorization))
            if is_seerr_client(authorization)
    );
    if !is_seerr {
        let request = input.build_for(&state, &target).await?;
        let mut server_info: ServerInfo = execute_json_request(&state.reqwest_client, request)
            .await
            .inspect_err(|error| error!("Failed to get upstream server info: {error}"))?;
        let cfg = state.config.read().await;
        server_info.id = cfg.server_id;
        server_info.server_name = cfg.server_name;
        server_info.local_address = cfg.public_address;
        server_info.version = Some(server_version());
        return Ok(Json(server_info));
    }

    let cfg = state.config.read().await;
    let os = std::env::consts::OS.to_string();
    Ok(Json(ServerInfo {
        operating_system_display_name: Some(os.clone()),
        operating_system: Some(os),
        system_architecture: Some(std::env::consts::ARCH.to_string()),
        has_pending_restart: Some(false),
        is_shutting_down: Some(false),
        supports_library_monitor: Some(false),
        can_self_restart: Some(false),
        can_launch_web_browser: Some(false),
        has_update_available: Some(false),
        startup_wizard_completed: Some(true),
        local_address: cfg.public_address,
        server_name: cfg.server_name,
        id: cfg.server_id,
        version: Some(server_version()),
        ..Default::default()
    }))
}

pub(crate) async fn handle_branding(
    State(state): State<Services>,
) -> Result<Json<BrandingConfig>, ApplicationError> {
    let storage = &state.server_storage;
    let servers = storage.list_servers().await?;
    let links = servers.iter().map(|Server { url, name, .. }| {
        format!("<a href=\"{url}\" target=\"_blank\" rel=\"noopener noreferrer\">{name}</a>")
    });
    let links = links.collect::<Vec<_>>().join(", ");
    let names = if servers.is_empty() {
        "No servers configured."
    } else {
        &links
    };
    Ok(Json(BrandingConfig {
        login_disclaimer: format!("Jellyswarrm proxying to the following servers: {names}"),
        custom_css: custom_css(storage, &servers).await.unwrap_or_default(),
        splashscreen_enabled: false,
    }))
}

/// The custom CSS of the first healthy server that answers.
async fn custom_css(storage: &ServerStorageService, servers: &[Server]) -> Option<String> {
    for server in servers {
        if !storage.is_online(server.id).await {
            continue;
        }
        let Ok(client) = storage.public_client(server) else {
            continue;
        };
        if let Ok(branding) = client.get_branding_configuration().await {
            return branding.custom_css;
        }
    }
    None
}

#[derive(RustEmbed)]
#[folder = "static/"]
pub(crate) struct Asset;

/// Version metadata belonging to the embedded Jellyfin web assets.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct JellyfinUiVersion {
    pub(crate) version: String,
    pub(crate) commit: String,
}
impl Default for JellyfinUiVersion {
    fn default() -> Self {
        Self {
            version: "unknown".into(),
            commit: "unknown".into(),
        }
    }
}
fn embedded_version() -> Option<JellyfinUiVersion> {
    let Some(file) = Asset::get("ui-version.env") else {
        tracing::error!("Failed to load Jellyfin UI version info from embedded resources");
        return None;
    };
    let content = String::from_utf8_lossy(&file.data);
    let mut result = JellyfinUiVersion::default();
    for line in content.lines() {
        if let Some(version) = line.strip_prefix("UI_VERSION=") {
            result.version = version.into();
        } else if let Some(commit) = line.strip_prefix("UI_COMMIT=") {
            result.commit = commit.into();
        }
    }
    Some(result)
}
pub(crate) static JELLYFIN_UI_VERSION: LazyLock<Option<JellyfinUiVersion>> =
    LazyLock::new(embedded_version);

pub(crate) async fn index_handler(
    State(state): State<Services>,
) -> Result<Response, ApplicationError> {
    // Without servers there is nothing to browse: show the management UI.
    if state.server_storage.list_servers().await?.is_empty() {
        return Ok(Redirect::temporary("/ui").into_response());
    }
    Ok(asset("/").unwrap_or_else(|| StatusCode::NOT_FOUND.into_response()))
}

/// An embedded file of the web client. Clients like the official WebOS app load
/// `<server>/web/index.html`, but the files are embedded without `web/`.
pub(crate) fn asset(path: &str) -> Option<Response> {
    let path = percent_decode_str(path.strip_prefix('/').unwrap_or(path)).decode_utf8_lossy();
    let key = asset_key(&path);
    let file = Asset::get(key)?;
    let mime = mime_guess::from_path(key).first_or_octet_stream();
    let mime = HeaderValue::from_str(mime.as_ref()).ok()?;
    Some(([(CONTENT_TYPE, mime)], file.data).into_response())
}

fn asset_key(path: &str) -> &str {
    match path.strip_prefix("web/").unwrap_or(path) {
        "" | "web" => "index.html",
        key => key,
    }
}

/// Monitoring stays outside the URL prefix and needs no authentication.
pub(crate) fn health_routes(pool: SqlitePool) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .with_state(pool)
}

async fn health() -> &'static str {
    "healthy"
}

async fn ready(State(pool): State<SqlitePool>) -> (StatusCode, &'static str) {
    // Serving starts only after initialization and migrations complete. Check that
    // the shared database remains usable, bounding both pool acquisition and SQL.
    match tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("SELECT 1").execute(&pool),
    )
    .await
    {
        Ok(Ok(_)) => (StatusCode::OK, "ready"),
        Ok(Err(error)) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "Readiness database check failed"
            );
            (StatusCode::SERVICE_UNAVAILABLE, "not ready")
        }
        Err(_) => {
            tracing::warn!("Readiness database check timed out");
            (StatusCode::SERVICE_UNAVAILABLE, "not ready")
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use serde_json::json;
    use sqlx::{sqlite::SqlitePoolOptions, SqlitePool};
    use tower::ServiceExt;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use crate::{config::MediaStreamingMode, persistence::MIGRATOR};

    use super::{asset_key, *};

    #[test]
    fn keeps_root_level_paths_unchanged() {
        assert_eq!(asset_key("index.html"), "index.html");
        assert_eq!(
            asset_key("main.jellyfin.bundle.js"),
            "main.jellyfin.bundle.js"
        );
        assert_eq!(
            asset_key("fonts/noto-sans-latin-400-normal.woff2"),
            "fonts/noto-sans-latin-400-normal.woff2"
        );
    }

    #[test]
    fn maps_web_root_to_index_html() {
        assert_eq!(asset_key("web"), "index.html");
        assert_eq!(asset_key("web/"), "index.html");
    }

    #[test]
    fn strips_web_prefix_for_embedded_assets() {
        assert_eq!(asset_key("web/index.html"), "index.html");
        assert_eq!(asset_key("web/manifest.json"), "manifest.json");
        // Query strings never reach this function (path only), but hashed names must
        // survive the strip.
        assert_eq!(
            asset_key("web/fonts/noto-sans-latin-400-normal.f5cd7b617bcb047bfaa4.woff2"),
            "fonts/noto-sans-latin-400-normal.f5cd7b617bcb047bfaa4.woff2"
        );
    }

    #[test]
    fn does_not_strip_when_prefix_is_not_exactly_web_slash() {
        // "webfonts" starts with "web" but not with the "web/" directory prefix.
        assert_eq!(
            asset_key("webfonts/some-font.ttf"),
            "webfonts/some-font.ttf"
        );
        // Upstream API paths are untouched and keep falling through to proxying.
        assert_eq!(asset_key("Users/abc/Items"), "Users/abc/Items");
    }

    async fn check(app: Router, path: &str, status: StatusCode, body: &str) {
        let response = app
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), body.as_bytes());
    }

    #[tokio::test]
    async fn probes_succeed_without_authentication_or_configured_servers() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let app = health_routes(pool);
        check(app.clone(), "/health", StatusCode::OK, "healthy").await;
        check(app, "/ready", StatusCode::OK, "ready").await;
    }

    #[tokio::test]
    async fn database_failure_affects_readiness_but_not_liveness() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        pool.close().await;
        let app = health_routes(pool);
        check(app.clone(), "/health", StatusCode::OK, "healthy").await;
        check(app, "/ready", StatusCode::SERVICE_UNAVAILABLE, "not ready").await;
    }

    #[tokio::test]
    async fn readiness_times_out_when_pool_is_exhausted() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let _connection = pool.acquire().await.unwrap();
        tokio::time::pause();
        check(
            health_routes(pool),
            "/ready",
            StatusCode::SERVICE_UNAVAILABLE,
            "not ready",
        )
        .await;
    }

    #[tokio::test]
    async fn probes_stay_at_root_with_a_prefixed_application() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let app = Router::new()
            .nest(
                "/jellyswarrm",
                Router::new().route("/", get(|| async { "app" })),
            )
            .fallback(|| async { axum::response::Redirect::temporary("/jellyswarrm") })
            .merge(health_routes(pool));
        check(app.clone(), "/health", StatusCode::OK, "healthy").await;
        check(app, "/ready", StatusCode::OK, "ready").await;
    }

    #[test]
    fn reported_version_keeps_ui_compatible_fallback() {
        assert_eq!(reported_server_version(""), "12.0.0");
        assert_eq!(reported_server_version(" UNKNOWN "), "12.0.0");
        assert_eq!(reported_server_version(" 10.11.2 "), "10.11.2");
    }

    async fn test_storage() -> ServerStorageService {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        ServerStorageService::new(pool)
    }

    async fn mount_upstream(server: &MockServer, branding_response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path("/System/Info/Public"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ServerName": "Upstream"
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/Branding/Configuration"))
            .respond_with(branding_response)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn fetch_custom_css_uses_highest_priority_healthy_server() {
        let high_priority = MockServer::start().await;
        mount_upstream(
            &high_priority,
            ResponseTemplate::new(200).set_body_json(json!({
                "CustomCss": "body { color: high-priority; }"
            })),
        )
        .await;
        let low_priority = MockServer::start().await;
        mount_upstream(
            &low_priority,
            ResponseTemplate::new(200).set_body_json(json!({
                "CustomCss": "body { color: low-priority; }"
            })),
        )
        .await;

        let storage = test_storage().await;
        storage
            .add_server(
                "Low priority",
                &low_priority.uri(),
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        storage
            .add_server(
                "High priority",
                &high_priority.uri(),
                200,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        storage.check_servers_health().await;

        let servers = storage.list_servers().await.unwrap();
        let custom_css = custom_css(&storage, &servers).await.unwrap_or_default();

        assert_eq!(custom_css, "body { color: high-priority; }");
    }

    #[tokio::test]
    async fn fetch_custom_css_falls_back_when_higher_priority_branding_fails() {
        let high_priority = MockServer::start().await;
        mount_upstream(&high_priority, ResponseTemplate::new(500)).await;
        let low_priority = MockServer::start().await;
        mount_upstream(
            &low_priority,
            ResponseTemplate::new(200).set_body_json(json!({
                "CustomCss": "body { color: fallback; }"
            })),
        )
        .await;

        let storage = test_storage().await;
        storage
            .add_server(
                "Low priority",
                &low_priority.uri(),
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        storage
            .add_server(
                "High priority",
                &high_priority.uri(),
                200,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        storage.check_servers_health().await;

        let servers = storage.list_servers().await.unwrap();
        let custom_css = custom_css(&storage, &servers).await.unwrap_or_default();

        assert_eq!(custom_css, "body { color: fallback; }");
    }
}
