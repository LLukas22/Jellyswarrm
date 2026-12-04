//! Serve embedded web assets and the root index, preserving exact `/web` lookup semantics.
use crate::servers::ServerStorageService;
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use percent_encoding::percent_decode_str;
use rust_embed::RustEmbed;
use std::sync::{Arc, LazyLock};
use tracing::{debug, error};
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

/// The web client's `index.html` with the loaded plugins' web injections,
/// built once when the router is. A request extension on the core routes.
#[derive(Clone)]
pub(crate) struct WebIndex(Option<Arc<[u8]>>);

impl WebIndex {
    pub(crate) fn new(plugins: &crate::plugins::wasm::WasmPlugins) -> Self {
        let injections: Vec<_> = plugins
            .iter()
            .flat_map(|plugin| plugin.manifest().web_injections.iter())
            .collect();
        if injections.is_empty() {
            return Self(None);
        }
        let Some(index) = Asset::get("index.html") else {
            return Self(None);
        };
        let html = inject(&String::from_utf8_lossy(&index.data), &injections);
        Self(Some(Arc::from(html.into_bytes())))
    }

    fn html(request: &Request) -> Vec<u8> {
        match request
            .extensions()
            .get::<Self>()
            .and_then(|index| index.0.as_ref())
        {
            Some(html) => html.to_vec(),
            None => Asset::get("index.html")
                .map(|index| index.data.into_owned())
                .unwrap_or_default(),
        }
    }
}

/// Insert each injection before the last `</head>` or `</body>`, keeping
/// their order; at the end of the page if the tag is missing.
fn inject(html: &str, injections: &[&jellyswarrm_wasm_host::WebInjection]) -> String {
    use jellyswarrm_wasm_host::WebLocation;
    let block = |location| {
        injections
            .iter()
            .filter(|injection| injection.location == location)
            .map(|injection| format!("{}\n", injection.html))
            .collect::<String>()
    };
    let mut html = html.to_owned();
    for (location, tag) in [
        (WebLocation::Head, "</head>"),
        (WebLocation::Body, "</body>"),
    ] {
        let block = block(location);
        if block.is_empty() {
            continue;
        }
        match html.to_ascii_lowercase().rfind(tag) {
            Some(at) => html.insert_str(at, &block),
            None => html.push_str(&block),
        }
    }
    html
}

