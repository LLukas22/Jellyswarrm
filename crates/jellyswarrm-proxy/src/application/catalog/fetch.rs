//! Fetch catalog pages from authorized backends with bounded scans and completeness evidence.
use std::{future::Future, sync::Arc, time::Duration};

use crate::application::error::{ApplicationError, FailureStage};
use tokio::task::JoinSet;
use tracing::{debug, error, trace, warn};

use crate::application::media_services::MediaServices;
use crate::{
    application::request::response::response_json_to_payload,
    auth::service::AuthorizationSession,
    domain::ids::{ServerId, VirtualItemId},
    libraries::service::{normalize_library_id, DiscoveredLibrary, TitleFilter},
    protocol::caller::JellyfinAuthorization,
    protocol::models::{ItemsResponseVariants, ItemsResponseWithCount},
    servers::storage::Server,
    statistics::inventory::IndexedItem,
    translation::response_processor::ResponseProcessingProfile,
};

use super::{
    item_store::StoredListing,
    library_resolution::{is_library_folder, library_metadata, CatalogFetchTarget},
    postprocessing::{Pagination, ResponseShape, ServerItems, SortKey, SortPolicy},
    query::CatalogEndpoint,
    request_policy::{
        complete_library_listing, narrows_library, normalize_upstream_pagination,
        replace_aggregate_parent_id, set_upstream_page, CatalogRequestPolicy, UPSTREAM_PAGE_SIZE,
        UPSTREAM_SCAN_CONCURRENCY,
    },
    scan::{CatalogReport, FetchOutcome, PartialReason, ScanProgress, SourceOutcome},
    shared_items::{Assembled, PageRecords, SharedScan},
};
use crate::protocol::url::replace_path_id;

pub(crate) struct FetchedCatalog<T = ServerItems> {
    pub(crate) server_items: Vec<FetchedServerItems<T>>,
    pub(crate) response_shape: ResponseShape,
    pub(crate) report: CatalogReport,
}

