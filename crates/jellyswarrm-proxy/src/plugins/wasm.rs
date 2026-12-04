//! WebAssembly plugins (docs/plans/wasm-plugins.md): loaded once at startup
//! from the plugin directories, then served by [`dispatch`] ahead of the
//! proxy's own routes. Requests no loaded plugin handles take normal routing.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use jellyswarrm_plugin_api::Host;
use jellyswarrm_wasm_host::{Manifest, Plugin, Policy, Runtime};
use serde_json::Value;
use tracing::{error, info, warn};

use super::host::ProxyHost;
use crate::application::media_services::MediaServices;

/// Keys of `[plugins.<id>]` that configure Jellyswarrm rather than the
/// plugin; they are not passed to the plugin.
const HOST_KEYS: [&str; 2] = ["enabled", "allowed_hosts"];

/// First path segments the proxy serves itself. A plugin may not take them
/// over; everything else it doesn't claim stays with normal routing.
const CORE_ROOTS: &[&str] = &[
    "Artists",
    "Audio",
    "Auth",
    "Branding",
    "Genres",
    "GetUtcTime",
    "Items",
    "Library",
    "LiveStreams",
    "LiveTv",
    "MediaSegments",
    "Persons",
    "QuickConnect",
    "Sessions",
    "Shows",
    "socket",
    "Studios",
    "SyncPlay",
    "System",
    "UserItems",
    "Users",
    "UserViews",
    "Videos",
    "web",
    "websocket",
];

/// The loaded plugins, in the order their prefixes are matched, and what
/// happened to every plugin file found at startup.
#[derive(Default)]
pub(crate) struct WasmPlugins {
    plugins: Vec<Plugin>,
    reports: Vec<PluginReport>,
    /// Where plugins were loaded from, later ones overriding earlier ones.
    dirs: Vec<PathBuf>,
    /// Plugins whose proxied routes were skipped because they clash with
    /// existing routes; recorded while the router is built.
    route_clashes: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

/// What startup did with one plugin file.
#[derive(Clone, Debug)]
pub(crate) struct PluginReport {
    pub(crate) id: String,
    pub(crate) path: PathBuf,
    /// SHA-256 of the file as loaded, unless it couldn't be read.
    pub(crate) digest: Option<String>,
    pub(crate) status: LoadStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LoadStatus {
    Loaded,
    /// `enabled = false` in `[plugins.<id>]`.
    Disabled,
    /// Not loaded, with the reason.
    Failed(String),
}

impl WasmPlugins {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Plugin> {
        self.plugins.iter()
    }

    /// Every plugin file found at startup, by ID.
    pub(crate) fn reports(&self) -> &[PluginReport] {
        &self.reports
    }

    pub(crate) fn report(&self, id: &str) -> Option<&PluginReport> {
        self.reports.iter().find(|report| report.id == id)
    }

    /// Where new plugins are installed: the last plugin directory, which
    /// overrides the others.
    pub(crate) fn install_dir(&self) -> Option<&Path> {
        self.dirs.last().map(PathBuf::as_path)
    }

    /// No plugins loaded from `dirs`, for tests of what comes later.
    #[cfg(test)]
    pub(crate) fn in_dirs(dirs: Vec<PathBuf>) -> Self {
        Self {
            dirs,
            ..Self::default()
        }
    }

    /// Where plugin `id` is installed, overriding any shipped copy.
    pub(crate) fn install_path(&self, id: &str) -> Option<PathBuf> {
        Some(self.install_dir()?.join(format!("{id}.wasm")))
    }

    /// The plugin files there are now, which may differ from those loaded.
    pub(crate) fn on_disk(&self) -> BTreeMap<String, PathBuf> {
        discover(&self.dirs)
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Plugin> {
        self.plugins
            .iter()
            .find(|plugin| plugin.manifest().id == id)
    }

    pub(crate) fn mark_route_clash(&self, id: &str) {
        self.route_clashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned());
    }

    /// Whether `id`'s proxied routes were skipped for clashing.
    pub(crate) fn has_route_clash(&self, id: &str) -> bool {
        self.route_clashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
    }

    /// Add the loaded plugins' ID rules to the app's. Call once, before the
    /// first request.
    pub(crate) fn install_id_rules(&self, media: &MediaServices) {
        media.url_selection.id_rules().install(
            &self
                .plugins
                .iter()
                .map(|plugin| &plugin.manifest().conventions)
                .collect::<Vec<_>>(),
        );
    }

