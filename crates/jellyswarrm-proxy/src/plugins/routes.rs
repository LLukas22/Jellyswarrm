//! Mount the loaded plugins' proxied routes, bound to existing proxy
//! handlers. They join the core routes, so they inherit the URL prefix,
//! session, read-only key and tracing layers like any core route.

use axum::{
    routing::{on, MethodFilter, MethodRouter},
    Router,
};
use jellyswarrm_plugin_api::{Behavior, Method};
use jellyswarrm_wasm_host::Manifest;

use crate::http::{client_routes, forwarding, state::AppState};

/// Add the loaded WebAssembly plugins' proxied routes to the complete core
/// router, one plugin at a time. A plugin whose routes clash with existing
/// ones is logged and its routes are skipped.
pub(crate) fn mount_proxied(
    mut app: Router<AppState>,
    plugins: &super::wasm::WasmPlugins,
    ui_route: &str,
) -> Router<AppState> {
    for plugin in plugins.iter() {
        let manifest = plugin.manifest();
        match try_mount(&app, manifest, ui_route) {
            Ok(merged) => app = merged,
            Err(reason) => {
                tracing::error!(plugin = %manifest.id, "Skipping proxied routes: {reason}");
                plugins.mark_route_clash(&manifest.id);
            }
        }
    }
    app
}

/// Check the same expanded paths Axum will register, allowing an update to
/// replace its own routes.
pub(super) fn check_candidate(
    plugins: &super::wasm::WasmPlugins,
    candidate: &Manifest,
    ui_route: &str,
) -> anyhow::Result<()> {
    if candidate.proxied_routes.is_empty() {
        return Ok(());
    }
    let mut app = crate::http::router::routes();
    for manifest in plugins.iter().map(|plugin| plugin.manifest()) {
        if manifest.id != candidate.id && !plugins.has_route_clash(&manifest.id) {
            app = try_mount(&app, manifest, ui_route)?;
        }
    }
    try_mount(&app, candidate, ui_route).map(|_| ())
}

fn try_mount(
    app: &Router<AppState>,
    manifest: &Manifest,
    ui_route: &str,
) -> anyhow::Result<Router<AppState>> {
    let candidate = app.clone();
    if manifest.proxied_routes.is_empty() {
        return Ok(candidate);
    }
    // Axum can panic during either registration or merge. Build on a copy
    // so the entire plugin's route set is accepted or discarded together.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let mut routes = Router::new();
        for route in &manifest.proxied_routes {
            let handler = on_behavior(route.method, route.behavior, route.public);
            for path in spellings(route.nest.as_deref(), &route.path) {
                // These endpoints are attached outside the core route table.
                if path.split('/').nth(1) == Some(ui_route)
                    || matches!(path.as_str(), "/health" | "/ready" | "/GetUTCTime")
                {
                    anyhow::bail!("route {path} is reserved by Jellyswarrm");
                }
                routes = routes.route(&path, handler.clone());
            }
        }
        Ok(candidate.merge(routes))
    }))
    .map_err(|_| anyhow::anyhow!("invalid or conflicting proxied routes for {}", manifest.id))?
}

/// The spellings the core routes accept: `nest` and `path` each as written
/// and lowercased, so a nested route matches four ways and a flat one two.
pub(crate) fn spellings(nest: Option<&str>, path: &str) -> Vec<String> {
    let variants = |value: &str| {
        let lower = value.to_lowercase();
        if lower == value {
            vec![value.to_owned()]
        } else {
            vec![value.to_owned(), lower]
        }
    };
    let prefixes = nest.map_or_else(|| vec![String::new()], variants);
    let paths = variants(path);
    prefixes
        .iter()
        .flat_map(|prefix| paths.iter().map(move |path| format!("{prefix}{path}")))
        .collect()
}

fn on_behavior(method: Method, behavior: Behavior, public: bool) -> MethodRouter<AppState> {
    let filter = match method {
        Method::Get => MethodFilter::GET,
        Method::Post => MethodFilter::POST,
        Method::Put => MethodFilter::PUT,
        Method::Delete => MethodFilter::DELETE,
    };
    match behavior {
        // The manifest check allows `public` only with `Forward`.
        Behavior::Forward if public => on(filter, forwarding::forward_public),
        Behavior::Forward => on(filter, forwarding::forward),
        Behavior::ItemList => on(filter, client_routes::item_list),
    }
}

#[cfg(test)]
mod tests {
    use super::spellings;

    #[test]
    fn plugin_check_rejects_invalid_patterns_alias_collisions_and_reserved_routes() {
        use super::*;
        use jellyswarrm_wasm_host::Route;
        let plugins = crate::plugins::wasm::WasmPlugins::default();
        let check = |paths: &[&str]| {
            let manifest = Manifest {
                id: "adapter".into(),
                proxied_routes: paths
                    .iter()
                    .map(|path| Route {
                        method: Method::Get,
                        nest: None,
                        path: (*path).into(),
                        behavior: Behavior::Forward,
                        public: false,
                    })
                    .collect(),
                ..Manifest::default()
            };
            check_candidate(&plugins, &manifest, "manage")
        };
        assert!(check(&["/Adapter/{id}"]).is_ok());
        for paths in [
            &["/Adapter", "/adapter"][..],
            &["/Adapter/{"],
            &["/Branding/Configuration"],
            &["/manage/users"],
        ] {
            assert!(check(paths).is_err(), "{paths:?}");
        }
    }

    #[test]
    fn routes_get_the_spellings_of_lowercase_routes() {
        assert_eq!(
            spellings(Some("/Videos"), "/{stream_id}/Trickplay/{*path}"),
            [
                "/Videos/{stream_id}/Trickplay/{*path}",
                "/Videos/{stream_id}/trickplay/{*path}",
                "/videos/{stream_id}/Trickplay/{*path}",
                "/videos/{stream_id}/trickplay/{*path}",
            ]
        );
        assert_eq!(
            spellings(None, "/MediaSegments/{item_id}"),
            ["/MediaSegments/{item_id}", "/mediasegments/{item_id}"]
        );
    }
}