fn source_outcomes(targets: &[CatalogFetchTarget]) -> Vec<SourceOutcome> {
    targets
        .iter()
        .map(|target| SourceOutcome {
            server_id: target.server.id,
            parent_id: target.parent.as_ref().map(|parent| parent.backend.clone()),
            outcome: FetchOutcome::Partial(PartialReason::Failed),
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) enum FetchMode {
    Show,
    Root,
    Listing,
    VirtualLibrary,
}

/// Backend IDs have not been translated. Only inventory grouping or the
/// translation boundary can consume these responses.
pub(super) struct RawServerItems {
    pub(super) response: ItemsResponseVariants,
    pub(super) server: Server,
}

pub(crate) struct FetchedServerItems<T = ServerItems> {
    pub(crate) server_items: T,
    pub(crate) outcome: FetchOutcome,
    pub(crate) source_parent_id: Option<crate::domain::ids::BackendItemId>,
}

/// Applied after a source was kept for change checks: those compare it with
/// what the backend lists.
pub(super) trait TitleListing {
    fn retain_titles(&mut self, titles: &TitleFilter) -> Result<(), ApplicationError>;
}

fn is_shown(titles: &TitleFilter, item: &crate::protocol::models::MediaItem) -> bool {
    titles.shows(&item.id, super::media_reconciliation::series_parent(item))
}

impl TitleListing for ServerItems {
    fn retain_titles(&mut self, titles: &TitleFilter) -> Result<(), ApplicationError> {
        self.response
            .items_mut()
            .retain(|item| is_shown(titles, item));
        Ok(())
    }
}

/// Roots list folders, never titles.
impl TitleListing for RawServerItems {
    fn retain_titles(&mut self, _: &TitleFilter) -> Result<(), ApplicationError> {
        Ok(())
    }
}

impl TitleListing for CompactSource {
    fn retain_titles(&mut self, titles: &TitleFilter) -> Result<(), ApplicationError> {
        let mut kept = Vec::with_capacity(self.keys.len());
        for position in 0..self.keys.len() {
            if is_shown(titles, &self.listing.media_item(position)?) {
                kept.push(position);
            }
        }
        if kept.len() < self.keys.len() {
            let mut shown = kept.iter().copied().peekable();
            let mut position = 0..;
            self.keys.retain(|_| {
                position
                    .next()
                    .is_some_and(|at| shown.next_if_eq(&at).is_some())
            });
            self.listing.select(kept);
        }
        Ok(())
    }
}

/// A missing SeasonId allows every show member. An unknown one matches none.
async fn show_seasons(
    state: &MediaServices,
    original_request: &reqwest::Request,
) -> Result<Option<Vec<crate::media::storage::MediaMapping>>, ApplicationError> {
    let Some(id) = original_request
        .url()
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("SeasonId"))
        .map(|(_, id)| VirtualItemId::from(id.as_ref()))
    else {
        return Ok(None);
    };
    let media = &state.media_storage;
    let mappings = match media
        .get_media_version_group(&id)
        .await
        .map_err(ApplicationError::Storage)?
    {
        Some(group) => media
            .get_media_version_members(group.id)
            .await
            .map_err(ApplicationError::Storage)?
            .into_iter()
            .map(|member| member.mapping)
            .collect(),
        None => media
            .get_media_mapping_by_virtual(&id)
            .await
            .map_err(ApplicationError::Storage)?
            .into_iter()
            .collect(),
    };
    Ok(Some(mappings))
}

#[derive(Clone, Copy)]
enum ScanPolicy {
    Items,
    // Views has an unpaginated first request and a bare response is a complete
    // inventory. Continuations still use the same validation and deadline.
    LibraryInventory,
}

pub(crate) async fn fetch_catalog(
    state: &MediaServices,
    original_request: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    targets: Vec<CatalogFetchTarget>,
    mode: FetchMode,
    failures: usize,
) -> Result<FetchedCatalog, ApplicationError> {
    fetch_catalog_operation(
        state,
        original_request,
        policy,
        targets,
        mode,
        failures,
        fetch_server_items,
    )
    .await
}

struct SourceRequest {
    changes: Option<Arc<super::changes::Plan>>,
    index: usize,
    state: MediaServices,
    request: reqwest::Request,
    target: CatalogFetchTarget,
    pagination: Pagination,
    upstream_limited: bool,
    /// Where a cold feed keeps this source's answer.
    keep_as: Option<String>,
}

/// Raw folders and translated media use the same per-source decision. Keep
/// their types separate at the boundary where they enter the merge.
async fn fetch_merge_input<T, F>(
    source: SourceRequest,
    fetch: impl FnOnce(SourceRequest) -> F,
    wrap: impl FnOnce(Server, ItemsResponseVariants) -> T,
) -> Result<(FetchedServerItems<T>, ResponseShape), ApplicationError>
where
    F: Future<Output = Result<(ItemsResponseVariants, FetchOutcome), ApplicationError>>,
{
    let index = source.index;
    let server = source.target.server.clone();
    let changes = source.changes.clone();
    let cached = match &changes {
        Some(plan) => plan.restore(index).await,
        None => None,
    };
    let (response, outcome) = if let Some(response) = cached {
        (response, FetchOutcome::Reused)
    } else {
        let (response, outcome) = fetch(source).await?;
        let response = match changes {
            Some(plan) => plan.capture(index, response).await?,
            None => response,
        };
        (response, outcome)
    };
    let shape = ResponseShape::from_responses([&response]);
    Ok((
        FetchedServerItems {
            server_items: wrap(server, response),
            outcome,
            source_parent_id: None,
        },
        shape,
    ))
}

async fn fetch_server_items(
    source: SourceRequest,
) -> Result<(FetchedServerItems, ResponseShape), ApplicationError> {
    fetch_merge_input(
        source,
        |source| async move {
            let SourceRequest {
                index,
                state,
                request,
                target,
                pagination,
                upstream_limited,
                keep_as,
                ..
            } = source;
            if upstream_limited {
                let snapshots = Arc::clone(&state.catalog_snapshots);
                let items = fetch_items_from_server(
                    index,
                    state,
                    request,
                    target.session,
                    target.server,
                    pagination,
                );
                let response = async { Ok(items.await?.response) };
                let response = match keep_as {
                    Some(key) => snapshots
                        .feed_sources
                        .try_get_with(key, response)
                        .await
                        .map_err(ApplicationError::Shared)?,
                    None => response.await?,
                };
                Ok((response, FetchOutcome::BoundedFeed))
            } else {
                let response = scan_items(
                    index,
                    &state,
                    request,
                    &target.session,
                    &target.server,
                    ScanPolicy::Items,
                )
                .await?;
                Ok((response, FetchOutcome::Complete))
            }
        },
        |server, response| ServerItems { response, server },
    )
    .await
}

pub(super) async fn fetch_indexed(
    state: &MediaServices,
    request: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    targets: Vec<CatalogFetchTarget>,
    failures: usize,
) -> Result<FetchedCatalog<super::streaming::Source>, ApplicationError> {
    let sort = Arc::new(policy.sort.clone());
    fetch_catalog_operation(
        state,
        request,
        policy,
        targets,
        FetchMode::VirtualLibrary,
        failures,
        move |source| {
            let sort = sort.clone();
            async move {
                let SourceRequest {
                    changes,
                    index,
                    state,
                    request,
                    target,
                    ..
                } = source;
                let store = state.catalog_snapshots.item_store();
                let title_year = state.merge_by_title_year_enabled().await;
                let mut source =
                    super::streaming::Source::new(target.server, StoredListing::new(store.clone()));
                let prepare = move |page: ItemsResponseVariants, _: Option<PageRecords>| {
                    let mut items = page.into_items();
                    let metadata =
                        super::streaming::Metadata::from_page(&mut items, &sort, title_year);
                    let records = store.prepare(items, None, |_| Default::default())?;
                    Ok((metadata, records))
                };
                let cached = match &changes {
                    Some(plan) => plan.restore(index).await,
                    None => None,
                };
                let (shape, outcome) = if let Some(response) = cached {
                    let shape = ResponseShape::from_responses([&response]);
                    source.extend(prepare(response, None)?);
                    (shape, FetchOutcome::Reused)
                } else {
                    let server = source.server.clone();
                    let shape = scan_pages(
                        index,
                        &state,
                        request,
                        &target.session,
                        &server,
                        ScanPolicy::Items,
                        Box::new(prepare),
                        |page| {
                            source.extend(page);
                            Ok(())
                        },
                    )
                    .await?;
                    if let Some(plan) = changes {
                        let counted = shape == ResponseShape::Counted;
                        source = tokio::task::spawn_blocking(move || {
                            plan.capture_listing(index, &source.listing, counted);
                            source
                        })
                        .await
                        .map_err(|e| ApplicationError::Internal(e.into()))?;
                    }
                    (shape, FetchOutcome::Complete)
                };
                Ok((
                    FetchedServerItems {
                        server_items: source,
                        outcome,
                        source_parent_id: None,
                    },
                    shape,
                ))
            }
        },
    )
    .await
}

pub(super) struct CompactSource {
    pub(super) listing: StoredListing,
    pub(super) keys: Vec<SortKey>,
}

pub(super) async fn fetch_compact_catalog(
    state: &MediaServices,
    request: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    targets: Vec<CatalogFetchTarget>,
    failures: usize,
    name_policy: crate::media::presentation::ItemNamePolicy,
) -> Result<FetchedCatalog<CompactSource>, ApplicationError> {
    let sort = Arc::new(policy.sort.clone());
    let searchable = policy.search.is_some();
    fetch_catalog_operation(
        state,
        request,
        policy,
        targets,
        FetchMode::Listing,
        failures,
        move |source| fetch_compact_source(source, sort.clone(), name_policy, searchable),
    )
    .await
}

async fn fetch_compact_source(
    source: SourceRequest,
    sort: Arc<SortPolicy>,
    name_policy: crate::media::presentation::ItemNamePolicy,
    searchable: bool,
) -> Result<(FetchedServerItems<CompactSource>, ResponseShape), ApplicationError> {
    let SourceRequest {
        changes,
        index,
        state,
        request,
        target,
        ..
    } = source;
    let store = state.catalog_snapshots.item_store();
    let mut listing = StoredListing::new(Arc::clone(&store));
    let mut keys = Vec::new();
    let server_name = target.server.name.clone();
    // Sort keys and records are made on each page's task; the scan only
    // adds them in order. Names this listing presents differently go to its
    // overlay, so shared records keep the backend's names.
    let prepare = move |page: ItemsResponseVariants, records: Option<PageRecords>| {
        let items = page.into_items();
        let keys = items
            .iter()
            .map(|item| {
                let mut key = sort.key(item);
                key.title = searchable.then(|| super::search::PendingTitle::new(item, None));
                key
            })
            .collect::<Vec<_>>();
        store
            .prepare(items, records, |item| {
                name_policy.renamed(item, &server_name)
            })
            .map(|items| (keys, items))
    };
    let cached = match &changes {
        Some(plan) => plan.restore(index).await,
        None => None,
    };
    let (shape, outcome) = if let Some(response) = cached {
        let shape = ResponseShape::from_responses([&response]);
        let (cached_keys, items) = tokio::task::spawn_blocking(move || prepare(response, None))
            .await
            .map_err(|e| ApplicationError::Internal(e.into()))??;
        keys = cached_keys;
        listing.extend_prepared(items);
        (shape, FetchOutcome::Reused)
    } else {
        let shape = scan_pages(
            index,
            &state,
            request,
            &target.session,
            &target.server,
            ScanPolicy::Items,
            Box::new(prepare),
            |(page_keys, items)| {
                keys.extend(page_keys);
                listing.extend_prepared(items);
                Ok(())
            },
        )
        .await?;
        let counted = shape == ResponseShape::Counted;
        match changes {
            Some(plan) if plan.keeps_directory(index) => {
                listing = tokio::task::spawn_blocking(move || {
                    plan.capture_listing(index, &listing, counted);
                    listing
                })
                .await
                .map_err(|e| ApplicationError::Internal(e.into()))?;
            }
            Some(plan) if counted => plan.record(index, keys.len()),
            _ => {}
        }
        (shape, FetchOutcome::Complete)
    };
    Ok((
        FetchedServerItems {
            server_items: CompactSource { listing, keys },
            outcome,
            source_parent_id: None,
        },
        shape,
    ))
}

async fn fetch_catalog_operation<T, F, Fut>(
    state: &MediaServices,
    original_request: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    targets: Vec<CatalogFetchTarget>,
    mode: FetchMode,
    mut failures: usize,
    fetch_source: F,
) -> Result<FetchedCatalog<T>, ApplicationError>
where
    T: TitleListing + Send + 'static,
    F: Fn(SourceRequest) -> Fut,
    Fut: Future<Output = Result<(FetchedServerItems<T>, ResponseShape), ApplicationError>>
        + Send
        + 'static,
{
    let unavailable_targets = failures;
    let mut join_set = JoinSet::new();
    let mut outcomes = source_outcomes(&targets);
    let show = matches!(mode, FetchMode::Show);
    let seasons = if show {
        show_seasons(state, original_request).await?
    } else {
        None
    };

    for (index, target) in targets.into_iter().enumerate() {
        let Some(mut request) = original_request.try_clone() else {
            error!("Failed to clone request for server: {}", target.server.name);
            failures += 1;
            continue;
        };
        if let Some(mappings) = &seasons {
            let Some(mapping) = mappings
                .iter()
                .find(|mapping| mapping.server_id == target.server.id)
            else {
                continue;
            };
            let pairs = request
                .url()
                .query_pairs()
                .map(|(key, value)| {
                    let value = if key.eq_ignore_ascii_case("SeasonId") {
                        mapping.virtual_media_id.as_str().to_owned()
                    } else {
                        value.into_owned()
                    };
                    (key.into_owned(), value)
                })
                .collect::<Vec<_>>();
            request
                .url_mut()
                .query_pairs_mut()
                .clear()
                .extend_pairs(pairs);
        }
        // UserViews discovery consumes the raw, unmodified folder request.
        if !matches!(mode, FetchMode::Root) {
            if !show
                && !super::filters::restrict_named_ids(state, request.url_mut(), target.server.id)
                    .await?
            {
                continue;
            }
            policy.prepare_upstream(
                request.url_mut(),
                target.parent.is_some()
                    || matches!(mode, FetchMode::VirtualLibrary | FetchMode::Show),
            );
        }
        let source_parent_id = target.parent.as_ref().map(|parent| parent.backend.clone());
        let titles = target
            .parent
            .as_ref()
            .and_then(|parent| parent.titles.clone());
        if let Some(parent) = target.parent.as_ref() {
            if show {
                if let Some(url) = replace_path_id(request.url(), "Shows", parent.member.as_str()) {
                    *request.url_mut() = url;
                }
            } else {
                *request.url_mut() =
                    replace_aggregate_parent_id(request.url(), &parent.requested, &parent.member);
            }
        }
        // A bounded row needs each backend's first `StartIndex + Limit` items in one
        // request that keeps the client's `EnableTotalRecordCount=false`.
        let upstream_limited = policy.is_upstream_window();
        let pagination = policy.pagination;
        let fetch = fetch_source(SourceRequest {
            changes: policy.changes.clone(),
            index,
            state: state.clone(),
            request,
            target,
            pagination,
            upstream_limited,
            keep_as: policy
                .cold_feed
                .as_ref()
                .map(|feed| format!("{feed}|{index}")),
        });
        join_set.spawn(async move {
            let result = async {
                let (mut fetched, shape) = fetch.await?;
                fetched.source_parent_id = source_parent_id;
                if let Some(titles) = titles {
                    // Checking a large library must not block request workers.
                    fetched = tokio::task::spawn_blocking(move || {
                        fetched.server_items.retain_titles(&titles)?;
                        Ok::<_, ApplicationError>(fetched)
                    })
                    .await
                    .map_err(|error| ApplicationError::Internal(error.into()))??;
                }
                Ok((fetched, shape))
            };
            (index, result.await)
        });
    }

    if join_set.is_empty() && failures == 0 {
        return Ok(FetchedCatalog {
            server_items: Vec::new(),
            response_shape: ResponseShape::Counted,
            report: CatalogReport::new(outcomes, unavailable_targets),
        });
    }
    let (indexed_results, _) = collect_federated_results(
        join_set,
        failures,
        &mut outcomes,
        policy
            .cold_feed
            .is_some()
            .then_some(super::snapshots::FEED_WAIT),
        |(items, _)| items.outcome,
    )
    .await?;
    let mut response_shape = ResponseShape::Bare;
    let server_items = indexed_results
        .into_iter()
        .map(|(_, (items, shape))| {
            if shape == ResponseShape::Counted {
                response_shape = shape;
            }
            items
        })
        .collect();

    Ok(FetchedCatalog {
        server_items,
        response_shape,
        report: CatalogReport::new(outcomes, unavailable_targets),
    })
}

/// After `patience`, sources that have not answered count as failed if another
/// one has. Their requests go on.
async fn collect_federated_results<T: Send + 'static>(
    mut join_set: JoinSet<(usize, Result<T, ApplicationError>)>,
    mut failures: usize,
    outcomes: &mut [SourceOutcome],
    patience: Option<Duration>,
    outcome: impl Fn(&T) -> FetchOutcome,
) -> Result<(Vec<(usize, T)>, usize), ApplicationError> {
    let mut indexed_results = Vec::new();
    let mut causes = Vec::new();
    let deadline = tokio::time::sleep(patience.unwrap_or_default());
    tokio::pin!(deadline);
    loop {
        let result = tokio::select! {
            biased;
            result = join_set.join_next() => match result {
                Some(result) => result,
                None => break,
            },
            () = &mut deadline, if patience.is_some() && !indexed_results.is_empty() => {
                failures += join_set.len();
                join_set.detach_all();
                break;
            }
        };
        match result {
            Ok((index, Ok(items))) => {
                let result = outcome(&items);
                outcomes[index].outcome = result;
                if matches!(result, FetchOutcome::Partial(_)) {
                    failures += 1;
                } else {
                    indexed_results.push((index, items));
                }
            }
            Ok((index, Err(e))) => {
                failures += 1;
                error!("Federated server request failed: {:?}", e);
                if let ApplicationError::IncompleteCatalog { reason, .. } = &e {
                    outcomes[index].outcome = FetchOutcome::Partial(*reason);
                }
                causes.push(e);
            }
            Err(e) => {
                failures += 1;
                error!("Task failed: {:?}", e);
                causes.push(ApplicationError::Internal(e.into()));
            }
        }
    }

    if indexed_results.is_empty() {
        error!("All federated server requests failed");
        return Err(ApplicationError::SourcesFailed(causes));
    }
    if failures > 0 {
        warn!(
            failures,
            "Serving available federation sources; failed sources retain their inventories"
        );
    }

    indexed_results.sort_by_key(|(index, _)| *index);
    Ok((indexed_results, failures))
}

