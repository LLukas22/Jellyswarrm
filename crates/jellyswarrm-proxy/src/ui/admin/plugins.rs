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
    pub(crate) file: String,
    pub(crate) status: &'static str,
    /// A `.badge` modifier.
    pub(crate) badge: &'static str,
    pub(crate) detail: Option<String>,
    pub(crate) handles: Vec<String>,
    pub(crate) proxied_routes: usize,
    pub(crate) id_rules: usize,
    /// Whether the plugin loads at the next start.
    pub(crate) enabled: bool,
    /// The saved choice differs from what is running.
    pub(crate) restart_pending: bool,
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
            file: report.file.display().to_string(),
            status: "Disabled",
            badge: "muted",
            detail: None,
            handles: Vec::new(),
            proxied_routes: 0,
            id_rules: 0,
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
                let rules = &manifest.conventions;
                view.name = manifest.name.clone();
                view.handles = manifest.handles.clone();
                view.proxied_routes = manifest.proxied_routes.len();
                view.id_rules = rules.media_id_path_tags.len()
                    + rules.user_id_path_tags.len()
                    + rules.media_id_array_fields.len()
                    + rules.media_id_map_key_fields.len();
                (view.status, view.badge) = if plugins.has_route_clash(&report.id) {
                    view.detail = Some(
                        "Its proxied routes clash with existing routes and were skipped".into(),
                    );
                    ("Routes skipped", "warning")
                } else if view.handles.is_empty() && view.proxied_routes == 0 && view.id_rules == 0
                {
                    view.detail = Some("Loaded, but serves nothing; check its settings".into());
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
            file: format!("/app/plugins/{id}.wasm"),
            status,
            badge,
            detail: None,
            handles: Vec::new(),
            proxied_routes: 0,
            id_rules: 0,
            enabled,
            restart_pending: false,
        }
    }

    #[test]
    fn list_shows_status_details_and_pending_restarts() {
        let mut active = view("moonfin", "Active", "success", true);
        active.name = "Moonfin".into();
        active.handles = vec!["/Moonfin/Ping".into()];
        let mut failed = view("broken", "Failed", "danger", true);
        failed.detail = Some("manifest id <mismatch>".into());
        let mut disabled = view("trickplay", "Disabled", "muted", true);
        disabled.restart_pending = true;
        let html = PluginListTemplate {
            plugins: vec![active, failed, disabled],
            restart_pending: true,
            error: None,
            ui_route: "ui".into(),
        }
        .render()
        .unwrap();
        assert!(html.contains("Moonfin"));
        assert!(html.contains("/Moonfin/Ping"));
        assert!(html.contains("badge success"));
        assert!(html.contains("manifest id &#60;mismatch&#62;"), "{html}");
        assert!(html.contains("hx-post=\"/ui/plugins/trickplay/enabled\""));
        assert!(html.contains("Restart Jellyswarrm"));
        assert_eq!(html.matches("Restart to apply").count(), 1);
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
