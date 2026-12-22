//! Fetch catalog pages from authorized backends with bounded scans and completeness evidence.
use std::{collections::VecDeque, future::Future, sync::Arc, time::Duration};

use jellyswarrm_catalog::{
    Assembled, CatalogEndpoint, CatalogQuery, Identity, PageRecords, Pagination, ResponseShape,
    StoredListing,
};
use jellyswarrm_media::{ItemsResponseVariants, ServerId, VirtualItemId};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, error, warn};

use crate::{
    auth::service::AuthorizationSession,
    domain::ids::BackendItemId,
    error::ApplicationError,
    index::{
        changes,
        filters::restrict_named_ids,
        merge::{RowReader, Rows},
        offload,
        request_policy::{
            complete_library_listing, narrows_library, normalize_upstream_pagination,
            replace_aggregate_parent_id, set_upstream_page, CatalogRequestPolicy,
            UPSTREAM_PAGE_SIZE, UPSTREAM_SCAN_CONCURRENCY,
        },
        scan::{
            incomplete, CatalogReport, FetchOutcome, PageMeta, PartialReason, ScanProgress,
            ScanStep, SourceOutcome,
        },
        shared_items::SharedScan,
        snapshots::FEED_WAIT,
        sources::{is_library_folder, library_metadata, CatalogFetchTarget, Combine, Sources},
    },
    libraries::service::DiscoveredLibrary,
    protocol::{
        caller::JellyfinAuthorization,
        url::{has_query_key, query_values, replace_path_id, rewrite_query},
    },
    request::caller::AuthorizedTarget,
    servers::storage::Server,
    services::Services,
    statistics::inventory::IndexedItem,
    upstream::response_json_to_payload,
};

/// What the sources of a listing returned.
pub(super) struct Fetched<T> {
    pub(super) sources: Vec<FetchedSource<T>>,
    pub(super) shape: ResponseShape,
    pub(super) report: CatalogReport,
}

pub(super) struct FetchedSource<T> {
    pub(super) server: Server,
    /// The library or show that was read, by the backend's ID.
    pub(super) parent: Option<BackendItemId>,
    pub(super) items: T,
    pub(super) outcome: FetchOutcome,
    shape: ResponseShape,
}

/// The items of one source, the shape they came in and how complete they are.
type SourceItems<T> = (T, ResponseShape, FetchOutcome);

/// One source's part of a listing, owned by its fetch task.
struct SourceRequest {
    state: Services,
    request: reqwest::Request,
    target: CatalogFetchTarget,
    /// Set if the source's first items are enough. Otherwise all are scanned.
    window: Option<Window>,
    changes: Option<Arc<changes::Plan>>,
    index: usize,
}

/// The first items of a source, in one request.
struct Window {
    page: Pagination,
    /// Where a cold feed keeps this source's answer.
    keep_as: Option<String>,
}

impl SourceRequest {
    /// The items an earlier build read, if a change check found them current.
    async fn unchanged(&self) -> Option<ItemsResponseVariants> {
        self.changes.as_ref()?.restore(self.index).await
    }

    async fn window(&mut self) -> Result<Option<ItemsResponseVariants>, ApplicationError> {
        let Some(Window { page, keep_as }) = self.window.take() else {
            return Ok(None);
        };
        normalize_upstream_pagination(self.request.url_mut(), page);
        let response = fetch_page(&self.state, &self.request, &self.target);
        let Some(key) = keep_as else {
            return response.await.map(Some);
        };
        let answers = &self.state.catalog_snapshots.feed_sources;
        let answer = answers.try_get_with(key, response).await;
        answer.map(Some).map_err(ApplicationError::Shared)
    }

    fn scan(&self, pages: Pages) -> Scan<'_> {
        Scan {
            state: &self.state,
            request: &self.request,
            target: &self.target,
            pages,
        }
    }
}

/// The translated items of `sources`.
pub(super) async fn fetch_items(
    state: &Services,
    request: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    sources: Sources,
) -> Result<Fetched<ItemsResponseVariants>, ApplicationError> {
    fetch_sources(state, request, policy, sources, |mut source| async move {
        if let Some(items) = source.window().await? {
            let shape = ResponseShape::of(&items);
            return Ok((items, shape, FetchOutcome::BoundedFeed));
        }
        let (items, shape) = source.scan(Pages::Translated).items().await?;
        Ok((items, shape, FetchOutcome::Complete))
    })
    .await
}