pub(super) async fn fetch_inventory(
    state: &MediaServices,
    request: &super::OperationRequest,
    policy: &CatalogRequestPolicy,
    targets: Vec<CatalogFetchTarget>,
) -> Result<FetchedCatalog<RawServerItems>, ApplicationError> {
    let skipped = super::library_resolution::unavailable_source_count(request, &targets);
    fetch_catalog_operation(
        state,
        &request.original_request,
        policy,
        targets,
        FetchMode::Root,
        skipped,
        |source| {
            fetch_merge_input(source, fetch_library_inventory, |server, response| {
                RawServerItems { server, response }
            })
        },
    )
    .await
}

pub(super) async fn fetch_items_from_server(
    index: usize,
    state: MediaServices,
    request: reqwest::Request,
    session: AuthorizationSession,
    server: Server,
    pagination: Pagination,
) -> Result<ServerItems, ApplicationError> {
    let proxy_api_key = JellyfinAuthorization::from_headers_url(request.headers(), request.url())
        .and_then(|auth| auth.token_ref().map(str::to_string));
    let mut request = request;
    normalize_upstream_pagination(request.url_mut(), pagination);
    let request = prepare_backend_request(request, &state, &session, &server).await?;
    let mut response = execute_raw_items_request(index, &state, request, &server).await?;
    track_discovered_libraries(&state, &server, &response).await;
    process_items_response_json(&mut response, &state, &server, proxy_api_key.as_deref()).await?;

    debug!(
        "Successfully retrieved {} items from server: {}",
        response.len(),
        server.name
    );
    trace!(
        "Items from server '{}' at index {}: {}",
        server.name,
        index,
        serde_json::to_string(&response).unwrap_or_default()
    );

    Ok(ServerItems { response, server })
}

