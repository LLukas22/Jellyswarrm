//! What Jellyswarrm provides to its WebAssembly plugins, on the host side.
//!
//! Plugins themselves are written against `wit/jellyswarrm-plugin.wit` (in
//! Rust, with `plugins/sdk`). The WebAssembly host (`jellyswarrm-wasm-host`)
//! answers their calls through a [`Host`]: the signed-in [`Caller`], settings,
//! server name, URL prefix and encrypted per-user values. The proxy implements
//! [`Host`] over its own services; [`testing::TestHost`] (feature `testing`)
//! is an in-memory one for tests.
mod host;
#[cfg(feature = "testing")]
pub mod testing;

pub use host::{Caller, CredentialKind, Host, HostError, SecretRevision, UserSecret};

/// HTTP method of a proxied route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

/// Existing proxy behaviour a plugin's proxied route delegates to. Grows only
/// when a plugin needs another one; the proxy maps every variant to a handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    /// Same as the catch-all: pick the backend that owns the request's IDs,
    /// translate the request and the response, and stream the body back.
    Forward,
    /// An item-scoped list from the owning backend, without merging media
    /// versions (the proxy's handler for `/Items/{id}/Similar` and friends).
    ItemList,
}