/// Fetch sources as rows of a stored listing, page by page. A source that a
/// change check found untouched is read back instead.
pub(super) async fn fetch_rows(
    state: &Services,
    request: &reqwest::Request,
    sources: Sources,
    reader: &Arc<RowReader>,
) -> Result<Fetched<Rows>, ApplicationError> {
    fetch_sources(state, request, &reader.policy, sources, |source| {
        fetch_source_rows(source, Arc::clone(reader))
    })
    .await
}

async fn fetch_source_rows(
    mut source: SourceRequest,
    reader: Arc<RowReader>,
) -> Result<SourceItems<Rows>, ApplicationError> {
    let store = source.state.catalog_snapshots.store.clone();
    let merged = reader.merging.is_some();
    let mut rows = Rows::new(StoredListing::new(Arc::clone(&store)));
    let server = source.target.server.name.clone();
    let read = move |page, records| reader.read(&store, &server, page, records);
    if let Some(items) = source.unchanged().await {
        let shape = ResponseShape::of(&items);
        let large = items.len() > UPSTREAM_PAGE_SIZE;
        rows.extend(offload(large, move || read(items, None)).await??);
        return Ok((rows, shape, FetchOutcome::Reused));
    }
    let (shape, outcome) = if let Some(items) = source.window().await? {
        let shape = ResponseShape::of(&items);
        rows.extend(read(items, None)?);
        (shape, FetchOutcome::BoundedFeed)
    } else {
        let scan = source.scan(Pages::Translated);
        let accept = |page| rows.extend(page);
        let shape = scan.run(Box::new(read), accept).await?;
        (shape, FetchOutcome::Complete)
    };
    if let Some(plan) = source.changes {
        let counted = shape == ResponseShape::Counted;
        rows.listing = plan
            .capture_listing(source.index, rows.listing, counted, merged)
            .await?;
    }
    Ok((rows, shape, outcome))
}

/// The library folders of `sources`, still under the backends' own IDs.
pub(super) async fn fetch_inventory(
    state: &Services,
    request: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    sources: Sources,
) -> Result<Fetched<ItemsResponseVariants>, ApplicationError> {
    fetch_sources(state, request, policy, sources, |source| async move {
        let (items, outcome) = match source.unchanged().await {
            Some(items) => (items, FetchOutcome::Reused),
            None => {
                let (index, changes) = (source.index, source.changes.clone());
                let mut items = fetch_library_inventory(source).await?;
                if let Some(plan) = changes {
                    items = plan.capture(index, items).await?;
                }
                (items, FetchOutcome::Complete)
            }
        };
        let shape = ResponseShape::of(&items);
        Ok((items, shape, outcome))
    })
    .await
}

