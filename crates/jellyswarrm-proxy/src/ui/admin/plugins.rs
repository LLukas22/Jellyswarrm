//! The plugins found at startup: what they serve, turning them on or off,
//! and installing or removing them. Plugins load at startup, so every change
//! applies after a restart.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use askama::Template;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    Extension, Form,
};
use jellyswarrm_plugin_api::{Behavior, Method};
use jellyswarrm_wasm_host::Manifest;
use serde::Deserialize;
use tracing::error;

use crate::{
    http::state::SettingsState,
    plugins::{
        install::{Asset, Checked, Installer},
        wasm::{self, LoadStatus, PluginReport, WasmPlugins},
    },
};

#[derive(Template)]
#[template(path = "admin/plugins.html")]
pub(crate) struct PluginsPageTemplate {
    pub(crate) ui_route: String,
    pub(crate) can_install: bool,
}

#[derive(Template)]
#[template(path = "admin/plugin_list.html")]
pub(crate) struct PluginListTemplate {
    pub(crate) plugins: Vec<PluginView>,
    pub(crate) restart_pending: bool,
    pub(crate) error: Option<String>,
    pub(crate) ui_route: String,
}

/// The result of checking or installing a plugin, shown under the form.
#[derive(Template, Default)]
#[template(path = "admin/plugin_check.html")]
pub(crate) struct PluginCheckTemplate {
    pub(crate) error: Option<String>,
    pub(crate) notice: Option<String>,
    /// A release with several plugin files to pick from.
    pub(crate) release: String,
    pub(crate) assets: Vec<AssetView>,
    /// A checked plugin, ready to install.
    pub(crate) plugin: Option<PluginView>,
    pub(crate) candidate: Option<CandidateView>,
    pub(crate) ui_route: String,
}

pub(crate) struct AssetView {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) size: String,
    pub(crate) digest: String,
}

pub(crate) struct CandidateView {
    pub(crate) digest: String,
    pub(crate) short_digest: String,
    pub(crate) verified: bool,
    pub(crate) source: String,
    pub(crate) size: String,
    pub(crate) replaces: Option<String>,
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
    pub(crate) web: Vec<WebView>,
    /// Whether the plugin loads at the next start.
    pub(crate) enabled: bool,
    /// The plugin's file changed since startup.
    pub(crate) change: Option<&'static str>,
    /// Installed here, so it can be removed from the page.
    pub(crate) removable: bool,
    /// The saved choice or the file differs from what is running.
    pub(crate) restart_pending: bool,
}

/// A path the plugin adds, and what Jellyswarrm does with it.
pub(crate) struct RouteView {
    /// One or more methods, or `ANY`.
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) action: &'static str,
}

/// An element the plugin adds to the web client's page.
pub(crate) struct WebView {
    /// `HEAD` or `BODY`.
    pub(crate) place: &'static str,
    /// What it loads, or the start of its inline content.
    pub(crate) summary: String,
    pub(crate) kind: &'static str,
}

