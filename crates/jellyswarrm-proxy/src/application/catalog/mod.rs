//! Catalog workflow entry points and dispatch. Start with `get_catalog`.
//!
//! Flow: input → library_resolution → snapshots/fetch → media_reconciliation
//! → postprocessing. Roots, batch lookup, and facets branch to their named modules.
//! See `../../../DATA_FLOW.md`; dependencies come from `application::media_services`.
use crate::application::details::get_item_detail;
use crate::application::error::{ApplicationError, FailureStage};
use tracing::debug;

use crate::application::{media_services::MediaServices, request::input::OperationRequest};

mod query;
pub(crate) mod refresh;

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
mod request_policy;
pub(crate) mod scan;
mod shared_items;
pub(crate) mod snapshots;

use fetch::{fetch_catalog, FetchMode, FetchedCatalog};
use library_resolution::{
    resolve_catalog_plan, CatalogFetchTarget, CatalogPlan, ResolvedCatalogParent,
};
use library_root::{get_automatic_library_root, get_configured_library_root};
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

    pub(crate) async fn get_items_from_all_servers_if_not_restricted(
        state: &MediaServices,
        preprocessed: OperationRequest,
    ) -> Result<serde_json::Value, ApplicationError> {
        super::get_items_from_all_servers_if_not_restricted(state, preprocessed)
            .await?
            .into_json()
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

async fn is_aggregate_id(state: &MediaServices, url: &url::Url) -> Result<bool, ApplicationError> {
    let series_id = url.query_pairs().find_map(|(key, value)| {
        (key.eq_ignore_ascii_case("SeriesId") || key.eq_ignore_ascii_case("SeasonId"))
            .then(|| value.into_owned())
    });
    let Some(series_id) = series_id else {
        return Ok(false);
    };
    Ok(state
        .media_storage
        .get_media_version_group(&series_id.into())
        .await
        .map_err(ApplicationError::Storage)?
        .is_some())
}

pub(crate) async fn get_items_from_all_servers_if_not_restricted(
    state: &MediaServices,
    preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let original_request = &preprocessed.original_request;

    if has_query_key(original_request.url(), &["SeriesId"])
        && !is_aggregate_id(state, original_request.url()).await?
    {
        return get_item_detail(state, preprocessed, false)
            .await
            .map(Into::into);
    }

    get_catalog(state, preprocessed).await
}

/// Federates `/Shows/{seriesId}/Seasons|Episodes` when `seriesId` is a
/// collapsed show aggregate; otherwise falls back to single-server proxying.
pub(crate) async fn get_show_children(
    state: &MediaServices,
    mut preprocessed: OperationRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let queue = episode_queue::WebEpisodeQueue::from_request(&preprocessed);
    if let Some(queue) = &queue {
        // Validate the client's anchor before removing it from the upstream URL.
        preprocessed
            .validate_access(preprocessed.original_request.url(), &state.url_selection)
            .await?;
        queue.prepare(preprocessed.original_request.url_mut());
    }
    let token = preprocessed
        .context
        .authorization()
        .and_then(|auth| auth.token_ref())
        .map(str::to_string);
    let response = get_show_children_catalog(state, preprocessed, queue.is_some()).await?;
    if let Some(queue) = queue {
        let response = queue.apply(state, response.into_json()?).await?;
        if let Some(token) = token {
            state
                .client_sessions
                .cache_media_response(&token, &response)
                .await;
        }
        Ok(response.into())
    } else {
        Ok(response)
    }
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
    if !state.deduplicate_media_enabled().await {
        return episode_queue::single_show_children(state, preprocessed, scan_queue)
            .await
            .map(Into::into);
    }
    let Some(group) = state
        .media_storage
        .get_media_version_group(&aggregate_id.as_str().into())
        .await
        .map_err(ApplicationError::Storage)?
    else {
        return episode_queue::single_show_children(state, preprocessed, scan_queue)
            .await
            .map(Into::into);
    };
    let members = state
        .media_storage
        .get_media_version_members(group.id)
        .await
        .map_err(ApplicationError::Storage)?;
    let Some(sessions) = preprocessed.context.backends().sessions.clone() else {
        return Err(ApplicationError::MissingIdentity("show catalog sessions")
            .at(FailureStage::CallerAuthentication));
    };
    let mut skipped_targets = 0;
    let mut targets = Vec::new();
    for member in members {
        if preprocessed
            .context
            .access_scope()
            .is_some_and(|scope| !scope.allows(member.server.id))
        {
            continue;
        }
        let Some((session, server)) = sessions
            .iter()
            .find(|(_, server)| server.id == member.server.id)
            .cloned()
        else {
            skipped_targets += 1;
            continue;
        };
        targets.push(CatalogFetchTarget {
            session,
            server,
            parent: Some(ResolvedCatalogParent {
                backend: member.mapping.original_media_id,
                member: member.mapping.virtual_media_id,
                requested: aggregate_id.clone().into(),
            }),
        });
    }
    if targets.is_empty() {
        return episode_queue::single_show_children(state, preprocessed, scan_queue)
            .await
            .map(Into::into);
    }
    media_reconciliation::get_aggregate_show_items(
        state,
        preprocessed,
        group.virtual_media_id.into_string(),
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
    let query = preprocessed.catalog_query();
    if query.is_batch_lookup() {
        if let Some(lookup) = item_lookup::RequestedItems::resolve(state, &preprocessed).await? {
            return lookup.fetch(state, preprocessed).await.map(Into::into);
        }
    }
    let plan = resolve_catalog_plan(state, &preprocessed).await?;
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
                &query.policy(false),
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
                preprocessed,
                catalog_scope_key,
                targets,
                skipped_targets,
            )
            .await
        }
        CatalogPlan::Interleaved(targets) => {
            get_interleaved_root(state, preprocessed, targets).await
        }
        CatalogPlan::AutomaticRoot(targets) => {
            get_library_root(state, preprocessed, targets, true).await
        }
        CatalogPlan::ConfiguredRoot(targets) => {
            get_library_root(state, preprocessed, targets, false).await
        }
    }
}

