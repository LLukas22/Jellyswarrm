//! Cache and materialize catalog snapshots with query-aware pagination and refresh policy.
//!
//! A snapshot is the processed listing of one query. Building it scans every
//! backend. For complete recursive listings, background refreshes first check
//! backend change signals ([`super::changes`]). A client that gives up does not
//! cancel the scan, and concurrent requests share one build. A snapshot stays
//! fresh for [`CatalogCacheSettings::fresh_for`]. After that it is still served,
//! up to [`CatalogCacheSettings::max_age`], while a rebuild runs in the
//! background, so a large library is scanned behind the client rather than
//! while it waits. A rebuild that fails or comes back partial keeps the old
//! snapshot, and the next attempt waits another freshness period.
//! During an outage, callers share fresh results but wait for due refreshes.
//! A failed refresh never extends the lifetime of a degraded listing.
//!
//! Listings keep their items in the shared [`ItemStore`], so two listings of
//! the same items store each item once. The budget charges every record that a
//! cached listing references once and evicts the least recently used listings
//! until the total fits. Records held only by running scans or by readers of
//! evicted listings are not charged, so a large scan in progress cannot flush
//! the cache.
//!
//! A snapshot belongs to a viewer, not to a session: every device and login of
//! the viewer shares it. Builds run with [`SHARED_TOKEN`] in place of the
//! caller's token, and serving a page writes in the caller's own. Other
//! viewers get their own snapshots, but their scans reuse the item data
//! earlier scans left behind ([`super::shared_items`]).
//!
//! Bounded home rows and library roots are cached briefly per window. Resume
//! and Next Up share the merged scan across windows and refresh behind each view.
//! Complete listings that do not depend on watched state are also kept on
//! disk ([`super::disk_cache`]), so after a restart they are served at once and
//! refreshed behind the first view.
//!
//! Two revisions per viewer fence snapshots. Changes to what a viewer may see
//! or to the library bump the inventory revision, which is part of every key.
//! Watched, favorite and progress writes bump only the user-data revision:
//! queries that filter or sort by user data include it in their key. Other
//! item listings share one snapshot per query: small pages refresh their user
//! data with batch lookups and remember the result, and larger pages wait for
//! a rebuild that replaces the snapshot for everyone.
//!
//! A listing built while some of the viewer's servers are unavailable is
//! cached in memory only. Its key also holds the viewer's outage revision, so
//! it is never served in a later outage, after a fuller build may have merged
//! its items under other IDs.
use super::{
    changes,
    disk_cache::{DiskCache, PersistTarget},
    item_store::{ItemStore, RawPage, StoredListing},
    library_resolution::CatalogFetchTarget,
    postprocessing::Pagination,
    CatalogResponse,
};
use crate::application::error::ApplicationError;
use crate::application::media_services::MediaServices;
use crate::client_sessions::PageId;
use crate::config::CatalogCacheSettings;
use crate::domain::ids::ServerId;
use crate::{
    application::request::input::OperationRequest, protocol::caller::JellyfinAuthorization,
};
use futures_util::future::{BoxFuture, FutureExt, Shared};
use hyper::body::Bytes;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) type DocumentIdentity = ([u8; 32], (u64, u64));

type HomeWindow = (Vec<usize>, usize);
type BuildOutcome = Result<Arc<Snapshot>, Arc<ApplicationError>>;
type SharedBuild = Shared<BoxFuture<'static, BuildOutcome>>;
type SharedRestore = Shared<BoxFuture<'static, Option<Arc<Snapshot>>>>;

#[derive(Clone)]
struct SourceDocument {
    stored_at: Instant,
    json: Arc<str>,
    // Filter options and library folders survive playback changes.
    playback: Option<(u64, u64)>,
}

/// Bounded, token/viewer/target-scoped materialized query results. Builds in
/// which a requested source failed are returned to their waiters but never cached.
pub(crate) struct CatalogSnapshots {
    // At most 100 positions per query. Never hold item payloads, credentials
    // or a reference to the source listing after it is evicted.
    home_rows: moka::sync::Cache<(u64, [u8; 32]), Option<HomeWindow>>,
    monitors: Option<changes::Monitors>,
    metadata: moka::sync::Cache<[u8; 32], SourceDocument>,
    settings: CatalogCacheSettings,
    store: Arc<ItemStore>,
    cache: Mutex<ListingCache>,
    builds: Arc<Mutex<HashMap<String, SharedBuild>>>,
    revisions: Mutex<HashMap<String, ViewerRevisions>>,
    /// Answers to cold feeds by source. A read that gave up on a slow source
    /// leaves its request running, and the next read uses all the answers.
    /// They expire before the complete feed built from them.
    pub(super) feed_sources:
        moka::future::Cache<String, crate::protocol::models::ItemsResponseVariants>,
    /// Upstream scan pages in flight per backend, across all builds.
    scan_permits: Mutex<HashMap<crate::domain::ids::ServerId, Arc<tokio::sync::Semaphore>>>,
    /// Listings kept across restarts, if enabled.
    disk: Option<Arc<DiskCache>>,
    /// Running loads from disk, so concurrent requests read a file once.
    restores: Arc<Mutex<HashMap<String, SharedRestore>>>,
    /// Item data shared by every viewer of a backend.
    shared_items: super::shared_items::SharedItems,
}

/// Scan pages that may be in flight against one backend across every running
/// build. One scan uses up to [`UPSTREAM_SCAN_CONCURRENCY`] of them, so two
/// scans can overlap and further scans queue instead of flooding the backend.
///
/// [`UPSTREAM_SCAN_CONCURRENCY`]: super::request_policy::UPSTREAM_SCAN_CONCURRENCY
const SCAN_PAGES_PER_BACKEND: usize = 2 * super::request_policy::UPSTREAM_SCAN_CONCURRENCY;

/// Playback writes and backend events invalidate feeds immediately. Poll
/// only as a fallback for changes we did not observe.
const FEED_FRESH_FOR: Duration = Duration::from_secs(30);
/// Wait for current playback before falling back to an earlier window, or to
/// the sources that answered if there is none.
pub(super) const FEED_WAIT: Duration = Duration::from_secs(5);
/// Maximum age while a feed refresh runs.
const FEED_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// How long a cached response is served, and which builds may be cached.
#[derive(Clone, Copy, Debug)]
struct Freshness {
    fresh_for: Duration,
    max_age: Duration,
    /// Cache a successful bounded window, such as a feed. Otherwise only a
    /// complete inventory is cached.
    bounded: bool,
}

#[derive(Default, Clone)]
struct ViewerRevisions {
    /// Servers usable at the viewer's latest catalog request.
    usable: HashSet<ServerId>,
    /// Fences listings built without all servers. See [`CatalogSnapshots::observe_servers`].
    outage: u64,
    playback_event: u64,
    resume_scan: u64,
    inventory: u64,
    user_data: u64,
}

pub(crate) struct Snapshot {
    /// Unique per built or restored listing, for remembering served pages.
    id: u64,
    pub(super) listing: StoredListing,
    /// Cached results with unavailable sources require synchronous refresh.
    pub(super) report: super::scan::CatalogReport,
    /// The viewer's user-data revision when the build started.
    user_data_revision: u64,
    /// When a hit should start a rebuild. Pushed back by each attempt, so a
    /// failing rebuild is retried once per freshness period, not per request.
    refresh_at: Mutex<Instant>,
    baseline: Option<changes::Baseline>,
    /// How long the listing is served without a rebuild.
    fresh_for: Duration,
    /// Loaded from disk rather than built in this run. Its user data may
    /// predate the viewer's latest changes, so served pages refresh it.
    restored: bool,
    /// `UserData` fetched after the build, by item ID, with the user-data
    /// revision it reflects. Repeated pages reuse it instead of looking the
    /// same items up again.
    user_data: Mutex<HashMap<String, (u64, serde_json::Value)>>,
}

#[derive(Default)]
struct BuildOptions {
    persist: Option<PersistTarget>,
    changes: Option<Arc<changes::Plan>>,
    stale: Option<Arc<Snapshot>>,
}

fn build_identity(key: &str, user_data_revision: u64) -> String {
    format!("{key}@{user_data_revision}")
}

fn next_id() -> u64 {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Snapshot {
    fn is_current(&self, user_data_revision: u64) -> bool {
        self.user_data_revision >= user_data_revision
            && !self.baseline.as_ref().is_some_and(|b| b.dirty())
            && *self.refresh_at.lock().unwrap() > Instant::now()
    }

    fn new(
        listing: StoredListing,
        report: super::scan::CatalogReport,
        user_data_revision: u64,
        refresh_at: Instant,
        fresh_for: Duration,
    ) -> Self {
        Self {
            id: next_id(),
            listing,
            report,
            user_data_revision,
            refresh_at: Mutex::new(refresh_at),
            baseline: None,
            fresh_for,
            restored: false,
            user_data: Mutex::default(),
        }
    }

    /// A listing loaded from disk. It is due for a rebuild at once, so the
    /// request that loads it also refreshes it.
    fn restored(listing: StoredListing, user_data_revision: u64, fresh_for: Duration) -> Self {
        Self {
            restored: true,
            ..Self::new(
                listing,
                super::scan::CatalogReport::new(Vec::new(), 0),
                user_data_revision,
                Instant::now(),
                fresh_for,
            )
        }
    }
}

/// Stop charging evicted listings to the budget, then drop them outside any
/// cache lock. Readers may still hold them.
fn release(snapshots: impl IntoIterator<Item = Arc<Snapshot>>) {
    for snapshot in snapshots {
        snapshot.listing.unmark_cached();
    }
}

/// Cached listings in least-recently-used order. Their items live in the
/// shared store; `listing_bytes` counts only what the listings own.
#[derive(Default)]
struct ListingCache {
    entries: HashMap<String, CachedListing>,
    listing_bytes: usize,
    page_bytes: usize,
    clock: u64,
}

struct CachedListing {
    /// Last rendered range, before restoring any caller's credential.
    page: Option<ServedPage>,
    snapshot: Arc<Snapshot>,
    inserted: Instant,
    verified: Instant,
    max_age: Duration,
    last_used: u64,
    bytes: usize,
}

impl ListingCache {
    fn remove(&mut self, key: &str) -> Option<Arc<Snapshot>> {
        let removed = self.entries.remove(key)?;
        self.listing_bytes -= removed.bytes;
        if let Some(page) = removed.page {
            self.page_bytes -= page.json.len();
        }
        Some(removed.snapshot)
    }

    fn least_recently_used(&self, except: &str) -> Option<String> {
        self.entries
            .iter()
            .filter(|(key, _)| key.as_str() != except)
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone())
    }

    fn take_all(&mut self) -> Vec<Arc<Snapshot>> {
        self.listing_bytes = 0;
        self.page_bytes = 0;
        self.entries
            .drain()
            .map(|(_, entry)| entry.snapshot)
            .collect()
    }
}

fn snapshot_len(cache: &ListingCache, key: &str) -> usize {
    cache
        .entries
        .get(key)
        .map_or(0, |entry| entry.snapshot.listing.len())
}

impl Default for CatalogSnapshots {
    fn default() -> Self {
        Self::new(CatalogCacheSettings::default())
    }
}

