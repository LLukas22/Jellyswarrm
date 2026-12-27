//! Jellyswarrm presents several Jellyfin servers as one.
//!
//! Every client request takes the same four steps:
//!
//! ```text
//! request    who sent it, what it asks for, which backend it belongs to
//! router     the table of routes: which handler answers it
//! handlers   what happens: ask a backend, the index, or the proxy's own state
//! response   how the result, or an error, is written back
//! ```
//!
//! Behind that, two modules make browsing fast:
//!
//! ```text
//! backends --> indexer    a copy of each library, kept up to date in the background
//!              index      each viewer's listings, built from those copies
//!              handlers   ask the index first, and a backend only for the rest
//! ```
//!
//! ARCHITECTURE.md describes the rest.

// The path of a request.
mod error;
mod handlers;
mod request;
mod response;
mod router;

// Browsing: what the backends have, each viewer's listings of it, and one
// item's full document.
mod details;
mod index;
mod indexer;

// What handlers work with. `services` bundles it.
mod auth;
mod bandwidth;
mod client_sessions;
mod libraries;
mod media;
mod playback;
mod servers;
mod services;
mod statistics;
mod syncplay;

// Talking to backends.
mod protocol;
mod translation;
mod upstream;

// The management pages.
mod ui;

// Startup, settings and storage.
mod config;
mod domain;
mod persistence;
mod startup;

#[cfg(test)]
#[path = "../tests/http/mod.rs"]
mod http_tests;
#[cfg(test)]
mod test_support;

/// Run the Jellyswarrm server until shutdown.
///
/// Requires a Tokio runtime. Initializes process-wide logging, loads configuration,
/// connects to the database, and starts the HTTP listener and background services.
/// Call once per process.
///
/// ```no_run
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     jellyswarrm_proxy::run().await
/// }
/// ```
pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    startup::run().await
}
