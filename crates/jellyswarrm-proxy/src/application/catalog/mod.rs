//! Catalog workflow entry points and dispatch. Start with `get_catalog`.
//!
//! Flow: input → library_resolution → snapshots/fetch → media_reconciliation
//! → postprocessing. Roots, batch lookup, and facets branch to their named modules.
//! See `../../../DATA_FLOW.md`; dependencies come from `application::media_services`.
use crate::application::details::get_item_detail;
use crate::application::error::{ApplicationError, FailureStage};
use tracing::debug;

use crate::application::{
    media_services::MediaServices,
    request::{context::RequestContext, input::OperationRequest},
};

mod query;
mod search;

pub(super) fn is_library_root(url: &url::Url) -> bool {
    query::CatalogEndpoint::from_url(url).is_library_root()
        || query::CatalogEndpoint::lists_viewer_root(url)
}

mod changes;
pub(crate) mod derived;
mod disk_cache;
mod episode_queue;
mod fetch;
mod filters;
mod item_lookup;
pub(crate) mod item_store;
mod library_resolution;
mod library_root;
mod media_reconciliation;
mod postprocessing;
pub(crate) mod preload;
mod request_policy;
pub(crate) mod scan;
mod shared_items;
pub(crate) mod snapshots;
mod streaming;

use fetch::{fetch_catalog, FetchMode, FetchedCatalog};
#[cfg(test)]
use library_resolution::resolve_catalog_plan;
use library_resolution::{CatalogFetchTarget, CatalogPlan};

use postprocessing::{FederatedItems, ResponseShape};
use request_policy::{has_query_key, CatalogRequestPolicy};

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

/// How long a server may take to confirm that it rejects the caller's login.
const LOGIN_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Answer 401 instead of 503 when no server of the caller accepts their login
/// any more, so that clients ask for a new sign-in instead of retrying.
///
/// The failed request may have asked only some of the caller's servers. Ask all
/// of them: one that still works, or is unavailable, keeps the original error.
async fn report_rejected_login<T>(
    state: &MediaServices,
    context: &RequestContext,
    result: Result<T, ApplicationError>,
) -> Result<T, ApplicationError> {
    let error = match result {
        Err(error) if error.sources_rejected_login() => error,
        result => return result,
    };
    let servers = context
        .access_scope()
        .map(|scope| scope.server_ids())
        .unwrap_or_default();
    let checks = servers.iter().map(|id| async move {
        // Offline servers and servers without a session have no target.
        let target = context.target(*id).ok()?;
        // Always send the session's own credentials. A request without any
        // would be answered with 401 by every server.
        let request = state
            .reqwest_client
            .get(crate::protocol::url::join_server_url(
                &target.server().url,
                "/Users/Me",
            ))
            .header(
                reqwest::header::AUTHORIZATION,
                target.session()?.to_authorization().to_header_value(),
            )
            .build()
            .ok()?;
        let status = crate::upstream::json::execute_status(&state.reqwest_client, request);
        tokio::time::timeout(LOGIN_CHECK_TIMEOUT, status)
            .await
            .ok()?
            .ok()
    });
    let statuses = futures_util::future::join_all(checks).await;
    if !statuses.is_empty()
        && statuses
            .iter()
            .all(|status| *status == Some(hyper::StatusCode::UNAUTHORIZED))
    {
        debug!("Every server of the caller rejects their login");
        return Err(error.at(FailureStage::CallerAuthentication));
    }
    Err(error)
}

/// The entry points as JSON trees, for tests that inspect responses.
#[cfg(test)]
pub(crate) mod as_json {
    use super::*;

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
        media_reconciliation::get_virtual_library_items(
            state,
            preprocessed.catalog_query(),
            preprocessed,
            catalog_scope_key,
            targets,
            skipped_targets,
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
        media_reconciliation::get_aggregate_show_items(
            state,
            preprocessed,
            aggregate_id,
            targets,
            skipped_targets,
        )
        .await?
        .into_json()
    }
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
    preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let context = preprocessed.context.clone();
    let result = read_show_children(state, preprocessed).await;
    report_rejected_login(state, &context, result).await
}

