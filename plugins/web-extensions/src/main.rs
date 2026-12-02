//! Web client extensions from a backend's Jellyfin plugins, in Jellyswarrm's
//! own web client (#244).
//!
//! Jellyfin plugins such as Media Bar Enhanced, JavaScript Injector and
//! Jellyfin Enhanced add `<script>`, `<link>` and `<style>` elements to the
//! web client a backend serves. Jellyswarrm serves its own web client, so at
//! startup this plugin reads `index.html` from `source_url`, adds the same
//! elements to Jellyswarrm's, and forwards the API roots they load from
//! (`/MediaBarEnhanced/…`), including requests without a token such as a
//! browser loading a script.
//!
//! Plugins that patch jellyfin-web's bundled code (Home Screen Sections,
//! Plugin Pages, Custom Tabs) can't be carried over: those patches only fit
//! the backend's exact web client build.
use std::time::Duration;

use jellyswarrm_plugin_sdk::{
    export_plugin, log, settings, Behavior, Manifest, Method, Plugin, ProxiedRoute, WebLocation,
};
use serde::Deserialize;
use wstd::http::{Body, Client, Request};

mod extract;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The backend whose web client extensions to show, as reachable from
    /// Jellyswarrm. Should be the highest-priority server, where requests
    /// without item IDs go.
    source_url: String,
    /// Plugin roots to leave out, e.g. `["JavaScriptInjector"]`.
    #[serde(default)]
    ignore: Vec<String>,
}

struct WebExtensions;

impl Plugin for WebExtensions {
    fn describe() -> Manifest {
        let manifest = Manifest::new("web-extensions", "Web client extensions");
        let settings = match settings::<Settings>() {
            Ok(Some(settings)) => settings,
            Ok(None) => {
                log::info("Not configured: set [plugins.web-extensions] source_url");
                return manifest;
            }
            Err(cause) => {
                log::error(&format!("Invalid [plugins.web-extensions]: {cause}"));
                return manifest;
            }
        };
        let source = match url::Url::parse(settings.source_url.trim()) {
            Ok(url)
                if matches!(url.scheme(), "http" | "https")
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
                    "plugins.web-extensions.source_url must be an HTTP(S) base URL without credentials, query or fragment",
                );
                return manifest;
            }
        };
        let page = match wstd::runtime::block_on(index_html(&source)) {
            Ok(page) => page,
            Err(cause) => {
                log::error(&format!(
                    "Could not read the source server's web client, so nothing is added: {cause}. Restart Jellyswarrm to try again."
                ));
                return manifest;
            }
        };
        with_injections(manifest, &page, source.path(), &settings.ignore)
    }
}

export_plugin!(WebExtensions);

/// Adapters have no handler; `main` only makes this a component binary.
fn main() {}

async fn index_html(source: &url::Url) -> Result<String, String> {
    let mut target = source.clone();
    target.set_path(&format!(
        "{}/web/index.html",
        source.path().trim_end_matches('/')
    ));
    let mut client = Client::new();
    client.set_connect_timeout(Duration::from_secs(5));
    client.set_first_byte_timeout(Duration::from_secs(10));
    let request = Request::get(target.as_str())
        .header("User-Agent", "Jellyswarrm-WebExtensions")
        .body(Body::empty())
        .map_err(|cause| cause.to_string())?;
    let mut response = client
        .send(request)
        .await
        .map_err(|cause| cause.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    response
        .body_mut()
        .str_contents()
        .await
        .map(str::to_owned)
        .map_err(|cause| cause.to_string())
}

/// The page's injections, without those loading from an ignored root, and a
/// public forwarding route for each root they load from.
fn with_injections(
    mut manifest: Manifest,
    page: &str,
    base_path: &str,
    ignore: &[String],
) -> Manifest {
    let ignored = |root: &String| ignore.iter().any(|skip| skip.eq_ignore_ascii_case(root));
    let mut roots: Vec<String> = Vec::new();
    for injection in extract::injections(page, base_path) {
        if injection.roots.iter().any(ignored) {
            continue;
        }
        let location = match injection.location {
            extract::Location::Head => WebLocation::Head,
            extract::Location::Body => WebLocation::Body,
        };
        manifest = manifest.inject(location, injection.html);
        for root in injection.roots {
            if !roots.iter().any(|known| known.eq_ignore_ascii_case(&root)) {
                roots.push(root);
            }
        }
    }
    for root in &roots {
        for method in [Method::Get, Method::Post, Method::Put, Method::Delete] {
            manifest = manifest.proxied_route(ProxiedRoute {
                method,
                nest: None,
                path: format!("/{root}/{{*path}}"),
                behavior: Behavior::Forward,
                public: true,
            });
        }
    }
    if manifest.web_injections.is_empty() {
        log::info("The source server's web client has no plugin additions");
    } else {
        log::info(&format!(
            "Adding {} element(s) from the source server's web client; forwarding {}",
            manifest.web_injections.len(),
            if roots.is_empty() {
                "nothing".to_owned()
            } else {
                roots.join(", ")
            }
        ));
    }
    manifest
}
