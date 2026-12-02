//! Loads and runs Jellyswarrm plugins compiled to WebAssembly components
//! (`wit/jellyswarrm-plugin.wit`, docs/plans/wasm-plugins.md).
//!
//! Each call gets a fresh instance from pre-linked components, with no
//! filesystem, environment or sockets, a memory cap, a deadline, and outgoing
//! HTTP limited to an allowlist. The plugin's [`Host`] answers the
//! `jellyswarrm:plugin/host` calls; Jellyswarrm's own credentials are removed
//! before the plugin sees a request.
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use http_body_util::BodyExt;
use jellyswarrm_plugin_api::{Caller, Host};
use wasmtime::{
    component::{Component, HasSelf, Linker, ResourceTable},
    Config, Engine, Result, Store, StoreLimitsBuilder,
};
use wasmtime_wasi::WasiCtx;
use wasmtime_wasi_http::{
    p2::{
        bindings::{http::types::Scheme, ProxyPre},
        body::HyperOutgoingBody,
    },
    Error as HttpError, WasiHttpCtx, WasiHttpView,
};

mod credentials;
mod manifest;
mod state;
#[cfg(feature = "testing")]
pub mod testing;

pub use manifest::{Conventions, Manifest, Route, WebInjection, WebLocation};
use state::{AllowList, State};

mod bindings {
    wasmtime::component::bindgen!({
        world: "plugin",
        path: "../../wit",
        imports: { default: async },
        exports: { default: async },
    });
}

/// The version of the `jellyswarrm:plugin` interface this host provides. A
/// plugin built for another version is rejected with a message saying so;
/// within `0.x`, versions with the same minor version are compatible.
pub const INTERFACE_VERSION: &str = "0.2.0";

const INTERFACE: &str = "jellyswarrm:plugin/";

/// How often the epoch advances; deadlines are counted in these ticks.
const EPOCH_TICK: Duration = Duration::from_millis(100);

/// What one plugin may do.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Outgoing HTTP targets, as `host` (any port) or `host:port`.
    pub allowed_hosts: Vec<String>,
    /// Upper bound for one call, including time spent in outgoing requests.
    pub timeout: Duration,
    /// Linear memory per instance, in bytes.
    pub max_memory: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            timeout: Duration::from_secs(30),
            max_memory: 64 * 1024 * 1024,
        }
    }
}

/// Compiles and links plugins. Cheap to clone; loaded plugins keep it alive.
#[derive(Clone)]
pub struct Runtime(Arc<RuntimeInner>);

struct RuntimeInner {
    engine: Engine,
    linker: Linker<State>,
    ticking: Arc<AtomicBool>,
    /// Compiled components by content, so loading the same file again (e.g.
    /// one test fixture after another) skips compilation.
    compiled: Mutex<HashMap<u64, Component>>,
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        self.ticking.store(false, Ordering::Relaxed);
    }
}

impl Runtime {
    pub fn new() -> Result<Self> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)?;
        wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker)?;
        bindings::Plugin::add_to_linker::<State, HasSelf<State>>(&mut linker, |state| state)?;

        // Advance the epoch so plugin code stuck in a loop hits its deadline.
        let ticking = Arc::new(AtomicBool::new(true));
        let (running, ticker) = (ticking.clone(), engine.clone());
        std::thread::Builder::new()
            .name("wasm-epoch".into())
            .spawn(move || {
                while running.load(Ordering::Relaxed) {
                    std::thread::sleep(EPOCH_TICK);
                    ticker.increment_epoch();
                }
            })?;
        Ok(Self(Arc::new(RuntimeInner {
            engine,
            linker,
            ticking,
            compiled: Mutex::default(),
        })))
    }

    /// Compile and link a component, then ask it for its manifest, which must
    /// carry `id`. `host` answers its calls, including the settings it needs
    /// to decide what to serve.
    pub async fn load(
        &self,
        id: &str,
        wasm: &[u8],
        host: Arc<dyn Host>,
        policy: Policy,
    ) -> Result<Plugin> {
        self.open(Some(id), wasm, host, policy).await
    }

    /// Check a component that isn't installed yet: it must be built for this
    /// host's interface, link, and report a valid manifest, whose ID it
    /// would be installed under.
    pub async fn inspect(
        &self,
        wasm: &[u8],
        host: Arc<dyn Host>,
        policy: Policy,
    ) -> Result<Manifest> {
        Ok(self.open(None, wasm, host, policy).await?.manifest)
    }

    async fn open(
        &self,
        expected: Option<&str>,
        wasm: &[u8],
        host: Arc<dyn Host>,
        policy: Policy,
    ) -> Result<Plugin> {
        let component = self.compile(wasm, expected.is_some())?;
        let interface = check_interface(&self.0.engine, &component)?;
        let pre = self.0.linker.instantiate_pre(&component).map_err(|cause| {
            if newer(&interface) {
                cause.context(format!(
                    "the plugin needs plugin interface {interface}, newer than this \
                     Jellyswarrm's {INTERFACE_VERSION}; update Jellyswarrm"
                ))
            } else {
                cause
            }
        })?;
        let metadata = bindings::PluginPre::new(pre.clone())?;
        let handler = ProxyPre::new(pre).ok();
        // Before the manifest is read, calls are attributed to the expected
        // ID, or to "new" for a plugin being inspected.
        let id = expected.unwrap_or("new");
        let mut plugin = Plugin {
            runtime: self.clone(),
            handler,
            host,
            policy: Arc::new(policy),
            manifest: Manifest {
                id: id.to_owned(),
                ..Manifest::default()
            },
            id: id.into(),
        };
        let manifest = plugin.describe(&metadata).await?;
        manifest.validate().map_err(wasmtime::Error::msg)?;
        if expected.is_some_and(|id| manifest.id != id) {
            wasmtime::bail!("the manifest's id {:?} isn't {id:?}", manifest.id);
        }
        if !manifest.handles.is_empty() && plugin.handler.is_none() {
            wasmtime::bail!(
                "the manifest lists handled prefixes, but the component exports no wasi:http/incoming-handler"
            );
        }
        plugin.manifest = manifest;
        Ok(plugin)
    }
}

