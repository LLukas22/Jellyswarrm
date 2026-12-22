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
    library_resolution::CatalogFetchTarget,
};
use crate::application::error::ApplicationError;
use crate::application::media_services::MediaServices;
use crate::client_sessions::PageId;
use crate::config::CatalogCacheSettings;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use hyper::body::Bytes;
use jellyswarrm_catalog::{
    CatalogQuery, ItemStore, Pagination, RawPage, SearchRequest, StoredListing,
};
use jellyswarrm_media::ServerId;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) type DocumentIdentity = ([u8; 32], (u64, u64));

pub(super) type HomeWindow = (Vec<usize>, usize);
type BuildOutcome = Result<Arc<Snapshot>, Arc<ApplicationError>>;
pub(super) type SharedBuild = Shared<BoxFuture<'static, BuildOutcome>>;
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
    pub(super) feed_sources: moka::future::Cache<String, jellyswarrm_media::ItemsResponseVariants>,
    /// Upstream scan pages in flight per backend, across all builds.
    scan_permits: Mutex<HashMap<jellyswarrm_media::ServerId, Arc<tokio::sync::Semaphore>>>,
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
pub(super) struct Freshness {
    fresh_for: Duration,
    max_age: Duration,
    /// Cache a successful bounded window, such as a feed. Otherwise only a
    /// complete inventory is cached.
    pub(super) bounded: bool,
}

#[derive(Default, Clone)]
pub(super) struct ViewerRevisions {
    /// Servers usable at the viewer's latest catalog request.
    usable: HashSet<ServerId>,
    /// Fences listings built without all servers. See [`CatalogSnapshots::observe_servers`].
    outage: u64,
    playback_event: u64,
    resume_scan: u64,
    pub(super) inventory: u64,
    pub(super) user_data: u64,
}

pub(crate) struct Snapshot {
    /// Unique per built or restored listing, for remembering served pages.
    pub(super) id: u64,
    pub(super) listing: StoredListing,
    /// Cached results with unavailable sources require synchronous refresh.
    pub(super) report: super::scan::CatalogReport,
    /// The viewer's user-data revision when the build started.
    pub(super) user_data_revision: u64,
    /// When a hit should start a rebuild. Pushed back by each attempt, so a
    /// failing rebuild is retried once per freshness period, not per request.
    refresh_at: Mutex<Instant>,
    baseline: Option<changes::Baseline>,
    /// How long the listing is served without a rebuild.
    fresh_for: Duration,
    /// Loaded from disk rather than built in this run. Its user data may
    /// predate the viewer's latest changes, so served pages refresh it.
    pub(super) restored: bool,
    /// `UserData` fetched after the build, by item ID, with the user-data
    /// revision it reflects. Repeated pages reuse it instead of looking the
    /// same items up again.
    pub(super) user_data: Mutex<HashMap<String, (u64, serde_json::Value)>>,
}

#[derive(Default)]
pub(super) struct BuildOptions {
    pub(super) persist: Option<PersistTarget>,
    pub(super) changes: Option<Arc<changes::Plan>>,
    pub(super) stale: Option<Arc<Snapshot>>,
}

pub(super) fn build_identity(key: &str, user_data_revision: u64) -> String {
    format!("{key}@{user_data_revision}")
}

