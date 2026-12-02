//! List the WebAssembly plugins found at startup and turn them on or off.
//! Plugins load at startup, so a change applies after a restart.
use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    Extension, Form,
};
use serde::Deserialize;
use tracing::error;

use jellyswarrm_plugin_api::{Behavior, Method};

use crate::{
    http::state::SettingsState,
    plugins::wasm::{LoadStatus, WasmPlugins},
};

#[derive(Template)]
#[template(path = "admin/plugins.html")]
pub(crate) struct PluginsPageTemplate {
    pub(crate) ui_route: String,
}

#[derive(Template)]
#[template(path = "admin/plugin_list.html")]
pub(crate) struct PluginListTemplate {
    pub(crate) plugins: Vec<PluginView>,
    pub(crate) restart_pending: bool,
    pub(crate) error: Option<String>,
    pub(crate) ui_route: String,
}

pub(crate) struct PluginView {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) status: &'static str,
    /// A `.badge` modifier.
    pub(crate) badge: &'static str,
    pub(crate) detail: Option<String>,
    pub(crate) routes: Vec<RouteView>,
    pub(crate) id_rules: Vec<RuleView>,
    /// Whether the plugin loads at the next start.
    pub(crate) enabled: bool,
    /// The saved choice differs from what is running.
    pub(crate) restart_pending: bool,
}

/// A path the plugin adds, and what Jellyswarrm does with it.
pub(crate) struct RouteView {
    pub(crate) method: &'static str,
    pub(crate) path: String,
    pub(crate) action: &'static str,
}

/// Where the plugin has Jellyswarrm translate IDs.
pub(crate) struct RuleView {
    /// `PATH` or `BODY`.
    pub(crate) place: &'static str,
    pub(crate) kind: &'static str,
    pub(crate) location: String,
}

fn routes(manifest: &jellyswarrm_wasm_host::Manifest) -> Vec<RouteView> {
    let handled = manifest.handles.iter().map(|prefix| RouteView {
        method: "ANY",
        path: prefix.clone(),
        action: "Handled by the plugin",
    });
    let proxied = manifest.proxied_routes.iter().map(|route| RouteView {
        method: match route.method {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        },
        path: format!(
            "{}{}",
            route.nest.as_deref().unwrap_or_default(),
            route.path
        ),
        action: match route.behavior {
            Behavior::Forward => "Forwarded to the item's server",
            Behavior::ItemList => "Item list from the item's server",
        },
    });
    handled.chain(proxied).collect()
}

fn id_rules(rules: &jellyswarrm_wasm_host::Conventions) -> Vec<RuleView> {
    let rule = |place, kind, location: String| RuleView {
        place,
        kind,
        location,
    };
    rules
        .media_id_path_tags
        .iter()
        .map(|tag| rule("PATH", "Item ID", format!("/{tag}/{{id}}")))
        .chain(
            rules
                .user_id_path_tags
                .iter()
                .map(|tag| rule("PATH", "User ID", format!("/{tag}/{{userId}}"))),
        )
        .chain(
            rules
                .media_id_array_fields
                .iter()
                .map(|field| rule("BODY", "Item IDs in the list", format!("{field}[]"))),
        )
        .chain(
            rules
                .media_id_map_key_fields
                .iter()
                .map(|field| rule("BODY", "Item IDs as keys", format!("{field}{{id: …}}"))),
        )
        .collect()
}

impl PluginView {
    fn new(
        plugins: &WasmPlugins,
        report: &crate::plugins::wasm::PluginReport,
        enabled: bool,
    ) -> Self {
        let mut view = Self {
            id: report.id.clone(),
            name: report.id.clone(),
            status: "Disabled",
            badge: "muted",
            detail: None,
            routes: Vec::new(),
            id_rules: Vec::new(),
            enabled,
            restart_pending: enabled != (report.status != LoadStatus::Disabled),
        };
        match &report.status {
            LoadStatus::Disabled => {}
            LoadStatus::Failed(reason) => {
                view.status = "Failed";
                view.badge = "danger";
                view.detail = Some(reason.clone());
            }
            LoadStatus::Loaded => {
                let Some(manifest) = plugins.get(&report.id).map(|plugin| plugin.manifest()) else {
                    return view;
                };
                view.name = manifest.name.clone();
                view.routes = routes(manifest);
                view.id_rules = id_rules(&manifest.conventions);
                (view.status, view.badge) = if plugins.has_route_clash(&report.id) {
                    view.detail =
                        Some("Its routes clash with existing ones and were skipped.".into());
                    ("Routes skipped", "warning")
                } else if view.routes.is_empty() && view.id_rules.is_empty() {
                    view.detail = Some(format!(
                        "Loaded, but serves nothing. Check [plugins.{}] in the configuration.",
                        report.id
                    ));
                    ("Not configured", "secondary")
                } else {
                    ("Active", "success")
                };
            }
        }
        view
    }
}

