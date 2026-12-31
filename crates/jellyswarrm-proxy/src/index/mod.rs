//! Catalog workflows. Start with [`read`]: it answers from the index or picks
//! the fallback. [`sources`] decides which backends a listing reads, [`build`]
//! builds a listing that is not cached, and [`snapshots`] keeps it and shares
//! one build between readers. Everybody with the same access uses the same
//! listing, with their own watched state on top ([`shared`]).
//!
//! `jellyswarrm-index` selects rows from authorized library copies and maps
//! viewer progress onto the merged rows. `jellyswarrm-catalog` stores listings
//! and answers searches on them. See `../../DATA_FLOW.md`.
mod build;
mod episode_queue;
mod fetch;
mod filters;
pub(crate) mod inventory;
mod item_lookup;
mod library_root;
mod media_reconciliation;
mod merge;
mod postprocessing;
pub(crate) mod read;
#[cfg(test)]
mod reliability_tests;
pub(crate) mod report;
mod request_policy;
#[cfg(test)]
mod scale_tests;
mod shared;
#[cfg(test)]
mod snapshot_tests;
pub(crate) mod snapshots;
mod sources;
#[cfg(test)]
mod tests;
use crate::error::ApplicationError;

pub(crate) use library_root::publish_ancestors;
pub(crate) use read::{
    exceeds_limits, get_catalog, get_filters, get_item_counts, get_live_tv_programs,
    get_media_folders, get_named_listing, get_show_children, get_user_views, hidden_views,
    try_index,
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

/// The entry points as JSON trees, for tests that inspect responses.
#[cfg(test)]
pub(crate) mod as_json {
    use super::*;
    use crate::media::scope::MediaScopeKind;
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
        let combine = Combine::Copies {
            scope,
            show: None,
            home: None,
        };
        get_merged(state, preprocessed, targets, skipped, combine).await
    }

    /// Like a listing that searches use, whatever the settings for browsing are.
    pub(crate) async fn get_search_inventory(state: &Services, request: ClientRequest) {
        let query = request.catalog_query();
        let plan = sources::resolve_plan(state, &request, &query, true).await;
        let Ok(sources::CatalogPlan::Listing(sources)) = plan else {
            panic!("no listing");
        };
        let listing = read::serve_listing(state, request, query, sources).await;
        listing.unwrap();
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
        let combine = Combine::Copies {
            scope: MediaScopeKind::Aggregate.key(&aggregate_id),
            show: Some(aggregate_id),
            home: None,
        };
        get_merged(state, preprocessed, targets, skipped, combine).await
    }
}