/// The `jellyswarrm:plugin` version the component was built for, if it is
/// one this host can run.
fn check_interface(engine: &Engine, component: &Component) -> Result<String> {
    let ty = component.component_type();
    let names = ty
        .imports(engine)
        .map(|(name, _)| name)
        .chain(ty.exports(engine).map(|(name, _)| name))
        .filter_map(|name| name.strip_prefix(INTERFACE))
        .collect::<Vec<_>>();
    if !names
        .iter()
        .any(|name| name.split('@').next() == Some("metadata"))
    {
        wasmtime::bail!("not a Jellyswarrm plugin: it doesn't export {INTERFACE}metadata");
    }
    let mut version = None;
    for name in names {
        let found = name.split_once('@').map_or("", |(_, version)| version);
        if !compatible(found) {
            wasmtime::bail!(
                "built for plugin interface {}, but this Jellyswarrm provides {INTERFACE_VERSION}{}",
                if found.is_empty() { "without a version" } else { found },
                if newer(found) { "; update Jellyswarrm" } else { "; the plugin needs an update" },
            );
        }
        version.get_or_insert(found);
    }
    Ok(version.unwrap_or_default().to_owned())
}

/// `(major, minor, patch)` of a plain `x.y.z` version.
fn semver(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(str::parse::<u64>);
    let version = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    parts.next().is_none().then_some(version)
}

/// Semver-compatible with [`INTERFACE_VERSION`]: same major, and for `0.x`
/// the same minor.
fn compatible(version: &str) -> bool {
    let (Some(ours), Some(theirs)) = (semver(INTERFACE_VERSION), semver(version)) else {
        return false;
    };
    ours.0 == theirs.0 && (ours.0 != 0 || ours.1 == theirs.1)
}

fn newer(version: &str) -> bool {
    matches!(
        (semver(version), semver(INTERFACE_VERSION)),
        (Some(theirs), Some(ours)) if theirs > ours
    )
}

impl Runtime {
    fn compile(&self, wasm: &[u8], cache: bool) -> Result<Component> {
        match wasm.get(..8) {
            Some([0, b'a', b's', b'm', 0x0d, 0, 0x01, 0]) => {}
            Some([0, b'a', b's', b'm', 0x01, 0, 0, 0]) => wasmtime::bail!(
                "this is a core WebAssembly module, not a component; build the plugin for wasm32-wasip2"
            ),
            _ => wasmtime::bail!("not a WebAssembly component"),
        }
        if !cache {
            return Component::new(&self.0.engine, wasm);
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        wasm.hash(&mut hasher);
        let key = hasher.finish();
        if let Some(component) = self.0.compiled.lock().unwrap().get(&key) {
            return Ok(component.clone());
        }
        let component = Component::new(&self.0.engine, wasm)?;
        self.0
            .compiled
            .lock()
            .unwrap()
            .insert(key, component.clone());
        Ok(component)
    }
}

/// A loaded plugin. Every call runs in its own instance.
pub struct Plugin {
    runtime: Runtime,
    handler: Option<ProxyPre<State>>,
    host: Arc<dyn Host>,
    policy: Arc<Policy>,
    manifest: Manifest,
    /// The expected ID, known before the manifest is read.
    id: Arc<str>,
}

impl Plugin {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Whether requests under the manifest's `handles` prefixes go to it.
    pub fn serves_http(&self) -> bool {
        self.handler.is_some() && !self.manifest.handles.is_empty()
    }