/// Address `original` to each source and run `fetch` for all of them at once.
async fn fetch_sources<T, F, Fut>(
    state: &Services,
    original: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    sources: Sources,
    fetch: F,
) -> Result<Fetched<T>, ApplicationError>
where
    T: Send + 'static,
    F: Fn(SourceRequest) -> Fut,
    Fut: Future<Output = Result<SourceItems<T>, ApplicationError>> + Send + 'static,
{
    let Sources {
        targets,
        skipped,
        combine,
    } = sources;
    let show = matches!(combine, Combine::Copies { show: Some(_), .. });
    // A missing SeasonId allows every show member. An unknown one matches none.
    let mut seasons = None;
    if let Some(id) = query_values(original.url(), "SeasonId")
        .next()
        .filter(|_| show)
    {
        let id = VirtualItemId::from(id.as_ref());
        seasons = Some(state.media_storage.copies(&id).await?);
    }
    let mut tasks = JoinSet::new();
    let mut outcomes = Vec::with_capacity(targets.len());
    for (index, target) in targets.into_iter().enumerate() {
        let server = target.server.clone();
        let parent = target.parent.as_ref().map(|parent| parent.backend.clone());
        outcomes.push(SourceOutcome {
            server_id: server.id,
            parent_id: parent.clone(),
            outcome: FetchOutcome::Partial(PartialReason::Failed),
        });
        let mut request = original
            .try_clone()
            .ok_or(ApplicationError::MissingIdentity(
                "cloneable catalog request",
            ))?;
        let url = request.url_mut();
        if let Some(seasons) = &seasons {
            let Some(season) = seasons.iter().find(|copy| copy.server.id == server.id) else {
                continue;
            };
            rewrite_query(url, |key, value| {
                Some(if key.eq_ignore_ascii_case("SeasonId") {
                    season.mapping.virtual_media_id.as_str().to_owned()
                } else {
                    value
                })
            });
        }
        // Discovering the library root takes the client's request as it is.
        if !matches!(combine, Combine::Root { .. }) {
            if !show && !restrict_named_ids(state, url, server.id).await? {
                continue;
            }
            let merged = matches!(combine, Combine::Copies { .. });
            policy.prepare_upstream(url, merged || parent.is_some());
        }
        if let Some(parent) = &target.parent {
            if show {
                if let Some(renamed) = replace_path_id(url, "Shows", parent.member.as_str()) {
                    *url = renamed;
                }
            } else {
                *url = replace_aggregate_parent_id(url, &parent.requested, &parent.member);
            }
        }
        let fetch = fetch(SourceRequest {
            state: state.clone(),
            request,
            target,
            window: policy.is_upstream_window().then(|| Window {
                page: policy.pagination,
                keep_as: policy
                    .cold_feed
                    .as_ref()
                    .map(|feed| format!("{feed}|{index}")),
            }),
            changes: policy.changes.clone(),
            index,
        });
        tasks.spawn(async move {
            let fetched = fetch.await.map(|(items, shape, outcome)| FetchedSource {
                server,
                parent,
                items,
                outcome,
                shape,
            });
            (index, fetched)
        });
    }

    if tasks.is_empty() && skipped == 0 {
        return Ok(Fetched {
            sources: Vec::new(),
            shape: ResponseShape::Counted,
            report: CatalogReport::new(outcomes, skipped),
        });
    }
    let patience = policy.cold_feed.is_some().then_some(FEED_WAIT);
    let sources = collect_sources(tasks, skipped, &mut outcomes, patience).await?;
    let counted = |source: &FetchedSource<T>| source.shape == ResponseShape::Counted;
    Ok(Fetched {
        shape: ResponseShape::counted_if(sources.iter().any(counted)),
        sources,
        report: CatalogReport::new(outcomes, skipped),
    })
}

/// After `patience`, sources that have not answered count as failed if another
/// one has. Their requests go on.
async fn collect_sources<T: Send + 'static>(
    mut join_set: JoinSet<(usize, Result<FetchedSource<T>, ApplicationError>)>,
    mut failures: usize,
    outcomes: &mut [SourceOutcome],
    patience: Option<Duration>,
) -> Result<Vec<FetchedSource<T>>, ApplicationError> {
    let mut fetched = Vec::new();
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
            () = &mut deadline, if patience.is_some() && !fetched.is_empty() => {
                failures += join_set.len();
                join_set.detach_all();
                break;
            }
        };
        match result {
            Ok((index, Ok(source))) => {
                outcomes[index].outcome = source.outcome;
                fetched.push((index, source));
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

    if fetched.is_empty() {
        error!("All federated server requests failed");
        return Err(ApplicationError::SourcesFailed(causes));
    }
    if failures > 0 {
        warn!(
            failures,
            "Serving available federation sources; failed sources retain their inventories"
        );
    }

    fetched.sort_by_key(|(index, _)| *index);
    Ok(fetched.into_iter().map(|(_, source)| source).collect())
}

/// The translated answer to one request.
pub(super) async fn fetch_page(
    state: &Services,
    request: &reqwest::Request,
    target: &CatalogFetchTarget,
) -> Result<ItemsResponseVariants, ApplicationError> {
    let server = &target.server;
    let token = JellyfinAuthorization::token_from_request(request);
    let request = prepare_backend_request(request, state, &target.session, server).await?;
    let mut items = execute_items_request(state, request, server).await?;
    track_libraries(state, server, &discovered_libraries(server.id, &items)).await;
    translate_items(&mut items, state, server, token.as_deref()).await?;
    Ok(items)
}

/// What a scan does with its pages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pages {
    /// Translate them, and publish the libraries they mention once all succeeded.
    Translated,
    /// Keep the backend's own IDs. Views has an unpaginated first request, and
    /// a bare response is a complete inventory. Continuations still use the
    /// same validation and deadline.
    Raw,
}