impl CatalogSnapshots {
    pub(crate) fn new(settings: CatalogCacheSettings) -> Self {
        let store = Arc::<ItemStore>::default();
        Self {
            settings,
            monitors: None,
            home_rows: moka::sync::Cache::new(512),
            metadata: moka::sync::Cache::builder()
                .max_capacity((settings.max_bytes / 32).min(16 * 1024 * 1024))
                .weigher(|_, value: &SourceDocument| {
                    u32::try_from(value.json.len() + 128).unwrap_or(u32::MAX)
                })
                .time_to_live(settings.fresh_for.min(Duration::from_secs(300)))
                .build(),
            store: Arc::clone(&store),
            cache: Mutex::default(),
            builds: Arc::default(),
            revisions: Mutex::default(),
            feed_sources: moka::future::Cache::builder()
                .max_capacity(256)
                .time_to_live(FEED_MAX_AGE.min(settings.max_age))
                .build(),
            scan_permits: Mutex::default(),
            disk: None,
            restores: Arc::default(),
            // Shared item data is registered among the listings' records.
            shared_items: super::shared_items::SharedItems::new(store, settings.max_bytes == 0),
        }
    }

    pub(super) fn resume_scanned(&self, viewer: &str) {
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        revisions.entry(viewer.to_owned()).or_default().resume_scan += 1;
    }

    pub(crate) fn document_identity(
        &self,
        request: &reqwest::Request,
        target: &crate::application::request::context::AuthorizedTarget,
    ) -> Option<DocumentIdentity> {
        let server = target.server();
        target
            .session()
            .filter(|_| {
                self.caching_enabled()
                    && request.method() == reqwest::Method::GET
                    && request
                        .body()
                        .is_none_or(|body| body.as_bytes() == Some(&[]))
                    && target.access_scope().is_some()
            })
            .map(|session| {
                let event = self.monitors.as_ref().map_or(0, |monitors| {
                    monitors
                        .watch(&CatalogFetchTarget {
                            server: server.clone(),
                            session: session.clone(),
                            parent: None,
                        })
                        .playback_revision()
                });
                let revision = self.observe_playback(&session.user_id, event);
                let mut hash = Sha256::new();
                hash.update(format!(
                    "{}|{}|{}|{}|{}|{}",
                    server.id,
                    session.user_id,
                    session.original_user_id,
                    revision.inventory,
                    self.library_revision(server.id),
                    super::query::CatalogQuery::from_url(request.url()).metadata_identity()
                ));
                let key: [u8; 32] = hash.finalize().into();
                (key, (revision.user_data, revision.resume_scan))
            })
    }

    /// Backend-owned playlist order and recommendations cannot be inferred
    /// from titles. Keep the untranslated result under its exact account,
    /// query and revisions, and translate it anew on each authorized read.
    pub(crate) fn source_page(&self, (key, revision): DocumentIdentity) -> Option<Bytes> {
        self.metadata
            .get(&key)
            .filter(|doc| {
                doc.playback == Some(revision) && doc.stored_at.elapsed() < FEED_FRESH_FOR
            })
            .map(|doc| Bytes::copy_from_slice(doc.json.as_bytes()))
    }

    pub(crate) fn remember_source_page(&self, (key, revision): DocumentIdentity, bytes: &[u8]) {
        if let Ok(text) = std::str::from_utf8(bytes) {
            self.metadata.insert(
                key,
                SourceDocument {
                    stored_at: Instant::now(),
                    json: text.into(),
                    playback: Some(revision),
                },
            );
        }
    }

    // Cache source documents before translation. Each read still checks access,
    // rewrites URLs for this session and reconciles the current playback source.
    pub(crate) async fn metadata(
        &self,
        state: &MediaServices,
        request: reqwest::Request,
        target: &crate::application::request::context::AuthorizedTarget,
        token: Option<&str>,
    ) -> Result<serde_json::Value, ApplicationError> {
        use crate::translation::response_processor::ResponseProcessingProfile;
        let server = target.server();
        let filters = request
            .url()
            .path_segments()
            .and_then(Iterator::last)
            .is_some_and(|path| {
                path.eq_ignore_ascii_case("Filters") || path.eq_ignore_ascii_case("Filters2")
            });
        let identity = self.document_identity(&request, target);
        let cached = identity.and_then(|(key, revision)| {
            self.metadata
                .get(&key)
                .filter(|doc| doc.playback.is_none_or(|r| r == revision))
        });
        let hit = cached.is_some();
        let document: Arc<str> = match cached {
            Some(data) => data.json,
            None => crate::upstream::json::execute(&state.reqwest_client, request)
                .await?
                .into(),
        };
        let mut payload: serde_json::Value =
            serde_json::from_str(&document).map_err(ApplicationError::InvalidUpstreamJson)?;
        state
            .process_response_json(
                &mut payload,
                server,
                ResponseProcessingProfile::Media,
                token,
            )
            .await?;
        // An incomplete playable detail cannot establish the resume position.
        let folder = matches!(
            payload["Type"].as_str(),
            Some("CollectionFolder" | "UserView" | "UserRootFolder" | "Folder")
        );
        let stable = filters || folder;
        let complete = payload.is_array()
            || (payload.is_object()
                && (stable || payload["UserData"].is_object() || payload["Items"].is_array()));
        if let Some((key, revision)) = identity.filter(|_| !hit && complete) {
            self.metadata.insert(
                key,
                SourceDocument {
                    stored_at: Instant::now(),
                    json: document,
                    playback: (!stable).then_some(revision),
                },
            );
        }
        Ok(payload)
    }

    pub(crate) fn with_change_tracking(mut self) -> Self {
        if self.settings.max_bytes > 0 {
            self.monitors = Some(Default::default());
        }
        self
    }

    pub(super) fn preload_interval(&self) -> Duration {
        self.settings
            .fresh_for
            .clamp(Duration::from_secs(30), Duration::from_secs(300))
    }

    pub(crate) fn caching_enabled(&self) -> bool {
        self.settings.max_bytes > 0
    }

    pub(crate) fn library_revision(&self, server: crate::domain::ids::ServerId) -> u64 {
        self.monitors
            .as_ref()
            .map_or(0, |monitors| monitors.revision(server))
    }

    /// The management UI may join an existing Jellyfin session's listener.
    /// Temporary password logins must still be closed after each operation.
    pub(crate) fn watch_libraries(
        &self,
        sessions: Vec<(
            crate::auth::service::AuthorizationSession,
            crate::servers::Server,
        )>,
    ) {
        if let Some(monitors) = &self.monitors {
            for (session, server) in sessions {
                monitors.watch(&CatalogFetchTarget {
                    session,
                    server,
                    parent: None,
                });
            }
        }
    }

    /// Keep complete listings in `dir` across restarts, up to the configured
    /// disk budget.
    pub(crate) fn with_disk(mut self, dir: std::path::PathBuf) -> Self {
        if self.settings.max_bytes > 0 {
            self.disk = DiskCache::open(dir, self.settings.disk_bytes, self.settings.max_age);
        }
        self
    }