pub(super) async fn index_handler(
    State(state): State<Arc<ServerStorageService>>,
    req: Request,
) -> Result<Response<Body>, StatusCode> {
    let servers = state.list_servers().await.map_err(|e| {
        error!("Failed to list servers: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    if servers.is_empty() {
        // No servers configured, redirect to UI management
        Ok(Response::builder()
            .status(StatusCode::TEMPORARY_REDIRECT)
            .header("Location", "/ui")
            .body(Body::empty())
            .map_err(|e| {
                error!("Failed to build redirect response: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?)
    } else {
        // Servers exist, return the index.html page
        let content = WebIndex::html(&req);
        if !content.is_empty() {
            Ok(Response::builder()
                .header("Content-Type", "text/html")
                .body(Body::from(content))
                .map_err(|e| {
                    error!("Failed to build index response: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                })?)
        } else {
            // Fallback if index.html is not found in assets
            error!("index.html not found in static assets");
            Err(StatusCode::NOT_FOUND)
        }
    }
}

/// Map a request path to the embedded asset key. Clients like the official WebOS
/// app load the UI from `<server>/web/index.html`, but the dist is embedded with
/// root-relative keys, so strip the `/web/` prefix (and map bare `/web` to
/// `index.html`). Unprefixed paths pass through unchanged.
fn normalize_asset_lookup_path(path: &str) -> String {
    if path == "web" || path == "web/" {
        // Bare /web (or /web/) serves the UI entry point just like /.
        return "index.html".to_string();
    }

    match path.strip_prefix("web/") {
        Some(rest) => {
            if rest.is_empty() {
                "index.html".to_string()
            } else {
                rest.to_string()
            }
        }
        None => path.to_string(),
    }
}

pub(super) fn serve(req: &Request) -> Option<Result<Response<Body>, StatusCode>> {
    // check if a resource was requested
    let path = req.uri().path();
    debug!("Using generic processing for path: {}", path);
    let path = if let Some(path) = path.strip_prefix('/') {
        path
    } else {
        path
    };
    let path = if path.is_empty() { "index.html" } else { path };
    let decoded_path = normalize_asset_lookup_path(&percent_decode_str(path).decode_utf8_lossy());
    let index = (decoded_path == "index.html")
        .then(|| WebIndex::html(req))
        .filter(|html| !html.is_empty());
    if let Some(html) = index {
        return Some(
            Response::builder()
                .header("Content-Type", "text/html")
                .body(Body::from(html))
                .map_err(|e| {
                    error!("Failed to build index response: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                }),
        );
    }
    if let Some(content) = Asset::get(&decoded_path) {
        let mime = mime_guess::from_path(&decoded_path).first_or_octet_stream();
        return Some(
            Response::builder()
                .header("Content-Type", mime.as_ref())
                .body(Body::from(content.data.into_owned()))
                .map_err(|e| {
                    error!("Failed to build static asset response: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                }),
        );
    }

    None
}

#[cfg(test)]
mod web_index_tests {
    use jellyswarrm_wasm_host::{WebInjection, WebLocation};

    #[test]
    fn injections_go_before_the_closing_tags_in_order() {
        let css = WebInjection {
            location: WebLocation::Head,
            html: "<link rel=\"stylesheet\" href=\"../A/a.css\">".into(),
        };
        let first = WebInjection {
            location: WebLocation::Body,
            html: "<script src=\"../A/a.js\"></script>".into(),
        };
        let second = WebInjection {
            location: WebLocation::Body,
            html: "<script src=\"../B/b.js\"></script>".into(),
        };
        let html = super::inject(
            "<html><HEAD><title>x</title></HEAD><body><p>x</p></BODY></html>",
            &[&first, &css, &second],
        );
        assert_eq!(
            html,
            "<html><HEAD><title>x</title><link rel=\"stylesheet\" href=\"../A/a.css\">\n</HEAD>\
             <body><p>x</p><script src=\"../A/a.js\"></script>\n\
             <script src=\"../B/b.js\"></script>\n</BODY></html>"
        );
        assert_eq!(
            super::inject("<p>", &[&first]),
            "<p><script src=\"../A/a.js\"></script>\n"
        );
    }
}

#[cfg(test)]
mod web_asset_path_tests {
    use super::normalize_asset_lookup_path;

    #[test]
    fn keeps_root_level_paths_unchanged() {
        assert_eq!(normalize_asset_lookup_path("index.html"), "index.html");
        assert_eq!(
            normalize_asset_lookup_path("main.jellyfin.bundle.js"),
            "main.jellyfin.bundle.js"
        );
        assert_eq!(
            normalize_asset_lookup_path("fonts/noto-sans-latin-400-normal.woff2"),
            "fonts/noto-sans-latin-400-normal.woff2"
        );
    }

    #[test]
    fn maps_web_root_to_index_html() {
        assert_eq!(normalize_asset_lookup_path("web"), "index.html");
        assert_eq!(normalize_asset_lookup_path("web/"), "index.html");
    }

    #[test]
    fn strips_web_prefix_for_embedded_assets() {
        assert_eq!(normalize_asset_lookup_path("web/index.html"), "index.html");
        assert_eq!(
            normalize_asset_lookup_path("web/manifest.json"),
            "manifest.json"
        );
        // Query strings never reach this function (path only), but hashed names must
        // survive the strip.
        assert_eq!(
            normalize_asset_lookup_path(
                "web/fonts/noto-sans-latin-400-normal.f5cd7b617bcb047bfaa4.woff2"
            ),
            "fonts/noto-sans-latin-400-normal.f5cd7b617bcb047bfaa4.woff2"
        );
    }

    #[test]
    fn does_not_strip_when_prefix_is_not_exactly_web_slash() {
        // "webfonts" starts with "web" but not with the "web/" directory prefix.
        assert_eq!(
            normalize_asset_lookup_path("webfonts/some-font.ttf"),
            "webfonts/some-font.ttf"
        );
        // Upstream API paths are untouched and keep falling through to proxying.
        assert_eq!(
            normalize_asset_lookup_path("Users/abc/Items"),
            "Users/abc/Items"
        );
    }
}