/// Reads one source to its end.
struct Scan<'a> {
    state: &'a Services,
    request: &'a reqwest::Request,
    target: &'a CatalogFetchTarget,
    pages: Pages,
}

impl Scan<'_> {
    async fn items(&self) -> Result<(ItemsResponseVariants, ResponseShape), ApplicationError> {
        let mut items = Vec::new();
        let accept = |page: ItemsResponseVariants| items.extend(page.into_items());
        let shape = self.run(Box::new(|page, _| Ok(page)), accept).await?;
        let count = items.len();
        Ok((shape.wrap(items, count, Pagination::unbounded()), shape))
    }

    /// Pass each validated page to `accept`, strictly in offset order.
    ///
    /// Once a counted page has told us the size of the listing, up to
    /// [`UPSTREAM_SCAN_CONCURRENCY`] further pages are in flight while earlier
    /// ones are consumed. Each page is fetched, parsed and translated on its own
    /// task, so pages are processed in parallel and the backend never waits for
    /// the proxy. Library inventories and uncounted listings stay sequential.
    async fn run<P: Send + 'static>(
        &self,
        prepare: Box<PreparePage<P>>,
        mut accept: impl FnMut(P),
    ) -> Result<ResponseShape, ApplicationError> {
        let state = self.state;
        let CatalogFetchTarget {
            session, server, ..
        } = self.target;
        let translate = self.pages == Pages::Translated;
        let token = JellyfinAuthorization::token_from_request(self.request);
        let mut request = prepare_backend_request(self.request, state, session, server).await?;
        let types = CatalogRequestPolicy::from_query(&CatalogQuery::from_url(request.url()))
            .inventory_types;
        let inventory = translate && !types.is_empty();
        // The admin statistics follow every account's complete library.
        let whole_library = inventory
            && !request
                .url()
                .query_pairs()
                .any(|(key, _)| narrows_library(&key));
        if whole_library {
            complete_library_listing(request.url_mut());
        }
        let began = std::time::Instant::now();
        if inventory {
            tracing::info!(server = %server.name, server_id = %server.id, ?types, "Starting backend media scan");
        }
        // Reuse the item data other viewers' scans left behind.
        let mut shared = None;
        if translate {
            let context = translation_context(state, server, token.is_some()).await;
            let items = &state.catalog_snapshots.shared_items;
            shared = items.plan(server.id, &request, context, token.as_deref());
        }
        // The configured timeout bounds each page, not the size of a valid catalog.
        let page_timeout = Duration::from_secs(state.config.read().await.timeout.clamp(1, 300));
        let job = Arc::new(PageJob {
            state: state.clone(),
            server: server.clone(),
            token,
            shared,
            permits: state.catalog_snapshots.scan_permits(server.id),
            page_timeout,
            translate,
            whole_library,
            prepare,
        });

        let mut libraries = Vec::new();
        let mut indexed = Vec::new();
        let mut progress = ScanProgress::default();
        let mut known_total: Option<usize> = None;
        // The client response keeps a counted shape even when the total is unreliable.
        let mut counted = false;
        let mut page_size = UPSTREAM_PAGE_SIZE;
        // Length of the last short page. A backend that caps its pages returns
        // the same short length again; one that returned a short page only once
        // keeps the full page size.
        let mut short_page: Option<usize> = None;
        // Pages requested ahead of the one being consumed, with their end offset.
        // They have the same size until a short page clears the queue.
        let mut in_flight = VecDeque::<(usize, PageTask<P>)>::new();
        loop {
            let offset = progress.offset();
            let mut next = in_flight.back().map_or(offset, |(end, _)| *end);
            // Probe the next page alone after a short one.
            let ahead = if translate && known_total.is_some() && short_page.is_none() {
                UPSTREAM_SCAN_CONCURRENCY
            } else {
                1
            };
            while in_flight.len() < ahead
                && (in_flight.is_empty() || known_total.is_some_and(|total| next < total))
            {
                let (lean, template) = job
                    .shared
                    .as_ref()
                    .map_or((false, &request), SharedScan::request);
                let mut page_request = clone_page(template)?;
                if translate || next > 0 {
                    set_upstream_page(&mut page_request, next, page_size)?;
                }
                let range = PageRange {
                    lean,
                    start: next,
                    limit: page_size,
                };
                next += page_size;
                let task = tokio::spawn(Arc::clone(&job).run(page_request, range));
                in_flight.push_back((next, PageTask(task)));
            }
            let (_, mut task) = in_flight.pop_front().expect("a page is in flight");
            let page = (&mut task.0)
                .await
                .map_err(|error| ApplicationError::Internal(error.into()))?
                .map_err(|error| page_failure(error, offset == 0))?;
            known_total = page.meta.total().or(known_total);
            counted |= page.meta.is_counted();
            let received = page.meta.len();
            let step = progress.accept_meta(&page.meta)?;
            libraries.extend(page.libraries);
            accept(page.processed?);
            indexed.extend(page.indexed);
            if step == ScanStep::Complete || (!translate && !page.meta.is_counted()) {
                break;
            }
            if received >= page_size {
                short_page = None;
                continue;
            }
            // A backend may return a short page before the end. Pages
            // requested after it then start at the wrong offset, so drop
            // them and continue from what was actually received. Two short
            // pages of the same length mean the backend caps its pages, so
            // request that size from then on.
            in_flight.clear();
            if known_total.is_some() && translate {
                if short_page == Some(received) {
                    page_size = received;
                    short_page = None;
                } else {
                    short_page = Some(received);
                }
            }
        }
        drop(in_flight);
        if inventory {
            tracing::info!(server = %server.name, server_id = %server.id, items = progress.offset(), elapsed_ms = began.elapsed().as_millis(), "Finished backend media scan");
        }
        if translate {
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
        Ok(ResponseShape::counted_if(counted))
    }
}

