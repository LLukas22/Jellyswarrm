//! Read one listing of one backend, page by page, to its end.
//!
//! The index uses this for client requests that its indexed listings do not
//! cover, the indexer for its own copies. A scan only succeeds if the pages
//! add up to one complete listing.
use std::{
    collections::{BTreeSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use jellyswarrm_catalog::{shorten_credits, ResponseShape};
use jellyswarrm_index::BackendIds;
use jellyswarrm_media::{ItemsResponseVariants, MediaItem};
use tokio::{sync::Semaphore, task::JoinHandle};
use tracing::{debug, error};

use crate::{
    error::ApplicationError,
    media::storage::NamedIds,
    protocol::url::remove_query,
    servers::Server,
    services::Services,
    translation::{media_ids, update_posted_guide},
    upstream::{execute_json_request, response_json_to_payload},
};

/// Items per upstream page of a full scan. Large pages keep the number of
/// round trips low: 22,000 episodes take 44 pages instead of 220.
pub(crate) const PAGE_SIZE: usize = 500;
/// Pages of one scan that may be in flight against one backend at a time.
const CONCURRENT_PAGES: usize = 4;
/// The same for the indexer's own copies, which can take their time.
const CONCURRENT_COPIED_PAGES: usize = 2;
/// Pages that may be in flight against one backend across every running scan.
/// The indexer reads one library at a time, which leaves room for clients.
pub(super) const PAGES_PER_BACKEND: usize = CONCURRENT_PAGES;

/// Items whose new IDs are written together. Backend IDs are random, so every write
/// touches most of their index, however few it adds.
const ITEMS_PER_WRITE: usize = 20 * PAGE_SIZE;

/// Uncounted listings end here, so an endless one is noticed.
const MAX_SCAN_ITEMS: usize = 100_000;
const MAX_SCAN_PAGES: usize = 10_000;

/// Which pages a scan asks for, and what it does with them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pages {
    /// Give the items the proxy's own IDs and URLs.
    Translated,
    /// Like `Translated`, for a copy, which has only the names of people.
    Copied,
    /// Keep the backend's IDs.
    Raw,
    /// Like `Raw`, but ask for everything at once first. An uncounted answer
    /// to that is complete.
    Unpaged,
}

pub(crate) struct Scan<'a> {
    pub(crate) state: &'a Services,
    pub(crate) server: &'a Server,
    /// Authorized and with the backend's own IDs. The scan sets the page.
    pub(crate) request: reqwest::Request,
    /// The caller's token for translated delivery URLs.
    pub(crate) token: Option<String>,
    pub(crate) pages: Pages,
}

