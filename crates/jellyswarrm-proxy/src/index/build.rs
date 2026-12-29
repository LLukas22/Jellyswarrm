//! Build the listing a read could not find: get the rows of its sources, put
//! them in order and finish the listing for the snapshot cache. Rows of copies
//! are merged in [`super::merge`], the library root is built in
//! [`super::library_root`].
//!
//! If the library index holds all sources, the listing is the same for everybody
//! with the same access and built only once ([`super::shared`]).
//!
//! [`super::read`] decides which listing a request needs and whether it is
//! already cached; [`super::snapshots`] runs one build per listing and keeps
//! the result.
use std::sync::Arc;

use jellyswarrm_catalog::{ItemList, ItemNamePolicy, ResponseShape, SortKey, StoredListing};
use jellyswarrm_index::{Copies, RowMap};

use crate::{
    error::ApplicationError,
    index::{
        fetch::{address, fetch_rows, Fetched},
        inventory, library_root,
        merge::{self, Merging, RowReader, Rows},
        postprocessing::interleave_sources,
        report::CatalogReport,
        request_policy::CatalogRequestPolicy,
        shared::{self, Published},
        snapshots::{SnapshotBody, SnapshotResponse},
        sources::{Combine, Sources},
    },
    indexer::blocking,
    media::{
        scope::{MediaScopeKind, WHOLE_CATALOG},
        storage::ReconciliationGeneration,
    },
    request::ClientRequest,
    services::Services,
};

pub(super) async fn listing(
    state: &Services,
    request: ClientRequest,
    sources: Sources,
    mut policy: CatalogRequestPolicy,
) -> Result<SnapshotResponse, ApplicationError> {
    let mut names = ItemNamePolicy::Preserve;
    let mut merging = None;
    match &sources.combine {
        Combine::Root { automatic } => {
            let automatic = *automatic;
            return library_root::build(state, request, sources, policy, automatic).await;
        }
        Combine::Copies { scope, show, home } => {
            let deduplicate = state.deduplicate_media_enabled().await;
            policy.reconcile_playback = deduplicate;
            // A genre or person opened as a folder is only a part of the servers
            // that this scope covers. It must not count as a list of all they have.
            let in_folder = sources.targets.iter().any(|target| target.parent.is_some());
            if in_folder && *scope == MediaScopeKind::Catalog.key(WHOLE_CATALOG) {
                policy.inventory_types.clear();
            }
            merging = Some(Merging {
                scope: scope.clone(),
                home: home.clone(),
                deduplicate,
                series_group: show.clone(),
            });
        }
        Combine::Owner => {}
        Combine::Interleave => names = name_policy(state).await,
    }
    let merges = merging.as_ref().is_some_and(|merging| merging.deduplicate);
    if merges && policy.may_list_episodes() {
        inventory::match_titles(state, &request).await;
    }
    // Taken before the scan, so a scan that started later wins.
    let generation = state.media_storage.begin_media_reconciliation().await?;
    // Every listing is planned for whole servers, so that it can answer the same reads.
    let sources = sources
        .by_library(state, &request, &request.catalog_query())
        .await?;
    let split = sources.is_split();
    let mut requests = address(state, &request.http, &policy, sources).await?;
    requests.find(&policy.sort).await;
    let reader = RowReader {
        policy: Arc::new(policy),
        names,
        merging,
        split,
        for_everybody: false,
    };
    if let Some(shared) = shared::listing(state, &request, &requests, &reader, generation).await? {
        return Ok(shared);
    }
    // An inventory comes from the library index or not at all, also if it cannot
    // be shared (for example after an access change).
    if reader.policy.only_indexed {
        return Err(ApplicationError::NotIndexed);
    }
    let fetched = fetch_rows(requests, &Arc::new(reader.clone())).await?;
    let built = build(state, &request, fetched, reader, generation).await?;
    Ok(SnapshotResponse {
        response: SnapshotBody::Stored(built.listing),
        report: built.report,
        matches: built.matches,
    })
}

/// A finished listing, and where its rows come from. The items of all sources
/// are numbered in their order. Further numbers are those of merged items.
pub(super) struct Built {
    pub(super) listing: StoredListing,
    pub(super) report: CatalogReport,
    /// Only shared listings need to map progress back to their inputs.
    pub(super) rows: Option<RowMap>,
    /// Set if this is for everybody and copies were merged.
    pub(super) published: Option<Published>,
    /// See [`SnapshotResponse::matches`].
    pub(super) matches: Option<u64>,
}

/// Make one listing of what the sources returned.
pub(super) async fn build(
    state: &Services,
    request: &ClientRequest,
    fetched: Fetched<Rows>,
    reader: RowReader,
    generation: ReconciliationGeneration,
) -> Result<Built, ApplicationError> {
    if let Some(merging) = reader.merging.clone() {
        return merge::build(state, request, fetched, reader, merging, generation).await;
    }
    let Fetched {
        sources,
        shape,
        report,
    } = fetched;
    let mut items = ItemList::new(state.catalog_snapshots.store.clone());
    // Sorting and indexing can take seconds on large inventories.
    blocking(move || {
        let repeated = merge::repeated_entries(&sources);
        let rows = sources
            .into_iter()
            .zip(repeated)
            .map(|(source, repeated)| {
                let start = items.len();
                items.append(source.items.list);
                (start..)
                    .zip(source.items.keys)
                    .filter(|(position, _)| !repeated.contains(&(position - start)))
                    .collect()
            })
            .collect();
        let rows = interleave_sources(rows, |(_, key): &(_, SortKey)| key.is_live_tv_view());
        let start_id = reader.policy.episode_start_id.as_deref();
        let (listing, rows) = finish(items, rows, &reader, start_id, shape, Vec::new());
        Built {
            listing,
            report,
            rows,
            published: None,
            matches: None,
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
    items: ItemList,
    mut rows: Vec<(usize, SortKey)>,
    reader: &RowReader,
    start_id: Option<&str>,
    shape: ResponseShape,
    rewrites: Vec<Copies>,
) -> (StoredListing, Option<RowMap>) {
    let policy = &reader.policy;
    let total = policy.sort.arrange(&mut rows, start_id, policy.pagination);
    let origins = reader
        .for_everybody
        .then(|| RowMap::new(items.len(), rows.iter().map(|(item, _)| *item), rewrites));
    let listing = items.finish(rows, total, shape, policy.search.clone());
    (listing, origins)
}