fn web(manifest: &jellyswarrm_wasm_host::Manifest) -> Vec<WebView> {
    use jellyswarrm_wasm_host::WebLocation;
    manifest
        .web_injections
        .iter()
        .map(|injection| {
            let html = injection.html.trim();
            let lower = html.to_ascii_lowercase();
            let target = ["src=", "href="].iter().find_map(|attribute| {
                let at = lower.find(attribute)? + attribute.len();
                let quote = html[at..]
                    .chars()
                    .next()
                    .filter(|c| *c == '"' || *c == '\'')?;
                let value = &html[at + 1..];
                Some(value[..value.find(quote)?].to_owned())
            });
            let kind = if lower.starts_with("<!--") {
                "Block of elements"
            } else if lower.starts_with("<link") {
                "Stylesheet or link"
            } else if lower.starts_with("<script") && target.is_some() {
                "Script"
            } else if lower.starts_with("<script") {
                "Inline script"
            } else if lower.starts_with("<style") {
                "Inline style"
            } else {
                "Element"
            };
            // A marked block by its label, an element by what it loads,
            // inline content by its start.
            let label = lower.starts_with("<!--").then(|| {
                let comment = &html[4..html.find("-->").unwrap_or(html.len())];
                let comment = comment.trim();
                comment
                    .get(..6)
                    .filter(|begin| begin.eq_ignore_ascii_case("begin "))
                    .map_or(comment, |_| &comment[6..])
                    .trim()
                    .to_owned()
            });
            let summary = label.or(target).unwrap_or_else(|| {
                let text: String = html.chars().take(60).collect();
                if html.chars().count() > 60 {
                    format!("{text}…")
                } else {
                    text
                }
            });
            WebView {
                place: match injection.location {
                    WebLocation::Head => "HEAD",
                    WebLocation::Body => "BODY",
                },
                summary,
                kind,
            }
        })
        .collect()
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
        method: "ANY".to_owned(),
        path: prefix.clone(),
        action: "Handled by the plugin",
    });
    // One row per path and behaviour, with its methods.
    let mut proxied: Vec<(RouteView, Vec<&'static str>)> = Vec::new();
    for route in &manifest.proxied_routes {
        let path = format!(
            "{}{}",
            route.nest.as_deref().unwrap_or_default(),
            route.path
        );
        let action = match route.behavior {
            Behavior::Forward if route.public => "Forwarded, also without signing in",
            Behavior::Forward => "Forwarded to the item's server",
            Behavior::ItemList => "Item list from the item's server",
        };
        let method = match route.method {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        };
        match proxied
            .iter_mut()
            .find(|(row, _)| row.path == path && row.action == action)
        {
            Some((_, methods)) => methods.push(method),
            None => proxied.push((
                RouteView {
                    method: String::new(),
                    path,
                    action,
                },
                vec![method],
            )),
        }
    }
    let proxied = proxied.into_iter().map(|(mut row, methods)| {
        row.method = if methods.len() >= 4 {
            "ANY".to_owned()
        } else {
            methods.join(" ")
        };
        row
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
    fn new(id: &str, enabled: bool) -> Self {
        Self {
            id: id.to_owned(),
            name: id.to_owned(),
            status: "Disabled",
            badge: "muted",
            detail: None,
            routes: Vec::new(),
            id_rules: Vec::new(),
            web: Vec::new(),
            enabled,
            change: None,
            removable: false,
            restart_pending: false,
        }
    }

    fn describe(&mut self, manifest: &Manifest) {
        self.name = manifest.name.clone();
        self.routes = routes(manifest);
        self.id_rules = id_rules(&manifest.conventions);
        self.web = web(manifest);
    }

    fn serves_nothing(&self) -> bool {
        self.routes.is_empty() && self.id_rules.is_empty() && self.web.is_empty()
    }

    /// A plugin as startup left it.
    fn running(plugins: &WasmPlugins, report: &PluginReport, enabled: bool) -> Self {
        let mut view = Self::new(&report.id, enabled);
        view.restart_pending = enabled != (report.status != LoadStatus::Disabled);
        match &report.status {
            LoadStatus::Disabled => {}
            LoadStatus::Failed(reason) => {
                view.status = "Failed";
                view.badge = "danger";
                view.detail = Some(reason.clone());
            }
            LoadStatus::Loaded => {
                let Some(plugin) = plugins.get(&report.id) else {
                    return view;
                };
                view.describe(plugin.manifest());
                (view.status, view.badge) = if plugins.has_route_clash(&report.id) {
                    view.detail =
                        Some("Its routes clash with existing ones and were skipped.".into());
                    ("Routes skipped", "warning")
                } else if view.serves_nothing() {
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

    /// A plugin file added since startup.
    fn added(id: &str, manifest: Option<&Manifest>, enabled: bool) -> Self {
        let mut view = Self::new(id, enabled);
        (view.status, view.badge) = ("Installed", "secondary");
        if let Some(manifest) = manifest {
            view.describe(manifest);
        }
        view
    }
}

/// The plugin files there are now, with their digests.
async fn files_now(plugins: Arc<WasmPlugins>) -> BTreeMap<String, (PathBuf, Option<String>)> {
    tokio::task::spawn_blocking(move || {
        plugins
            .on_disk()
            .into_iter()
            .map(|(id, path)| {
                let digest = std::fs::read(&path).ok().map(|wasm| wasm::digest(&wasm));
                (id, (path, digest))
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

async fn plugin_views(
    state: &SettingsState,
    plugins: &Arc<WasmPlugins>,
    installer: &Installer,
) -> Vec<PluginView> {
    let now = files_now(plugins.clone()).await;
    let ids = plugins
        .reports()
        .iter()
        .map(|report| report.id.clone())
        .chain(now.keys().cloned())
        .collect::<BTreeSet<_>>();
    let mut views = Vec::new();
    for id in ids {
        let enabled = state.configuration.plugin_enabled(&id).await;
        let report = plugins.report(&id);
        let file = now.get(&id);
        let mut view = match report {
            Some(report) => PluginView::running(plugins, report, enabled),
            None => PluginView::added(&id, installer.installed(&id).as_ref(), enabled),
        };
        view.change = match (report, file) {
            (None, Some(_)) => Some("Installed. Restart Jellyswarrm to load it."),
            (Some(_), None) => Some("Removed. Restart Jellyswarrm to unload it."),
            (Some(report), Some((path, digest)))
                if report.path != *path || report.digest != *digest =>
            {
                Some("Replaced by another file. Restart Jellyswarrm to load it.")
            }
            _ => None,
        };
        view.restart_pending |= view.change.is_some();
        view.removable =
            file.is_some_and(|(path, _)| plugins.install_path(&id).as_ref() == Some(path));
        views.push(view);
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

async fn list_template(
    state: &SettingsState,
    plugins: &Arc<WasmPlugins>,
    installer: &Installer,
    error: Option<String>,
) -> PluginListTemplate {
    let plugins = plugin_views(state, plugins, installer).await;
    PluginListTemplate {
        restart_pending: plugins.iter().any(|plugin| plugin.restart_pending),
        plugins,
        error,
        ui_route: state.paths.ui_route(),
    }
}

async fn render_list(
    state: &SettingsState,
    plugins: &Arc<WasmPlugins>,
    installer: &Installer,
    error: Option<String>,
) -> Response {
    render(
        list_template(state, plugins, installer, error).await,
        "plugin list",
    )
}

pub(crate) async fn plugins_page(
    State(state): State<SettingsState>,
    Extension(plugins): Extension<Arc<WasmPlugins>>,
) -> Response {
    render(
        PluginsPageTemplate {
            ui_route: state.paths.ui_route(),
            can_install: plugins.install_dir().is_some(),
        },
        "plugins page",
    )
}

pub(crate) async fn plugin_list(
    State(state): State<SettingsState>,
    Extension(plugins): Extension<Arc<WasmPlugins>>,
    Extension(installer): Extension<Arc<Installer>>,
) -> Response {
    render_list(&state, &plugins, &installer, None).await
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
    Extension(installer): Extension<Arc<Installer>>,
    Path(id): Path<String>,
    Form(form): Form<EnabledForm>,
) -> Response {
    // Only plugins that exist; don't write tables for arbitrary IDs.
    if plugins.report(&id).is_none() && !plugins.on_disk().contains_key(&id) {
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
    render_list(&state, &plugins, &installer, error).await
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.0} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

#[derive(Deserialize)]
pub(crate) struct CheckForm {
    pub(crate) source: String,
    /// `sha256:<hex>` from a release listing.
    #[serde(default)]
    pub(crate) digest: Option<String>,
}

/// Download and check a plugin, and show what it would serve.
pub(crate) async fn check(
    State(state): State<SettingsState>,
    Extension(plugins): Extension<Arc<WasmPlugins>>,
    Extension(installer): Extension<Arc<Installer>>,
    Form(form): Form<CheckForm>,
) -> Response {
    let mut page = PluginCheckTemplate {
        ui_route: state.paths.ui_route(),
        ..PluginCheckTemplate::default()
    };
    let expected = form.digest.as_deref().filter(|digest| !digest.is_empty());
    match installer.check(&plugins, &form.source, expected).await {
        Err(cause) => page.error = Some(format!("{cause:#}")),
        Ok(Checked::Choose { release, assets }) => {
            page.release = release;
            page.assets = assets
                .into_iter()
                .map(
                    |Asset {
                         name,
                         url,
                         size: bytes,
                         digest,
                     }| AssetView {
                        name,
                        url,
                        size: size(bytes),
                        digest: digest.unwrap_or_default(),
                    },
                )
                .collect();
        }
        Ok(Checked::Ready(staged)) => {
            let id = &staged.manifest.id;
            let replaces = match (plugins.on_disk().get(id), plugins.install_path(id)) {
                (Some(path), Some(installed)) if *path == installed => {
                    Some(format!("Replaces the installed {id} plugin."))
                }
                (Some(_), _) => Some(format!(
                    "Takes the place of the shipped {id} plugin, which stays on disk."
                )),
                (None, _) => None,
            };
            let mut plugin = PluginView::new(id, true);
            plugin.describe(&staged.manifest);
            (plugin.status, plugin.badge) = ("Compatible", "success");
            if plugin.serves_nothing() {
                plugin.detail = Some(format!(
                    "This plugin declares no features with default settings. At startup it can read [plugins.{id}]."
                ));
            }
            page.candidate = Some(CandidateView {
                short_digest: staged.digest[..12].to_owned(),
                digest: staged.digest,
                verified: staged.verified,
                source: staged.release.unwrap_or(staged.url),
                size: size(staged.size as u64),
                replaces,
            });
            page.plugin = Some(plugin);
        }
    }
    render(page, "plugin check")
}

#[derive(Deserialize)]
pub(crate) struct InstallForm {
    pub(crate) digest: String,
}

/// Install a checked plugin. Answers with a notice for the check area and
/// the updated list, swapped in out of band.
pub(crate) async fn install(
    State(state): State<SettingsState>,
    Extension(plugins): Extension<Arc<WasmPlugins>>,
    Extension(installer): Extension<Arc<Installer>>,
    Form(form): Form<InstallForm>,
) -> Response {
    let mut notice = PluginCheckTemplate {
        ui_route: state.paths.ui_route(),
        ..PluginCheckTemplate::default()
    };
    match installer.install(&plugins, &form.digest).await {
        Ok(manifest) => {
            notice.notice = Some(format!(
                "Installed {}. Restart Jellyswarrm to load it.",
                manifest.name
            ));
        }
        Err(cause) => {
            error!("Failed to install a plugin: {cause:#}");
            notice.error = Some(format!("{cause:#}"));
        }
    }
    let list = list_template(&state, &plugins, &installer, None).await;
    match (notice.render(), list.render()) {
        (Ok(notice), Ok(list)) => Html(format!(
            "{notice}<div id=\"plugin-list\" hx-swap-oob=\"innerHTML\">{list}</div>"
        ))
        .into_response(),
        (Err(cause), _) | (_, Err(cause)) => {
            error!("Failed to render the plugin install result: {cause}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template error").into_response()
        }
    }
}

/// Remove a plugin installed here.
pub(crate) async fn remove(
    State(state): State<SettingsState>,
    Extension(plugins): Extension<Arc<WasmPlugins>>,
    Extension(installer): Extension<Arc<Installer>>,
    Path(id): Path<String>,
) -> Response {
    let error = installer.remove(&plugins, &id).await.err().map(|cause| {
        error!(plugin = %id, "Failed to remove the plugin: {cause:#}");
        format!("{cause:#}")
    });
    render_list(&state, &plugins, &installer, error).await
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
            web: Vec::new(),
            enabled,
            change: None,
            removable: false,
            restart_pending: false,
        }
    }

    #[test]
    fn list_shows_routes_rules_status_and_pending_restarts() {
        let mut active = view("trickplay", "Active", "success", true);
        active.name = "Trickplay".into();
        active.routes = vec![RouteView {
            method: "GET".into(),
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
        failed.restart_pending = true;
        let mut disabled = view("moonfin", "Disabled", "muted", true);
        disabled.restart_pending = true;
        disabled.removable = true;
        disabled.change = Some("Installed. Restart Jellyswarrm to load it.");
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
        assert_eq!(html.matches("/remove\"").count(), 1);
        assert!(html.contains("Installed. Restart Jellyswarrm to load it."));
        assert!(html.contains("Restart Jellyswarrm"));
        // Only the toggled card: the installed one explains its change.
        assert_eq!(html.matches("Restart to apply").count(), 1);
        assert!(!html.contains(".wasm"));
    }

    #[test]
    fn web_injections_and_public_routes_are_summarized() {
        use jellyswarrm_wasm_host::{Route, WebInjection, WebLocation};
        let route = |method| Route {
            method,
            nest: None,
            path: "/MediaBarEnhanced/{*path}".into(),
            behavior: Behavior::Forward,
            public: true,
        };
        let manifest = Manifest {
            id: "web-extensions".into(),
            name: "Web client extensions".into(),
            proxied_routes: [Method::Get, Method::Post, Method::Put, Method::Delete]
                .into_iter()
                .map(route)
                .collect(),
            web_injections: vec![
                WebInjection {
                    location: WebLocation::Head,
                    html: r#"<link rel="stylesheet" href="../MediaBarEnhanced/a.css">"#.into(),
                },
                WebInjection {
                    location: WebLocation::Body,
                    html: "<script src='../MediaBarEnhanced/a.js' defer></script>".into(),
                },
                WebInjection {
                    location: WebLocation::Body,
                    html: "<!-- BEGIN X --><script src=\"../X/x.js\"></script><!-- END X -->"
                        .into(),
                },
            ],
            ..Manifest::default()
        };
        let mut plugin = PluginView::new("web-extensions", true);
        plugin.describe(&manifest);
        let rows: Vec<_> = plugin
            .routes
            .iter()
            .map(|row| (row.method.as_str(), row.path.as_str(), row.action))
            .collect();
        assert_eq!(
            rows,
            [(
                "ANY",
                "/MediaBarEnhanced/{*path}",
                "Forwarded, also without signing in"
            )]
        );
        let web: Vec<_> = plugin
            .web
            .iter()
            .map(|element| (element.place, element.summary.as_str(), element.kind))
            .collect();
        assert_eq!(
            web,
            [
                ("HEAD", "../MediaBarEnhanced/a.css", "Stylesheet or link"),
                ("BODY", "../MediaBarEnhanced/a.js", "Script"),
                ("BODY", "X", "Block of elements"),
            ]
        );
        assert!(!plugin.serves_nothing());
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