impl Scan<'_> {
    /// Pass each validated page to `accept` with its items' backend IDs,
    /// strictly in offset order. `prepare` runs on a task for each page.
    ///
    /// Once a counted page has told us the size of the listing, up to
    /// [`CONCURRENT_PAGES`] further pages are in flight while earlier ones are
    /// consumed, so pages are processed in parallel and the backend never
    /// waits for the proxy. Uncounted listings stay sequential.
    pub(crate) async fn run<P: Send + 'static>(
        mut self,
        prepare: impl Fn(ItemsResponseVariants) -> Result<P, ApplicationError> + Send + Sync + 'static,
        mut accept: impl FnMut(Vec<BackendIds>, P),
    ) -> Result<ResponseShape, ApplicationError> {
        let state = self.state;
        // The configured timeout bounds each page, not the size of a valid catalog.
        let page_timeout = match self.request.timeout() {
            Some(timeout) => *timeout,
            None => Duration::from_secs(state.config.read().await.timeout.clamp(1, 300)),
        };
        let mut paged = self.pages != Pages::Unpaged;
        if !counts_rows(self.request.url()) {
            // Only an empty page would tell the end, and every page costs Jellyfin
            // as much as all of them.
            paged = false;
            remove_query(self.request.url_mut(), &["StartIndex", "Limit"]);
        }
        let job = Arc::new(PageJob {
            state: state.clone(),
            server: self.server.clone(),
            token: self.token,
            permits: state.indexer.scan_permits(self.server.id),
            page_timeout,
            translate: matches!(self.pages, Pages::Translated | Pages::Copied),
            shorten: self.pages == Pages::Copied,
            prepare,
        });
        let mut progress = ScanProgress::default();
        let mut known_total: Option<usize> = None;
        // The client response keeps a counted shape even when the total is unreliable.
        let mut counted = false;
        let mut page_size = PAGE_SIZE;
        // Length of the last short page. A backend that caps its pages returns
        // the same short length again; one that returned a short page only once
        // keeps the full page size.
        let mut short_page: Option<usize> = None;
        // Pages requested ahead of the one being consumed, with their end offset.
        // They have the same size until a short page clears the queue.
        let mut in_flight = VecDeque::<(usize, PageTask<ScannedPage>)>::new();
        // Pages in order that `accept` is still to get.
        let mut received_pages = Vec::new();
        let mut received_items = 0;
        loop {
            let offset = progress.offset();
            let mut next = in_flight.back().map_or(offset, |(end, _)| *end);
            // Probe the next page alone after a short one.
            let ahead = match self.pages {
                _ if !paged || known_total.is_none() || short_page.is_some() => 1,
                Pages::Copied => CONCURRENT_COPIED_PAGES,
                _ => CONCURRENT_PAGES,
            };
            while in_flight.len() < ahead
                && (in_flight.is_empty() || known_total.is_some_and(|total| next < total))
            {
                let mut request = self
                    .request
                    .try_clone()
                    .ok_or(ApplicationError::MissingIdentity("cloneable catalog page"))?;
                if paged || next > 0 {
                    set_page(&mut request, next, page_size)?;
                }
                next += page_size;
                let task = tokio::spawn(Arc::clone(&job).run(request));
                in_flight.push_back((next, PageTask(task)));
            }
            let (_, mut task) = in_flight.pop_front().expect("a page is in flight");
            let page = (&mut task.0)
                .await
                .map_err(|error| ApplicationError::Internal(error.into()))?
                .map_err(|error| page_failure(error, offset == 0))?;
            let meta = &page.meta;
            known_total = meta.total().or(known_total);
            counted |= meta.count.is_some();
            let received = meta.ids.len();
            let unbounded = meta.total().is_none();
            let step = progress.accept(meta)?;
            let complete = step == ScanStep::Complete || (!paged && unbounded);
            received_pages.push(page);
            received_items += received;
            if complete || !job.translate || received_items >= ITEMS_PER_WRITE {
                received_items = 0;
                for (ids, page) in job.process(std::mem::take(&mut received_pages)).await? {
                    accept(ids, page);
                }
            }
            if complete {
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
            if known_total.is_some() && paged {
                if short_page == Some(received) {
                    page_size = received;
                    short_page = None;
                } else {
                    short_page = Some(received);
                }
            }
        }
        Ok(ResponseShape::counted_if(counted))
    }
}

/// Work on a page, which ends with the scan that asked for it.
struct PageTask<T>(JoinHandle<Result<T, ApplicationError>>);

impl<T> Drop for PageTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ScannedPage {
    meta: PageMeta,
    items: ItemsResponseVariants,
    /// The media IDs in it, if it is one of several pages to translate.
    media_ids: NamedIds,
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

/// Everything a page task needs, owned, so pages run on their own tasks.
struct PageJob<F> {
    state: Services,
    server: Server,
    token: Option<String>,
    permits: Arc<Semaphore>,
    page_timeout: Duration,
    translate: bool,
    shorten: bool,
    prepare: F,
}

impl<F> PageJob<F> {
    async fn run(
        self: Arc<Self>,
        request: reqwest::Request,
    ) -> Result<ScannedPage, ApplicationError> {
        let url = request.url().clone();
        let mut items = {
            // Waiting for a backend slot does not consume the request timeout.
            let _permit = self.permits.acquire().await;
            let page = fetch_items(&self.state, request, &self.server);
            tokio::time::timeout(self.page_timeout, page).await??
        };
        if self.shorten {
            // Before the people get IDs.
            items.items_mut().iter_mut().for_each(shorten_credits);
        }
        let meta = PageMeta::of_listing(&items, &url);
        let mut page_ids = NamedIds::new();
        if self.translate && meta.total().is_some_and(|total| total > items.len()) {
            let page = serde_json::to_value(items.items());
            page_ids = media_ids(&mut page.map_err(ApplicationError::Serialization)?);
        }
        Ok(ScannedPage {
            meta,
            items,
            media_ids: page_ids,
        })
    }

