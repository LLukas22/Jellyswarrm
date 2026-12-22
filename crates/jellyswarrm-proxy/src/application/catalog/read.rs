//! Decide where a catalog read is answered: from the index, or by its fallback.
//! Each operation tries the index once. A miss keeps the client's original
//! request for the fallback, which never consults the same lookup again.
//!
//! A listing read resolves its sources ([`library_resolution`]), plans the
//! listing ([`plan`]) and serves it ([`page`]): from an index, else from the
//! listing's snapshot, which [`super::build`] or
//! [`super::merge`] makes when there is none.
//! Projections, named entries and ID lookups only select from indexes
//! ([`index`]).
mod index;
mod page;
mod plan;

pub(super) use index::{read_projection, LOOKUP};
pub(super) use plan::{ListingPlan, Sources};

use super::{
    build, episode_queue, filters, item_lookup,
    library_resolution::{self, CatalogFetchTarget, CatalogPlan},
    merge,
    postprocessing::FederatedItems,
    request_policy::CatalogRequestPolicy,
    CatalogResponse,
};
use crate::protocol::url::has_query_key;
use crate::{
    application::{
        details::get_item_detail,
        error::{ApplicationError, FailureStage},
        media_services::MediaServices,
        request::input::OperationRequest,
    },
    media::scope::{MediaCatalogScope, MediaScopeKind},
};
use jellyswarrm_catalog::{CatalogEndpoint, CatalogQuery, Projection, ResponseShape};
use serde_json::Value;

/// A read without a listing route of its own. `/Items/Counts` falls back to the
/// item detail workflow, the others to ordinary forwarding.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IndexRead {
    Projection(Projection),
    /// `/Genres/{name}` and the other directories: one entry by exact name.
    Named {
        directory: &'static str,
        name: String,
    },
    /// `/UserItems/{id}/UserData`
    UserData {
        item: String,
    },
}

impl IndexRead {
    /// Recognize the path the catch-all sees, in any casing: it receives every
    /// spelling the route table does not list. Routers nested under a prefix
    /// strip it, so pass a path from the top-level route only.
    ///
    /// Item details and ancestors stay with the owner: Jellyfin returns its full
    /// DTO for `/Items/{id}` regardless of `Fields`, and translates physical
    /// folders to library roots that a recursive listing never contains.
    pub(crate) fn from_path(path: &str) -> Option<Self> {
        let mut parts = path.trim_matches('/').split('/');
        let (base, tail, action) = (parts.next()?, parts.next(), parts.next());
        if parts.next().is_some() {
            return None;
        }
        let is = |name: &str| base.eq_ignore_ascii_case(name);
        match (tail, action) {
            (None, None) if is("Trailers") => Some(Self::Projection(Projection::Trailers)),
            (Some(tail), None) => {
                let projection = [
                    ("Search", "Hints", Projection::Hints),
                    ("Shows", "Upcoming", Projection::Upcoming),
                    ("Items", "Counts", Projection::Counts),
                ]
                .into_iter()
                .find(|(first, second, _)| is(first) && tail.eq_ignore_ascii_case(second));
                if let Some((.., projection)) = projection {
                    return Some(Self::Projection(projection));
                }
                [
                    "Genres",
                    "MusicGenres",
                    "Artists",
                    "Persons",
                    "Studios",
                    "Years",
                ]
                .into_iter()
                .find(|directory| is(directory))
                .map(|directory| Self::Named {
                    directory,
                    name: tail.to_owned(),
                })
            }
            (Some(item), Some(action))
                if is("UserItems") && action.eq_ignore_ascii_case("UserData") =>
            {
                Some(Self::UserData {
                    item: item.to_owned(),
                })
            }
            _ => None,
        }
    }
}

