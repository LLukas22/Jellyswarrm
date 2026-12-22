//! Application workflows shared by HTTP adapters and future background callers.
//! See [the architecture map](../../ARCHITECTURE.md) for ownership and request paths.
pub(crate) mod accounts;
pub(crate) mod admin;
pub(crate) mod bandwidth;
pub(crate) mod catalog;
pub(crate) mod client_sessions;
pub(crate) mod details;
pub(crate) mod error;
pub(crate) mod forwarding;
pub(crate) mod library_views;
pub(crate) mod media_services;
pub(crate) mod playback;
pub(crate) mod quick_connect;
pub(crate) mod request;
pub(crate) mod server_mappings;
pub(crate) mod syncplay;

/// Run CPU-bound work off the async workers.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, error::ApplicationError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| error::ApplicationError::Internal(error.into()))
}

/// [`blocking`] for `large` work. The rest is not worth the thread switch.
pub(crate) async fn offload<T: Send + 'static>(
    large: bool,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, error::ApplicationError> {
    if large {
        blocking(work).await
    } else {
        Ok(work())
    }
}