    fn store(&self, caller: Option<Caller>) -> Store<State> {
        let mut store = Store::new(
            &self.runtime.0.engine,
            State {
                // Nothing inherited: no env, args, stdio, files or sockets.
                wasi: WasiCtx::builder().build(),
                http: WasiHttpCtx::new(),
                table: ResourceTable::new(),
                hooks: AllowList(self.policy.clone()),
                limits: StoreLimitsBuilder::new()
                    .memory_size(self.policy.max_memory)
                    .build(),
                host: self.host.clone(),
                caller,
                plugin_id: self.id.clone(),
            },
        );
        store.limiter(|state| &mut state.limits);
        let ticks = self.policy.timeout.as_millis() / EPOCH_TICK.as_millis();
        store.set_epoch_deadline(u64::try_from(ticks).unwrap_or(u64::MAX).max(1));
        store
    }

    async fn describe(&self, metadata: &bindings::PluginPre<State>) -> Result<Manifest> {
        let mut store = self.store(None);
        let call = async {
            let instance = metadata.instantiate_async(&mut store).await?;
            instance
                .jellyswarrm_plugin_metadata()
                .call_describe(&mut store)
                .await
        };
        let manifest = tokio::time::timeout(self.policy.timeout, call)
            .await
            .map_err(|_| wasmtime::format_err!("describe exceeded {:?}", self.policy.timeout))??;
        Ok(manifest.into())
    }

    /// Serve one request with the plugin's HTTP handler. The caller is
    /// resolved from the request's credentials, which are then removed.
    pub async fn handle<B>(
        &self,
        request: hyper::Request<B>,
    ) -> Result<hyper::Response<HyperOutgoingBody>>
    where
        B: hyper::body::Body<Data = hyper::body::Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        let Some(handler) = self.handler.clone() else {
            wasmtime::bail!("plugin {} has no HTTP handler", self.manifest.id);
        };
        let (mut parts, body) = request.into_parts();
        let caller = self
            .host
            .caller(&parts)
            .await
            .map_err(|error| wasmtime::format_err!("resolving the caller failed: {error}"))?;
        credentials::strip(&mut parts);
        let body = body.map_err(|error| {
            tracing::debug!("Request body failed: {error}");
            HttpError::HttpProtocolError
        });

        let mut store = self.store(caller);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let request = store
            .data_mut()
            .http()
            .new_incoming_request(Scheme::Http, hyper::Request::from_parts(parts, body))?;
        let out = store.data_mut().http().new_response_outparam(sender)?;
        let timeout = self.policy.timeout;
        // Keeps the epoch ticker running while the call does.
        let runtime = self.runtime.clone();
        // The guest may keep streaming the body after sending headers. The
        // epoch deadline only fires while guest code runs; this wall-clock
        // limit also covers time spent waiting on host calls such as
        // outgoing HTTP.
        let task = tokio::task::spawn(async move {
            let _runtime = runtime;
            let run = async {
                let proxy = handler.instantiate_async(&mut store).await?;
                proxy
                    .wasi_http_incoming_handler()
                    .call_handle(store, request, out)
                    .await
            };
            tokio::time::timeout(timeout, run)
                .await
                .map_err(|_| wasmtime::format_err!("plugin exceeded its {timeout:?} limit"))?
        });
        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(Ok(response))) => Ok(response),
            Ok(Ok(Err(code))) => Err(wasmtime::format_err!("plugin answered with error {code:?}")),
            // The guest returned or was stopped without setting a response.
            Ok(Err(_)) => match task.await {
                Ok(Ok(())) => Err(wasmtime::format_err!("plugin set no response")),
                Ok(Err(error)) => Err(error),
                Err(join) => Err(wasmtime::format_err!("plugin task failed: {join}")),
            },
            Err(_) => {
                task.abort();
                Err(wasmtime::format_err!(
                    "plugin exceeded its {timeout:?} limit"
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_version_matches_the_wit_package() {
        let wit = include_str!("../../../wit/jellyswarrm-plugin.wit");
        assert!(wit.contains(&format!("package jellyswarrm:plugin@{INTERFACE_VERSION};")));
    }

    #[test]
    fn compatible_versions_follow_semver() {
        assert!(compatible(INTERFACE_VERSION));
        let (major, minor, patch) = semver(INTERFACE_VERSION).unwrap();
        assert!(compatible(&format!("{major}.{minor}.{}", patch + 1)));
        assert!(!compatible(&format!("{major}.{}.0", minor + 1)));
        assert!(!compatible(&format!("{}.0.0", major + 1)));
        assert!(!compatible(""));
        assert!(!compatible("0.1"));
        assert!(newer(&format!("{major}.{}.0", minor + 1)));
        assert!(!newer("0.0.1"));
    }
}