async fn scan_items(
    index: usize,
    state: &MediaServices,
    request: reqwest::Request,
    session: &AuthorizationSession,
    server: &Server,
    policy: ScanPolicy,
) -> Result<ItemsResponseVariants, ApplicationError> {
    let mut items = Vec::new();
    let shape = scan_pages(
        index,
        state,
        request,
        session,
        server,
        policy,
        Box::new(|page, _| Ok(page)),
        |page: ItemsResponseVariants| {
            items.extend(page.into_items());
            Ok(())
        },
    )
    .await?;
    let count = items.len();
    Ok(shape.wrap(items, count, Pagination::unbounded()))
}

/// Pass each validated page to the consumer, strictly in offset order.
/// Item scans translate pages and stage discoveries. A successful scan
/// publishes those discoveries, while inventory scans return raw IDs to their
/// caller.
///
/// Once a counted page has told us the size of the listing, up to
/// [`UPSTREAM_SCAN_CONCURRENCY`] further pages are in flight while earlier
/// ones are consumed. Each page is fetched, parsed and translated on its own
/// task, so pages are processed in parallel and the backend never waits for
/// the proxy. Library inventories and uncounted listings stay sequential.
#[allow(clippy::too_many_arguments)]
async fn scan_pages<P: Send + 'static>(
    index: usize,
    state: &MediaServices,
    request: reqwest::Request,
    session: &AuthorizationSession,
    server: &Server,
    policy: ScanPolicy,
    prepare: Box<PreparePage<P>>,
    mut accept_page: impl FnMut(P) -> Result<(), ApplicationError>,
) -> Result<ResponseShape, ApplicationError> {
    let proxy_api_key = JellyfinAuthorization::from_headers_url(request.headers(), request.url())
        .and_then(|auth| auth.token_ref().map(str::to_string));
    let mut request = prepare_backend_request(request, state, session, server).await?;
    let types = super::query::CatalogQuery::from_url(request.url())
        .policy()
        .inventory_types;
    let inventory = matches!(policy, ScanPolicy::Items) && !types.is_empty();
    // The admin statistics follow every account's complete library.
    let whole_library = inventory
        && !request
            .url()
            .query_pairs()
            .any(|(key, _)| narrows_library(&key));
    if whole_library {
        complete_library_listing(request.url_mut());
    }
    let mut indexed = Vec::new();
    let began = std::time::Instant::now();
    if inventory {
        tracing::info!(server = %server.name, server_id = %server.id, ?types, "Starting backend media scan");
    }
    // Item scans built for a shared listing reuse the item data other
    // viewers' scans left behind.
    let shared = if matches!(policy, ScanPolicy::Items) {
        // Delivery URLs carry the scan's token: only the shared listing
        // token, or none, can be handed to other viewers.
        let token = proxy_api_key.as_deref();
        let context = translation_context(state, server, token.is_some()).await;
        state.catalog_snapshots.shared_items().plan(
            server.id,
            &request,
            context,
            token.is_none_or(|token| token == super::snapshots::SHARED_TOKEN),
        )
    } else {
        None
    };
    let mut libraries = Vec::new();
    // The configured timeout bounds each page, not the size of a valid catalog.
    let page_timeout = Duration::from_secs(state.config.read().await.timeout.clamp(1, 300));
    let mut progress = ScanProgress::default();

    let mut known_total: Option<usize> = None;
    // The client response keeps a counted shape even when the total is unreliable.
    let mut counted = false;
    let mut page_size = UPSTREAM_PAGE_SIZE;
    // Length of the last short page. A backend that caps its pages returns
    // the same short length again; one that returned a short page only once
    // keeps the full page size.
    let mut short_page: Option<usize> = None;
    let job = Arc::new(PageJob {
        index,
        state: state.clone(),
        server: server.clone(),
        proxy_api_key,
        shared,
        permits: state.catalog_snapshots.scan_permits(server.id),
        page_timeout,
        translate: matches!(policy, ScanPolicy::Items),
        whole_library,
        prepare,
    });
    let mut in_flight = InFlight {
        pages: Default::default(),
    };
    loop {
        let offset = progress.offset();
        let mut next = in_flight.pages.back().map_or(offset, |(end, _)| *end);
        let ahead = match (policy, known_total) {
            // Probe the next page alone after a short one.
            _ if short_page.is_some() => 1,
            (ScanPolicy::Items, Some(_)) => UPSTREAM_SCAN_CONCURRENCY,
            _ => 1,
        };
        while in_flight.pages.len() < ahead
            && (in_flight.pages.is_empty() || known_total.is_some_and(|total| next < total))
        {
            let (lean, template) = job
                .shared
                .as_ref()
                .map_or((false, &request), SharedScan::request);
            let mut page_request = template
                .try_clone()
                .ok_or(ApplicationError::MissingIdentity("cloneable catalog page"))?;
            if matches!(policy, ScanPolicy::Items) || next > 0 {
                set_upstream_page(page_request.url_mut(), next, page_size);
            }
            let page = PageRequest {
                request: page_request,
                lean,
                start: next,
                limit: page_size,
            };
            in_flight
                .pages
                .push_back((next + page_size, tokio::spawn(job.clone().run(page))));
            next += page_size;
        }
        let (_, task) = in_flight.pages.pop_front().expect("a page is in flight");
        let FetchedPage {
            meta,
            libraries: discovered,
            indexed: page_index,
            processed,
        } = task
            .await
            .map_err(|error| ApplicationError::Internal(error.into()))?
            .map_err(|error| error.into_application_error(offset == 0))?;
        if let Some(total) = meta.total() {
            known_total = Some(total);
        }
        counted |= meta.is_counted();
        let bare_inventory = matches!(policy, ScanPolicy::LibraryInventory) && !meta.is_counted();
        let received = meta.len();
        let step = progress.accept_meta(&meta)?;
        libraries.extend(discovered);
        accept_page(processed?)?;
        indexed.extend(page_index);
        if step == super::scan::ScanStep::Complete || bare_inventory {
            break;
        }
        if received < page_size {
            // A backend may return a short page before the end. Pages
            // requested after it then start at the wrong offset, so drop
            // them and continue from what was actually received. Two short
            // pages of the same length mean the backend caps its pages, so
            // request that size from then on.
            in_flight.abort();
            if known_total.is_some() && matches!(policy, ScanPolicy::Items) {
                if short_page == Some(received) {
                    page_size = received;
                    short_page = None;
                } else {
                    short_page = Some(received);
                }
            }
            continue;
        }
        short_page = None;
    }
    in_flight.abort();
    if inventory {
        tracing::info!(server = %server.name, server_id = %server.id, items = progress.offset(), elapsed_ms = began.elapsed().as_millis(), "Finished backend media scan");
    }
    if matches!(policy, ScanPolicy::Items) {
        track_libraries(state, server, &libraries).await;
    }
    if whole_library {
        let saved = state
            .statistics
            .save_index(server.id, &session.user_id, indexed);
        if let Err(error) = saved.await {
            warn!(error = &error as &dyn std::error::Error, server = %server.name, "Could not update library statistics");
        }
    }
    Ok(if counted {
        ResponseShape::Counted
    } else {
        ResponseShape::Bare
    })
}

