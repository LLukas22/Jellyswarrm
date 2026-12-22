//! Catalog workflows. Start with [`read`]: it answers from the index or picks
//! the fallback. [`sources`] decides which backends a listing reads, [`build`]
//! builds a listing that is not cached, and [`snapshots`] keeps it and shares
//! one build between readers.
//!
//! What a query means, how listings are stored and how the index answers from
//! them is the `jellyswarrm-catalog` crate, which knows nothing of servers or
//! requests. See `../../DATA_FLOW.md`.
mod build;
mod changes;
mod disk_cache;
mod episode_queue;
mod fetch;
mod filters;
mod item_lookup;
mod library_root;
mod media_reconciliation;
mod merge;
mod postprocessing;
pub(crate) mod preload;
pub(crate) mod read;
#[cfg(test)]
mod reliability_tests;
mod request_policy;
#[cfg(test)]
mod scale_tests;
pub(crate) mod scan;
mod shared_items;
#[cfg(test)]
mod snapshot_tests;
pub(crate) mod snapshots;
mod sources;
#[cfg(test)]
mod tests;
use crate::error::ApplicationError;

pub(crate) use read::{
    get_catalog, get_filters, get_item_counts, get_live_tv_programs, get_media_folders,
    get_show_children, try_index,
};

/// A catalog answer. Pages of cached listings arrive as finished JSON text, so
/// serving them builds no JSON tree.
pub(crate) enum CatalogResponse {
    Json(serde_json::Value),
    Encoded(hyper::body::Bytes),
}

impl CatalogResponse {
    pub(crate) fn into_json(self) -> Result<serde_json::Value, ApplicationError> {
        match self {
            Self::Json(value) => Ok(value),
            Self::Encoded(json) => {
                serde_json::from_slice(&json).map_err(ApplicationError::Serialization)
            }
        }
    }
}

impl From<serde_json::Value> for CatalogResponse {
    fn from(value: serde_json::Value) -> Self {
        Self::Json(value)
    }
}

/// Run CPU-bound work off the async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApplicationError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ApplicationError::Internal(error.into()))
}

/// [`blocking`] for `large` work. The rest is not worth the thread switch.
async fn offload<T: Send + 'static>(
    large: bool,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApplicationError> {
    if large {
        blocking(work).await
    } else {
        Ok(work())
    }
}

/// The entry points as JSON trees, for tests that inspect responses.
#[cfg(test)]
pub(crate) mod as_json {
    use super::*;
    use crate::media::scope::{MediaCatalogScope, MediaScopeKind};
    use crate::request::ClientRequest;
    use crate::services::Services;
    use sources::{CatalogFetchTarget, Combine, Sources};

    pub(crate) async fn get_catalog(
        state: &Services,
        preprocessed: ClientRequest,
    ) -> Result<serde_json::Value, ApplicationError> {
        super::get_catalog(state, preprocessed).await?.into_json()
    }

    pub(crate) async fn get_show_children(
        state: &Services,
        preprocessed: ClientRequest,
    ) -> Result<serde_json::Value, ApplicationError> {
        super::get_show_children(state, preprocessed)
            .await?
            .into_json()
    }

    pub(crate) async fn get_live_tv_programs(
        state: &Services,
        preprocessed: ClientRequest,
    ) -> Result<serde_json::Value, ApplicationError> {
        super::get_live_tv_programs(state, preprocessed)
            .await?
            .into_json()
    }

    pub(crate) async fn get_virtual_library_items(
        state: &Services,
        preprocessed: ClientRequest,
        scope: String,
        targets: Vec<CatalogFetchTarget>,
        skipped: usize,
    ) -> Result<serde_json::Value, ApplicationError> {
        let combine = Combine::Copies { scope, show: None };
        get_merged(state, preprocessed, targets, skipped, combine).await
    }

    async fn get_merged(
        state: &Services,
        request: ClientRequest,
        targets: Vec<CatalogFetchTarget>,
        skipped: usize,
        combine: Combine,
    ) -> Result<serde_json::Value, ApplicationError> {
        let sources = Sources {
            targets,
            skipped,
            combine,
        };
        let query = request.catalog_query();
        read::serve_listing(state, request, query, sources)
            .await?
            .into_json()
    }

    pub(crate) async fn get_aggregate_show_items(
        state: &Services,
        preprocessed: ClientRequest,
        aggregate_id: String,
        targets: Vec<CatalogFetchTarget>,
        skipped: usize,
    ) -> Result<serde_json::Value, ApplicationError> {
        let scope = MediaCatalogScope {
            kind: MediaScopeKind::Aggregate,
            viewer: preprocessed.context.viewer_key(),
            resource_id: &aggregate_id,
        };
        let combine = Combine::Copies {
            scope: scope.to_string(),
            show: Some(aggregate_id.clone()),
        };
        get_merged(state, preprocessed, targets, skipped, combine).await
    }
}