    /// The semaphore bounding scan pages in flight against `server`.
    pub(super) fn scan_permits(
        &self,
        server: crate::domain::ids::ServerId,
    ) -> Arc<tokio::sync::Semaphore> {
        Arc::clone(
            self.scan_permits
                .lock()
                .expect("scan permits poisoned")
                .entry(server)
                .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(SCAN_PAGES_PER_BACKEND))),
        )
    }

    pub(super) fn item_store(&self) -> Arc<ItemStore> {
        Arc::clone(&self.store)
    }

    pub(super) fn shared_items(&self) -> &super::shared_items::SharedItems {
        &self.shared_items
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, ListingCache> {
        self.cache.lock().expect("snapshot cache poisoned")
    }

    /// A cached listing that has not outlived `max_age`.
    fn cached(&self, key: &str) -> Option<Arc<Snapshot>> {
        let mut cache = self.cache();
        cache.clock += 1;
        let clock = cache.clock;
        let entry = cache.entries.get_mut(key)?;
        if entry.inserted.elapsed() >= entry.max_age {
            let expired = cache.remove(key);
            drop(cache);
            release(expired);
            return None;
        }
        entry.last_used = clock;
        Some(Arc::clone(&entry.snapshot))
    }

    /// Bytes charged against the budget: every record a cached listing
    /// references, once, plus what each cached listing owns.
    fn retained_bytes(&self) -> usize {
        let cache = self.cache();
        cache.listing_bytes + cache.page_bytes + self.store.stats().cached_bytes
    }

    /// Keep a small rendered page only in spare space. A concurrent rebuild
    /// may have replaced the listing while this page was being assembled.
    fn remember_page(&self, key: &str, page: &ServedPage) {
        let budget = usize::try_from(self.settings.max_bytes).unwrap_or(usize::MAX);
        if page.json.len() > (256 * 1024).min(budget / 32) {
            return;
        }
        let mut cache = self.cache();
        let ListingCache {
            entries,
            listing_bytes,
            page_bytes,
            ..
        } = &mut *cache;
        let Some(entry) = entries.get_mut(key) else {
            return;
        };
        if entry.snapshot.id != page.id.snapshot {
            return;
        }
        let old = entry.page.as_ref().map_or(0, |p| p.json.len());
        let bytes = *page_bytes - old + page.json.len();
        if bytes <= budget / 32
            && *listing_bytes + bytes + self.store.stats().cached_bytes <= budget
        {
            entry.page = Some(page.clone());
            *page_bytes = bytes;
        }
    }

    /// Cache a complete listing, evicting the least recently used ones until
    /// the budget fits. Victims are released outside the cache lock.
    fn admit(&self, key: String, snapshot: Arc<Snapshot>, max_age: Duration) {
        let budget = usize::try_from(self.settings.max_bytes).unwrap_or(usize::MAX);
        let bytes =
            snapshot.listing.own_bytes() + snapshot.baseline.as_ref().map_or(0, |b| b.bytes());
        // A listing that cannot fit even in an empty cache must not flush
        // every other viewer's listings first. The listing it replaces is out
        // of date, so it goes too.
        if snapshot.listing.standalone_bytes() > budget {
            tracing::info!(
                items = snapshot.listing.len(),
                bytes = snapshot.listing.standalone_bytes(),
                budget,
                "Catalog listing exceeds the cache budget and is not retained"
            );
            let replaced = self.cache().remove(&key);
            release(replaced);
            return;
        }
        // Charge the records before the listing becomes visible, so an
        // eviction racing with this admit always finds it charged.
        snapshot.listing.mark_cached();
        let replaced = {
            let mut cache = self.cache();
            // A build that started before a user-data change can finish after
            // one that started later. Keep the newer listing.
            if cache.entries.get(&key).is_some_and(|existing| {
                existing.snapshot.user_data_revision > snapshot.user_data_revision
            }) {
                drop(cache);
                snapshot.listing.unmark_cached();
                return;
            }
            cache.clock += 1;
            let clock = cache.clock;
            let replaced = cache.remove(&key);
            cache.listing_bytes += bytes;
            cache.entries.insert(
                key.clone(),
                CachedListing {
                    page: None,
                    snapshot,
                    inserted: Instant::now(),
                    verified: Instant::now(),
                    max_age,
                    last_used: clock,
                    bytes,
                },
            );
            replaced
        };
        release(replaced);
        self.purge_expired();
        let stats = self.store.stats();
        tracing::debug!(
            items = snapshot_len(&self.cache(), &key),
            shared_records = stats.records,
            shared_bytes = stats.bytes,
            cached_bytes = stats.cached_bytes,
            budget,
            "Cached catalog listing"
        );
        // Each eviction frees exactly the records no other cached listing
        // shares, and the admitted listing fits on its own, so this ends.
        while self.retained_bytes() > budget {
            let victim = {
                let mut cache = self.cache();
                // Rendered pages are disposable. Drop them before evicting inventories.
                if cache.page_bytes > 0 {
                    for entry in cache.entries.values_mut() {
                        entry.page = None;
                    }
                    cache.page_bytes = 0;
                    continue;
                }
                let Some(victim) = cache.least_recently_used(&key) else {
                    break;
                };
                cache.remove(&victim)
            };
            release(victim);
        }
    }

    fn purge_expired(&self) {
        let expired = {
            let mut cache = self.cache();
            let keys = cache
                .entries
                .iter()
                .filter(|(_, entry)| entry.inserted.elapsed() >= entry.max_age)
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| cache.remove(&key))
                .collect::<Vec<_>>()
        };
        release(expired);
    }

    #[cfg(test)]
    async fn materialize(
        self: &Arc<Self>,
        key: String,
        user_data_revision: u64,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> Result<Arc<Snapshot>, ApplicationError> {
        self.materialize_with(
            key,
            user_data_revision,
            false,
            self.listing_freshness(),
            BuildOptions::default(),
            build,
        )
        .await
        .map(|(snapshot, _refresh)| snapshot)
    }

    /// Serve the cached listing for `key`, or build it. With
    /// `current_user_data`, a listing built before the viewer's latest
    /// user-data change counts as a miss and the caller waits for a rebuild.
    /// A stale hit also returns the rebuild it claimed, which starts when the
    /// caller drops it, so the rebuild does not compete with serving the page.
    async fn materialize_with(
        self: &Arc<Self>,
        key: String,
        user_data_revision: u64,
        current_user_data: bool,
        freshness: Freshness,
        mut options: BuildOptions,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> Result<(Arc<Snapshot>, Option<PendingRefresh>), ApplicationError> {
        let mut hit = self.cached(&key).filter(|snapshot| {
            !current_user_data || snapshot.user_data_revision >= user_data_revision
        });
        if hit.is_none() {
            if let Some(target) = &options.persist {
                hit = self
                    .restore(&key, target.clone(), user_data_revision, freshness)
                    .await;
            }
        }
        // A due outage listing must be verified before serving it. Leave its
        // deadline expired so concurrent readers join the build and failures retry.
        if let Some(snapshot) = hit.take_if(|s| s.report.failure_count() > 0) {
            if snapshot.is_current(user_data_revision) {
                return Ok((snapshot, None));
            }
            options.stale = Some(snapshot);
        }
        if let Some(snapshot) = hit {
            // Serve the stale listing now. The rebuild replaces it for later
            // requests, and a failed or partial one leaves it alone.
            let refresh = Self::claim_refresh(&snapshot).then(|| {
                let snapshots = Arc::clone(self);
                let stale = Arc::clone(&snapshot);
                PendingRefresh(Some(Box::new(move || {
                    drop(snapshots.start_build(
                        key,
                        user_data_revision,
                        freshness,
                        BuildOptions {
                            stale: Some(stale.clone()),
                            ..options
                        },
                        async move {
                            let result = build.await;
                            *stale.refresh_at.lock().expect("snapshot refresh poisoned") =
                                Instant::now() + stale.fresh_for;
                            result
                        },
                    ));
                })))
            });
            return Ok((snapshot, refresh));
        }
        self.start_build(key, user_data_revision, freshness, options, build)
            .await
            .map(|snapshot| (snapshot, None))
            .map_err(ApplicationError::Shared)
    }

    /// Load the listing for `key` from disk and cache it. Concurrent requests
    /// share one load.
    async fn restore(
        self: &Arc<Self>,
        key: &str,
        target: PersistTarget,
        user_data_revision: u64,
        freshness: Freshness,
    ) -> Option<Arc<Snapshot>> {
        let disk = Arc::clone(self.disk.as_ref()?);
        let restore = {
            let mut restores = self.restores.lock().expect("snapshot restores poisoned");
            match restores.get(key) {
                Some(running) => running.clone(),
                None => {
                    let snapshots = Arc::clone(self);
                    let admitted_key = key.to_owned();
                    let load = tokio::task::spawn_blocking(move || {
                        let began = Instant::now();
                        let (listing, remaining) =
                            disk.load(&target, freshness.max_age, &snapshots.store)?;
                        let remaining = remaining.checked_sub(began.elapsed())?;
                        tracing::debug!(
                            items = listing.len(),
                            elapsed = ?began.elapsed(),
                            "Loaded catalog listing from disk"
                        );
                        let snapshot = Arc::new(Snapshot::restored(
                            listing,
                            user_data_revision,
                            freshness.fresh_for,
                        ));
                        if snapshots.settings.max_bytes > 0 {
                            snapshots.admit(admitted_key, Arc::clone(&snapshot), remaining);
                        }
                        Some(snapshot)
                    });
                    let registry = Arc::clone(&self.restores);
                    let registered = key.to_owned();
                    let restore = async move {
                        let snapshot = load.await.ok().flatten();
                        registry
                            .lock()
                            .expect("snapshot restores poisoned")
                            .remove(&registered);
                        snapshot
                    }
                    .boxed()
                    .shared();
                    restores.insert(key.to_owned(), restore.clone());
                    restore
                }
            }
        };
        restore.await
    }

    /// Whether this hit should rebuild the snapshot. Claiming pushes the next
    /// attempt one freshness period out.
    fn claim_refresh(snapshot: &Snapshot) -> bool {
        let now = Instant::now();
        let mut refresh_at = snapshot
            .refresh_at
            .lock()
            .expect("snapshot refresh poisoned");
        let changed = snapshot.baseline.as_ref().is_some_and(|b| b.claim_change());
        if !changed && now < *refresh_at {
            return false;
        }
        *refresh_at = now + snapshot.fresh_for;
        true
    }

    fn listing_freshness(&self) -> Freshness {
        Freshness {
            fresh_for: self.settings.fresh_for,
            max_age: self.settings.max_age,
            bounded: false,
        }
    }

    fn feed_freshness(&self) -> Freshness {
        Freshness {
            fresh_for: FEED_FRESH_FOR.min(self.settings.fresh_for),
            max_age: FEED_MAX_AGE.min(self.settings.max_age),
            bounded: true,
        }
    }

    /// Join the running build for `key`, or start one. The build runs to
    /// completion even if every waiter goes away.
    fn start_build(
        self: &Arc<Self>,
        key: String,
        user_data_revision: u64,
        freshness: Freshness,
        options: BuildOptions,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> SharedBuild {
        // Requests join a running build only if it started at the same
        // user-data revision, so a caller that needs current user data never
        // receives a build that predates the change.
        let build_key = build_identity(&key, user_data_revision);
        let mut builds = self.builds.lock().expect("snapshot builds poisoned");
        if let Some(running) = builds.get(&build_key) {
            return running.clone();
        }
        let snapshots = Arc::clone(self);
        let store = Arc::clone(&self.store);
        // Unregisters the build when the task ends, even by panicking, so a
        // failed build is never handed to later requests.
        let slot = BuildSlot {
            builds: Arc::clone(&self.builds),
            key: build_key.clone(),
        };
        let task = tokio::spawn(async move {
            let BuildOptions {
                persist,
                changes,
                stale,
            } = options;
            if let (Some(plan), Some(previous)) = (&changes, stale) {
                if previous.user_data_revision == user_data_revision {
                    if let Some(baseline) = &previous.baseline {
                        if plan.unchanged(baseline).await {
                            // A successful probe renews local search coverage, but
                            // never extends the hard expiry or a replacement listing.
                            if let Some(entry) = snapshots.cache().entries.get_mut(&key) {
                                if Arc::ptr_eq(&entry.snapshot, &previous) {
                                    entry.verified = Instant::now();
                                    *previous.refresh_at.lock().unwrap() =
                                        entry.verified + previous.fresh_for;
                                }
                            }
                            return Ok(previous);
                        }
                    }
                }
            }
            let outcome = match build
                .await
                .and_then(|SnapshotResponse { response, report }| {
                    Ok((store.store_listing(response)?, report))
                }) {
                Ok((listing, report)) => {
                    let cacheable = if freshness.bounded {
                        report.can_cache_window()
                    } else {
                        report.can_cache_listing()
                    };
                    let mut snapshot = Snapshot::new(
                        listing,
                        report,
                        user_data_revision,
                        Instant::now() + freshness.fresh_for,
                        freshness.fresh_for,
                    );
                    snapshot.baseline = changes.map(|p| {
                        let budget =
                            usize::try_from(snapshots.settings.max_bytes).unwrap_or(usize::MAX);
                        p.baseline(budget.saturating_sub(snapshot.listing.standalone_bytes()))
                    });
                    let snapshot = Arc::new(snapshot);
                    if cacheable && snapshots.settings.max_bytes > 0 {
                        snapshots.admit(key, Arc::clone(&snapshot), freshness.max_age);
                        if let Some(target) = persist.filter(|_| !freshness.bounded) {
                            snapshots.persist(target, Arc::clone(&snapshot));
                        }
                    }
                    Ok(snapshot)
                }
                Err(error) => Err(Arc::new(error)),
            };
            drop(slot);
            outcome
        });
        let build = async move {
            task.await
                .unwrap_or_else(|error| Err(Arc::new(ApplicationError::Internal(error.into()))))
        }
        .boxed()
        .shared();
        builds.insert(build_key, build.clone());
        build
    }

    /// Write a freshly built listing to disk in the background. Skipped if
    /// the viewer's inventory changed since the build started.
    fn persist(self: &Arc<Self>, target: PersistTarget, snapshot: Arc<Snapshot>) {
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let snapshots = Arc::clone(self);
        drop(tokio::task::spawn_blocking(move || {
            let began = Instant::now();
            let current = || snapshots.revisions(&target.viewer).inventory == target.inventory;
            match disk.store(&target, &snapshot.listing, current) {
                Ok(()) => tracing::debug!(
                    items = snapshot.listing.len(),
                    elapsed = ?began.elapsed(),
                    "Saved catalog listing to disk"
                ),
                Err(error) => tracing::warn!("Could not save catalog listing to disk: {error}"),
            }
        }));
    }

    fn revisions(&self, viewer: &str) -> ViewerRevisions {
        self.observe_playback(viewer, 0)
    }

    fn observe_playback(&self, viewer: &str, event: u64) -> ViewerRevisions {
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        let current = revisions.entry(viewer.to_owned()).or_default();
        if event > current.playback_event {
            current.playback_event = event;
            current.user_data += 1;
        }
        current.clone()
    }

    /// Note the servers a request of the viewer can use, and return the
    /// viewer's outage revision. A server that came back may merge items under
    /// new IDs, so listings built without it must not outlive its return.
    fn observe_servers(&self, viewer: &str, usable: HashSet<ServerId>) -> u64 {
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        let current = revisions.entry(viewer.to_owned()).or_default();
        if !usable.is_subset(&current.usable) {
            current.outage += 1;
        }
        current.usable = usable;
        current.outage
    }

    /// A build that used `servers` ended. If one of them has become
    /// unavailable since, listings built without it may already be cached and
    /// predate the IDs this build merged.
    fn build_ended(&self, viewer: &str, servers: &[ServerId]) {
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        let current = revisions.entry(viewer.to_owned()).or_default();
        if servers.iter().any(|id| !current.usable.contains(id)) {
            current.outage += 1;
        }
    }

    /// The viewer's inventory or access changed. A revision also fences off
    /// builds that were in flight during the write.
    pub(crate) fn invalidate_viewer(&self, viewer: &str) {
        // Writes commit under the same fence, so none that started before
        // this change can land after its files are gone.
        let _fence = self.disk.as_ref().map(|disk| disk.fence());
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        let revisions = revisions.entry(viewer.to_string()).or_default();
        revisions.inventory += 1;
        revisions.user_data += 1;
        if let Some(disk) = &self.disk {
            disk.remove_viewer(viewer);
        }
    }

    /// Only the viewer's watched, favorite or progress state changed. Listings
    /// keep their inventory and refresh the user data of the page they serve.
    pub(crate) fn user_data_changed(&self, viewer: &str) {
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        revisions.entry(viewer.to_string()).or_default().user_data += 1;
    }

    /// Registry changes affect every viewer. Registering revisions at read time
    /// also fences builders that started before this mutation, not just entries
    /// already present in the cache.
    pub(crate) fn invalidate_all(&self) {
        if let Some(monitors) = &self.monitors {
            monitors.clear();
        }
        let fence = self.disk.as_ref().map(|disk| disk.fence());
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        for revision in revisions.values_mut() {
            revision.inventory += 1;
            revision.user_data += 1;
        }
        drop(revisions);
        if let Some(disk) = &self.disk {
            disk.clear();
        }
        drop(fence);
        self.metadata.invalidate_all();
        self.shared_items.clear();
        let dropped = self.cache().take_all();
        release(dropped);
    }

    /// Retained size of the shared item records.
    #[cfg(test)]
    pub(crate) fn store_stats(&self) -> super::item_store::StoreStats {
        self.store.stats()
    }
}

/// A rebuild claimed by a stale hit. It starts when dropped: after the page
/// is served, or at once if the request goes away first.
struct PendingRefresh(Option<Box<dyn FnOnce() + Send>>);

impl Drop for PendingRefresh {
    fn drop(&mut self) {
        if let Some(start) = self.0.take() {
            start();
        }
    }
}

struct BuildSlot {
    builds: Arc<Mutex<HashMap<String, SharedBuild>>>,
    key: String,
}

impl Drop for BuildSlot {
    fn drop(&mut self) {
        // A panic elsewhere must not turn into a second one while unwinding.
        if let Ok(mut builds) = self.builds.lock() {
            builds.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod registry_invalidation_tests {
    use super::*;

    #[test]
    fn an_outage_revision_ends_with_a_recovery_or_a_fuller_build() {
        let snapshots = CatalogSnapshots::default();
        let [a, b] = [1, 2].map(ServerId::new);
        let observe =
            |ids: &[ServerId]| snapshots.observe_servers("viewer", ids.iter().copied().collect());
        let complete = observe(&[a, b]);
        // Losing a server and repeated requests during the outage keep it.
        assert_eq!(observe(&[a]), complete);
        assert_eq!(observe(&[a]), complete);
        snapshots.build_ended("viewer", &[a]);
        assert_eq!(observe(&[a]), complete);
        // A build that still reached the lost server may have merged items.
        snapshots.build_ended("viewer", &[a, b]);
        let outage = observe(&[a]);
        assert_ne!(outage, complete);
        // So may any build after the server returned.
        let recovered = observe(&[a, b]);
        assert_ne!(recovered, outage);
        assert_eq!(observe(&[a, b]), recovered);
        // Viewers are independent.
        snapshots.observe_servers("other", [a].into());
        assert_eq!(observe(&[a]), recovered);
    }

    #[test]
    fn registry_mutations_fence_all_registered_viewers_including_inflight_builds() {
        let snapshots = CatalogSnapshots::default();
        let first = snapshots.revisions("first").inventory;
        let second = snapshots.revisions("second").inventory;
        snapshots.invalidate_all();
        assert_ne!(snapshots.revisions("first").inventory, first);
        assert_ne!(snapshots.revisions("second").inventory, second);
    }
}

#[cfg(test)]
impl CatalogSnapshots {
    pub(crate) fn expire(&self) {
        self.metadata.invalidate_all();
        self.feed_sources.invalidate_all();
        let dropped = self.cache().take_all();
        release(dropped);
    }

    /// Make every cached snapshot due for a rebuild.
    pub(crate) fn age(&self) {
        let now = Instant::now();
        for entry in self.cache().entries.values() {
            *entry.snapshot.refresh_at.lock().unwrap() = now;
        }
    }

    /// Advance the source ages too, after test readers and builds have finished.
    pub(super) fn age_sources(&self, elapsed: Duration) {
        self.age();
        for entry in self.cache().entries.values_mut() {
            let snapshot = Arc::get_mut(&mut entry.snapshot).expect("snapshot still in use");
            if let Some(baseline) = &mut snapshot.baseline {
                baseline.age_sources(elapsed);
            }
        }
    }

    pub(crate) fn cached_for_test(&self, key: &str) -> Option<Arc<Snapshot>> {
        self.cached(key)
    }

    /// Wait until no build is running.
    pub(crate) async fn settle(&self) {
        loop {
            let running = self
                .builds
                .lock()
                .unwrap()
                .values()
                .cloned()
                .collect::<Vec<_>>();
            if running.is_empty() {
                return;
            }
            for build in running {
                let _ = build.await;
            }
            // The finished task unregisters itself just after resolving.
            tokio::task::yield_now().await;
        }
    }
}

/// A built listing can already own compact records, carry typed items for
/// incremental conversion into records, or hold finished JSON.
pub(crate) enum SnapshotBody {
    Json(serde_json::Value),
    Items(crate::protocol::models::ItemsResponseVariants),
    Stored(StoredListing),
}

impl SnapshotBody {
    fn into_json(self) -> Result<serde_json::Value, ApplicationError> {
        match self {
            Self::Json(value) => Ok(value),
            Self::Stored(listing) => Ok(listing.page(Pagination::unbounded())),
            Self::Items(items) => {
                serde_json::to_value(items).map_err(ApplicationError::Serialization)
            }
        }
    }
}

impl From<serde_json::Value> for SnapshotBody {
    fn from(value: serde_json::Value) -> Self {
        Self::Json(value)
    }
}

pub(crate) struct SnapshotResponse {
    pub(crate) response: SnapshotBody,
    pub(crate) report: super::scan::CatalogReport,
}

pub(crate) struct SnapshotRequest {
    search: Option<super::search::Request>,
    key: Option<String>,
    pagination: Pagination,
    token: Option<String>,
    viewer: String,
    /// The servers the build reads.
    servers: Vec<ServerId>,
    user_data_revision: u64,
    /// Refreshes the user data of a served page when the snapshot predates a
    /// watched or favorite change. `None` when the key already covers it or
    /// the page is too large to refresh.
    hydration: Option<OperationRequest>,
    /// The key leaves out the user-data revision, but this page cannot be
    /// refreshed item by item: a snapshot older than the viewer's latest
    /// user-data change is rebuilt before serving.
    current_user_data: bool,
    /// A bounded row may use the inventory already built for later pages.
    reuse: Option<Arc<Snapshot>>,
    /// The build itself applies the page window.
    windowed: bool,
    freshness: Freshness,
    changes: Option<Arc<changes::Plan>>,
    /// Where the listing is kept on disk, for listings that are.
    persist: Option<PersistTarget>,
}

/// Stands in for the caller's token while a shared listing is built. Builds
/// write the token into delivery URLs; serving swaps in each caller's own.
/// Alphanumeric, so URL encoding leaves it unchanged.
pub(crate) const SHARED_TOKEN: &str = "jellyswarrmsharedlistingtoken7c1e04b9";

/// What makes two requests the same listing: the viewer, what they may see and
/// the query. Not the session: every device and login of a viewer shares the
/// listing, and the caller's token is swapped in when a page is served.
fn hash_request_identity(
    hash: &mut Sha256,
    request: &OperationRequest,
    scope: &str,
    has_token: bool,
    query: &str,
) {
    hash.update(format!(
        "{scope}|{}|{}|{:?}|{:?}|{has_token}",
        request.original_request.method(),
        query,
        request.context.access_scope(),
        request.context.user().map(|user| &user.id),
    ));
    // Origin is HTTP cache metadata, not part of request-independent query intent.
    hash.update(
        request
            .original_request
            .url()
            .origin()
            .ascii_serialization(),
    );
    if let Some(body) = request
        .original_request
        .body()
        .and_then(reqwest::Body::as_bytes)
    {
        hash.update(body);
    }
}

/// Whether a query's membership or order depends on the viewer's watched,
/// favorite or rating state. Such a listing cannot be patched page by page.
fn depends_on_user_data(query: &super::query::CatalogQuery) -> bool {
    const FILTERS: &[&str] = &[
        "IsPlayed",
        "IsUnplayed",
        "IsFavorite",
        "IsResumable",
        "Likes",
        "Dislikes",
        "IsFavoriteOrLikes",
    ];
    const SORTS: &[&str] = &[
        "DatePlayed",
        "SeriesDatePlayed",
        "PlayCount",
        "IsFavoriteOrLiked",
        "IsPlayed",
        "IsUnplayed",
    ];
    let listed = |value: &str, names: &[&str]| {
        value.split(',').any(|value| {
            names
                .iter()
                .any(|name| value.trim().eq_ignore_ascii_case(name))
        })
    };
    query.parameters().iter().any(|(key, value)| {
        (key.eq_ignore_ascii_case("Filters") && listed(value, FILTERS))
            || (key.eq_ignore_ascii_case("SortBy") && listed(value, SORTS))
            || ["IsPlayed", "IsFavorite", "IsLiked", "IsResumable"]
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
    })
}

impl SnapshotRequest {
    /// Hash the original feed before projection loses options like GroupItems
    /// and NextUpDateCutoff. The identity excludes tokens and includes paging.
    pub(super) fn home_window(&mut self, query: &super::query::CatalogQuery) {
        if let Some(search) = &mut self.search {
            if search
                .page
                .limit
                .is_some_and(|n| n <= super::request_policy::MAX_BOUNDED_ROW_LIMIT)
                && search.scope.sort != super::postprocessing::SortPolicy::Random
            {
                search.home_key = Some(Sha256::digest(query.metadata_identity()).into());
            }
        }
    }

    /// `skipped` counts the sources missing from `targets` because their
    /// server is unavailable.
    pub(super) async fn prepare(
        state: &MediaServices,
        request: &OperationRequest,
        query: super::query::CatalogQuery,
        targets: &[CatalogFetchTarget],
        skipped: usize,
        scope: &str,
    ) -> (Self, super::CatalogRequestPolicy) {
        // Derive fetch policy before viewer normalization changes the cache key.
        let mut policy = query.policy();
        let snapshot = Self::plan(state, request, query, &policy, targets, skipped, scope).await;
        if snapshot.key.is_some() && !snapshot.windowed && snapshot.reuse.is_none() {
            policy.materialize();
        }
        if snapshot.is_materialized() {
            policy.search = snapshot
                .search
                .as_ref()
                .filter(|s| s.is_inventory())
                .map(|s| s.scope.clone());
        }
        policy.changes = snapshot.changes.clone();
        policy.cold_feed = snapshot
            .key
            .as_ref()
            .filter(|key| {
                snapshot.windowed
                    && snapshot.current_user_data
                    && state.catalog_snapshots.cached(key).is_none()
            })
            .map(|key| build_identity(key, snapshot.user_data_revision));
        (snapshot, policy)
    }

    async fn plan(
        state: &MediaServices,
        request: &OperationRequest,
        query: super::query::CatalogQuery,
        policy: &super::CatalogRequestPolicy,
        targets: &[CatalogFetchTarget],
        skipped: usize,
        scope: &str,
    ) -> Self {
        let token = request
            .context
            .authorization()
            .and_then(|auth| auth.token_ref())
            .map(str::to_string)
            .or_else(|| {
                JellyfinAuthorization::from_headers_url(
                    request.original_request.headers(),
                    request.original_request.url(),
                )
                .and_then(|auth| auth.token())
            });
        let endpoint = query.endpoint();
        tracing::debug!(?endpoint, scope, "Planning catalog materialization");
        let pagination = query.pagination;
        let viewer = request
            .context
            .access_scope()
            .map(|scope| scope.user_id())
            .or_else(|| request.context.user().map(|user| user.id.as_str()))
            .unwrap_or("anonymous")
            .to_string();
        let patchable =
            endpoint == super::query::CatalogEndpoint::Items && !depends_on_user_data(&query);
        let changes = state.catalog_snapshots.monitors.as_ref().map(|monitors| {
            changes::Plan::new(
                monitors,
                &state.reqwest_client,
                targets,
                &query,
                if request.original_request.method() != reqwest::Method::GET {
                    changes::Tracking::None
                } else if patchable && !policy.inventory_types.is_empty() {
                    changes::Tracking::Inventory
                } else if endpoint.is_library_root()
                    || endpoint == super::query::CatalogEndpoint::Latest
                    || policy.is_bounded_row()
                {
                    changes::Tracking::Window
                } else if query.follows_library_events() {
                    changes::Tracking::Stream
                } else {
                    changes::Tracking::None
                },
                state.catalog_snapshots.settings.max_bytes,
            )
        });
        let revisions = state
            .catalog_snapshots
            .observe_playback(&viewer, changes.as_ref().map_or(0, |p| p.playback()));
        let sessions = request.context.backends().sessions.as_deref();
        let usable: HashSet<ServerId> = sessions
            .unwrap_or_default()
            .iter()
            .map(|(_, server)| server.id)
            .collect();
        // An ID lookup covers all of the viewer's servers, so its key follows
        // every outage, even one that does not touch this listing.
        let missing_server = request
            .context
            .access_scope()
            .is_some_and(|scope| scope.server_ids().iter().any(|id| !usable.contains(id)));
        let outage = state.catalog_snapshots.observe_servers(&viewer, usable);
        // Playback cannot change folder membership. Keep the same root and
        // per-source baselines across progress writes and watched-state events.
        let user_data_revision = if endpoint.is_library_root() {
            0
        } else {
            revisions.user_data
        };
        let mut uncached = Self {
            search: None,
            key: None,
            pagination,
            token: token.clone(),
            viewer: viewer.clone(),
            servers: targets.iter().map(|target| target.server.id).collect(),
            user_data_revision,
            hydration: None,
            current_user_data: false,
            reuse: None,
            windowed: false,
            freshness: state.catalog_snapshots.listing_freshness(),
            persist: None,
            changes,
        };
        let feed = endpoint.is_feed() || endpoint.is_library_root();
        let windowed = feed && policy.is_upstream_window();
        let row = !feed && policy.is_bounded_row();
        // A random row can sample a complete index, but must never reuse
        // a rendered window. Unsupported tie-breakers still sample upstream.
        let random_row = row
            && query.parameters().iter().any(|(key, value)| {
                key.eq_ignore_ascii_case("SortBy")
                    && value
                        .split(',')
                        .any(|sort| sort.trim().eq_ignore_ascii_case("Random"))
            });
        let hydration = (patchable
            && pagination.limit.is_some_and(|limit| {
                limit <= MAX_REFRESHED_PAGE
                    || (limit <= 800
                        && query
                            .parameters()
                            .iter()
                            .any(|(key, _)| key.eq_ignore_ascii_case("SearchTerm")))
            }))
        .then(|| {
            Some(OperationRequest {
                original_request: request.original_request.try_clone()?,
                context: request.context.clone(),
                body_analysis: None,
            })
        })
        .flatten();
        let current_user_data = windowed || (patchable && hydration.is_none());
        let query = if request.context.access_scope().is_some() {
            query.for_viewer(&viewer)
        } else {
            query
        };
        // What the listing is, independent of this run's revisions: the key
        // on disk. Revisions fence it in memory.
        let mut hash = Sha256::new();
        if windowed {
            hash.update(format!(
                "feed|{}|{:?}",
                pagination.start_index, pagination.limit
            ));
        }
        if endpoint.is_library_root() {
            hash.update(
                state
                    .virtual_library_service
                    .assignments_revision()
                    .to_le_bytes(),
            );
        }
        hash_request_identity(
            &mut hash,
            request,
            scope,
            token.is_some(),
            &query.identity(),
        );
        let config = state.config.read().await;
        let mut sources = format!(
            "{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}",
            config.deduplicate_media,
            config.include_server_name_in_media,
            config.server_id,
            config.url_prefix,
            config.public_address,
            config.server_name,
            config.media_streaming_mode
        );
        let deduplicate = config.deduplicate_media;
        drop(config);
        let config_len = sources.len();
        // The backend account decides what a source returns, not the session.
        // Only server settings that shape the response count: startup saves
        // configured servers again, which must not change every key.
        for target in targets {
            let server = &target.server;
            use std::fmt::Write;
            write!(
                sources,
                "{}|{}|{}|{}|{:?}|{:?}|{}",
                server.id,
                server.name,
                server.url.as_str(),
                server.priority,
                server.media_streaming_mode,
                target.parent,
                target.session.original_user_id,
            )
            .unwrap();
        }
        hash.update(&sources);
        // The global search and browse plans have different reconciliation
        // scopes. Local reads use the published inventory IDs, without writing.
        if request.original_request.method() == reqwest::Method::GET
            && request
                .original_request
                .body()
                .is_none_or(|b| b.as_bytes() == Some(&[]))
            && !targets.is_empty()
            && state.catalog_snapshots.settings.max_bytes > 0
        {
            uncached.search = super::search::Request::new(&query, &viewer, |params| {
                let mut h = Sha256::new();
                let scope = if targets.iter().all(|t| t.parent.is_none()) {
                    "global"
                } else {
                    scope
                };
                hash_request_identity(
                    &mut h,
                    request,
                    scope,
                    token.is_some(),
                    &format!("{}?{params}", query.path()),
                );
                h.update(revisions.inventory.to_le_bytes());
                if skipped > 0 {
                    h.update(format!("outage|{outage}|"));
                }
                h.update(&sources);
                h.finalize().into()
            });
        }
        if let Some(search) = uncached.search.as_mut() {
            // Exact IDs are already scoped identities. A library may supply
            // them to a global batch, but only for the same viewer and set
            // of active source accounts, and never from a directory.
            if query.endpoint() == super::query::CatalogEndpoint::Items
                && request.context.access_scope().is_some()
            {
                let mut h = Sha256::new();
                hash_request_identity(&mut h, request, "item-ids", token.is_some(), query.path());
                h.update(&sources.as_bytes()[..config_len]);
                h.update(revisions.inventory.to_le_bytes());
                if missing_server {
                    h.update(format!("outage|{outage}|"));
                }
                for (session, server) in sessions.into_iter().flatten() {
                    h.update(format!(
                        "{:?}",
                        (
                            server.id,
                            &server.name,
                            &server.url,
                            server.priority,
                            server.media_streaming_mode,
                            &session.original_user_id
                        )
                    ));
                }
                for (key, value) in query.parameters() {
                    if ["EnableImages", "EnableUserData", "UserId"]
                        .iter()
                        .any(|k| k.eq_ignore_ascii_case(key))
                    {
                        h.update(format!("{:?}", (key.to_ascii_lowercase(), value)));
                    }
                }
                search.scope.id_key = Some(h.finalize().into());
            }
            search.scope.library_feed = token.as_deref() == Some(SHARED_TOKEN)
                && targets.iter().all(|target| target.parent.is_some());
            search.scope.separate_copies = deduplicate
                && scope == "listing"
                && query.endpoint() == super::query::CatalogEndpoint::Items;
        }
        if random_row {
            return uncached;
        }
        let identity = hex::encode(hash.finalize());
        let mut hash = Sha256::new();
        hash.update(identity.as_bytes());
        hash.update(revisions.inventory.to_le_bytes());
        if !patchable && !windowed {
            hash.update(user_data_revision.to_le_bytes());
        }
        if skipped > 0 {
            hash.update(format!("outage|{outage}"));
        }
        let key = hex::encode(hash.finalize());
        let reuse = if row {
            state.catalog_snapshots.cached(&key).filter(|snapshot| {
                snapshot.is_current(if current_user_data {
                    revisions.user_data
                } else {
                    0
                })
            })
        } else {
            None
        };
        if row && reuse.is_none() {
            // A row is never evidence for a full inventory. Keep it separate
            // by range and watch state, even for an otherwise patchable query.
            return Self {
                key: Some(format!(
                    "row:{key}:{:?}:{}",
                    pagination.limit, revisions.user_data
                )),
                pagination: Pagination::unbounded(),
                hydration,
                windowed: true,
                freshness: state.catalog_snapshots.feed_freshness(),
                ..uncached
            };
        }
        // The outage revision does not survive a restart.
        let persist = (patchable && !row && skipped == 0).then(|| PersistTarget {
            viewer: viewer.clone(),
            key: identity,
            inventory: revisions.inventory,
        });
        Self {
            key: Some(key),
            persist,
            pagination: if windowed {
                Pagination::unbounded()
            } else {
                pagination
            },
            hydration,
            current_user_data,
            reuse,
            windowed,
            freshness: if feed {
                state.catalog_snapshots.feed_freshness()
            } else {
                state.catalog_snapshots.listing_freshness()
            },
            ..uncached
        }
    }

    /// Whether the listing is shared by the viewer's sessions, so its build
    /// must not see the caller's token.
    fn is_shared(&self) -> bool {
        self.key.is_some() && self.token.is_some()
    }

    /// The request a build runs with. A shared listing is built with
    /// [`SHARED_TOKEN`] in place of the caller's credentials, so no session's
    /// token ends up in a listing that other sessions are served.
    pub(crate) fn build_request(&self, mut request: OperationRequest) -> OperationRequest {
        if self.is_shared() {
            replace_credentials(&mut request.original_request);
        }
        request
    }

    /// Whether the build produces a full snapshot rather than a bounded row.
    pub(super) fn is_materialized(&self) -> bool {
        self.key.is_some() && self.reuse.is_none() && !self.freshness.bounded
    }

    fn candidates(&self, state: &MediaServices, by_id: bool) -> Vec<Arc<Snapshot>> {
        let Some(search) = self.search.as_ref() else {
            return Vec::new();
        };
        let cache = &state.catalog_snapshots;
        let revision = cache.store.revision();
        let mut matches = {
            let mut listings = cache.cache();
            listings.clock += 1;
            let clock = listings.clock;
            listings
                .entries
                .values_mut()
                .filter_map(|entry| {
                    let s = &entry.snapshot;
                    let index = s.listing.search.as_ref()?;
                    let compatible = if by_id {
                        search.accepts_ids(&index.scope)
                    } else {
                        search.accepts(index)
                    };
                    (compatible
                        && index.store_revision.is_none_or(|r| r == revision)
                        && (s.user_data_revision == self.user_data_revision
                            || (!by_id && self.hydration.is_some()))
                        && entry.inserted.elapsed() < entry.max_age
                        && ((search.home_key.is_some() && entry.inserted.elapsed() < FEED_MAX_AGE)
                            || (entry.verified.elapsed() < s.fresh_for
                                && *s.refresh_at.lock().unwrap() > Instant::now()))
                        && !s.baseline.as_ref().is_some_and(|b| b.dirty()))
                    .then(|| {
                        // An index hit keeps its backing listing in the LRU.
                        if !by_id {
                            entry.last_used = clock;
                        }
                        (entry.inserted, s.clone())
                    })
                })
                .collect::<Vec<_>>()
        };
        matches.sort_unstable_by_key(|(time, _)| std::cmp::Reverse(*time));
        matches.into_iter().map(|(_, snapshot)| snapshot).collect()
    }

    /// Exact client IDs may be present in several complete type inventories.
    /// Never use a stale user overlay for a batch or for the refresh of one.
    pub(super) async fn indexed_items(
        &self,
        state: &MediaServices,
        ids: &[String],
    ) -> HashMap<String, serde_json::Value> {
        let mut found = HashMap::new();
        for snapshot in self.candidates(state, true) {
            let missing = ids
                .iter()
                .filter(|id| !found.contains_key(*id))
                .cloned()
                .collect::<Vec<_>>();
            if missing.is_empty() {
                break;
            }
            if !snapshot
                .listing
                .search
                .as_ref()
                .is_some_and(|index| missing.iter().any(|id| index.position(id).is_some()))
            {
                continue;
            }
            let source = snapshot.clone();
            let Ok(Some(raw)) =
                tokio::task::spawn_blocking(move || source.listing.by_ids(&missing)).await
            else {
                continue;
            };
            let bytes = raw.into_bytes();
            let bytes = match self.token.as_deref() {
                Some(token) => restore_token_text(&bytes, token),
                None => bytes.into(),
            };
            #[derive(serde::Deserialize)]
            struct Batch {
                #[serde(rename = "Items")]
                items: Vec<serde_json::Value>,
            }
            if let Ok(batch) = serde_json::from_slice::<Batch>(&bytes) {
                for mut item in batch.items {
                    if let Some(search) = &self.search {
                        if let Some(index) = &snapshot.listing.search {
                            search.project_item(&mut item, &index.scope);
                        }
                    }
                    if let Some(id) = item["Id"].as_str() {
                        found.insert(id.to_owned(), item);
                    }
                }
            }
        }
        tracing::debug!(
            hits = found.len(),
            requested = ids.len(),
            "Indexed item lookup"
        );
        found
    }

    pub(super) async fn project(
        mut self,
        state: &MediaServices,
        projection: super::derived::Projection,
        selection: Option<super::search::Selection>,
        excluded: Vec<String>,
    ) -> Option<serde_json::Value> {
        use super::derived::Projection;
        let search = self.search.as_mut()?;
        search.selection = selection;
        search.excluded_kinds = excluded;
        if projection == Projection::Upcoming {
            // Jellyfin starts the window at midnight UTC yesterday.
            search.upcoming_since = Some(
                chrono::Utc::now()
                    .date_naive()
                    .pred_opt()?
                    .and_hms_opt(0, 0, 0)?
                    .and_utc()
                    .timestamp(),
            );
        }
        self.key = None;
        self.hydration = None;
        if matches!(
            projection,
            Projection::Counts | Projection::Filters | Projection::Filters2
        ) {
            let snapshot = self.candidates(state, false).into_iter().next()?;
            let search = self.search.take()?;
            return tokio::task::spawn_blocking(move || {
                snapshot
                    .listing
                    .search
                    .as_ref()?
                    .summary(&search, projection)
            })
            .await
            .ok()?;
        }
        self.indexed_page(state).await
    }

    pub(super) async fn named_item(mut self, state: &MediaServices) -> Option<serde_json::Value> {
        self.search.as_mut()?.exact_name = true;
        let mut page = self.indexed_page(state).await?;
        if page["TotalRecordCount"].as_u64()? != 1 {
            return None;
        }
        page.get_mut("Items")?.as_array_mut()?.pop()
    }

    async fn indexed_page(mut self, state: &MediaServices) -> Option<serde_json::Value> {
        self.key = None;
        self.hydration = None;
        let page = self.local_page(state).await?;
        page.deliver(state, self.token.as_deref())
            .await
            .ok()?
            .into_json()
            .ok()
    }

    async fn local_page(&mut self, state: &MediaServices) -> Option<ServedPage> {
        let cache = &state.catalog_snapshots;
        let search = self.search.as_ref()?;
        // Exact full snapshots have a cheaper rendered-page cache. A bounded
        // row may still be answered from a broader complete inventory.
        if search.is_inventory()
            && !self.windowed
            && self
                .key
                .as_ref()
                .is_some_and(|key| cache.cached(key).is_some())
        {
            return None;
        }
        let revision = cache.store.revision();
        let snapshot = self.candidates(state, false).into_iter().next()?;
        // A new order can require decoding a large library. Keep it off
        // the HTTP worker and never hold the listing cache lock while sorting.
        let page = search.page;
        let search = self.search.take()?;
        let source = snapshot.clone();
        // Candidate selection above checks viewer, sources, playback and
        // freshness on every hit. A rebuilt snapshot gets a new ID. Coalesce
        // simultaneous loads, including known coverage misses, per window.
        let rows = cache.home_rows.clone();
        let mut raw = tokio::task::spawn_blocking(move || {
            let select = || source.listing.search_positions(&search);
            let (positions, total) = match search.home_key {
                Some(key) => rows.get_with((source.id, key), select),
                None => select(),
            }?;
            source.listing.render_search_page(&search, positions, total)
        })
        .await
        .ok()??;
        if snapshot.user_data_revision < self.user_data_revision {
            refresh_user_data(
                state,
                self.hydration.take()?,
                &snapshot,
                self.user_data_revision,
                &mut raw,
            )
            .await;
        }
        tracing::debug!(snapshot = snapshot.id, "Served page from catalog index");
        let id = PageId {
            snapshot: next_id(),
            revision,
            start: page.start_index,
            limit: page.limit,
        };
        Some(ServedPage::new(id, raw, None))
    }

    /// `build` runs as its own task, so it owns everything it uses.
    pub(crate) async fn serve(
        mut self,
        state: &MediaServices,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> Result<CatalogResponse, ApplicationError> {
        if let Some(page) = self.local_page(state).await {
            return page.deliver(state, self.token.as_deref()).await;
        }
        let Self {
            search: _,
            key,
            pagination,
            token,
            viewer,
            servers,
            user_data_revision,
            hydration,
            current_user_data,
            reuse,
            windowed,
            freshness,
            persist,
            changes,
        } = self;
        let token = token.as_deref();
        // The build can contain an entire discovery and merge workflow.
        // Keep it off the stack as it moves through refresh scheduling.
        let build = {
            let snapshots = Arc::clone(&state.catalog_snapshots);
            let viewer = viewer.clone();
            async move {
                let result = build.await;
                // Even a failed build may have merged some items.
                snapshots.build_ended(&viewer, &servers);
                result
            }
        }
        .boxed();
        let serve_page = |key: String, snapshot: Arc<Snapshot>| async move {
            let snapshots = &state.catalog_snapshots;
            // Sample before rendering. An edit during assembly will also
            // invalidate this page on the next read.
            let id = PageId {
                snapshot: snapshot.id,
                revision: snapshots.store.revision(),
                start: pagination.start_index,
                limit: pagination.limit,
            };
            let refresh = hydration.and_then(|template| {
                let current = snapshots.revisions(&viewer).user_data;
                (snapshot.user_data_revision < current || snapshot.restored)
                    .then_some((template, current))
            });
            let refreshed_at = refresh.as_ref().map(|(_, revision)| *revision);
            if let Some(page) = snapshots
                .cache()
                .entries
                .get(&key)
                .and_then(|entry| entry.page.as_ref())
                .filter(|page| page.id == id && page.refreshed_at == refreshed_at)
            {
                return page.clone();
            }
            let mut raw = snapshot.listing.raw_page(pagination);
            let complete = match refresh {
                Some((template, current)) => {
                    refresh_user_data(state, template, &snapshot, current, &mut raw).await
                }
                None => true,
            };
            let page = ServedPage::new(id, raw, refreshed_at);
            if complete {
                snapshots.remember_page(&key, &page);
            }
            page
        };
        let Some(key) = key else {
            return serve_built(state, build, token).await;
        };
        let (snapshot, refresh) = match reuse {
            Some(snapshot) => (snapshot, None),
            None => {
                let snapshots = &state.catalog_snapshots;
                let pending = snapshots.materialize_with(
                    key.clone(),
                    user_data_revision,
                    current_user_data,
                    freshness,
                    BuildOptions {
                        persist,
                        changes,
                        stale: None,
                    },
                    build,
                );
                // The shared build owns its task, so it goes on without this
                // reader. A cold build gives up on slow sources by itself.
                if windowed {
                    tokio::pin!(pending);
                    match tokio::time::timeout(FEED_WAIT, &mut pending).await {
                        Ok(result) => result?,
                        Err(_) => match snapshots.cached(&key) {
                            Some(previous) => (previous, None),
                            None => pending.await?,
                        },
                    }
                } else {
                    pending.await?
                }
            }
        };
        // The indexer uses Views to decide which folders to warm next. Join
        // its refresh (including one started by a client) in this same pass.
        // Foreground callers can keep using the previous complete page.
        if token == Some(SHARED_TOKEN) && freshness.bounded {
            drop(refresh);
            let cache = &state.catalog_snapshots;
            let running = cache
                .builds
                .lock()
                .expect("snapshot builds poisoned")
                .get(&build_identity(&key, user_data_revision))
                .cloned();
            if let Some(running) = running {
                let _ = running.await;
            }
            let page = serve_page(key.clone(), cache.cached(&key).unwrap_or(snapshot)).await;
            return page.deliver(state, token).await;
        }
        let page = serve_page(key, snapshot).await;
        drop(refresh);
        page.deliver(state, token).await
    }
}

/// A page of a cached snapshot, rendered as JSON text.
#[derive(Clone)]
struct ServedPage {
    /// The snapshot and range the page shows.
    id: PageId,
    json: Bytes,
    has_token: bool,
    /// User-data revision applied on top of the original listing, if any.
    refreshed_at: Option<u64>,
}

impl ServedPage {
    fn new(id: PageId, page: RawPage, refreshed_at: Option<u64>) -> Self {
        let json = page.into_bytes();
        let has_token = std::str::from_utf8(&json).is_ok_and(|text| text.contains(SHARED_TOKEN));
        Self {
            id,
            json: json.into(),
            has_token,
            refreshed_at,
        }
    }

    /// The page as sent to the caller holding `token`. Snapshots are shared
    /// builds, so their pages carry [`SHARED_TOKEN`] until this restores it.
    async fn deliver(
        self,
        state: &MediaServices,
        token: Option<&str>,
    ) -> Result<CatalogResponse, ApplicationError> {
        let Some(token) = token else {
            return Ok(CatalogResponse::Encoded(self.json));
        };
        let json = if self.has_token {
            restore_token_text(&self.json, token)
        } else {
            self.json
        };
        // A page served again soon after holds the same items; decode it for
        // the metadata cache only the first time.
        if state.client_sessions.first_page_serving(token, self.id) {
            let response =
                serde_json::from_slice(&json).map_err(ApplicationError::Serialization)?;
            state
                .client_sessions
                .cache_media_response(token, &response)
                .await;
        }
        Ok(CatalogResponse::Encoded(json))
    }
}

/// An uncached response built with the caller’s own credentials.
async fn serve_built(
    state: &MediaServices,
    build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>,
    token: Option<&str>,
) -> Result<CatalogResponse, ApplicationError> {
    let response = build.await?.response.into_json()?;
    if let Some(token) = token {
        state
            .client_sessions
            .cache_media_response(token, &response)
            .await;
    }
    Ok(CatalogResponse::Json(response))
}

/// Remove every credential the request carries and authenticate it with
/// [`SHARED_TOKEN`] instead. Client metadata in the authorization headers goes
/// too: builds authenticate upstream with the backend session, never these.
fn replace_credentials(request: &mut reqwest::Request) {
    let headers = request.headers_mut();
    for name in [
        "authorization",
        "x-emby-authorization",
        "x-emby-token",
        "x-mediabrowser-token",
    ] {
        headers.remove(name);
    }
    headers.insert(
        "x-mediabrowser-token",
        reqwest::header::HeaderValue::from_static(SHARED_TOKEN),
    );
    let url = request.url_mut();
    if url.query_pairs().any(|(key, _)| is_query_credential(&key)) {
        let pairs = url
            .query_pairs()
            .filter(|(key, _)| !is_query_credential(key))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        if pairs.is_empty() {
            url.set_query(None);
        } else {
            url.query_pairs_mut().clear().extend_pairs(pairs);
        }
    }
}

fn is_query_credential(key: &str) -> bool {
    key.eq_ignore_ascii_case("api_key") || key.eq_ignore_ascii_case("ApiKey")
}

/// Restore the caller’s token in serialized JSON. The token is URL-encoded, so it needs no
/// JSON escaping, and [`SHARED_TOKEN`] only occurs inside strings.
fn restore_token_text(json: &[u8], token: &str) -> Bytes {
    std::str::from_utf8(json)
        .expect("serialized JSON is UTF-8")
        .replace(SHARED_TOKEN, &encoded_token(token))
        .into()
}

/// The caller's token as written into URLs.
fn encoded_token(token: &str) -> String {
    url::form_urlencoded::byte_serialize(token.as_bytes()).collect()
}

/// Pages up to this size have their user data refreshed after a watched or
/// favorite change. Larger or unlimited pages rebuild instead: refreshing them
/// would take many lookups per request.
const MAX_REFRESHED_PAGE: usize = 300;
/// IDs per refresh lookup, which keeps backend URLs well under common
/// request-line limits.
const REFRESH_LOOKUP_IDS: usize = 100;

/// Replace the `UserData` of a page's items with the backends' current state,
/// using batch `Ids` lookups. Membership and order stay as in the snapshot.
/// Results are remembered on the snapshot at revision `current`, so later
/// pages look up only items they have not refreshed since the last change.
/// Return false if any lookup is missing so the next request retries it.
/// On failure the page keeps its snapshot user data rather than failing.
async fn refresh_user_data(
    state: &MediaServices,
    template: OperationRequest,
    snapshot: &Snapshot,
    current: u64,
    page: &mut RawPage,
) -> bool {
    let url = template.original_request.url();
    if url.query_pairs().any(|(key, value)| {
        key.eq_ignore_ascii_case("EnableUserData") && value.eq_ignore_ascii_case("false")
    }) {
        return true;
    }
    let page_ids = page.item_ids();
    let mut user_data = HashMap::new();
    let ids = {
        let known = snapshot
            .user_data
            .lock()
            .expect("snapshot user data poisoned");
        page_ids
            .iter()
            .flatten()
            .map(String::as_str)
            .filter(|id| match known.get(*id) {
                Some((revision, value)) if *revision >= current => {
                    user_data.insert(id.to_string(), value.clone());
                    false
                }
                _ => true,
            })
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let kept = url
        .query_pairs()
        .filter(|(key, _)| {
            ["UserId", "api_key", "ApiKey"]
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    let lookups = ids.chunks(REFRESH_LOOKUP_IDS).map(|ids| {
        let mut lookup = template
            .original_request
            .try_clone()
            .map(|original_request| OperationRequest {
                original_request,
                context: template.context.clone(),
                body_analysis: None,
            });
        if let Some(lookup) = &mut lookup {
            lookup
                .original_request
                .url_mut()
                .query_pairs_mut()
                .clear()
                .extend_pairs(&kept)
                .append_pair("Ids", &ids.join(","))
                .append_pair("EnableImages", "false")
                .append_pair("EnableUserData", "true");
        }
        async move {
            let lookup = lookup.ok_or(ApplicationError::MissingIdentity("cloneable refresh"))?;
            match super::item_lookup::RequestedItems::resolve(state, &lookup).await? {
                Some(requested) => requested.fetch(state, lookup).await.map(Some),
                None => Ok(None),
            }
        }
    });
    let mut fetched = Vec::new();
    for fresh in futures_util::future::join_all(lookups).await {
        let fresh = match fresh {
            Ok(Some(fresh)) => fresh,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!("Serving snapshot user data; refreshing it failed: {error:?}");
                continue;
            }
        };
        let fresh_items = fresh
            .get("Items")
            .and_then(serde_json::Value::as_array)
            .or_else(|| fresh.as_array());
        fetched.extend(fresh_items.into_iter().flatten().filter_map(|item| {
            Some((
                item.get("Id")?.as_str()?.to_string(),
                item.get("UserData")?.clone(),
            ))
        }));
    }
    if !fetched.is_empty() {
        let mut known = snapshot
            .user_data
            .lock()
            .expect("snapshot user data poisoned");
        for (id, value) in &fetched {
            known.insert(id.clone(), (current, value.clone()));
        }
    }
    user_data.extend(fetched);
    let mut complete = true;
    for (index, id) in page_ids.iter().enumerate() {
        let Some(id) = id else {
            continue;
        };
        if let Some(value) = user_data.get(id) {
            page.set_item_field(index, "UserData", value);
        } else {
            complete = false;
        }
    }
    complete
}

#[cfg(test)]
mod materialization_tests {
    use super::*;

    #[test]
    fn restoring_the_token_encodes_each_url_occurrence() {
        let value = serde_json::json!({
            "Items": [{"Url": format!("/Items/a/Images?api_key={SHARED_TOKEN}&x={SHARED_TOKEN}")}],
            "Plain": "untouched",
        });
        let json = serde_json::to_vec(&value).unwrap();
        let restored = restore_token_text(&json, "to/ken+=1");
        let parsed: serde_json::Value = serde_json::from_slice(&restored).unwrap();
        assert_eq!(
            parsed["Items"][0]["Url"],
            "/Items/a/Images?api_key=to%2Fken%2B%3D1&x=to%2Fken%2B%3D1"
        );
        assert!(!std::str::from_utf8(&restored)
            .unwrap()
            .contains(SHARED_TOKEN));
        let plain = br#"{"a":"b"}"#.to_vec();
        assert_eq!(restore_token_text(&plain, "token"), plain);
    }
    use crate::application::catalog::scan::{FetchOutcome, PartialReason, SourceOutcome};
    use std::time::Duration;

    #[tokio::test]
    async fn coalesced_build_failure_preserves_its_storage_cause() {
        let snapshots = Arc::new(CatalogSnapshots::default());
        let error = match snapshots
            .materialize("failed".into(), 0, async {
                Err(ApplicationError::Storage(sqlx::Error::RowNotFound))
            })
            .await
        {
            Ok(_) => panic!("failed builds cannot be cached"),
            Err(error) => error,
        };
        let mut cause: &(dyn std::error::Error + 'static) = &error;
        while !cause.is::<sqlx::Error>() {
            cause = cause
                .source()
                .expect("storage cause must survive shared cache errors");
        }

        assert!(snapshots
            .materialize("failed".into(), 0, async {
                Ok(result(FetchOutcome::Complete))
            })
            .await
            .is_ok());
    }

    fn result(outcome: FetchOutcome) -> SnapshotResponse {
        reported(outcome, 0)
    }

    fn reported(outcome: FetchOutcome, unavailable: usize) -> SnapshotResponse {
        SnapshotResponse {
            response: serde_json::json!({"Items": [{"Id": "a", "Future": {"kept": true}}, {"Id": "b"}], "TotalRecordCount": 2, "FutureEnvelope": 42}).into(),
            report: crate::application::catalog::scan::CatalogReport::new(
                vec![SourceOutcome {
                    server_id: crate::domain::ids::ServerId::new(1),
                    parent_id: Some("library".into()),
                    outcome,
                }],
                unavailable,
            ),
        }
    }

    fn request_identity(path: &str, viewer: &str, token: &str) -> String {
        let mut request = reqwest::Request::new(
            reqwest::Method::GET,
            url::Url::parse(&format!("http://proxy{path}")).unwrap(),
        );
        request
            .headers_mut()
            .insert("X-Emby-Token", token.parse().unwrap());
        let context = crate::application::request::context::RequestContext::new(
            &request,
            None,
            None,
            None,
            Some(crate::libraries::service::VirtualLibraryAccessScope::new(
                viewer,
                [],
            )),
        );
        let request = OperationRequest {
            original_request: request,
            context,
            body_analysis: None,
        };
        let mut hash = Sha256::new();
        hash_request_identity(
            &mut hash,
            &request,
            "library",
            !token.is_empty(),
            &request.catalog_query().identity(),
        );
        hex::encode(hash.finalize())
    }

    #[test]
    fn canonical_keys_preserve_mixed_case_duplicate_sort_precedence() {
        let original = request_identity("/Items?sortBy=AlbumArtist&SortBy=DateCreated,SortName&sortOrder=Ascending&SortOrder=Descending,Ascending&Limit=1", "viewer", "token");
        let same = request_identity("/Items?StartIndex=1&sortOrder=Ascending&SortOrder=Descending,Ascending&sortBy=AlbumArtist&SortBy=DateCreated,SortName", "viewer", "token");
        let reversed = request_identity("/Items?SortBy=DateCreated,SortName&sortBy=AlbumArtist&SortOrder=Descending,Ascending&sortOrder=Ascending", "viewer", "token");
        assert_eq!(original, same);
        assert_ne!(original, reversed);
    }

    #[test]
    fn canonical_keys_share_pages_and_sessions_but_isolate_viewers_and_extensions() {
        let base = request_identity("/Items?ParentId=p&Limit=2&Future=a", "viewer", "secret-a");
        assert_eq!(
            base,
            request_identity(
                "/Items?Future=a&StartIndex=2&ParentId=p&Limit=7",
                "viewer",
                "secret-a"
            )
        );
        assert_ne!(
            base,
            request_identity("/Items?ParentId=p&Future=a", "other", "secret-a")
        );
        // Every session of a viewer shares the listing, whichever way the
        // token is passed.
        assert_eq!(
            base,
            request_identity("/Items?ParentId=p&Future=a", "viewer", "secret-b")
        );
        assert_eq!(
            base,
            request_identity(
                "/Items?ParentId=p&Future=a&api_key=secret-c",
                "viewer",
                "secret-b"
            )
        );
        assert_ne!(
            base,
            request_identity("/Items?ParentId=p&Future=b", "viewer", "secret-a")
        );
    }

    #[tokio::test]
    async fn degraded_outcomes_survive_materialization_but_are_not_cached() {
        let cache = Arc::new(CatalogSnapshots::default());
        for outcome in [
            FetchOutcome::Partial(PartialReason::Deadline),
            FetchOutcome::BoundedFeed,
        ] {
            let response = cache
                .materialize("query".into(), 0, async move { Ok(result(outcome)) })
                .await
                .unwrap();
            assert_eq!(response.report.outcomes()[0].outcome, outcome);
            assert!(cache.cached_for_test("query").is_none());
        }
        cache
            .materialize("query".into(), 0, async {
                Ok(result(FetchOutcome::Complete))
            })
            .await
            .unwrap();
        let hit = cache
            .materialize("query".into(), 0, async {
                panic!("complete result should be reused")
            })
            .await
            .unwrap();
        let page = hit.listing.page(Pagination {
            start_index: 0,
            limit: Some(1),
        });
        assert_eq!(page["Items"][0]["Future"]["kept"], true);
        assert_eq!(page["FutureEnvelope"], 42);
        assert_eq!(page["TotalRecordCount"], 2);
        assert_eq!(hit.report.outcomes()[0].outcome, FetchOutcome::Complete);
    }

    #[tokio::test]
    async fn a_failed_outage_refresh_stays_due_until_a_successful_retry() {
        let cache = Arc::new(CatalogSnapshots::default());
        let build = || {
            cache.materialize("outage".into(), 0, async {
                Ok(reported(FetchOutcome::Complete, 1))
            })
        };
        let old = build().await.unwrap();
        cache.age();
        assert!(cache
            .materialize("outage".into(), 0, async {
                Err(ApplicationError::Storage(sqlx::Error::RowNotFound))
            })
            .await
            .is_err());
        let retry = build().await.unwrap();
        assert!(!Arc::ptr_eq(&old, &retry));
        let hit = cache
            .materialize("outage".into(), 0, async {
                panic!("a successful retry should be reused")
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&retry, &hit));
    }

    #[tokio::test]
    async fn stale_snapshots_are_served_while_one_rebuild_runs() {
        let cache = Arc::new(CatalogSnapshots::default());
        cache
            .materialize("query".into(), 0, async {
                Ok(result(FetchOutcome::Complete))
            })
            .await
            .unwrap();
        cache.age();
        let release = Arc::new(tokio::sync::Notify::new());
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..3 {
            let (release, builds) = (release.clone(), builds.clone());
            let stale = cache
                .materialize("query".into(), 0, async move {
                    builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    release.notified().await;
                    let mut fresh = result(FetchOutcome::Complete);
                    let SnapshotBody::Json(response) = &mut fresh.response else {
                        unreachable!("test listings are JSON")
                    };
                    response["FutureEnvelope"] = 43.into();
                    Ok(fresh)
                })
                .await
                .unwrap();
            assert_eq!(stale.listing.envelope().unwrap()["FutureEnvelope"], 42);
        }
        tokio::task::yield_now().await;
        assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 1);
        release.notify_one();
        cache.settle().await;
        let fresh = cache
            .materialize("query".into(), 0, async {
                panic!("fresh snapshot is reused")
            })
            .await
            .unwrap();
        assert_eq!(fresh.listing.envelope().unwrap()["FutureEnvelope"], 43);
    }

    #[tokio::test]
    async fn degraded_rebuilds_keep_the_stale_complete_snapshot() {
        let cache = Arc::new(CatalogSnapshots::default());
        cache
            .materialize("query".into(), 0, async {
                Ok(result(FetchOutcome::Complete))
            })
            .await
            .unwrap();
        cache.age();
        cache
            .materialize("query".into(), 0, async {
                Ok(result(FetchOutcome::Partial(PartialReason::Deadline)))
            })
            .await
            .unwrap();
        cache.settle().await;
        let kept = cache.cached_for_test("query").unwrap();
        assert_eq!(kept.report.outcomes()[0].outcome, FetchOutcome::Complete);
        // A backend that keeps failing must not cost a full scan per request:
        // the next attempt waits another freshness period.
        cache
            .materialize("query".into(), 0, async {
                panic!("rebuilds are not retried on every request")
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_panicking_build_does_not_poison_its_query() {
        let cache = Arc::new(CatalogSnapshots::default());
        let panicked = cache
            .materialize("query".into(), 0, async {
                if true {
                    panic!("build bug");
                }
                Ok(result(FetchOutcome::Complete))
            })
            .await;
        assert!(panicked.is_err());
        cache
            .materialize("query".into(), 0, async {
                Ok(result(FetchOutcome::Complete))
            })
            .await
            .expect("the next request builds again");
    }

    #[tokio::test]
    async fn a_zero_sized_cache_still_coalesces_but_keeps_nothing() {
        let cache = Arc::new(CatalogSnapshots::new(CatalogCacheSettings {
            max_bytes: 0,
            ..CatalogCacheSettings::default()
        }));
        cache
            .materialize("query".into(), 0, async {
                Ok(result(FetchOutcome::Complete))
            })
            .await
            .unwrap();
        assert!(cache.cached_for_test("query").is_none());
    }

    fn listing(ids: impl Iterator<Item = usize>) -> SnapshotResponse {
        let items = ids
            .map(|id| serde_json::json!({"Id": id.to_string(), "Overview": "x".repeat(200)}))
            .collect::<Vec<_>>();
        let mut complete = result(FetchOutcome::Complete);
        complete.response =
            serde_json::json!({"TotalRecordCount": items.len(), "Items": items}).into();
        complete
    }

    async fn build(cache: &Arc<CatalogSnapshots>, key: &str, response: SnapshotResponse) {
        cache
            .materialize(key.into(), 0, async move { Ok(response) })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn rendered_pages_are_charged_replaced_and_released_with_their_listing() {
        let cache = Arc::new(CatalogSnapshots::default());
        build(&cache, "movies", listing(0..10)).await;
        let snapshot = cache.cached("movies").unwrap();
        let initial = cache.retained_bytes();
        let render = |limit| {
            let range = Pagination {
                start_index: 0,
                limit: Some(limit),
            };
            let id = PageId {
                snapshot: snapshot.id,
                revision: cache.store.revision(),
                start: 0,
                limit: range.limit,
            };
            ServedPage::new(id, snapshot.listing.raw_page(range), None)
        };
        for page in [render(2), render(5)] {
            cache.remember_page("movies", &page);
            assert_eq!(cache.retained_bytes(), initial + page.json.len());
        }
        cache.invalidate_all();
        build(&cache, "movies", listing(0..10)).await;
        cache.remember_page("movies", &render(3));
        assert_eq!(
            cache.cache().page_bytes,
            0,
            "late render of the old listing"
        );
        cache.invalidate_all();
        assert_eq!(cache.retained_bytes(), 0);
    }

    #[tokio::test]
    async fn shared_items_are_charged_once_and_least_recently_used_listings_go_first() {
        let probe = Arc::new(CatalogSnapshots::default());
        build(&probe, "probe", listing(0..100)).await;
        let one = probe.retained_bytes();
        drop(probe);

        let budget = |factor: usize| {
            Arc::new(CatalogSnapshots::new(CatalogCacheSettings {
                max_bytes: (one * factor / 4) as u64,
                ..CatalogCacheSettings::default()
            }))
        };

        // Another order of the same items costs only its own entry list.
        let cache = budget(7);
        build(&cache, "by-name", listing(0..100)).await;
        build(&cache, "reversed", listing((0..100).rev())).await;
        assert!(cache.cached_for_test("by-name").is_some());
        assert!(cache.cached_for_test("reversed").is_some());
        assert_eq!(cache.store_stats().records, 100);
        assert!(cache.retained_bytes() < one * 5 / 4);
        // Evicting "reversed" frees only its entry list, so eviction goes on
        // until the shared records are released too.
        build(&cache, "other", listing(100..200)).await;
        assert!(cache.cached_for_test("reversed").is_none());
        assert!(cache.cached_for_test("by-name").is_none());
        assert!(cache.cached_for_test("other").is_some());
        assert_eq!(cache.store_stats().records, 100);
        assert!(cache.retained_bytes() <= one * 7 / 4);

        // Distinct listings: the least recently used one goes first.
        let cache = budget(10);
        build(&cache, "a", listing(0..100)).await;
        build(&cache, "b", listing(100..200)).await;
        assert!(cache.cached_for_test("a").is_some());
        build(&cache, "c", listing(200..300)).await;
        assert!(cache.cached_for_test("b").is_none());
        assert!(cache.cached_for_test("a").is_some());
        assert!(cache.cached_for_test("c").is_some());

        // A listing larger than the whole budget is served but flushes nothing.
        // Leave enough rows to exceed it even after dictionary compression.
        let oversized = cache
            .materialize("oversized".into(), 0, async { Ok(listing(300..1_300)) })
            .await
            .unwrap();
        assert_eq!(oversized.listing.len(), 1_000);
        assert!(oversized.listing.standalone_bytes() > one * 10 / 4);
        assert!(cache.cached_for_test("oversized").is_none());
        assert!(cache.cached_for_test("a").is_some());
        assert!(cache.cached_for_test("c").is_some());
        // Records held by an uncached reader or a scan in progress are not
        // charged, so admitting a small listing evicts nothing.
        assert!(cache.store_stats().bytes > (one * 10 / 4));
        build(&cache, "d", listing(1_300..1_310)).await;
        assert!(cache.cached_for_test("a").is_some());
        assert!(cache.cached_for_test("c").is_some());
        assert!(cache.cached_for_test("d").is_some());
        drop(oversized);
        assert_eq!(cache.store_stats().records, 210);

        // A rebuild that outgrew the budget retires the listing it replaces.
        cache.age();
        cache
            .materialize("d".into(), 0, async { Ok(listing(2_000..3_000)) })
            .await
            .unwrap();
        cache.settle().await;
        assert!(cache.cached_for_test("d").is_none());
        assert_eq!(cache.store_stats().records, 200);

        cache.invalidate_all();
        assert_eq!(cache.store_stats(), Default::default());
        assert_eq!(cache.retained_bytes(), 0);
    }

    #[tokio::test]
    async fn an_older_build_never_replaces_a_listing_with_newer_user_data() {
        let cache = Arc::new(CatalogSnapshots::default());
        let release = Arc::new(tokio::sync::Notify::new());
        let older = {
            let (cache, release) = (cache.clone(), release.clone());
            tokio::spawn(async move {
                cache
                    .materialize("query".into(), 0, async move {
                        release.notified().await;
                        Ok(listing(0..1))
                    })
                    .await
                    .map(|_| ())
            })
        };
        tokio::task::yield_now().await;
        // A caller that needs revision 1 does not join the revision 0 build.
        cache
            .materialize_with(
                "query".into(),
                1,
                true,
                cache.listing_freshness(),
                BuildOptions::default(),
                async { Ok(listing(0..2)) },
            )
            .await
            .unwrap();
        release.notify_one();
        older.await.unwrap().unwrap();
        cache.settle().await;
        let kept = cache.cached_for_test("query").unwrap();
        assert_eq!((kept.user_data_revision, kept.listing.len()), (1, 2));
    }

    #[tokio::test]
    async fn expired_listings_release_their_items() {
        let cache = Arc::new(CatalogSnapshots::new(CatalogCacheSettings {
            fresh_for: Duration::from_millis(5),
            max_age: Duration::from_millis(20),
            ..CatalogCacheSettings::default()
        }));
        build(&cache, "query", listing(0..10)).await;
        assert_eq!(cache.store_stats().records, 10);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(cache.cached_for_test("query").is_none());
        assert_eq!(cache.store_stats(), Default::default());
    }

    #[tokio::test]
    async fn a_reader_keeps_an_evicted_listing_readable() {
        let cache = Arc::new(CatalogSnapshots::default());
        build(&cache, "query", listing(0..10)).await;
        let reader = cache.cached_for_test("query").unwrap();
        cache.invalidate_all();
        assert_eq!(cache.store_stats().records, 10);
        assert_eq!(
            reader.listing.page(Pagination::unbounded())["Items"][9]["Id"],
            "9"
        );
        drop(reader);
        assert_eq!(cache.store_stats(), Default::default());
    }

    #[tokio::test]
    async fn abandoned_builds_still_complete_and_are_cached() {
        let cache = Arc::new(CatalogSnapshots::default());
        let abandoned = tokio::time::timeout(
            Duration::from_millis(10),
            cache.materialize("query".into(), 0, async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(result(FetchOutcome::Complete))
            }),
        )
        .await;
        assert!(abandoned.is_err(), "the client gave up first");
        cache.settle().await;
        assert!(cache.cached_for_test("query").is_some());
    }

    #[test]
    fn user_data_queries_are_recognized() {
        let depends = |query: &str| {
            depends_on_user_data(&super::super::query::CatalogQuery::from_url(
                &url::Url::parse(&format!("http://proxy/Items?{query}")).unwrap(),
            ))
        };
        for query in [
            "Filters=IsUnplayed",
            "filters=IsFolder,IsFavorite",
            "SortBy=DatePlayed",
            "sortBy=seriesdateplayed",
            "SortBy=SortName,IsFavoriteOrLiked",
            "IsPlayed=false",
            "isFavorite=true",
        ] {
            assert!(depends(query), "{query}");
        }
        for query in [
            "Filters=IsFolder",
            "SortBy=SortName",
            "ParentId=library&Recursive=true",
        ] {
            assert!(!depends(query), "{query}");
        }
    }
}