/// Answer from the index, or return `None` for the caller's fallback. Access is
/// checked before anything is selected, so a denial is an error, never a miss.
pub(crate) async fn try_index(
    state: &MediaServices,
    request: &OperationRequest,
    read: IndexRead,
) -> Result<Option<Value>, ApplicationError> {
    let Some(scope) = request.context.access_scope() else {
        return Ok(None);
    };
    if !request.can_reuse_read()
        || !state.catalog_snapshots.caching_enabled()
        || request
            .context
            .backends()
            .sessions
            .as_ref()
            .is_none_or(Vec::is_empty)
    {
        return Ok(None);
    }
    request
        .validate_access(request.original_request.url(), &state.url_selection)
        .await?;
    let query = request.catalog_query();
    Ok(match read {
        IndexRead::Projection(projection) => {
            read_projection(state, request, &query, projection).await
        }
        IndexRead::Named { directory, name } => {
            index::named_entry(state, request, &query, scope.user_id(), directory, &name).await
        }
        IndexRead::UserData { item } => {
            index::user_data(state, request, &query, scope.user_id(), &item).await
        }
    })
}

/// `/Items/Counts`: totals of the covered inventory, else one backend's own.
pub(crate) async fn get_item_counts(
    state: &MediaServices,
    request: OperationRequest,
) -> Result<Value, ApplicationError> {
    if let Some(counts) =
        try_index(state, &request, IndexRead::Projection(Projection::Counts)).await?
    {
        return Ok(counts);
    }
    get_item_detail(state, request, false).await
}

/// `/Items/Filters` and `/Items/Filters2`: the options of the covered
/// inventory, else the union of the sources' own.
pub(crate) async fn get_filters(
    state: &MediaServices,
    request: OperationRequest,
) -> Result<Value, ApplicationError> {
    let modern = request
        .original_request
        .url()
        .path_segments()
        .and_then(Iterator::last)
        .is_some_and(|s| s.eq_ignore_ascii_case("Filters2"));
    let projection = if modern {
        Projection::Filters2
    } else {
        Projection::Filters
    };
    let query = request.catalog_query();
    if let Some(value) = read_projection(state, &request, &query, projection).await {
        return Ok(value);
    }
    filters::fetch_filters(state, request, &query).await
}

/// Select a feed, season or episode listing from the item inventory.
/// Unlike [`try_index`] this checks no access: listing routes already did when
/// they collected the request.
async fn read_derived(
    state: &MediaServices,
    request: &OperationRequest,
    query: &CatalogQuery,
) -> Option<Value> {
    let projection = match query.endpoint() {
        CatalogEndpoint::NextUp => Projection::NextUp,
        CatalogEndpoint::Latest => Projection::Latest,
        CatalogEndpoint::Resume => Projection::Resume,
        CatalogEndpoint::ShowSeasons => Projection::Seasons,
        CatalogEndpoint::ShowEpisodes => Projection::Episodes,
        _ => return None,
    };
    read_projection(state, request, query, projection).await
}

/// Series detail and single-channel/genre guides identify one upstream item.
/// Query only its owning server so unrelated programs cannot enter the result.
pub(crate) async fn get_live_tv_programs(
    state: &MediaServices,
    preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let url = preprocessed.original_request.url();
    let single_scoped_id = url.query_pairs().any(|(key, value)| {
        (key.eq_ignore_ascii_case("ChannelIds") || key.eq_ignore_ascii_case("GenreIds"))
            && value.split(',').filter(|id| !id.trim().is_empty()).count() == 1
    });
    if has_query_key(url, &["LibrarySeriesId"]) || single_scoped_id {
        get_item_detail(state, preprocessed, false)
            .await
            .map(Into::into)
    } else {
        get_catalog(state, preprocessed).await
    }
}

/// Read seasons and episodes locally when covered. Web playback queues
/// require a complete ordered list before selecting the anchor window.
pub(crate) async fn get_show_children(
    state: &MediaServices,
    mut preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let query = preprocessed.catalog_query();
    let Some(queue) = episode_queue::WebEpisodeQueue::from_request(&preprocessed, &query) else {
        if let Some(value) = read_derived(state, &preprocessed, &query).await {
            return Ok(value.into());
        }
        return get_show_children_catalog(state, preprocessed, query, false).await;
    };

    // Validate the client's anchor before removing it from the upstream URL.
    preprocessed
        .validate_access(preprocessed.original_request.url(), &state.url_selection)
        .await?;
    queue.prepare(preprocessed.original_request.url_mut());
    let token = preprocessed
        .context
        .authorization()
        .and_then(|auth| auth.token_ref())
        .map(str::to_string);
    let query = preprocessed.catalog_query();
    let response = get_show_children_catalog(state, preprocessed, query, true).await?;
    let response = queue.apply(state, response.into_json()?).await?;
    if let Some(token) = token {
        state
            .client_sessions
            .cache_media_response(&token, &response)
            .await;
    }
    Ok(response.into())
}