async fn plugin_views(state: &SettingsState, plugins: &WasmPlugins) -> Vec<PluginView> {
    let mut views = Vec::new();
    for report in plugins.reports() {
        let enabled = state.configuration.plugin_enabled(&report.id).await;
        views.push(PluginView::new(plugins, report, enabled));
    }
    views
}

fn render(template: impl Template, what: &str) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(cause) => {
            error!("Failed to render {what}: {cause}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template error").into_response()
        }
    }
}

async fn render_list(
    state: &SettingsState,
    plugins: &WasmPlugins,
    error: Option<String>,
) -> Response {
    let plugins = plugin_views(state, plugins).await;
    render(
        PluginListTemplate {
            restart_pending: plugins.iter().any(|plugin| plugin.restart_pending),
            plugins,
            error,
            ui_route: state.paths.ui_route(),
        },
        "plugin list",
    )
}

pub(crate) async fn plugins_page(State(state): State<SettingsState>) -> Response {
    render(
        PluginsPageTemplate {
            ui_route: state.paths.ui_route(),
        },
        "plugins page",
    )
}

pub(crate) async fn plugin_list(
    State(state): State<SettingsState>,
    Extension(plugins): Extension<Arc<WasmPlugins>>,
) -> Response {
    render_list(&state, &plugins, None).await
}

#[derive(Deserialize)]
pub(crate) struct EnabledForm {
    // An unchecked checkbox sends nothing.
    #[serde(default)]
    pub(crate) enabled: bool,
}

pub(crate) async fn set_enabled(
    State(state): State<SettingsState>,
    Extension(plugins): Extension<Arc<WasmPlugins>>,
    Path(id): Path<String>,
    Form(form): Form<EnabledForm>,
) -> Response {
    // Only plugins that were found; don't write tables for arbitrary IDs.
    if !plugins.reports().iter().any(|report| report.id == id) {
        return (StatusCode::NOT_FOUND, "Unknown plugin").into_response();
    }
    let error = match state
        .configuration
        .set_plugin_enabled(id.clone(), form.enabled)
        .await
    {
        Ok(()) => None,
        Err(cause) => {
            error!(plugin = %id, "Failed to save the plugin's enabled setting: {cause}");
            Some("Could not save the change. The previous configuration is still active.".into())
        }
    };
    render_list(&state, &plugins, error).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(id: &str, status: &'static str, badge: &'static str, enabled: bool) -> PluginView {
        PluginView {
            id: id.into(),
            name: id.into(),
            status,
            badge,
            detail: None,
            routes: Vec::new(),
            id_rules: Vec::new(),
            enabled,
            restart_pending: false,
        }
    }

    #[test]
    fn list_shows_routes_rules_status_and_pending_restarts() {
        let mut active = view("trickplay", "Active", "success", true);
        active.name = "Trickplay".into();
        active.routes = vec![RouteView {
            method: "GET",
            path: "/Videos/{stream_id}/Trickplay/{*path}".into(),
            action: "Forwarded to the item's server",
        }];
        active.id_rules = vec![RuleView {
            place: "BODY",
            kind: "Item IDs as keys",
            location: "Trickplay{id: …}".into(),
        }];
        let mut failed = view("broken", "Failed", "danger", true);
        failed.detail = Some("manifest id <mismatch>".into());
        let mut disabled = view("moonfin", "Disabled", "muted", true);
        disabled.restart_pending = true;
        let html = PluginListTemplate {
            plugins: vec![active, failed, disabled],
            restart_pending: true,
            error: None,
            ui_route: "ui".into(),
        }
        .render()
        .unwrap();
        assert!(html.contains("Trickplay"));
        assert!(html.contains("/Videos/{stream_id}/Trickplay/{*path}"));
        assert!(
            html.contains("Forwarded to the item&#39;s server"),
            "{html}"
        );
        assert!(html.contains("Item IDs as keys"));
        assert!(html.contains("badge success"));
        assert!(html.contains("manifest id &#60;mismatch&#62;"), "{html}");
        assert!(html.contains("hx-post=\"/ui/plugins/moonfin/enabled\""));
        assert!(html.contains("Restart Jellyswarrm"));
        assert_eq!(html.matches("Restart to apply").count(), 1);
        assert!(!html.contains(".wasm"));
    }

    #[test]
    fn empty_list_explains_where_plugins_come_from() {
        let html = PluginListTemplate {
            plugins: Vec::new(),
            restart_pending: false,
            error: None,
            ui_route: "ui".into(),
        }
        .render()
        .unwrap();
        assert!(html.contains("No plugins found"));
        assert!(!html.contains("Restart Jellyswarrm"));
    }
}
