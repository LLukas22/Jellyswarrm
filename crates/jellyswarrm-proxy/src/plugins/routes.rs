//! Mount the loaded plugins' proxied routes, bound to existing proxy
//! handlers. They join the core routes, so they inherit the URL prefix,
//! session, read-only key and tracing layers like any core route.

use axum::{
    routing::{on, MethodFilter, MethodRouter},
    Router,
};
use jellyswarrm_plugin_api::{Behavior, Method};

use crate::http::{client_routes, forwarding, state::AppState};

/// Add the loaded WebAssembly plugins' proxied routes to the complete core
/// router, one plugin at a time. A plugin whose routes clash with existing
/// ones is logged and its routes are skipped.
pub(crate) fn mount_proxied(
    mut app: Router<AppState>,
    plugins: &super::wasm::WasmPlugins,
) -> Router<AppState> {
    for plugin in plugins.iter() {
        let manifest = plugin.manifest();
        if manifest.proxied_routes.is_empty() {
            continue;
        }
        let mut routes = Router::new();
        for route in &manifest.proxied_routes {
            let handler = on_behavior(route.method, route.behavior);
            for path in spellings(route.nest.as_deref(), &route.path) {
                tracing::debug!(plugin = %manifest.id, "Registered route: {path}");
                routes = routes.route(&path, handler.clone());
            }
        }
        // Axum panics on a clash. Merge into a copy so a clash leaves the
        // router as it was; the panic message is logged by the panic hook.
        let candidate = app.clone();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            candidate.merge(routes)
        })) {
            Ok(merged) => app = merged,
            Err(_) => {
                tracing::error!(
                    plugin = %manifest.id,
                    "Skipping the plugin's proxied routes: they clash with existing routes"
                );
                plugins.mark_route_clash(&manifest.id);
            }
        }
    }
    app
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

fn on_behavior(method: Method, behavior: Behavior) -> MethodRouter<AppState> {
    let filter = match method {
        Method::Get => MethodFilter::GET,
        Method::Post => MethodFilter::POST,
        Method::Put => MethodFilter::PUT,
        Method::Delete => MethodFilter::DELETE,
    };
    match behavior {
        Behavior::Forward => on(filter, forwarding::forward),
        Behavior::ItemList => on(filter, client_routes::item_list),
    }
}

#[cfg(test)]
mod tests {
    use super::spellings;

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