pub(super) fn next_id() -> u64 {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Snapshot {
    pub(super) fn is_current(&self, user_data_revision: u64) -> bool {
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
                    CatalogQuery::from_url(request.url()).metadata_identity()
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

    pub(crate) fn library_revision(&self, server: jellyswarrm_media::ServerId) -> u64 {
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
        server: jellyswarrm_media::ServerId,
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

    pub(super) fn store_revision(&self) -> u64 {
        self.store.revision()
    }

    pub(super) fn max_bytes(&self) -> u64 {
        self.settings.max_bytes
    }

    /// Window selections by listing and home row, shared by concurrent readers.
    pub(super) fn home_rows(&self) -> moka::sync::Cache<(u64, [u8; 32]), Option<HomeWindow>> {
        self.home_rows.clone()
    }

    /// The change signals of `targets`, in order, if changes are tracked.
    pub(super) fn signals(
        &self,
        targets: &[CatalogFetchTarget],
    ) -> Option<Vec<Arc<changes::Signal>>> {
        let monitors = self.monitors.as_ref()?;
        Some(
            targets
                .iter()
                .map(|target| monitors.watch(target))
                .collect(),
        )
    }

    /// The running build of `key` at `user_data_revision`, if any.
    pub(super) fn running_build(&self, key: &str, user_data_revision: u64) -> Option<SharedBuild> {
        self.builds
            .lock()
            .expect("snapshot builds poisoned")
            .get(&build_identity(key, user_data_revision))
            .cloned()
    }

    /// The page last rendered from the listing at `key`, if it shows `id`
    /// with the same user-data refresh.
    pub(super) fn rendered_page(
        &self,
        key: &str,
        id: PageId,
        refreshed_at: Option<u64>,
    ) -> Option<ServedPage> {
        self.cache()
            .entries
            .get(key)
            .and_then(|entry| entry.page.as_ref())
            .filter(|page| page.id == id && page.refreshed_at == refreshed_at)
            .cloned()
    }

    /// Fresh cached listings whose index can answer `search`, newest first.
    /// With `user_data`, only listings built at that user-data revision.
    pub(super) fn indexed(
        &self,
        search: &SearchRequest,
        by_id: bool,
        user_data: Option<u64>,
    ) -> Vec<Arc<Snapshot>> {
        let revision = self.store.revision();
        let mut matches = {
            let mut listings = self.cache();
            listings.clock += 1;
            let clock = listings.clock;
            listings
                .entries
                .values_mut()
                .filter_map(|entry| {
                    let s = &entry.snapshot;
                    let index = s.listing.index()?;
                    let compatible = if by_id {
                        search.accepts_ids(&index.scope)
                    } else {
                        search.accepts(index)
                    };
                    (compatible
                        && index.store_revision.is_none_or(|r| r == revision)
                        && user_data.is_none_or(|revision| s.user_data_revision == revision)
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

    fn cache(&self) -> std::sync::MutexGuard<'_, ListingCache> {
        self.cache.lock().expect("snapshot cache poisoned")
    }

    /// A cached listing that has not outlived `max_age`.
    pub(super) fn cached(&self, key: &str) -> Option<Arc<Snapshot>> {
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
    pub(super) fn remember_page(&self, key: &str, page: &ServedPage) {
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
    pub(super) async fn materialize_with(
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

    pub(super) fn listing_freshness(&self) -> Freshness {
        Freshness {
            fresh_for: self.settings.fresh_for,
            max_age: self.settings.max_age,
            bounded: false,
        }
    }

    pub(super) fn feed_freshness(&self) -> Freshness {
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
                    Ok((response.store(&store)?, report))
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

    pub(super) fn revisions(&self, viewer: &str) -> ViewerRevisions {
        self.observe_playback(viewer, 0)
    }

    pub(super) fn observe_playback(&self, viewer: &str, event: u64) -> ViewerRevisions {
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
    pub(super) fn observe_servers(&self, viewer: &str, usable: HashSet<ServerId>) -> u64 {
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
    pub(super) fn build_ended(&self, viewer: &str, servers: &[ServerId]) {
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
    pub(crate) fn store_stats(&self) -> jellyswarrm_catalog::StoreStats {
        self.store.stats()
    }
}

/// A rebuild claimed by a stale hit. It starts when dropped: after the page
/// is served, or at once if the request goes away first.
pub(super) struct PendingRefresh(Option<Box<dyn FnOnce() + Send>>);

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

    pub(super) fn cached_snapshots(&self) -> Vec<Arc<Snapshot>> {
        let cache = self.cache();
        cache.entries.values().map(|e| e.snapshot.clone()).collect()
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

/// A built listing: its records, or a small finished response.
pub(crate) enum SnapshotBody {
    Json(serde_json::Value),
    Stored(StoredListing),
}

impl SnapshotBody {
    fn store(self, store: &Arc<ItemStore>) -> Result<StoredListing, ApplicationError> {
        match self {
            Self::Stored(listing) => Ok(listing),
            Self::Json(value) => Ok(store.store_json(value)?),
        }
    }

    pub(super) fn into_json(self) -> serde_json::Value {
        match self {
            Self::Json(value) => value,
            Self::Stored(listing) => listing.page(Pagination::unbounded()),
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

/// Stands in for the caller's token while a shared listing is built. Builds
/// write the token into delivery URLs; serving swaps in each caller's own.
/// Alphanumeric, so URL encoding leaves it unchanged.
pub(crate) const SHARED_TOKEN: &str = "jellyswarrmsharedlistingtoken7c1e04b9";

/// A page of a cached snapshot, rendered as JSON text.
#[derive(Clone)]
pub(super) struct ServedPage {
    /// The snapshot and range the page shows.
    pub(super) id: PageId,
    pub(super) json: Bytes,
    pub(super) has_token: bool,
    /// User-data revision applied on top of the original listing, if any.
    refreshed_at: Option<u64>,
}

impl ServedPage {
    pub(super) fn new(id: PageId, page: RawPage, refreshed_at: Option<u64>) -> Self {
        let json = page.into_bytes();
        let has_token = std::str::from_utf8(&json).is_ok_and(|text| text.contains(SHARED_TOKEN));
        Self {
            id,
            json: json.into(),
            has_token,
            refreshed_at,
        }
    }
}

#[cfg(test)]
mod materialization_tests;