    /// The plugin and its handled prefix covering `path`, compared like the
    /// proxy's own routes: case-insensitively, on whole segments.
    fn serving(&self, path: &str) -> Option<(&Plugin, &str)> {
        self.plugins
            .iter()
            .filter(|plugin| plugin.serves_http())
            .find_map(|plugin| {
                let prefix = plugin
                    .manifest()
                    .handles
                    .iter()
                    .find(|prefix| covers(prefix, path))?;
                Some((plugin, prefix.as_str()))
            })
    }
}

/// The matched prefix in the plugin's own spelling: `/hello/me` reaches a
/// plugin handling `/Hello` as `/Hello/me`. The rest of the path is unchanged.
fn with_declared_prefix(mut request: Request, prefix: &str) -> Request {
    let uri = request.uri();
    let rest = &uri.path()[prefix.len()..];
    let path_and_query = match uri.query() {
        Some(query) => format!("{prefix}{rest}?{query}"),
        None => format!("{prefix}{rest}"),
    };
    let mut parts = uri.clone().into_parts();
    if let Ok(path_and_query) = path_and_query.parse() {
        parts.path_and_query = Some(path_and_query);
        if let Ok(uri) = axum::http::Uri::from_parts(parts) {
            *request.uri_mut() = uri;
        }
    }
    request
}

fn covers(prefix: &str, path: &str) -> bool {
    path.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        && matches!(path.as_bytes().get(prefix.len()), None | Some(b'/'))
}

/// Serve requests under a loaded plugin's prefixes; pass everything else on.
pub(crate) async fn dispatch(
    State(plugins): State<Arc<WasmPlugins>>,
    request: Request,
    next: Next,
) -> Response {
    let Some((plugin, prefix)) = plugins.serving(request.uri().path()) else {
        return next.run(request).await;
    };
    match plugin.handle(with_declared_prefix(request, prefix)).await {
        Ok(response) => response.map(Body::new),
        Err(cause) => {
            error!(plugin = %plugin.manifest().id, "Plugin request failed: {cause:#}");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

/// Load every `*.wasm` in `dirs`. The file name without `.wasm` is the
/// plugin's ID and must match its manifest; a file in a later directory
/// replaces one with the same name in an earlier one. A plugin that fails to
/// load, or clashes with another, is logged and skipped.
pub(crate) async fn load(
    dirs: &[PathBuf],
    settings: &BTreeMap<String, Value>,
    media: &MediaServices,
    session_key: &[u8],
) -> WasmPlugins {
    let mut loaded = WasmPlugins {
        dirs: dirs.to_vec(),
        ..WasmPlugins::default()
    };
    let files = discover(dirs);
    if files.is_empty() {
        return loaded;
    }
    let runtime = runtime();
    for (id, path) in files {
        let table = settings.get(&id);
        let wasm = std::fs::read(&path);
        let digest = wasm.as_deref().ok().map(digest);
        let status = if table
            .and_then(|table| table.get("enabled"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            info!(plugin = %id, "Plugin disabled in [plugins.{id}]");
            LoadStatus::Disabled
        } else if let Some(runtime) = &runtime {
            let plugin = match &wasm {
                Ok(wasm) => load_one(runtime, &id, wasm, table, media, session_key).await,
                Err(cause) => Err(wasmtime::format_err!("cannot read the file: {cause}")),
            };
            match plugin {
                Ok(plugin) => match clash(&loaded, plugin.manifest()) {
                    None => {
                        let manifest = plugin.manifest();
                        info!(
                            plugin = %id,
                            handles = ?manifest.handles,
                            "Loaded plugin {} from {}",
                            manifest.name,
                            path.display()
                        );
                        loaded.plugins.push(plugin);
                        LoadStatus::Loaded
                    }
                    Some(reason) => {
                        error!(plugin = %id, "Skipping {}: {reason}", path.display());
                        LoadStatus::Failed(reason)
                    }
                },
                Err(cause) => {
                    error!(plugin = %id, "Skipping {}: {cause:#}", path.display());
                    LoadStatus::Failed(format!("{cause:#}"))
                }
            }
        } else {
            LoadStatus::Failed("WebAssembly plugins are unavailable".to_owned())
        };
        loaded.reports.push(PluginReport {
            id,
            path,
            digest,
            status,
        });
    }
    loaded
}

/// The process's runtime: one engine and epoch ticker, and a cache of compiled
/// components, shared by every app in the process (tests build many).
pub(crate) fn runtime() -> Option<Runtime> {
    static RUNTIME: std::sync::OnceLock<Option<Runtime>> = std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Runtime::new()
                .inspect_err(|cause| error!("WebAssembly plugins are unavailable: {cause:#}"))
                .ok()
        })
        .clone()
}

/// Hex SHA-256, to tell plugin files apart.
pub(crate) fn digest(wasm: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(wasm))
}

/// `(id, path)` per plugin, later directories overriding earlier ones.
/// Hidden files, such as an install in progress, are skipped.
fn discover(dirs: &[PathBuf]) -> BTreeMap<String, PathBuf> {
    let mut files = BTreeMap::new();
    for dir in dirs {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => continue,
            Err(cause) => {
                warn!("Cannot read plugin directory {}: {cause}", dir.display());
                continue;
            }
        };
        for path in entries.filter_map(|entry| entry.ok().map(|entry| entry.path())) {
            if path
                .extension()
                .is_some_and(|extension| extension == "wasm")
            {
                if let Some(id) = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .filter(|id| !id.starts_with('.'))
                {
                    files.insert(id.to_owned(), path.clone());
                }
            }
        }
    }
    files
}

/// What a plugin may do, from its `[plugins.<id>]` table.
fn policy(table: Option<&Value>) -> Policy {
    Policy {
        allowed_hosts: allowed_hosts(table),
        ..Policy::default()
    }
}

/// `[plugins.<id>]` without the keys that configure Jellyswarrm.
fn plugin_settings(table: Option<&Value>) -> Option<Value> {
    table.map(|table| {
        let mut table = table.clone();
        if let Some(fields) = table.as_object_mut() {
            for key in HOST_KEYS {
                fields.remove(key);
            }
        }
        table
    })
}

async fn load_one(
    runtime: &Runtime,
    id: &str,
    wasm: &[u8],
    table: Option<&Value>,
    media: &MediaServices,
    session_key: &[u8],
) -> wasmtime::Result<Plugin> {
    let policy = policy(table);
    let plugin_settings = plugin_settings(table);
    let host: Arc<dyn Host> = Arc::new(ProxyHost::new(
        id,
        media.clone(),
        plugin_settings,
        session_key,
    ));
    // The file name is the ID the manifest must carry.
    runtime.load(id, wasm, host, policy).await
}

/// `allowed_hosts` if set; otherwise the hosts of the plugin's own `*_url`
/// settings (e.g. Moonfin's `seerr_url`), so a plugin can reach the services
/// it was pointed at and nothing else.
fn allowed_hosts(table: Option<&Value>) -> Vec<String> {
    let Some(fields) = table.and_then(Value::as_object) else {
        return Vec::new();
    };
    if let Some(hosts) = fields.get("allowed_hosts").and_then(Value::as_array) {
        return hosts
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    fields
        .iter()
        .filter(|(key, _)| key.ends_with("_url"))
        .filter_map(|(_, value)| url::Url::parse(value.as_str()?).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .filter_map(|url| {
            let host = url.host_str()?;
            Some(match url.port_or_known_default() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
        })
        .collect()
}

/// Why a plugin with `manifest` can't be loaded next to the core routes and
/// the other plugins in `loaded`.
pub(crate) fn clash(loaded: &WasmPlugins, manifest: &Manifest) -> Option<String> {
    for prefix in &manifest.handles {
        let root = prefix[1..].split('/').next().unwrap_or_default();
        if CORE_ROOTS
            .iter()
            .any(|core| core.eq_ignore_ascii_case(root))
        {
            return Some(format!("{prefix} is served by Jellyswarrm itself"));
        }
        for other in loaded
            .plugins
            .iter()
            .filter(|other| other.manifest().id != manifest.id)
        {
            if let Some(taken) = other
                .manifest()
                .handles
                .iter()
                .find(|taken| covers(taken, prefix) || covers(prefix, taken))
            {
                return Some(format!(
                    "{prefix} overlaps {taken}, handled by {}",
                    other.manifest().id
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::covers;

    #[test]
    fn plugins_may_reach_their_configured_services_unless_told_otherwise() {
        use super::allowed_hosts;
        use serde_json::json;
        assert_eq!(
            allowed_hosts(Some(&json!({
                "seerr_url": "http://seerr:5055/base",
                "other_url": "https://media.example",
                "greeting": "http://not-a-url-key",
            }))),
            ["media.example:443", "seerr:5055"]
        );
        assert_eq!(
            allowed_hosts(Some(
                &json!({ "seerr_url": "http://seerr", "allowed_hosts": ["a:1"] })
            )),
            ["a:1"]
        );
        assert!(allowed_hosts(None).is_empty());
    }

    #[test]
    fn prefixes_cover_whole_segments_case_insensitively() {
        assert!(covers("/Moonfin", "/Moonfin"));
        assert!(covers("/Moonfin", "/moonfin/Ping"));
        assert!(!covers("/Moonfin", "/MoonfinX"));
        assert!(!covers("/Moonfin", "/Moon"));
        assert!(!covers("/Moonfin", "/Möonfin"));
    }
}