async fn read_show_children(
    state: &MediaServices,
    mut preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let Some(queue) = episode_queue::WebEpisodeQueue::from_request(&preprocessed) else {
        let projection = match query::CatalogEndpoint::from_url(preprocessed.original_request.url())
        {
            query::CatalogEndpoint::ShowSeasons => derived::Projection::Seasons,
            _ => derived::Projection::Episodes,
        };
        if let Some(value) = derived::read(state, &preprocessed, projection).await {
            return Ok(value.into());
        }
        return get_show_children_catalog(state, preprocessed, false).await;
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
    let response = get_show_children_catalog(state, preprocessed, true).await?;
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
        return episode_queue::single_show_children(state, preprocessed, scan_queue)
            .await
            .map(Into::into);
    };
    media_reconciliation::get_aggregate_show_items(
        state,
        preprocessed,
        id,
        targets,
        skipped_targets,
    )
    .await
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
    let path = query::CatalogEndpoint::media_folders_views_path(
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
    preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let context = preprocessed.context.clone();
    let result = read_catalog(state, preprocessed).await;
    report_rejected_login(state, &context, result).await
}

async fn read_catalog(
    state: &MediaServices,
    mut preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    if let Some(path) = preprocessed.context.user().and_then(|user| {
        query::CatalogEndpoint::root_items_views_path(preprocessed.original_request.url(), &user.id)
    }) {
        preprocessed.original_request.url_mut().set_path(&path);
    }
    let query = preprocessed.catalog_query();
    use query::CatalogEndpoint::*;
    let projection = match query.endpoint() {
        NextUp => Some(derived::Projection::NextUp),
        Latest => Some(derived::Projection::Latest),
        Resume => Some(derived::Projection::Resume),
        _ => None,
    };
    if let Some(projection) = projection {
        if let Some(value) = derived::read(state, &preprocessed, projection).await {
            return Ok(value.into());
        }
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
        if let Some(lookup) = item_lookup::RequestedItems::resolve(state, &preprocessed).await? {
            return lookup
                .read(state, preprocessed, query)
                .await
                .map(Into::into);
        }
    }
    get_listing(state, preprocessed, query, false).await
}

async fn get_listing(
    state: &MediaServices,
    preprocessed: OperationRequest,
    query: query::CatalogQuery,
    search_inventory: bool,
) -> Result<CatalogResponse, ApplicationError> {
    let plan =
        library_resolution::resolve_plan(state, &preprocessed, &query, search_inventory).await?;
    if query.endpoint() == query::CatalogEndpoint::Items
        && has_query_key(preprocessed.original_request.url(), &["ParentId"])
        && (matches!(plan, CatalogPlan::SingleServer)
            || matches!(&plan, CatalogPlan::Virtual{catalog_scope_key,..} if catalog_scope_key.starts_with("aggregate:")))
    {
        if let Some(value) = derived::read(state, &preprocessed, derived::Projection::Tracks).await
        {
            return Ok(value.into());
        }
    }
    match plan {
        CatalogPlan::EmptyVirtual => {
            let response_shape = if query.endpoint() == query::CatalogEndpoint::Latest {
                ResponseShape::Bare
            } else {
                ResponseShape::Counted
            };
            finalize_items_response(
                state,
                &preprocessed.original_request,
                FederatedItems::default(),
                &query.policy(),
                response_shape,
            )
            .await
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
            media_reconciliation::get_virtual_library_items(
                state,
                query,
                preprocessed,
                catalog_scope_key,
                targets,
                skipped_targets,
            )
            .await
        }
        CatalogPlan::Interleaved(targets) => {
            get_interleaved_root(state, preprocessed, targets, query).await
        }
    }
}

async fn get_interleaved_root(
    state: &MediaServices,
    preprocessed: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
    query: query::CatalogQuery,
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
    let (snapshot, policy) =
        snapshots::SnapshotRequest::prepare(state, &preprocessed, query, &targets, skipped, scope)
            .await;
    let preprocessed = snapshot.build_request(preprocessed);
    let compact = snapshot.is_materialized() && policy.episode_start_id.is_none();
    let build_state = state.clone();
    snapshot
        .serve(state, async move {
            if root {
                return library_root::build(&build_state, preprocessed, targets, policy, automatic)
                    .await;
            }
            // A single library keeps its original names.
            let names = if singleton {
                crate::media::presentation::ItemNamePolicy::Preserve
            } else {
                catalog_name_policy(&build_state).await
            };
            if compact {
                build_compact_listing(&build_state, preprocessed, targets, policy, skipped, names)
                    .await
            } else {
                get_interleaved_root_uncached(
                    &build_state,
                    preprocessed,
                    targets,
                    policy,
                    skipped,
                    names,
                )
                .await
            }
        })
        .await
}

async fn build_compact_listing(
    state: &MediaServices,
    request: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
    policy: CatalogRequestPolicy,
    skipped_targets: usize,
    name_policy: crate::media::presentation::ItemNamePolicy,
) -> Result<snapshots::SnapshotResponse, ApplicationError> {
    let store_revision = state.catalog_snapshots.item_store().revision();
    let FetchedCatalog {
        server_items,
        response_shape,
        report,
    } = fetch::fetch_compact_catalog(
        state,
        &request.original_request,
        &policy,
        targets,
        skipped_targets,
        name_policy,
    )
    .await?;
    let mut listing = item_store::StoredListing::new(state.catalog_snapshots.item_store());
    // Sorting and building viewer indexes can take seconds on large
    // inventories. Keep that CPU work off the async request workers.
    tokio::task::spawn_blocking(move || {
        let keys = server_items
            .into_iter()
            .map(|source| {
                let fetch::CompactSource {
                    listing: source,
                    keys,
                } = source.server_items;
                let start = listing.len();
                listing.append(source);
                (start..).zip(keys).collect()
            })
            .collect();
        let mut order = postprocessing::interleave_sources(keys, |(_, key)| key.live_tv_view);
        policy.sort.sort_compact(&mut order);
        // Consume sort keys as we index. A second vector of pending titles
        // would keep hundreds of MiB live on a multi-million-item inventory.
        let positions = order.iter().map(|(index, _)| *index).collect();
        if let Some(scope) = policy.search {
            listing.search = Some(Box::new(search::Index::new(
                scope,
                order
                    .into_iter()
                    .map(|(_, key)| key.title.expect("searchable sort key")),
                Some(store_revision),
            )));
        }
        listing.finish(positions, response_shape);
        snapshots::SnapshotResponse {
            response: snapshots::SnapshotBody::Stored(listing),
            report,
        }
    })
    .await
    .map_err(|error| ApplicationError::Internal(error.into()))
}

async fn catalog_name_policy(state: &MediaServices) -> crate::media::presentation::ItemNamePolicy {
    use crate::media::presentation::ItemNamePolicy;
    if state.config.read().await.include_server_name_in_media {
        ItemNamePolicy::IncludeServerName
    } else {
        ItemNamePolicy::Preserve
    }
}

async fn get_interleaved_root_uncached(
    state: &MediaServices,
    preprocessed: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
    policy: CatalogRequestPolicy,
    skipped_targets: usize,
    name_policy: crate::media::presentation::ItemNamePolicy,
) -> Result<snapshots::SnapshotResponse, ApplicationError> {
    let original_request = preprocessed.original_request;
    let FetchedCatalog {
        server_items,
        response_shape,
        report,
    } = fetch_catalog(
        state,
        &original_request,
        &policy,
        targets,
        FetchMode::Listing,
        skipped_targets,
    )
    .await?;
    let server_count = server_items.len();
    let items = FederatedItems::from_servers(
        server_items
            .into_iter()
            .map(|items| items.server_items)
            .collect(),
        name_policy,
    );

    debug!("Combined items from {server_count} servers");

    Ok(snapshots::SnapshotResponse {
        response: finalize_snapshot_response(
            state,
            &original_request,
            items,
            &policy,
            response_shape,
        )
        .await?,
        report,
    })
}

/// Finalize a listing for the snapshot cache. Item listings stay typed so
/// the item store can convert them one item at a time instead of building a
/// JSON tree of the whole catalog first.
pub(super) async fn finalize_snapshot_response(
    state: &MediaServices,
    request: &reqwest::Request,
    items: FederatedItems,
    policy: &CatalogRequestPolicy,
    response_shape: ResponseShape,
) -> Result<snapshots::SnapshotBody, ApplicationError> {
    if policy.endpoint().is_library_root() {
        return finalize_items_response(state, request, items, policy, response_shape)
            .await
            .map(snapshots::SnapshotBody::Json);
    }
    if let Some(scope) = &policy.search {
        use crate::media::presentation::ItemPresentation;
        let mut items = items;
        items.order(policy);
        let titles = items.items_mut().iter().map(|item| {
            let aliases = match &item.presentation {
                ItemPresentation::Merged(names) => Some(names.as_slice()),
                _ => None,
            };
            search::PendingTitle::new(item, aliases)
        });
        let index = search::Index::new(scope.clone(), titles, None);
        let response =
            snapshots::SnapshotBody::Items(items.present(policy.pagination, response_shape));
        let mut listing = state
            .catalog_snapshots
            .item_store()
            .store_listing(response)?;
        listing.search = Some(Box::new(index));
        return Ok(snapshots::SnapshotBody::Stored(listing));
    }
    Ok(snapshots::SnapshotBody::Items(
        items.into_response_with_policy(policy, response_shape),
    ))
}

pub(super) async fn finalize_items_response(
    state: &MediaServices,
    request: &reqwest::Request,
    items: FederatedItems,
    policy: &CatalogRequestPolicy,
    response_shape: ResponseShape,
) -> Result<serde_json::Value, ApplicationError> {
    let response = serde_json::to_value(items.into_response_with_policy(policy, response_shape))
        .map_err(ApplicationError::Serialization)?;
    if policy.endpoint().is_library_root() {
        if let Some(auth) = crate::protocol::caller::JellyfinAuthorization::from_headers_url(
            request.headers(),
            request.url(),
        ) {
            // A shared build has no caller; serving records the response
            // for each caller instead.
            if let Some(token) = auth
                .token_ref()
                .filter(|token| *token != snapshots::SHARED_TOKEN)
            {
                state
                    .client_sessions
                    .cache_media_response(token, &response)
                    .await;
            }
        }
    }
    Ok(response)
}

#[cfg(test)]
mod reliability_tests;
#[cfg(test)]
mod scale_tests;
#[cfg(test)]
mod snapshot_tests;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use filters::get_filters;