/// Turns a translated page into what the scan's consumer takes, on the
/// page's own task. Pages of scans that share item data come with their
/// items' registry identities.
type PreparePage<P> =
    dyn Fn(ItemsResponseVariants, Option<PageRecords>) -> Result<P, ApplicationError> + Send + Sync;

/// A page being fetched, which ends with the scan that asked for it.
struct PageTask<P>(JoinHandle<Result<FetchedPage<P>, ApplicationError>>);

impl<P> Drop for PageTask<P> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The first page's failure is the scan's. A later one comes after the scan
/// already got data, so what it has is only incomplete.
fn page_failure(error: ApplicationError, first: bool) -> ApplicationError {
    if first {
        return error;
    }
    ApplicationError::IncompleteCatalog {
        reason: match error {
            ApplicationError::Deadline(_) => PartialReason::Deadline,
            _ => PartialReason::Failed,
        },
        cause: Some(Box::new(error)),
    }
}

fn clone_page(request: &reqwest::Request) -> Result<reqwest::Request, ApplicationError> {
    request
        .try_clone()
        .ok_or(ApplicationError::MissingIdentity("cloneable catalog page"))
}

/// A fetched page: what paging validation needs of the upstream page, and
/// the page as the consumer receives it.
struct FetchedPage<P> {
    meta: PageMeta,
    libraries: Vec<DiscoveredLibrary>,
    /// The page's items for the admin statistics, if the scan feeds them.
    indexed: Vec<IndexedItem>,
    processed: Result<P, ApplicationError>,
}

/// The part of the listing a page asked for.
#[derive(Clone, Copy)]
struct PageRange {
    /// Requested lean.
    lean: bool,
    start: usize,
    limit: usize,
}

/// Everything a page task needs, owned, so pages run on their own tasks.
struct PageJob<P> {
    state: Services,
    server: Server,
    token: Option<String>,
    shared: Option<SharedScan>,
    permits: Arc<tokio::sync::Semaphore>,
    page_timeout: Duration,
    translate: bool,
    /// The scan also feeds the admin statistics.
    whole_library: bool,
    prepare: Box<PreparePage<P>>,
}

type TranslatedPage = (ItemsResponseVariants, Option<PageRecords>);