/// Library roots are cached briefly like the other home-screen feeds. The
/// build still refreshes automatic library membership when it runs.
async fn get_library_root(
    state: &MediaServices,
    preprocessed: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
    automatic: bool,
) -> Result<CatalogResponse, ApplicationError> {
    let snapshot =
        snapshots::SnapshotRequest::prepare(state, &preprocessed, &targets, "library-root").await;
    let preprocessed = snapshot.build_request(preprocessed);
    let build_state = state.clone();
    snapshot
        .serve(state, async move {
            if automatic {
                get_automatic_library_root(&build_state, preprocessed, targets).await
            } else {
                get_configured_library_root(&build_state, preprocessed, targets).await
            }
        })
        .await
}

async fn get_interleaved_root(
    state: &MediaServices,
    preprocessed: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
) -> Result<CatalogResponse, ApplicationError> {
    let snapshot =
        snapshots::SnapshotRequest::prepare(state, &preprocessed, &targets, "listing").await;
    let policy = snapshot.materialization_policy(&preprocessed);
    let preprocessed = snapshot.build_request(preprocessed);
    let compact = snapshot.is_materialized() && policy.episode_start_id.is_none();
    let build_state = state.clone();
    snapshot
        .serve(state, async move {
            if compact {
                return build_compact_listing(&build_state, preprocessed, targets, policy).await;
            }
            get_interleaved_root_uncached(&build_state, preprocessed, targets, policy).await
        })
        .await
}

async fn build_compact_listing(
    state: &MediaServices,
    request: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
    policy: CatalogRequestPolicy,
) -> Result<snapshots::SnapshotResponse, ApplicationError> {
    let skipped_targets = library_resolution::unavailable_source_count(&request, &targets);
    let name_policy = catalog_name_policy(state).await;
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
    listing.finish(
        order.into_iter().map(|(index, _)| index).collect(),
        response_shape,
    );
    Ok(snapshots::SnapshotResponse {
        response: snapshots::SnapshotBody::Stored(listing),
        report,
    })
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
) -> Result<snapshots::SnapshotResponse, ApplicationError> {
    let skipped_targets = library_resolution::unavailable_source_count(&preprocessed, &targets);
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
    let name_policy = catalog_name_policy(state).await;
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