/// Turns a translated page into what the scan's consumer takes, on the
/// page's own task. Pages of scans that share item data come with their
/// items' registry identities.
type PreparePage<P> =
    dyn Fn(ItemsResponseVariants, Option<PageRecords>) -> Result<P, ApplicationError> + Send + Sync;

type PageTask<P> = tokio::task::JoinHandle<Result<FetchedPage<P>, PageError>>;

/// Pages requested ahead of the one being consumed, in offset order.
struct InFlight<P> {
    // All queued requests have the same size until a short page clears the queue.
    pages: std::collections::VecDeque<(usize, PageTask<P>)>,
}

impl<P> InFlight<P> {
    fn abort(&mut self) {
        for (_, task) in self.pages.drain(..) {
            task.abort();
        }
    }
}

impl<P> Drop for InFlight<P> {
    fn drop(&mut self) {
        self.abort();
    }
}

enum PageError {
    Status(ApplicationError),
    Elapsed(tokio::time::error::Elapsed),
}

impl PageError {
    // Preserve the original failure on the first request. A continuation
    // or a full-page retry failed after we already received partial data.
    fn into_application_error(self, first: bool) -> ApplicationError {
        let (reason, cause) = match self {
            Self::Status(error) if first => return error,
            Self::Elapsed(error) if first => {
                return ApplicationError::Internal(error.into()).at(FailureStage::CatalogDeadline)
            }
            Self::Status(error) => (PartialReason::Failed, error),
            Self::Elapsed(error) => (
                PartialReason::Deadline,
                ApplicationError::Internal(error.into()),
            ),
        };
        ApplicationError::IncompleteCatalog {
            reason,
            cause: Some(Box::new(cause)),
        }
    }
}

/// A fetched page: what paging validation needs of the upstream page, and
/// the page as the consumer receives it.
struct FetchedPage<P> {
    meta: super::scan::PageMeta,
    libraries: Vec<DiscoveredLibrary>,
    /// The page's items for the admin statistics, if the scan feeds them.
    indexed: Vec<IndexedItem>,
    processed: Result<P, ApplicationError>,
}

struct PageRequest {
    request: reqwest::Request,
    /// Requested lean.
    lean: bool,
    start: usize,
    limit: usize,
}

/// Everything a page task needs, owned, so pages run on their own tasks.
struct PageJob<P> {
    index: usize,
    state: MediaServices,
    server: Server,
    proxy_api_key: Option<String>,
    shared: Option<SharedScan>,
    permits: Arc<tokio::sync::Semaphore>,
    page_timeout: Duration,
    /// Item scans translate their pages; inventory scans keep them raw.
    translate: bool,
    /// The scan also feeds the admin statistics.
    whole_library: bool,
    prepare: Box<PreparePage<P>>,
}

impl<P: Send + 'static> PageJob<P> {
    async fn run(self: Arc<Self>, page: PageRequest) -> Result<FetchedPage<P>, PageError> {
        let PageRequest {
            request,
            lean,
            start,
            limit,
        } = page;
        let url = request.url().clone();
        let page = self.fetch(request).await?;
        let meta = super::scan::PageMeta::of_listing(&page, &url);
        if !self.translate {
            return Ok(FetchedPage {
                meta,
                libraries: Vec::new(),
                indexed: Vec::new(),
                processed: (self.prepare)(page, None),
            });
        }
        let libraries = discovered_libraries_from_response(self.server.id, &page);
        // Translation replaces the IDs, and keeps every item in place.
        let mut ids = Vec::new();
        if self.whole_library {
            ids.extend(page.items().iter().map(|item| item.id.clone()));
        }
        let processed = match &self.shared {
            Some(scan) => {
                self.translate_shared(
                    scan,
                    SharedPage {
                        page,
                        lean,
                        start,
                        limit,
                    },
                )
                .await
            }
            None => translate_page(
                page,
                &self.state,
                &self.server,
                self.proxy_api_key.as_deref(),
            )
            .await
            .map(|page| (page, None)),
        };
        let indexed = processed.as_ref().map_or_else(
            |_| Vec::new(),
            |(page, _)| {
                ids.iter()
                    .zip(page.items())
                    .filter_map(|(id, item)| IndexedItem::new(id, item))
                    .collect()
            },
        );
        Ok(FetchedPage {
            meta,
            libraries,
            indexed,
            processed: processed.and_then(|(page, records)| (self.prepare)(page, records)),
        })
    }

    async fn fetch(&self, request: reqwest::Request) -> Result<ItemsResponseVariants, PageError> {
        // Waiting for a backend slot does not consume the request timeout.
        let _permit = self.permits.acquire().await;
        let page = execute_raw_items_request(self.index, &self.state, request, &self.server);
        tokio::time::timeout(self.page_timeout, page)
            .await
            .map_err(PageError::Elapsed)?
            .map_err(PageError::Status)
    }

    /// Translate a page of a scan that shares item data, with its items'
    /// registry identities. A lean page is completed from registered
    /// records, or fetched again in full when it holds items without a
    /// current record.
    async fn translate_shared(
        &self,
        scan: &SharedScan,
        page: SharedPage,
    ) -> Result<(ItemsResponseVariants, Option<PageRecords>), ApplicationError> {
        let shared = self.state.catalog_snapshots.shared_items();
        let SharedPage {
            mut page,
            lean,
            start,
            limit,
        } = page;
        let identities = scan.identify(page_items(&mut page));
        if !lean {
            return self.translate_full(scan, page, identities).await;
        }
        // Known items skip translation: their records already are translated.
        let received = identities.len();
        let items = std::mem::take(page_items(&mut page));
        match scan.assemble(shared, items, identities) {
            Assembled::Complete(items, records) => {
                *page_items(&mut page) = items;
                return Ok((page, Some(records)));
            }
            Assembled::Repair(mut items, records, missing) => {
                if self
                    .repair(scan, &mut items, &records, &missing)
                    .await
                    .is_some()
                {
                    *page_items(&mut page) = items;
                    return Ok((page, Some(records)));
                }
            }
            Assembled::Incomplete => {}
        }
        let mut request = scan
            .full_request()
            .try_clone()
            .ok_or(ApplicationError::MissingIdentity("cloneable catalog page"))?;
        set_upstream_page(request.url_mut(), start, limit);
        let mut full = self
            .fetch(request)
            .await
            .map_err(|error| error.into_application_error(false))?;
        // The scan already accepted the lean page's length. A listing that
        // changed in between is caught by the next build.
        if full.len() != received {
            return Err(ApplicationError::IncompleteCatalog {
                reason: PartialReason::Failed,
                cause: None,
            });
        }
        let identities = scan.identify(page_items(&mut full));
        self.translate_full(scan, full, identities).await
    }

    /// Repair a lean page only if every requested ID and Etag still matches.
    /// A backend may reorder the results, ignore Ids or change during the read.
    /// Any ambiguity sends the caller through the normal full-page fetch.
    async fn repair(
        &self,
        scan: &SharedScan,
        items: &mut [crate::protocol::models::MediaItem],
        records: &PageRecords,
        missing: &[usize],
    ) -> Option<()> {
        let mut request = scan.full_request().try_clone()?;
        if request.method() != reqwest::Method::GET
            || request
                .url()
                .query_pairs()
                .any(|(key, _)| key.eq_ignore_ascii_case("Ids"))
        {
            return None;
        }
        let ids = missing
            .iter()
            .map(|&i| items[i].id.as_str())
            .collect::<Vec<_>>();
        if ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 64 || id.contains(','))
        {
            return None;
        }
        set_upstream_page(request.url_mut(), 0, ids.len());
        request
            .url_mut()
            .query_pairs_mut()
            .append_pair("Ids", &ids.join(","));
        let mut response = self.fetch(request).await.ok()?;
        let fetched = page_items(&mut response);
        if fetched.len() != missing.len() {
            return None;
        }
        for (index, id) in ids.iter().enumerate() {
            let at = fetched[index..].iter().position(|item| item.id == *id)?;
            fetched.swap(index, index + at);
        }
        let identities = scan.identify(fetched);
        if !missing
            .iter()
            .zip(&identities)
            .all(|(&index, id)| records.matches(index, id))
        {
            return None;
        }
        let translated = translate_page(
            response,
            &self.state,
            &self.server,
            self.proxy_api_key.as_deref(),
        )
        .await
        .ok()?;
        if translated.len() != missing.len() {
            return None;
        }
        for (&index, item) in missing.iter().zip(translated.into_items()) {
            items[index] = item;
        }
        Some(())
    }

    async fn translate_full(
        &self,
        scan: &SharedScan,
        page: ItemsResponseVariants,
        identities: Vec<Option<super::shared_items::Identity>>,
    ) -> Result<(ItemsResponseVariants, Option<PageRecords>), ApplicationError> {
        let translated = translate_page(
            page,
            &self.state,
            &self.server,
            self.proxy_api_key.as_deref(),
        )
        .await?;
        // Translation keeps every item in place; anything else must not
        // attach identities to the wrong items.
        let records = (translated.len() == identities.len()).then(|| scan.records(identities));
        Ok((translated, records))
    }
}

