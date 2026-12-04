//! Plugins are WebAssembly components (`wit/jellyswarrm-plugin.wit`), loaded
//! at startup from the plugin directories. A plugin that isn't loaded
//! contributes no routes and no ID rules, so its requests take normal
//! routing; the core keeps no plugin-specific fallbacks.
mod conventions;
mod host;
pub(crate) mod install;
pub(crate) mod routes;
pub(crate) mod wasm;

pub(crate) use conventions::{ActiveConventions, IdRules};