impl<P: Send + 'static> PageJob<P> {
    async fn run(
        self: Arc<Self>,
        request: reqwest::Request,
        range: PageRange,
    ) -> Result<FetchedPage<P>, ApplicationError> {
        let url = request.url().clone();
        let page = self.fetch(request).await?;
        let meta = PageMeta::of_listing(&page, &url);
        if !self.translate {
            return Ok(FetchedPage {
                meta,
                libraries: Vec::new(),
                indexed: Vec::new(),
                processed: (self.prepare)(page, None),
            });
        }
        let libraries = discovered_libraries(self.server.id, &page);
        // Translation replaces the IDs, and keeps every item in place.
        let mut ids = Vec::new();
        if self.whole_library {
            ids.extend(page.items().iter().map(|item| item.id.clone()));
        }
        let processed = match &self.shared {
            Some(scan) => self.translate_shared(scan, page, range).await,
            None => self.translate(page).await.map(|page| (page, None)),
        };
        let mut indexed = Vec::new();
        if let Ok((page, _)) = &processed {
            let items = ids.iter().zip(page.items());
            indexed.extend(items.filter_map(|(id, item)| IndexedItem::new(id, item)));
        }
        Ok(FetchedPage {
            meta,
            libraries,
            indexed,
            processed: processed.and_then(|(page, records)| (self.prepare)(page, records)),
        })
    }

    async fn fetch(
        &self,
        request: reqwest::Request,
    ) -> Result<ItemsResponseVariants, ApplicationError> {
        // Waiting for a backend slot does not consume the request timeout.
        let _permit = self.permits.acquire().await;
        let page = execute_items_request(&self.state, request, &self.server);
        tokio::time::timeout(self.page_timeout, page).await?
    }

    async fn translate(
        &self,
        page: ItemsResponseVariants,
    ) -> Result<ItemsResponseVariants, ApplicationError> {
        translate_page(page, &self.state, &self.server, self.token.as_deref()).await
    }

    /// Translate a page of a scan that shares item data, with its items'
    /// registry identities. A lean page is completed from registered
    /// records, or fetched again in full when it holds items without a
    /// current record.
    async fn translate_shared(
        &self,
        scan: &SharedScan,
        mut page: ItemsResponseVariants,
        range: PageRange,
    ) -> Result<TranslatedPage, ApplicationError> {
        let identities = scan.records.identify(page_items(&mut page));
        if !range.lean {
            return self.translate_full(scan, page, identities).await;
        }
        // Known items skip translation: their records already are translated.
        let received = identities.len();
        let items = std::mem::take(page_items(&mut page));
        let shared = &self.state.catalog_snapshots.shared_items;
        match scan.assemble(shared, items, identities) {
            Assembled::Complete(items, records) => {
                *page_items(&mut page) = items;
                return Ok((page, Some(records)));
            }
            Assembled::Repair(mut items, records, missing) => {
                let repaired = self.repair(scan, &mut items, &records, &missing).await;
                if repaired.is_some() {
                    *page_items(&mut page) = items;
                    return Ok((page, Some(records)));
                }
            }
            Assembled::Unknown | Assembled::Incomplete => {}
        }
        let mut request = clone_page(scan.full_request())?;
        set_upstream_page(&mut request, range.start, range.limit)?;
        let mut full = self
            .fetch(request)
            .await
            .map_err(|error| page_failure(error, false))?;
        // The scan already accepted the lean page's length. A listing that
        // changed in between is caught by the next build.
        if full.len() != received {
            return Err(incomplete(PartialReason::Failed));
        }
        let identities = scan.records.identify(page_items(&mut full));
        self.translate_full(scan, full, identities).await
    }

    /// Repair a lean page only if every requested ID and Etag still matches.
    /// A backend may reorder the results, ignore Ids or change during the read.
    /// Any ambiguity sends the caller through the normal full-page fetch.
    async fn repair(
        &self,
        scan: &SharedScan,
        items: &mut [jellyswarrm_media::MediaItem],
        records: &PageRecords,
        missing: &[usize],
    ) -> Option<()> {
        let mut request = scan.full_request().try_clone()?;
        if request.method() != reqwest::Method::GET || has_query_key(request.url(), &["Ids"]) {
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
        set_upstream_page(&mut request, 0, ids.len()).ok()?;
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
        let identities = scan.records.identify(fetched);
        if !missing
            .iter()
            .zip(&identities)
            .all(|(&index, id)| records.matches(index, id))
        {
            return None;
        }
        let translated = self.translate(response).await.ok()?;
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
        identities: Vec<Option<Identity>>,
    ) -> Result<TranslatedPage, ApplicationError> {
        let translated = self.translate(page).await?;
        // Translation keeps every item in place; anything else must not
        // attach identities to the wrong items.
        let records =
            (translated.len() == identities.len()).then(|| scan.records.records(identities));
        Ok((translated, records))
    }
}

