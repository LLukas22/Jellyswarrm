//! Write Jellyswarrm plugins in Rust.
//!
//! A plugin is a WebAssembly component (`wasm32-wasip2`) for the WIT world
//! in `wit/jellyswarrm-plugin.wit`. This crate holds the generated bindings
//! and wraps the host calls:
//!
//! - [`Plugin`] and [`export_plugin!`]: describe the plugin with a
//!   [`Manifest`].
//! - [`caller`], [`settings`], [`server_name`], [`url_prefix`]: what
//!   Jellyswarrm tells the plugin about the current request.
//! - [`secrets`]: encrypted values per signed-in user.
//! - With the `axum` feature: [`Caller`] as an extractor, and
//!   [`lowercase_routes!`] for the same route spellings Jellyswarrm's own
//!   routes accept (as written and lowercased). It logs each route with
//!   `tracing::debug!`, so a plugin using it depends on `tracing`.
//!
//! A plugin that serves HTTP also exports `wasi:http/incoming-handler`,
//! usually through `wstd-axum`:
//!
//! ```ignore
//! use axum::{routing::get, Router};
//! use jellyswarrm_plugin_sdk::{export_plugin, Caller, Manifest, Plugin};
//!
//! struct Hello;
//!
//! impl Plugin for Hello {
//!     fn describe() -> Manifest {
//!         Manifest::new("hello", "Hello").handle("/Hello")
//!     }
//! }
//!
//! export_plugin!(Hello);
//!
//! #[wstd_axum::http_server]
//! fn main() -> Router {
//!     Router::new().route("/Hello/me", get(|caller: Caller| async move { caller.user_name }))
//! }
//! ```
//!
//! Build with `cargo build --release --target wasm32-wasip2`; the file name of
//! the `.wasm` must be the manifest's ID. Outgoing HTTP (`wstd::http::Client`)
//! only reaches hosts the admin allowed in `[plugins.<id>] allowed_hosts`.
//!
//! The host calls only work inside Jellyswarrm. Test a plugin as a built
//! component with `jellyswarrm_wasm_host::testing::Harness`.

#[doc(hidden)]
pub mod bindings {
    wit_bindgen::generate!({
        world: "plugin",
        path: "../../wit",
        pub_export_macro: true,
        export_macro_name: "export_plugin",
        default_bindings_module: "jellyswarrm_plugin_sdk::bindings",
        additional_derives: [PartialEq, Eq],
    });
}

pub mod secrets;

/// Write to Jellyswarrm's log, tagged with the plugin's ID. `tracing` output
/// inside a plugin goes nowhere; use these. Never log credentials, cookies or
/// configured URLs.
pub mod log {
    use crate::bindings::jellyswarrm::plugin::host::{self, Level};

    pub fn error(message: &str) {
        host::log(Level::Error, message);
    }
    pub fn warn(message: &str) {
        host::log(Level::Warn, message);
    }
    pub fn info(message: &str) {
        host::log(Level::Info, message);
    }
    pub fn debug(message: &str) {
        host::log(Level::Debug, message);
    }
}

/// `export_plugin!(MyPlugin)`: export `MyPlugin`'s [`Plugin`] implementation.
pub use bindings::export_plugin;
/// Implement it to describe the plugin, then call [`export_plugin!`].
pub use bindings::exports::jellyswarrm::plugin::metadata::Guest as Plugin;
use bindings::jellyswarrm::plugin::host;
pub use bindings::jellyswarrm::plugin::types::{
    Behavior, Caller, Conventions, Credential, Manifest, Method, ProxiedRoute, WebInjection,
    WebLocation,
};
#[cfg(feature = "axum")]
pub use jellyswarrm_macros::lowercase_routes;

impl Manifest {
    /// A plugin with no ID rules, proxied routes, handled prefixes or web
    /// injections.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            conventions: Conventions::default(),
            proxied_routes: Vec::new(),
            handles: Vec::new(),
            web_injections: Vec::new(),
        }
    }

    /// Serve requests under `prefix` (e.g. `"/Moonfin"`) with the plugin's
    /// HTTP handler.
    pub fn handle(mut self, prefix: impl Into<String>) -> Self {
        self.handles.push(prefix.into());
        self
    }

    pub fn conventions(mut self, conventions: Conventions) -> Self {
        self.conventions = conventions;
        self
    }

    pub fn proxied_route(mut self, route: ProxiedRoute) -> Self {
        self.proxied_routes.push(route);
        self
    }

    /// Add `html` to the web client's `index.html`, before `</head>` or
    /// `</body>`.
    pub fn inject(mut self, location: WebLocation, html: impl Into<String>) -> Self {
        self.web_injections.push(WebInjection {
            location,
            html: html.into(),
        });
        self
    }
}

// A generated type: deriving would mean deriving on every WIT type.
#[allow(clippy::derivable_impls)]
impl Default for Conventions {
    fn default() -> Self {
        Self {
            media_id_path_tags: Vec::new(),
            user_id_path_tags: Vec::new(),
            media_id_array_fields: Vec::new(),
            media_id_map_key_fields: Vec::new(),
        }
    }
}

impl Caller {
    /// Signed in with a login rather than a read-only API key. Check it
    /// before acting on the user's behalf, e.g. with their stored session.
    pub fn is_login(&self) -> bool {
        self.credential == Credential::Login
    }
}

/// The signed-in user of the current request. Jellyswarrm resolves it and
/// removes its own credentials before the plugin sees the request.
pub fn caller() -> Option<Caller> {
    host::current_caller()
}

/// The plugin's `[plugins.<id>]` table as `T`; `Ok(None)` without one.
/// Use `#[serde(deny_unknown_fields)]` so misspelled keys are reported.
pub fn settings<T: serde::de::DeserializeOwned>() -> Result<Option<T>, serde_json::Error> {
    host::settings()
        .map(|settings| serde_json::from_str(&settings))
        .transpose()
}

/// The configured server name.
pub fn server_name() -> String {
    host::server_name()
}

/// The URL prefix Jellyswarrm is served under, without slashes.
pub fn url_prefix() -> Option<String> {
    host::url_prefix()
}

#[cfg(feature = "axum")]
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Caller {
    type Rejection = axum::http::StatusCode;

    /// Requires a signed-in user; answers 401 otherwise.
    async fn from_request_parts(
        _parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        caller().ok_or(axum::http::StatusCode::UNAUTHORIZED)
    }
}