/// What shapes translated items besides the request: the backend, the
/// proxy's public identity and whether delivery URLs carry a token.
async fn translation_context(state: &MediaServices, server: &Server, token: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let config = state.config.read().await;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!(
        "{token}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        server.url.as_str(),
        server.media_streaming_mode,
        config.url_prefix,
        config.public_address,
        config.server_id,
        config.server_name,
        config.media_streaming_mode,
    )
    .hash(&mut hasher);
    hasher.finish()
}

struct SharedPage {
    page: ItemsResponseVariants,
    /// Requested lean.
    lean: bool,
    start: usize,
    limit: usize,
}

fn page_items(page: &mut ItemsResponseVariants) -> &mut Vec<crate::protocol::models::MediaItem> {
    match page {
        ItemsResponseVariants::WithCount(counted) => &mut counted.items,
        ItemsResponseVariants::Bare(items) => items,
    }
}

async fn fetch_library_inventory(
    source: SourceRequest,
) -> Result<(ItemsResponseVariants, FetchOutcome), ApplicationError> {
    let SourceRequest {
        index,
        state,
        mut request,
        target,
        ..
    } = source;
    let CatalogFetchTarget {
        session, server, ..
    } = target;
    // Keep the first request unpaginated for ordinary Jellyfin user Views.
    // MediaFolders can be an administrator-wide inventory; filtered Views are
    // not evidence that omitted libraries are inaccessible to this viewer.
    let generation = if CatalogEndpoint::from_url(request.url()) == CatalogEndpoint::UserViews {
        Some(
            state
                .virtual_library_service
                .begin_viewer_inventory()
                .await
                .map_err(ApplicationError::Storage)?,
        )
    } else {
        None
    };
    let unfiltered = super::query::has_only_presentation_parameters(request.url());
    normalize_upstream_pagination(request.url_mut(), Pagination::unbounded());
    let mut response = scan_items(
        index,
        &state,
        request,
        &session,
        &server,
        ScanPolicy::LibraryInventory,
    )
    .await?;
    apply_library_type_overrides(&state, server.id, page_items(&mut response)).await?;
    // Commit discoveries only after all pages succeeded. A failed continuation
    // must not make a partial inventory look authoritative.
    let libraries = discovered_libraries_from_response(server.id, &response);
    if let Some(generation) = generation {
        // A folder without a usable name was skipped by discovery.
        // Its absence from the list cannot justify removing a route.
        let complete = unfiltered
            && response
                .items()
                .iter()
                .filter(|item| is_library_folder(item))
                .count()
                == libraries.len();
        state
            .virtual_library_service
            .record_viewer_libraries(
                &session.user_id,
                server.id,
                generation,
                complete,
                &libraries,
            )
            .await
            .map_err(ApplicationError::Storage)?;
    } else {
        track_libraries(&state, &server, &libraries).await;
    }
    Ok((response, FetchOutcome::Complete))
}

async fn prepare_backend_request(
    request: reqwest::Request,
    state: &MediaServices,
    session: &AuthorizationSession,
    server: &Server,
) -> Result<reqwest::Request, ApplicationError> {
    let auth = JellyfinAuthorization::Authorization(session.to_authorization());
    // This executor only receives concrete targets from access-checked plans.
    // Preserve its established session Authorization wire style.
    let target = crate::application::request::context::AuthorizedTarget::new(
        server.clone(),
        Some(session.clone()),
        Some(auth),
        None,
    )
    .map_err(|error| ApplicationError::Internal(error.into()).at(FailureStage::CatalogEncoding))?;
    state
        .request_builder()
        .build(&target, &request)
        .await
        .map_err(Into::into)
}

async fn execute_raw_items_request(
    index: usize,
    state: &MediaServices,
    request: reqwest::Request,
    server: &Server,
) -> Result<ItemsResponseVariants, ApplicationError> {
    // Straight into items: a JSON value first would double the parsing.
    let items_response = crate::application::request::response::execute_json_request::<
        ItemsResponseVariants,
    >(&state.reqwest_client, request)
    .await
    .inspect_err(|e| {
        error!("Failed to get items from server '{}': {:?}", server.name, e);
    })?;
    debug!(
        "Fetched {} raw items from server '{}' at index {}",
        items_response.len(),
        server.name,
        index
    );

    Ok(items_response)
}

/// Give libraries the type an administrator chose for them. Everything after
/// this point (virtual library membership, merging libraries by name, viewer
/// access and what clients are shown) then sees the chosen type.
async fn apply_library_type_overrides(
    state: &MediaServices,
    server_id: ServerId,
    items: &mut [crate::protocol::models::MediaItem],
) -> Result<(), ApplicationError> {
    let overrides = state
        .virtual_library_service
        .library_type_overrides(server_id)
        .await
        .map_err(ApplicationError::Storage)?;
    if overrides.is_empty() {
        return Ok(());
    }
    for item in items.iter_mut().filter(|item| {
        matches!(
            item.item_type,
            crate::protocol::models::enums::BaseItemKind::UserView
                | crate::protocol::models::enums::BaseItemKind::CollectionFolder
        )
    }) {
        if let Some(kind) = overrides.get(&normalize_library_id(&item.id)) {
            item.collection_type =
                serde_json::from_value(serde_json::Value::String(kind.clone())).ok();
        }
    }
    Ok(())
}