    /// Translate and prepare `pages`, each on its own task.
    async fn process<P>(
        self: &Arc<Self>,
        mut pages: Vec<ScannedPage>,
    ) -> Result<Vec<(Vec<BackendIds>, P)>, ApplicationError>
    where
        F: Fn(ItemsResponseVariants) -> Result<P, ApplicationError> + Send + Sync + 'static,
        P: Send + 'static,
    {
        // Translating a page then finds its IDs. It would write those that are missing.
        let mut ids = NamedIds::new();
        for page in &mut pages {
            for (id, entry) in std::mem::take(&mut page.media_ids) {
                let known = ids.entry(id).or_default();
                *known = entry.or(known.take());
            }
        }
        if !ids.is_empty() {
            let media = &self.state.media_storage;
            let created = media.virtual_media_ids(ids, &self.server).await?.created;
            let items = pages.iter().flat_map(|page| page.items.items());
            let media_ids = items.filter(|item| is_media(item)).map(|item| &*item.id);
            log_new_media(created, media_ids, &self.server);
        }
        let tasks = pages.into_iter().map(|page| {
            let (job, mut items) = (Arc::clone(self), page.items);
            let task = tokio::spawn(async move {
                if job.translate {
                    let token = job.token.as_deref();
                    translate(&mut items, &job.state, &job.server, token).await?;
                }
                (job.prepare)(items)
            });
            (page.meta.ids, PageTask(task))
        });
        let tasks: Vec<_> = tasks.collect();
        let mut processed = Vec::with_capacity(tasks.len());
        for (ids, mut task) in tasks {
            let page = (&mut task.0).await;
            let page = page.map_err(|error| ApplicationError::Internal(error.into()))??;
            processed.push((ids, page));
        }
        Ok(processed)
    }
}

fn set_page(
    request: &mut reqwest::Request,
    start_index: usize,
    limit: usize,
) -> Result<(), ApplicationError> {
    let url = request.url_mut();
    remove_query(url, &["StartIndex", "Limit", "EnableTotalRecordCount"]);
    url.query_pairs_mut()
        .append_pair("EnableTotalRecordCount", "true")
        .append_pair("StartIndex", &start_index.to_string())
        .append_pair("Limit", &limit.to_string());
    update_posted_guide(request)
}

pub(crate) async fn fetch_items(
    state: &Services,
    request: reqwest::Request,
    server: &Server,
) -> Result<ItemsResponseVariants, ApplicationError> {
    // Straight into items: a JSON value first would double the parsing.
    let page: ItemsResponseVariants = execute_json_request(&state.reqwest_client, request)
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

/// Give the items of a listing the proxy's own IDs and URLs, one page at a
/// time, so a large one never exists as a single JSON tree.
pub(crate) async fn translate(
    response: &mut ItemsResponseVariants,
    state: &Services,
    server: &Server,
    token: Option<&str>,
) -> Result<(), ApplicationError> {
    let translated = response.items_mut();
    let mut items = std::mem::take(translated).into_iter();
    loop {
        let page = items.by_ref().take(PAGE_SIZE).collect::<Vec<_>>();
        if page.is_empty() {
            return Ok(());
        }
        translated.extend(translate_page(page, state, server, token).await?);
    }
}

async fn translate_page(
    page: Vec<MediaItem>,
    state: &Services,
    server: &Server,
    token: Option<&str>,
) -> Result<Vec<MediaItem>, ApplicationError> {
    let mut page_json = serde_json::to_value(&page).map_err(ApplicationError::Serialization)?;
    // Keep only the IDs needed for discovery logging while translation
    // holds the JSON page and waits for database batches.
    let mut media_ids = Vec::with_capacity(page.len());
    for item in page {
        if is_media(&item) {
            media_ids.push(item.id);
        }
    }
    let translated = state
        .translation
        .to_client(&mut page_json, server, token)
        .await
        .inspect_err(|error| {
            error!(
                "Failed to process media items from server '{}': {error:?}",
                server.name
            )
        })?;
    log_new_media(
        translated.discovered,
        media_ids.iter().map(String::as_str),
        server,
    );
    response_json_to_payload(page_json)
}

fn is_media(item: &MediaItem) -> bool {
    jellyswarrm_media::MediaKind::from_item_kind(&item.item_type).is_some()
}

/// Leaves out the nested IDs and folders among those that were `created`.
fn log_new_media<'a>(
    mut created: BTreeSet<String>,
    media_ids: impl Iterator<Item = &'a str>,
    server: &Server,
) {
    if created.is_empty() {
        return;
    }
    let count = media_ids
        .filter(|id| created.remove(&jellyswarrm_media::normalize_media_id(id)))
        .count();
    if count > 0 {
        tracing::info!(server = %server.name, server_id = %server.id, count, "Discovered new media in the catalog");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartialReason {
    Changed,
    Stalled,
    Failed,
    Deadline,
    Budget,
}

/// Shared validation for catalog and library-inventory scans. An uncounted
/// page is not proof of completion unless it is empty.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CountShape {
    Counted,
    Uncounted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanStep {
    Continue,
    Complete,
}

/// Whether the `TotalRecordCount` of a listing is the number of its rows.
/// Jellyfin's `/Years` reports how many media items are behind the years instead.
/// For any page of it, Jellyfin reads the whole library.
pub(super) fn counts_rows(url: &url::Url) -> bool {
    let path = url.path().trim_end_matches('/');
    let last = path.rsplit('/').next();
    last.is_none_or(|segment| !segment.eq_ignore_ascii_case("Years"))
}

/// What paging validation needs of an upstream page, taken before the page
/// is translated.
struct PageMeta {
    /// `StartIndex` and `TotalRecordCount` of a counted page.
    count: Option<(i64, i64)>,
    /// The page is counted, but its `TotalRecordCount` does not count its rows.
    unreliable_total: bool,
    ids: Vec<BackendIds>,
}

impl PageMeta {
    fn of(page: &ItemsResponseVariants) -> Self {
        Self {
            count: match page {
                ItemsResponseVariants::WithCount(page) => {
                    Some((page.start_index.into(), page.total_record_count.into()))
                }
                ItemsResponseVariants::Bare(_) => None,
            },
            unreliable_total: false,
            ids: page.items().iter().map(BackendIds::of).collect(),
        }
    }

    /// The page keeps its counted shape for the client response.
    fn of_listing(page: &ItemsResponseVariants, url: &url::Url) -> Self {
        let mut meta = Self::of(page);
        meta.unreliable_total = !counts_rows(url);
        meta
    }

    /// A total the scan can rely on to bound paging.
    fn total(&self) -> Option<usize> {
        self.count
            .filter(|_| !self.unreliable_total)
            .map(|(_, total)| total.max(0) as usize)
    }
}

#[derive(Default)]
struct ScanProgress {
    paging: jellyfin_api::library_pagination::LibraryPagination,
    pages: usize,
    count_shape: Option<CountShape>,
}

impl ScanProgress {
    fn offset(&self) -> usize {
        self.paging.fetched_count()
    }

    fn accept(&mut self, page: &PageMeta) -> Result<ScanStep, ApplicationError> {
        let counted = page.count.is_some();
        let shape = if counted {
            CountShape::Counted
        } else {
            CountShape::Uncounted
        };
        if self.count_shape.is_some_and(|previous| previous != shape)
            || page.ids.iter().any(|item| item.id.is_empty())
        {
            return Err(incomplete(PartialReason::Changed));
        }
        self.count_shape = Some(shape);
        self.pages += 1;
        // A stable counted response already bounds the scan. Only uncounted
        // sources need a fixed work budget to detect an endless inventory.
        if (!counted || page.unreliable_total)
            && (self.pages > MAX_SCAN_PAGES
                || self.offset().saturating_add(page.ids.len()) > MAX_SCAN_ITEMS)
        {
            return Err(incomplete(PartialReason::Budget));
        }
        let total = match page.count {
            Some((start_index, total_record_count)) => {
                if start_index < 0
                    || start_index as usize != self.offset()
                    || total_record_count < 0
                {
                    return Err(incomplete(PartialReason::Changed));
                }
                (!page.unreliable_total).then_some(total_record_count as usize)
            }
            None => None,
        };
        let old_offset = self.offset();
        let complete = self
            .paging
            .accept_page(total, page.ids.iter().map(|item| item.id.as_str()))
            .map_err(|error| ApplicationError::IncompleteCatalog {
                reason: if page.ids.is_empty() {
                    PartialReason::Stalled
                } else {
                    PartialReason::Changed
                },
                cause: Some(Box::new(ApplicationError::Internal(error.into()))),
            })?;
        if total.is_some_and(|total| self.offset() > total) {
            return Err(incomplete(PartialReason::Changed));
        }
        if self.offset() == old_offset && complete != Some(true) {
            return Err(incomplete(PartialReason::Stalled));
        }
        Ok(if complete == Some(true) {
            ScanStep::Complete
        } else {
            ScanStep::Continue
        })
    }
}

fn incomplete(reason: PartialReason) -> ApplicationError {
    ApplicationError::IncompleteCatalog {
        reason,
        cause: None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn accepts(
        progress: &mut ScanProgress,
        page: &ItemsResponseVariants,
    ) -> Result<bool, PartialReason> {
        progress
            .accept(&PageMeta::of(page))
            .map(|step| step == ScanStep::Complete)
            .map_err(|error| match error {
                ApplicationError::IncompleteCatalog { reason, .. } => reason,
                _ => unreachable!("scan validation only produces incomplete inventory errors"),
            })
    }

    fn page(ids: &[&str], total: i32, offset: i32) -> ItemsResponseVariants {
        serde_json::from_value(json!({"Items": ids.iter().map(|id| json!({"Id": id, "Type": "Movie"})).collect::<Vec<_>>(), "TotalRecordCount": total, "StartIndex": offset})).unwrap()
    }

    #[test]
    fn a_page_request_keeps_the_other_parameters() {
        let url = "http://localhost/Items?StartIndex=20&Limit=10&Recursive=true&Fields=Genres";
        let mut request = reqwest::Request::new(http::Method::GET, url.parse().unwrap());
        set_page(&mut request, 300, 100).unwrap();
        assert_eq!(
            request.url().query(),
            Some(
                "Recursive=true&Fields=Genres&EnableTotalRecordCount=true&StartIndex=300&Limit=100"
            )
        );
    }

    #[test]
    fn rejects_changed_inventories_and_false_completion() {
        for next in [
            page(&["c"], 4, 2),
            page(&["c"], 3, 0),
            page(&["b"], 3, 2),
            page(&[], 3, 2),
            page(&["c", "d"], 3, 2),
            page(&[""], 3, 2),
            page(&["c"], -1, 2),
            ItemsResponseVariants::Bare(Vec::new()),
        ] {
            let mut progress = ScanProgress::default();
            assert!(!accepts(&mut progress, &page(&["a", "b"], 3, 0)).unwrap());
            assert!(accepts(&mut progress, &next).is_err(), "{next:?}");
        }
    }

    #[test]
    fn caps_work_and_accepts_short_pages_only_with_completion_evidence() {
        let mut progress = ScanProgress::default();
        assert!(!accepts(&mut progress, &page(&["a"], 2, 0)).unwrap());
        assert!(accepts(&mut progress, &page(&["b"], 2, 1)).unwrap());
        let mut progress = ScanProgress::default();
        assert!(!accepts(
            &mut progress,
            &ItemsResponseVariants::Bare(page(&["a"], 1, 0).into_items())
        )
        .unwrap());
        assert!(accepts(&mut progress, &ItemsResponseVariants::Bare(Vec::new())).unwrap());
        progress.pages = MAX_SCAN_PAGES;
        assert_eq!(
            accepts(&mut progress, &ItemsResponseVariants::Bare(Vec::new())),
            Err(PartialReason::Budget)
        );
        let mut progress = ScanProgress::default();
        let oversized = ItemsResponseVariants::Bare(
            (0..=MAX_SCAN_ITEMS)
                .map(|index| {
                    serde_json::from_value(json!({"Id": index.to_string(), "Type": "Movie"}))
                        .unwrap()
                })
                .collect(),
        );
        assert_eq!(
            accepts(&mut progress, &oversized),
            Err(PartialReason::Budget)
        );
        // Large, counted libraries must remain browsable past the defensive
        // limits intended for sources that provide no completion evidence.
        let counted = ItemsResponseVariants::WithCount(jellyswarrm_media::ItemsResponseWithCount {
            total_record_count: oversized.len() as i32,
            start_index: 0,
            items: oversized.into_items(),
        });
        let mut progress = ScanProgress {
            pages: MAX_SCAN_PAGES,
            ..Default::default()
        };
        assert!(accepts(&mut progress, &counted).unwrap());
    }
}