async fn get_show_children_catalog(
    state: &MediaServices,
    preprocessed: OperationRequest,
    query: CatalogQuery,
    scan_queue: bool,
) -> Result<CatalogResponse, ApplicationError> {
    use crate::protocol::url::contains_id;

    let aggregate_id = contains_id(preprocessed.original_request.url(), "Shows");
    let Some(aggregate_id) = aggregate_id else {
        return get_item_detail(state, preprocessed, false)
            .await
            .map(Into::into);
    };
    let aggregate = if state.deduplicate_media_enabled().await {
        library_resolution::aggregate_targets(state, &preprocessed, &aggregate_id).await?
    } else {
        None
    };
    let Some(library_resolution::AggregateTargets {
        id,
        targets,
        skipped_targets,
    }) = aggregate
    else {
        return episode_queue::single_show_children(state, preprocessed, &query, scan_queue)
            .await
            .map(Into::into);
    };
    get_aggregate_show_items(state, query, preprocessed, id, targets, skipped_targets).await
}

pub(crate) async fn get_media_folders(
    state: &MediaServices,
    mut preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let user_id = preprocessed
        .context
        .user()
        .map(|user| user.id.clone())
        .ok_or_else(|| {
            ApplicationError::MissingIdentity("media folder viewer")
                .at(FailureStage::CallerAuthentication)
        })?;
    let path = CatalogEndpoint::media_folders_views_path(
        preprocessed.original_request.url().path(),
        &user_id,
    );
    preprocessed.original_request.url_mut().set_path(&path);

    get_catalog(state, preprocessed).await
}

/// Cause-preserving catalog service boundary. Only HTTP adapters reduce errors
/// to the endpoint's established status contract.
pub(crate) async fn get_catalog(
    state: &MediaServices,
    mut preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    if let Some(path) = preprocessed.context.user().and_then(|user| {
        CatalogEndpoint::root_items_views_path(preprocessed.original_request.url(), &user.id)
    }) {
        preprocessed.original_request.url_mut().set_path(&path);
    }
    let query = preprocessed.catalog_query();
    if let Some(value) = read_derived(state, &preprocessed, &query).await {
        return Ok(value.into());
    }
    // A concrete series restricts these listings to its owner. A merged
    // series uses the ordinary aggregate plan on an index miss.
    if let Some(id) = query.restricted_series() {
        if state
            .media_storage
            .get_media_version_group(&id.into())
            .await
            .map_err(ApplicationError::Storage)?
            .is_none()
        {
            return get_item_detail(state, preprocessed, false)
                .await
                .map(Into::into);
        }
    }
    if query.is_batch_lookup() {
        if let Some(lookup) =
            item_lookup::RequestedItems::resolve(state, &preprocessed, &query).await?
        {
            return lookup
                .read(state, preprocessed, query)
                .await
                .map(Into::into);
        }
    }
    get_listing(state, preprocessed, query, false).await
}

