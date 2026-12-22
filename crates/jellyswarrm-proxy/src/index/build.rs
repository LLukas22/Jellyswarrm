//! Build the listing a read could not find: scan the sources, put their rows
//! in order and finish the listing for the snapshot cache. Listings that merge
//! copies are built in [`super::merge`], the library root in
//! [`super::library_root`].
//!
//! [`super::read`] decides which listing a request needs and whether it is
//! already cached; [`super::snapshots`] runs one build per listing and keeps
//! the result.
use std::sync::Arc;

use jellyswarrm_catalog::{ItemNamePolicy, ResponseShape, SortKey, StoredListing};

use crate::{
    error::ApplicationError,
    index::{
        blocking,
        fetch::{fetch_rows, Fetched},
        library_root,
        merge::{self, RowReader},
        postprocessing::interleave_sources,
        request_policy::CatalogRequestPolicy,
        snapshots::{SnapshotBody, SnapshotResponse},
        sources::{Combine, Sources},
    },
    request::ClientRequest,
    services::Services,
};

pub(super) async fn listing(
    state: &Services,
    request: ClientRequest,
    sources: Sources,
    policy: CatalogRequestPolicy,
) -> Result<SnapshotResponse, ApplicationError> {
    let names = match &sources.combine {
        Combine::Root { automatic } => {
            let automatic = *automatic;
            return library_root::build(state, request, sources, policy, automatic).await;
        }
        Combine::Copies { scope, show } => {
            let (scope, show) = (scope.clone(), show.clone());
            return merge::build(state, request, sources, scope, show, policy).await;
        }
        Combine::Owner => ItemNamePolicy::Preserve,
        Combine::Interleave => name_policy(state).await,
    };
    let store_revision = state.catalog_snapshots.store.revision();
    let policy = Arc::new(policy);
    let reader = Arc::new(RowReader {
        policy: policy.clone(),
        names,
        merging: None,
    });
    let Fetched {
        sources,
        shape,
        report,
    } = fetch_rows(state, &request.http, sources, &reader).await?;
    let mut listing = StoredListing::new(state.catalog_snapshots.store.clone());
    // Sorting and indexing can take seconds on large inventories.
    blocking(move || {
        let rows = sources
            .into_iter()
            .map(|source| {
                let start = listing.len();
                listing.append(source.items.listing);
                (start..).zip(source.items.keys).collect()
            })
            .collect();
        let rows = interleave_sources(rows, |(_, key): &(_, SortKey)| key.is_live_tv_view());
        let start_id = policy.episode_start_id.as_deref();
        let revision = Some(store_revision);
        SnapshotResponse {
            response: SnapshotBody::Stored(finish(
                listing, rows, &policy, start_id, shape, revision,
            )),
            report,
        }
    })
    .await
}

pub(super) async fn name_policy(state: &Services) -> ItemNamePolicy {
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
