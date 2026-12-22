//! Build the listing a read could not find: scan the sources, put their rows
//! in order and finish the listing for the snapshot cache. [`super::merge`]
//! does the same for listings that merge copies.
//!
//! [`super::read`] decides which listing a request needs and whether it is
//! already cached; [`super::snapshots`] runs one build per listing and keeps
//! the result. Builds of the same scope share it.
use super::{
    fetch::{fetch_rows, FetchMode, FetchedCatalog},
    library_resolution::CatalogFetchTarget,
    library_root,
    merge::RowReader,
    postprocessing::interleave_sources,
    request_policy::CatalogRequestPolicy,
    snapshots::{SnapshotBody, SnapshotResponse},
};
use crate::application::{
    blocking, error::ApplicationError, media_services::MediaServices,
    request::input::OperationRequest,
};
use jellyswarrm_catalog::{ItemNamePolicy, ResponseShape, SortKey, StoredListing};
use std::sync::Arc;

/// How an interleaved listing is built.
pub(super) struct Interleaved {
    /// The library root, which groups folders.
    pub(super) root: bool,
    /// Group the root's folders automatically.
    pub(super) automatic: bool,
    /// One library of one server, which keeps its original names.
    pub(super) singleton: bool,
}

/// Combine `targets` side by side, without merging copies.
pub(super) async fn interleaved(
    state: &MediaServices,
    request: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
    policy: CatalogRequestPolicy,
    skipped_targets: usize,
    kind: Interleaved,
) -> Result<SnapshotResponse, ApplicationError> {
    if kind.root {
        return library_root::build(state, request, targets, policy, kind.automatic).await;
    }
    let names = if kind.singleton {
        ItemNamePolicy::Preserve
    } else {
        name_policy(state).await
    };
    let store_revision = state.catalog_snapshots.store_revision();
    let policy = Arc::new(policy);
    let reader = Arc::new(RowReader {
        policy: policy.clone(),
        names,
        merging: None,
    });
    let FetchedCatalog {
        server_items,
        response_shape,
        report,
    } = fetch_rows(
        state,
        &request.original_request,
        targets,
        FetchMode::Listing,
        skipped_targets,
        &reader,
    )
    .await?;
    let mut listing = StoredListing::new(state.catalog_snapshots.item_store());
    // Sorting and indexing can take seconds on large inventories.
    blocking(move || {
        let rows = server_items
            .into_iter()
            .map(|source| {
                let source = source.server_items;
                let start = listing.len();
                listing.append(source.listing);
                (start..).zip(source.keys).collect()
            })
            .collect();
        let rows = interleave_sources(rows, |(_, key): &(_, SortKey)| key.is_live_tv_view());
        SnapshotResponse {
            response: SnapshotBody::Stored(finish(
                listing,
                rows,
                &policy,
                policy.episode_start_id.as_deref(),
                response_shape,
                Some(store_revision),
            )),
            report,
        }
    })
    .await
}

pub(super) async fn name_policy(state: &MediaServices) -> ItemNamePolicy {
    if state.config.read().await.include_server_name_in_media {
        ItemNamePolicy::IncludeServerName
    } else {
        ItemNamePolicy::Preserve
    }
}

/// Order the collected `rows`, apply the window the build itself is limited
/// to and index them if the listing can answer other reads.
pub(super) fn finish(
    listing: StoredListing,
    mut rows: Vec<(usize, SortKey)>,
    policy: &CatalogRequestPolicy,
    start_id: Option<&str>,
    shape: ResponseShape,
    store_revision: Option<u64>,
) -> StoredListing {
    let total = policy.sort.arrange(&mut rows, start_id, policy.pagination);
    listing.finish(rows, total, shape, policy.search.clone(), store_revision)
}
