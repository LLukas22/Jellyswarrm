//! Catalog workflows. Start with [`read`]: it answers from the index or picks
//! the fallback. A listing that is not cached is built by [`build`],
//! or by [`merge`] if it merges copies, and
//! [`snapshots`] keeps it and shares one build between readers.
//!
//! What a query means, how listings are stored and how the index answers from
//! them is the `jellyswarrm-catalog` crate, which knows nothing of servers or
//! requests. See `../../../DATA_FLOW.md`; dependencies come from
//! `application::media_services`.
use crate::application::error::ApplicationError;

mod build;
mod changes;
mod disk_cache;
mod episode_queue;
mod fetch;
mod filters;
mod item_lookup;
mod library_resolution;
mod library_root;
mod media_reconciliation;
mod merge;
mod postprocessing;
pub(crate) mod preload;
mod query;
pub(crate) mod read;
mod request_policy;
pub(crate) mod scan;
mod shared_items;
pub(crate) mod snapshots;

pub(crate) use read::{
    get_catalog, get_filters, get_live_tv_programs, get_media_folders, get_show_children,
};

use jellyswarrm_catalog::CatalogEndpoint;

pub(super) fn is_library_root(url: &url::Url) -> bool {
    CatalogEndpoint::from_url(url).is_library_root() || CatalogEndpoint::lists_viewer_root(url)
}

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

/// The entry points as JSON trees, for tests that inspect responses.
#[cfg(test)]
pub(crate) mod as_json {
    use super::*;
    use crate::application::{media_services::MediaServices, request::input::OperationRequest};
    use library_resolution::CatalogFetchTarget;

    pub(crate) async fn get_catalog(
        state: &MediaServices,
        preprocessed: OperationRequest,
    ) -> Result<serde_json::Value, ApplicationError> {
        super::get_catalog(state, preprocessed).await?.into_json()
    }

    pub(crate) async fn get_show_children(
        state: &MediaServices,
        preprocessed: OperationRequest,
    ) -> Result<serde_json::Value, ApplicationError> {
        super::get_show_children(state, preprocessed)
            .await?
            .into_json()
    }

    pub(crate) async fn get_live_tv_programs(
        state: &MediaServices,
        preprocessed: OperationRequest,
    ) -> Result<serde_json::Value, ApplicationError> {
        super::get_live_tv_programs(state, preprocessed)
            .await?
            .into_json()
    }

    pub(crate) async fn get_virtual_library_items(
        state: &MediaServices,
        preprocessed: OperationRequest,
        catalog_scope_key: String,
        targets: Vec<CatalogFetchTarget>,
        skipped_targets: usize,
    ) -> Result<serde_json::Value, ApplicationError> {
        read::get_reconciled(
            state,
            preprocessed.catalog_query(),
            preprocessed,
            catalog_scope_key,
            targets,
            skipped_targets,
            None,
        )
        .await?
        .into_json()
    }

    pub(crate) async fn get_aggregate_show_items(
        state: &MediaServices,
        preprocessed: OperationRequest,
        aggregate_id: String,
        targets: Vec<CatalogFetchTarget>,
        skipped_targets: usize,
    ) -> Result<serde_json::Value, ApplicationError> {
        read::get_aggregate_show_items(
            state,
            preprocessed.catalog_query(),
            preprocessed,
            aggregate_id,
            targets,
            skipped_targets,
        )
        .await?
        .into_json()
    }
}

#[cfg(test)]
mod reliability_tests;
#[cfg(test)]
mod scale_tests;
#[cfg(test)]
mod snapshot_tests;
#[cfg(test)]
mod tests;