/// What shapes translated items besides the request: the backend, the
/// proxy's public identity and whether delivery URLs carry a token.
async fn translation_context(state: &Services, server: &Server, token: bool) -> u64 {
    use std::hash::Hash;
    use std::hash::Hasher;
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

fn page_items(page: &mut ItemsResponseVariants) -> &mut Vec<jellyswarrm_media::MediaItem> {
    match page {
        ItemsResponseVariants::WithCount(counted) => &mut counted.items,
        ItemsResponseVariants::Bare(items) => items,
    }
}

async fn fetch_library_inventory(
    mut source: SourceRequest,
) -> Result<ItemsResponseVariants, ApplicationError> {
    let url = source.request.url_mut();
    let unfiltered = jellyswarrm_catalog::has_only_presentation_parameters(url);
    normalize_upstream_pagination(url, Pagination::unbounded());
    let libraries = &source.state.virtual_library_service;
    // Keep the first request unpaginated for ordinary Jellyfin user Views.
    // MediaFolders can be an administrator-wide inventory; filtered Views are
    // not evidence that omitted libraries are inaccessible to this viewer.
    let generation = if CatalogEndpoint::from_url(url) == CatalogEndpoint::UserViews {
        Some(libraries.begin_viewer_inventory().await?)
    } else {
        None
    };
    let (response, _) = source.scan(Pages::Raw).items().await?;
    // Commit discoveries only after all pages succeeded. A failed continuation
    // must not make a partial inventory look authoritative.
    let CatalogFetchTarget {
        session, server, ..
    } = &source.target;
    let found = discovered_libraries(server.id, &response);
    if let Some(generation) = generation {
        // A folder without a usable name was skipped by discovery.
        // Its absence from the list cannot justify removing a route.
        let folders = response
            .items()
            .iter()
            .filter(|item| is_library_folder(item));
        let complete = unfiltered && folders.count() == found.len();
        libraries
            .record_viewer_libraries(&session.user_id, server.id, generation, complete, &found)
            .await?;
    } else {
        track_libraries(&source.state, server, &found).await;
    }
    Ok(response)
}

async fn prepare_backend_request(
    request: &reqwest::Request,
    state: &Services,
    session: &AuthorizationSession,
    server: &Server,
) -> Result<reqwest::Request, ApplicationError> {
    let auth = JellyfinAuthorization::Authorization(session.to_authorization());
    // This executor only receives concrete targets from access-checked plans.
    // Preserve its established session Authorization wire style.
    let target = AuthorizedTarget::new(server.clone(), Some(session.clone()), Some(auth), None)?;
    state.translation.to_backend(&target, request).await
}

async fn execute_items_request(
    state: &Services,
    request: reqwest::Request,
    server: &Server,
) -> Result<ItemsResponseVariants, ApplicationError> {
    // Straight into items: a JSON value first would double the parsing.
    let page: ItemsResponseVariants =
        crate::upstream::execute_json_request(&state.reqwest_client, request)
            .await
            .inspect_err(|error| {
                error!(
                    "Failed to get items from server '{}': {error:?}",
                    server.name
                )
            })?;
    debug!(
        "Fetched {} raw items from server '{}'",
        page.len(),
        server.name
    );
    Ok(page)
}

async fn track_libraries(state: &Services, server: &Server, libraries: &[DiscoveredLibrary]) {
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

fn discovered_libraries(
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

/// Translate a listing one upstream page at a time, so a large one never exists
/// as a single JSON tree.
pub(super) async fn translate_items(
    response: &mut ItemsResponseVariants,
    state: &Services,
    server: &Server,
    token: Option<&str>,
) -> Result<(), ApplicationError> {
    let mut items = std::mem::take(page_items(response)).into_iter();
    let translated = page_items(response);
    loop {
        let page = items.by_ref().take(UPSTREAM_PAGE_SIZE).collect::<Vec<_>>();
        if page.is_empty() {
            return Ok(());
        }
        let page = translate_page(ItemsResponseVariants::Bare(page), state, server, token).await?;
        translated.extend(page.into_items());
    }
}

async fn translate_page(
    page: ItemsResponseVariants,
    state: &Services,
    server: &Server,
    proxy_api_key: Option<&str>,
) -> Result<ItemsResponseVariants, ApplicationError> {
    let mut page_json = serde_json::to_value(&page).map_err(ApplicationError::Serialization)?;
    // Keep only the IDs needed for discovery logging while translation
    // holds the JSON page and waits for database batches.
    let mut media_ids = Vec::with_capacity(page.len());
    for item in page.into_items() {
        if jellyswarrm_media::MediaKind::from_item_kind(&item.item_type).is_some() {
            media_ids.push(item.id);
        }
    }
    let mut discovered = state
        .translation
        .to_client(&mut page_json, server, proxy_api_key)
        .await
        .inspect_err(|error| {
            error!(
                "Failed to process media items from server '{}': {error:?}",
                server.name
            )
        })?
        .discovered;
    // Exclude nested IDs, folders and mappings committed by a concurrent scan.
    if !discovered.is_empty() {
        let count = media_ids
            .iter()
            .filter(|id| discovered.remove(&jellyswarrm_media::normalize_media_id(id)))
            .count();
        if count > 0 {
            tracing::info!(server = %server.name, server_id = %server.id, count, "Discovered new media in catalog page");
        }
    }
    response_json_to_payload(page_json)
}

#[cfg(test)]
mod tests {
    use hyper::StatusCode;
    use jellyswarrm_media::MediaItem;
    use serde_json::json;

    use crate::test_support::MediaFixture;

    use super::*;

    async fn collision_fixture() -> (
        MediaFixture,
        CatalogFetchTarget,
        crate::media::storage::MediaMapping,
        wiremock::MockServer,
    ) {
        use crate::config::AppConfig;
        use crate::config::MediaStreamingMode;
        use crate::media::storage::MediaStorageService;
        use crate::persistence::MIGRATOR;
        use crate::protocol::caller::Device;
        use crate::servers::storage::ServerStorageService;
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
                parent: Some(crate::index::sources::ResolvedCatalogParent {
                    backend: parent.original_media_id,
                    member: parent.virtual_media_id,
                    requested: "aggregate".into(),
                }),
            },
            season,
            upstream,
        )
    }

    fn merged(target: CatalogFetchTarget, show: Option<&str>) -> Sources {
        Sources {
            combine: Combine::Copies {
                scope: "scope".into(),
                show: show.map(str::to_owned),
            },
            ..Sources::one(target)
        }
    }

    #[tokio::test]
    async fn catalog_fanout_preserves_json_causes_including_failed_continuation_pages() {
        use wiremock::matchers::method;
        use wiremock::Mock;
        use wiremock::ResponseTemplate;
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
            let error = match fetch_items(&state, &request, &policy, merged(target, None)).await {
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
            let logged = crate::error::diagnostic(&error);
            assert!(
                logged.contains("invalid upstream JSON: expected value"),
                "{logged}"
            );
            assert!(!format!("{error:?}").contains("private-invalid-payload"));
            assert_eq!(
                upstream.received_requests().await.unwrap().len(),
                if continuation { 2 } else { 1 }
            );
        }
    }

    #[tokio::test]
    async fn catalog_parent_collision_translates_member_once_and_retains_original_metadata() {
        use wiremock::matchers::method;
        use wiremock::matchers::path;
        use wiremock::matchers::query_param;
        use wiremock::Mock;
        use wiremock::ResponseTemplate;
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
            let fetched = fetch_items(&state, &original, &policy, merged(target, None))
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
                fetched.sources[0].parent.as_ref().map(|id| id.as_str()),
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
        use wiremock::matchers::method;
        use wiremock::matchers::path;
        use wiremock::matchers::query_param;
        use wiremock::Mock;
        use wiremock::ResponseTemplate;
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
            let fetched = fetch_items(&state, &original, &policy, merged(target, Some("show")))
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
                fetched.sources[0].parent.as_ref().map(|id| id.as_str()),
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
        tasks.spawn(async {
            let complete = FetchedSource {
                server: crate::test_support::server(0),
                parent: None,
                items: "complete",
                outcome: FetchOutcome::Complete,
                shape: ResponseShape::Bare,
            };
            (0, Ok(complete))
        });
        tasks.spawn(async {
            let changed = ApplicationError::IncompleteCatalog {
                reason: PartialReason::Changed,
                cause: None,
            };
            (1, Err(changed))
        });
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
        let visible = collect_sources(tasks, 0, &mut outcomes, None)
            .await
            .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].items, "complete");
        assert_eq!(outcomes[0].outcome, FetchOutcome::Complete);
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
            discovered_libraries(ServerId::new(7), &response),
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