async fn track_discovered_libraries(
    state: &MediaServices,
    server: &Server,
    response: &ItemsResponseVariants,
) {
    let libraries = discovered_libraries_from_response(server.id, response);
    track_libraries(state, server, &libraries).await;
}

async fn track_libraries(state: &MediaServices, server: &Server, libraries: &[DiscoveredLibrary]) {
    if let Err(error) = state
        .virtual_library_service
        .track_discovered_libraries(libraries)
        .await
    {
        warn!(
            "Failed to track libraries observed on server '{}': {error}",
            server.name
        );
    }
}

fn discovered_libraries_from_response(
    server_id: ServerId,
    response: &ItemsResponseVariants,
) -> Vec<DiscoveredLibrary> {
    response
        .items()
        .iter()
        .filter_map(|item| {
            let (kind, name) = library_metadata(item)?;
            Some(DiscoveredLibrary {
                server_id,
                original_library_id: item.id.clone(),
                name: name.to_owned(),
                collection_type: kind.to_owned(),
            })
        })
        .collect()
}

/// Translate a scanned listing one upstream page at a time. Each page goes
/// through the same JSON translation as before, in the same envelope shape, so
/// a large catalog never exists as a single JSON tree.
pub(super) async fn process_items_response_json(
    response: &mut ItemsResponseVariants,
    state: &MediaServices,
    server: &Server,
    proxy_api_key: Option<&str>,
) -> Result<(), ApplicationError> {
    let (items, envelope) = match response {
        ItemsResponseVariants::WithCount(counted) => (
            std::mem::take(&mut counted.items),
            Some((counted.total_record_count, counted.start_index)),
        ),
        ItemsResponseVariants::Bare(items) => (std::mem::take(items), None),
    };
    let mut translated = Vec::with_capacity(items.len());
    let mut items = items.into_iter().peekable();
    // An empty listing still goes through translation once, as before.
    let mut first = true;
    while first || items.peek().is_some() {
        first = false;
        let chunk = items.by_ref().take(UPSTREAM_PAGE_SIZE).collect::<Vec<_>>();
        let page = match envelope {
            Some((total_record_count, start_index)) => {
                ItemsResponseVariants::WithCount(ItemsResponseWithCount {
                    items: chunk,
                    total_record_count,
                    start_index,
                })
            }
            None => ItemsResponseVariants::Bare(chunk),
        };
        let page = translate_page(page, state, server, proxy_api_key).await?;
        translated.extend(page.into_items());
    }
    match response {
        ItemsResponseVariants::WithCount(counted) => counted.items = translated,
        ItemsResponseVariants::Bare(items) => *items = translated,
    }
    Ok(())
}