pub(super) async fn get_listing(
    state: &MediaServices,
    preprocessed: OperationRequest,
    query: CatalogQuery,
    search_inventory: bool,
) -> Result<CatalogResponse, ApplicationError> {
    let plan =
        library_resolution::resolve_plan(state, &preprocessed, &query, search_inventory).await?;
    if query.endpoint() == CatalogEndpoint::Items
        && query.parent_id().is_some()
        && (matches!(plan, CatalogPlan::SingleServer)
            || matches!(&plan, CatalogPlan::Virtual{catalog_scope_key,..} if catalog_scope_key.starts_with("aggregate:")))
    {
        if let Some(value) = read_projection(state, &preprocessed, &query, Projection::Tracks).await
        {
            return Ok(value.into());
        }
    }
    match plan {
        CatalogPlan::EmptyVirtual => {
            let response_shape = if query.endpoint() == CatalogEndpoint::Latest {
                ResponseShape::Bare
            } else {
                ResponseShape::Counted
            };
            FederatedItems::default()
                .into_json(&CatalogRequestPolicy::from_query(&query), response_shape)
                .map(Into::into)
        }
        CatalogPlan::SingleServer => get_item_detail(state, preprocessed, false)
            .await
            .map(Into::into),
        CatalogPlan::Virtual {
            catalog_scope_key,
            targets,
            skipped_targets,
        } => {
            get_reconciled(
                state,
                query,
                preprocessed,
                catalog_scope_key,
                targets,
                skipped_targets,
                None,
            )
            .await
        }
        CatalogPlan::Interleaved(targets) => {
            get_interleaved(state, preprocessed, targets, query).await
        }
    }
}

/// Sources side by side, such as the library root or one owner's library.
async fn get_interleaved(
    state: &MediaServices,
    preprocessed: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
    query: CatalogQuery,
) -> Result<CatalogResponse, ApplicationError> {
    let root = query.endpoint().is_library_root();
    let automatic = root && state.merge_libraries_enabled().await;
    let singleton = matches!(targets.as_slice(), [target] if target.parent.is_some());
    let scope = match (root, automatic) {
        (false, _) if singleton => "owner-library",
        (true, true) => "automatic-root",
        (true, false) => "library-root",
        _ => "listing",
    };
    // The one owner is the full source set. Don't count unrelated viewer
    // accounts as missing inputs.
    let skipped = if singleton {
        0
    } else {
        library_resolution::unavailable_source_count(&preprocessed, &targets)
    };
    let (plan, policy) =
        ListingPlan::prepare(state, &preprocessed, query, &targets, skipped, scope).await;
    let preprocessed = plan.build_request(preprocessed);
    let kind = build::Interleaved {
        root,
        automatic,
        singleton,
    };
    let build_state = state.clone();
    plan.serve(state, async move {
        build::interleaved(&build_state, preprocessed, targets, policy, skipped, kind).await
    })
    .await
}

/// Federates `/Shows/{aggregateId}/Seasons|Episodes` across the member
/// series of a collapsed show. Seasons and (Jellyfin v12+) episodes merge
/// using provider identities, with children identified by their matched parent
/// series and season/episode numbers when available.
pub(crate) async fn get_aggregate_show_items(
    state: &MediaServices,
    query: CatalogQuery,
    preprocessed: OperationRequest,
    aggregate_id: String,
    targets: Vec<CatalogFetchTarget>,
    skipped_targets: usize,
) -> Result<CatalogResponse, ApplicationError> {
    let catalog_scope_key = MediaCatalogScope {
        kind: MediaScopeKind::Aggregate,
        viewer: preprocessed.context.viewer_key(),
        resource_id: &aggregate_id,
    }
    .to_string();
    get_reconciled(
        state,
        query,
        preprocessed,
        catalog_scope_key,
        targets,
        skipped_targets,
        Some(aggregate_id),
    )
    .await
}

/// Copies of the same media merged across `targets` under one ID. A show
/// aggregate (`series_group`) merges its seasons and episodes.
pub(super) async fn get_reconciled(
    state: &MediaServices,
    query: CatalogQuery,
    preprocessed: OperationRequest,
    catalog_scope_key: String,
    targets: Vec<CatalogFetchTarget>,
    skipped_targets: usize,
    series_group: Option<String>,
) -> Result<CatalogResponse, ApplicationError> {
    let (plan, policy) = ListingPlan::prepare(
        state,
        &preprocessed,
        query,
        &targets,
        skipped_targets,
        &catalog_scope_key,
    )
    .await;
    let preprocessed = plan.build_request(preprocessed);
    let build_state = state.clone();
    plan.serve(state, async move {
        merge::build(
            &build_state,
            preprocessed,
            catalog_scope_key,
            targets,
            skipped_targets,
            series_group,
            policy,
        )
        .await
    })
    .await
}

#[cfg(test)]
mod tests;