async fn translate_page(
    page: ItemsResponseVariants,
    state: &MediaServices,
    server: &Server,
    proxy_api_key: Option<&str>,
) -> Result<ItemsResponseVariants, ApplicationError> {
    let mut page_json = serde_json::to_value(&page).map_err(ApplicationError::Serialization)?;
    // Keep only the IDs needed for discovery logging while translation
    // holds the JSON page and waits for database batches.
    let mut media_ids = Vec::with_capacity(page.len());
    for item in page.into_items() {
        if crate::media::identity::MediaKind::from_item_kind(&item.item_type).is_some() {
            media_ids.push(item.id);
        }
    }
    // Resolve the page's media IDs in batches. If that fails, translation
    // still maps each ID on its own.
    let known = match state.prepare_media_mappings(&page_json, server).await {
        Ok((known, mut inserted)) => {
            // Exclude nested IDs, folders and mappings committed by a concurrent scan.
            if !inserted.is_empty() {
                let count = media_ids
                    .iter()
                    .filter(|id| inserted.remove(&crate::domain::ids::normalize_media_id(id)))
                    .count();
                if count > 0 {
                    tracing::info!(server = %server.name, server_id = %server.id, count, "Discovered new media in catalog page");
                }
            }
            Some(Arc::new(known))
        }
        Err(error) => {
            warn!("Batched media ID mapping failed, mapping one by one: {error:?}");
            None
        }
    };
    state
        .process_response_json_with(
            &mut page_json,
            server,
            ResponseProcessingProfile::Media,
            proxy_api_key,
            known,
        )
        .await
        .inspect_err(|error| {
            error!(
                "Failed to process media items from server '{}': {error:?}",
                server.name
            )
        })?;
    response_json_to_payload(page_json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::models::MediaItem;
    use crate::test_support::MediaFixture;
    use hyper::StatusCode;
    use serde_json::json;

    async fn collision_fixture() -> (
        MediaFixture,
        CatalogFetchTarget,
        crate::media::storage::MediaMapping,
        wiremock::MockServer,
    ) {
        use crate::{
            config::{AppConfig, MediaStreamingMode},
            media::storage::MediaStorageService,
            persistence::MIGRATOR,
            protocol::device::Device,
            servers::storage::ServerStorageService,
        };
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let upstream = wiremock::MockServer::start().await;
        let servers = ServerStorageService::new(pool.clone());
        let id = servers
            .add_server(
                "Catalog owner",
                &upstream.uri(),
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let server = servers.get_server_by_id(id).await.unwrap().unwrap();
        let media = MediaStorageService::new(pool.clone());
        let decoy = media
            .get_or_create_media_mapping(&"wrong-parent".into(), &server)
            .await
            .unwrap();
        let parent = media
            .get_or_create_media_mapping(&decoy.virtual_media_id.as_str().into(), &server)
            .await
            .unwrap();
        let season_decoy = media
            .get_or_create_media_mapping(&"wrong-season".into(), &server)
            .await
            .unwrap();
        let season = media
            .get_or_create_media_mapping(&season_decoy.virtual_media_id.as_str().into(), &server)
            .await
            .unwrap();
        let state = MediaFixture::new(pool, AppConfig::default());
        let session = AuthorizationSession {
            user_id: "viewer".into(),
            device: Device {
                client: "test".into(),
                device: "test".into(),
                device_id: "test".into(),
                version: "1".into(),
            },
            upstream_device_id: None,
            jellyfin_token: "backend-token".into(),
            original_user_id: "backend-viewer".into(),
        };
        (
            state,
            CatalogFetchTarget {
                session,
                server,
                parent: Some(super::super::library_resolution::ResolvedCatalogParent {
                    backend: parent.original_media_id,
                    titles: None,
                    member: parent.virtual_media_id,
                    requested: "aggregate".into(),
                }),
            },
            season,
            upstream,
        )
    }

    #[tokio::test]
    async fn catalog_fanout_preserves_json_causes_including_failed_continuation_pages() {
        use wiremock::{matchers::method, Mock, ResponseTemplate};
        for continuation in [false, true] {
            let (state, target, _, upstream) = collision_fixture().await;
            Mock::given(method("GET")).respond_with(move |request: &wiremock::Request| {
                let first_page = request.url.query_pairs().any(|(key, value)| key == "StartIndex" && value == "0");
                if continuation && first_page {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "Items":[{"Id":"first", "Type":"Movie"}], "TotalRecordCount":2, "StartIndex":0
                    }))
                } else {
                    ResponseTemplate::new(200).set_body_string("private-invalid-payload")
                }
            }).mount(&upstream).await;
            let request = reqwest::Request::new(
                reqwest::Method::GET,
                "http://proxy/Items?ParentId=aggregate&Recursive=true"
                    .parse()
                    .unwrap(),
            );
            let policy = CatalogRequestPolicy::from_url(request.url());
            let error = match fetch_catalog(
                &state,
                &request,
                &policy,
                vec![target],
                FetchMode::VirtualLibrary,
                0,
            )
            .await
            {
                Ok(_) => panic!("invalid JSON must fail catalog scan"),
                Err(error) => error,
            };

            let ApplicationError::SourcesFailed(causes) = &error else {
                panic!("typed source failures required")
            };
            assert_eq!(causes.len(), 1);
            if continuation {
                assert!(matches!(
                    causes[0],
                    ApplicationError::IncompleteCatalog {
                        reason: PartialReason::Failed,
                        ..
                    }
                ));
            }
            let mut cause: &(dyn std::error::Error + 'static) = &error;
            while !cause.is::<serde_json::Error>() {
                cause = cause
                    .source()
                    .expect("original JSON cause must survive federation");
            }
            assert!(!format!("{error:?}").contains("private-invalid-payload"));
            assert_eq!(
                upstream.received_requests().await.unwrap().len(),
                if continuation { 2 } else { 1 }
            );
        }
    }

    #[tokio::test]
    async fn catalog_parent_collision_translates_member_once_and_retains_original_metadata() {
        use wiremock::{
            matchers::{method, path, query_param},
            Mock, ResponseTemplate,
        };
        for key in ["pArEnTiD", "sErIeSiD", "sEaSoNiD"] {
            let (state, target, _, upstream) = collision_fixture().await;
            let original_parent = target.parent.as_ref().unwrap().backend.as_str().to_owned();
            Mock::given(method("GET"))
                .and(path("/Items"))
                .and(query_param(key, &original_parent))
                .and(query_param("Extension", "opaque/value"))
                .and(query_param("StartIndex", "0"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"Items":[],"TotalRecordCount":0,"StartIndex":0})),
                )
                .expect(1)
                .mount(&upstream)
                .await;
            let original = reqwest::Request::new(reqwest::Method::GET,
                format!("http://proxy/Items?{key}=aggregate&Extension=opaque%2Fvalue&StartIndex=7&Limit=2").parse().unwrap());
            let policy = CatalogRequestPolicy::from_url(original.url());
            let fetched = fetch_catalog(
                &state,
                &original,
                &policy,
                vec![target],
                FetchMode::VirtualLibrary,
                0,
            )
            .await
            .unwrap();
            assert_eq!(
                fetched.report.outcomes()[0]
                    .parent_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some(original_parent.as_str())
            );
            assert_eq!(
                fetched.server_items[0]
                    .source_parent_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some(original_parent.as_str())
            );
            let traffic = upstream.received_requests().await.unwrap();
            assert_eq!(traffic.len(), 1);
            assert!(!traffic[0].url.as_str().contains("wrong-parent"));
            assert!(original.url().as_str().contains("aggregate"));
        }
    }

    #[tokio::test]
    async fn show_and_season_collisions_translate_members_once_and_retain_original_metadata() {
        use wiremock::{
            matchers::{method, path, query_param},
            Mock, ResponseTemplate,
        };
        for endpoint in ["Seasons", "Episodes"] {
            let (state, target, season, upstream) = collision_fixture().await;
            let original_parent = target.parent.as_ref().unwrap().backend.as_str().to_owned();
            Mock::given(method("GET"))
                .and(path(format!("/Shows/{original_parent}/{endpoint}")))
                .and(query_param("sEaSoNiD", season.original_media_id.as_str()))
                .and(query_param("Extension", "kept"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"Items":[],"TotalRecordCount":0,"StartIndex":0})),
                )
                .expect(1)
                .mount(&upstream)
                .await;
            let original = reqwest::Request::new(
                reqwest::Method::GET,
                format!(
                    "http://proxy/Shows/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/{endpoint}?sEaSoNiD={}&Extension=kept",
                    season.virtual_media_id.as_str()
                )
                .parse()
                .unwrap(),
            );
            let policy = CatalogRequestPolicy::from_url(original.url());
            let fetched =
                fetch_catalog(&state, &original, &policy, vec![target], FetchMode::Show, 0)
                    .await
                    .unwrap();
            assert_eq!(
                fetched.report.outcomes()[0]
                    .parent_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some(original_parent.as_str())
            );
            assert_eq!(
                fetched.server_items[0]
                    .source_parent_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some(original_parent.as_str())
            );
            let traffic = upstream.received_requests().await.unwrap();
            assert_eq!(traffic.len(), 1);
            assert!(!traffic[0].url.as_str().contains("wrong-parent"));
            assert!(!traffic[0].url.as_str().contains("wrong-season"));
        }
    }

    #[tokio::test]
    async fn collection_retains_scan_reason_while_discarding_partial_items() {
        let mut tasks = JoinSet::new();
        tasks.spawn(async { (0, Ok(FetchOutcome::Complete)) });
        tasks.spawn(async { (1, Ok(FetchOutcome::Partial(PartialReason::Changed))) });
        tasks.spawn(async {
            (
                2,
                Err(ApplicationError::UpstreamStatus(StatusCode::BAD_GATEWAY)),
            )
        });
        let mut outcomes = (0..3)
            .map(|index| SourceOutcome {
                server_id: ServerId::new(index),
                parent_id: Some(format!("library-{index}").into()),
                outcome: FetchOutcome::Partial(PartialReason::Failed),
            })
            .collect::<Vec<_>>();
        let (visible, failures) =
            collect_federated_results(tasks, 0, &mut outcomes, None, |outcome| *outcome)
                .await
                .unwrap();
        assert_eq!(visible, vec![(0, FetchOutcome::Complete)]);
        assert_eq!(failures, 2);
        assert_eq!(
            outcomes[1].outcome,
            FetchOutcome::Partial(PartialReason::Changed)
        );
        assert_eq!(
            outcomes[1].parent_id.as_ref().map(|id| id.as_str()),
            Some("library-1")
        );
        assert_eq!(
            outcomes[2].outcome,
            FetchOutcome::Partial(PartialReason::Failed)
        );
    }

    #[test]
    fn raw_library_responses_expose_real_libraries_for_tracking() {
        let mut library = typed_media_item("real-library-id", "CollectionFolder", Some("movies"));
        library.name = Some("Movies".to_string());
        let mut live_tv = typed_media_item("live-tv", "UserView", Some("livetv"));
        live_tv.name = Some("Live TV".to_string());
        let response = ItemsResponseVariants::Bare(vec![
            library,
            live_tv,
            typed_media_item("movie", "Movie", None),
        ]);

        assert_eq!(
            discovered_libraries_from_response(ServerId::new(7), &response),
            vec![DiscoveredLibrary {
                server_id: ServerId::new(7),
                original_library_id: "real-library-id".to_string(),
                name: "Movies".to_string(),
                collection_type: "movies".to_string(),
            }]
        );
    }

    fn typed_media_item(id: &str, item_type: &str, collection_type: Option<&str>) -> MediaItem {
        let mut item = json!({
            "Id": id,
            "Type": item_type,
        });

        if let Some(collection_type) = collection_type {
            item["CollectionType"] = json!(collection_type);
        }

        serde_json::from_value(item).unwrap()
    }
}
