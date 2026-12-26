//! Cache and materialize catalog snapshots with query-aware pagination and refresh policy.
//!
//! A snapshot is the processed listing of one query, built from what the
//! indexer knows of every backend ([`crate::indexer`]) or from the backends
//! themselves. A client that gives up does not cancel the build, and concurrent
//! requests share one. A snapshot stays fresh until the indexer hears of a
//! change ([`Follows`]), or for [`CatalogCacheSettings::fresh_for`] if it would
//! not. After that it is still served, up to [`CatalogCacheSettings::max_age`],
//! while a rebuild runs in the background, so a large library is read behind
//! the client rather than while it waits. Only a rebuild from the library index
//! is worth a short wait ([`REBUILT_WITHIN`]). A rebuild that fails or comes back
//! partial keeps the old snapshot, and the next attempt waits another freshness
//! period.
//! During an outage, callers share fresh results but wait for due refreshes.
//! A failed refresh never extends the lifetime of a degraded listing.
//!
//! Listings keep their items in the shared [`ItemStore`], so two listings of
//! the same items store each item once, and viewers of the same items also share
//! the index over them. The budget charges what cached listings share once,
//! plus what each has for itself, and evicts the least recently used listings
//! until the total fits. Records held only by running scans or by readers of
//! evicted listings are not charged, so a large scan in progress cannot flush
//! the cache.
//!
//! A snapshot belongs to a viewer, not to a session: every device and login of
//! the viewer shares it. Builds run with [`SHARED_TOKEN`] in place of the
//! caller's token, and serving a page writes in the caller's own. If the
//! library index holds the whole listing, the snapshot is only a reference to
//! the one of everybody with the same access, plus what the viewer watched
//! ([`Viewed`]).
//!
//! Bounded home rows and library roots are cached briefly per window. Resume
//! and Next Up share the merged scan across windows and refresh behind each view.
//! Nothing here outlives a restart. The library index does
//! ([`crate::indexer`]), and listings are built from that.
//!
//! Two revisions per viewer fence snapshots. Changes to what a viewer may see
//! or to the library bump the inventory revision, which is part of every key.
//! Watched, favorite and progress writes bump only the user-data revision (and
//! lists of people and artists only follow favorites and ratings). A shared
//! listing never depends on it, only the view that a page is cut from. For the
//! other snapshots, queries that filter or sort by user data include it in
//! their key. The rest share one snapshot per query: small pages refresh their
//! user data with batch lookups and remember the result, and larger pages wait
//! for a rebuild that replaces the snapshot for everyone.
//!
//! The key of a listing built while some of the viewer's servers are
//! unavailable also holds the viewer's outage revision, so it is never served
//! in a later outage, after a fuller build may have merged its items under
//! other IDs.
#[cfg(test)]
mod materialization_tests;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use futures_util::future::{BoxFuture, FutureExt, Shared};
use hyper::body::Bytes;
use jellyswarrm_catalog::{
    CatalogQuery, ItemStore, Pagination, RawPage, ScopeKeys, SearchRequest, StoredListing,
};
use jellyswarrm_media::{NamedKind, ServerId};
use sha2::{Digest, Sha256};

use crate::{
    client_sessions::PageId,
    config::CatalogCacheSettings,
    error::ApplicationError,
    index::{
        prepare::READY_FOR,
        report::CatalogReport,
        shared::{SharedListing, SharedListings, View, Viewed},
    },
    indexer::{Followed, Indexer, Topic},
    protocol::url::{matches_case_insensitive, query_list},
    services::Services,
};

/// A source document's cache key, and the playback revisions it reflects.
pub(crate) type DocumentIdentity = ([u8; 32], (u64, u64));

type HomeWindow = (Vec<usize>, usize);
type BuildOutcome = Result<Arc<Snapshot>, Arc<ApplicationError>>;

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
    pub(super) home_rows: moka::sync::Cache<(u64, [u8; 32]), Option<HomeWindow>>,
    metadata: moka::sync::Cache<[u8; 32], SourceDocument>,
    pub(crate) settings: CatalogCacheSettings,
    /// Shared with the indexer, so that items are not kept twice.
    pub(crate) store: Arc<ItemStore>,
    cache: Mutex<ListingCache>,
    /// A prepared listing did not find room.
    crowded: AtomicBool,
    builds: InFlight<BuildOutcome>,
    /// What snapshots of several viewers show.
    pub(super) shared: SharedListings,
    revisions: Mutex<HashMap<String, ViewerRevisions>>,
    /// Answers to cold feeds by source. A read that gave up on a slow source
    /// leaves its request running, and the next read uses all the answers.
    /// They expire before the complete feed built from them.
    pub(super) feed_sources: moka::future::Cache<String, jellyswarrm_media::ItemsResponseVariants>,
}

/// Wait this long for a rebuild from the library index before serving the
/// listing from before the change.
const REBUILT_WITHIN: Duration = Duration::from_secs(1);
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
    /// The last changes the indexer reported, see [`CatalogSnapshots::observe`].
    heard: [u64; 3],
    resume_scan: u64,
    pub(super) inventory: u64,
    /// See [`Wanted::matched`].
    pub(super) matched: u64,
    pub(super) user_data: u64,
    /// The part of `user_data` that concerns favorites and ratings.
    pub(super) ratings: u64,
}

pub(crate) struct Snapshot {
    /// Unique per built listing, for remembering served pages.
    pub(super) id: u64,
    /// Without what its viewer did if it is `viewed`. See [`Self::view`].
    pub(super) listing: StoredListing,
    /// What the listing answers, if it has an index.
    pub(super) keys: Option<ScopeKeys>,
    /// Set if the listing is the same for others.
    viewed: Option<Viewed>,
    /// Cached results with unavailable sources require synchronous refresh.
    pub(super) report: CatalogReport,
    /// The viewer's user-data revision when the build started.
    pub(super) user_data_revision: u64,
    /// See [`Wanted::matched`].
    pub(super) matched: u64,
    /// When a hit should start a rebuild. Pushed back by each attempt, so a
    /// failing rebuild is retried once per freshness period, not per request.
    refresh_at: Mutex<Instant>,
    /// `None` if only its age can tell that the listing is out of date.
    follows: Option<Follows>,
    /// The latest change that a rebuild was started for.
    claimed: AtomicU64,
    /// How long the listing is served without a rebuild.
    fresh_for: Duration,
    /// `UserData` fetched after the build, by item ID, with the user-data
    /// revision it reflects. Repeated pages reuse it instead of looking the
    /// same items up again.
    pub(super) user_data: Mutex<HashMap<String, (u64, serde_json::Value)>>,
}

/// A listing to serve from the cache, or to build and keep there.
#[derive(Clone)]
pub(super) struct Wanted {
    pub(super) key: String,
    pub(super) keys: Option<ScopeKeys>,
    pub(super) user_data_revision: u64,
    /// How often titles were matched for the viewer. An earlier listing can show
    /// their copies side by side, so it is built again before serving.
    pub(super) matched: u64,
    /// The key leaves out the user-data revision, but this page cannot be
    /// refreshed item by item: a snapshot older than the viewer's latest
    /// user-data change is rebuilt before serving.
    pub(super) current_user_data: bool,
    /// The build itself applies the page window.
    pub(super) windowed: bool,
    pub(super) freshness: Freshness,
    /// What makes the listing out of date.
    pub(super) follows: Option<Follows>,
    /// Asked for by [`super::prepare`]: wait for the rebuild of an outdated
    /// listing, and do not displace what others use. It is only built from the
    /// library index, so clients do not join it.
    pub(super) prepares: bool,
}

/// The accounts a listing is built from, and what about them it depends on.
#[derive(Clone)]
pub(super) struct Follows {
    accounts: Arc<[Followed]>,
    topic: Topic,
    /// Whether the backends announce everything that can change the listing.
    /// If not, only one from the library index can be followed.
    announced: bool,
    /// The last change before the build started.
    seen: u64,
}

impl Follows {
    pub(super) fn new(accounts: Arc<[Followed]>, topic: Topic, announced: bool) -> Self {
        let mut follows = Self {
            accounts,
            topic,
            announced,
            seen: 0,
        };
        follows.seen = follows.latest();
        follows
    }

    /// The number of the last change.
    fn latest(&self) -> u64 {
        let revisions = self.accounts.iter().map(|on| on.revision(self.topic));
        revisions.max().unwrap_or_default()
    }

    fn changed(&self) -> bool {
        self.latest() != self.seen
    }

    fn hears_changes(&self) -> bool {
        self.accounts.iter().all(Followed::hears_changes)
    }
}

impl Wanted {
    /// Requests join a running build only if it started at the same
    /// user-data revision, so a caller that needs current user data never
    /// receives a build that predates the change.
    pub(super) fn build_key(&self) -> String {
        let prepares = if self.prepares { "prepare|" } else { "" };
        let (user_data, matched) = (self.user_data_revision, self.matched);
        format!("{prepares}{}@{user_data}@{matched}", self.key)
    }
}

pub(super) type SharedWork<T> = Shared<BoxFuture<'static, T>>;

/// Work that everyone who asks for its key while it runs shares. It runs to
/// completion even if they all go away.
pub(super) struct InFlight<T> {
    running: Arc<Mutex<HashMap<String, SharedWork<T>>>>,
    /// The result of work that panicked.
    panicked: fn(tokio::task::JoinError) -> T,
}

impl<T: Clone + Send + Sync + 'static> InFlight<T> {
    pub(super) fn new(panicked: fn(tokio::task::JoinError) -> T) -> Self {
        Self {
            running: Arc::default(),
            panicked,
        }
    }

    /// Join the work running for `key`, or start `work`.
    pub(super) fn join(
        &self,
        key: String,
        work: impl std::future::Future<Output = T> + Send + 'static,
    ) -> SharedWork<T> {
        let mut running = self.running.lock().expect("running work poisoned");
        if let Some(work) = running.get(&key) {
            return work.clone();
        }
        let (registry, name) = (Arc::clone(&self.running), key.clone());
        let task = tokio::spawn(async move {
            // Only a task that runs has one. While the runtime shuts down, the
            // task is dropped right here, where `running` is locked.
            let _slot = Slot {
                running: registry,
                key: name,
            };
            work.await
        });
        let panicked = self.panicked;
        let work = async move { task.await.unwrap_or_else(panicked) };
        let work = work.boxed().shared();
        running.insert(key, work.clone());
        work
    }
}

/// Unregisters work when its task ends, even by panicking, so a failure is
/// never handed to later requests.
struct Slot<T> {
    running: Arc<Mutex<HashMap<String, SharedWork<T>>>>,
    key: String,
}

impl<T> Drop for Slot<T> {
    fn drop(&mut self) {
        // A panic elsewhere must not turn into a second one while unwinding.
        if let Ok(mut running) = self.running.lock() {
            running.remove(&self.key);
        }
    }
}

pub(super) fn next_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

impl Snapshot {
    fn new(
        listing: StoredListing,
        report: CatalogReport,
        user_data_revision: u64,
        fresh_for: Duration,
    ) -> Self {
        Self {
            id: next_id(),
            listing,
            keys: None,
            viewed: None,
            report,
            user_data_revision,
            matched: 0,
            refresh_at: Mutex::new(Instant::now() + fresh_for),
            follows: None,
            claimed: AtomicU64::default(),
            fresh_for,
            user_data: Mutex::default(),
        }
    }

    pub(super) fn is_shared(&self) -> bool {
        self.viewed.is_some()
    }

    /// Without a wait budget, use only history already in memory.
    pub(super) async fn view(
        &self,
        state: &Services,
        revision: u64,
        within: Option<Duration>,
        positions: Option<&[usize]>,
    ) -> View {
        let view = match &self.viewed {
            Some(viewed) => viewed.view(state, revision, within, positions).await,
            None => None,
        };
        view.unwrap_or_else(|| self.built())
    }

    /// The listing as it was built.
    pub(super) fn built(&self) -> View {
        View {
            id: self.id,
            listing: self.listing.clone(),
            reflects: self.viewed.is_none().then_some(self.user_data_revision),
        }
    }

    /// Whether it shows what the viewer did until `user_data_revision`.
    pub(super) fn reflects(&self, user_data_revision: u64) -> bool {
        self.viewed.is_some() || self.user_data_revision >= user_data_revision
    }

    pub(super) fn is_current(&self, user_data_revision: u64) -> bool {
        self.reflects(user_data_revision) && !self.is_due()
    }

    /// Rows without `UserData` have one that only the backend knows.
    pub(super) fn may_lack_user_data(&self) -> bool {
        self.report.is_indexed()
    }

    /// A rebuild could bring something new.
    fn is_due(&self) -> bool {
        self.has_changed()
            || (*self.refresh_at() <= Instant::now()
                && !self.follows.as_ref().is_some_and(Follows::hears_changes))
    }

    /// The backends reported a change since the build started, or nobody can
    /// tell any more what the viewer did.
    fn has_changed(&self) -> bool {
        self.follows.as_ref().is_some_and(Follows::changed)
            || self.viewed.as_ref().is_some_and(Viewed::is_gone)
    }

    /// Whether `other` is the same listing after a change.
    fn is_replaced_by(&self, other: &Self) -> bool {
        match (&self.viewed, &other.viewed) {
            (Some(this), Some(other)) => this.shared.is_replaced_by(&other.shared),
            _ => {
                (self.matched, self.user_data_revision) < (other.matched, other.user_data_revision)
            }
        }
    }

    fn refresh_at(&self) -> MutexGuard<'_, Instant> {
        self.refresh_at.lock().expect("snapshot refresh poisoned")
    }

    fn postpone_refresh(&self) {
        *self.refresh_at() = Instant::now() + self.fresh_for;
    }

    /// Whether this hit should rebuild the snapshot. Claiming pushes the next
    /// attempt one freshness period out, unless there is another change.
    fn claim_refresh(&self) -> bool {
        if !self.is_due() {
            return false;
        }
        let latest = self.follows.as_ref().map_or(0, Follows::latest);
        let claimed = self.claimed.swap(latest, Ordering::AcqRel);
        let now = Instant::now();
        let mut refresh_at = self.refresh_at();
        if (claimed == latest || !self.has_changed()) && now < *refresh_at {
            return false;
        }
        *refresh_at = now + self.fresh_for;
        true
    }
}

/// The kind of the genres in the filters of a listing: Jellyfin looks for music
/// genres if the listing is limited to one type of music.
fn listed_genres(url: &url::Url) -> NamedKind {
    match query_list(url, "IncludeItemTypes").as_slice() {
        [kind] if !kind.eq_ignore_ascii_case("AudioBook") => NamedKind::genre_of(kind),
        _ => NamedKind::Genre,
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
}

struct CachedListing {
    /// Last rendered range, before restoring any caller's credential.
    page: Option<ServedPage>,
    snapshot: Arc<Snapshot>,
    inserted: Instant,
    max_age: Duration,
    last_used: Instant,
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

    fn least_recently_used(&self, except: &str) -> Option<(String, Instant)> {
        self.entries
            .iter()
            .filter(|(key, _)| key.as_str() != except)
            .map(|(key, entry)| (key, entry.last_used))
            .min_by_key(|(_, last_used)| *last_used)
            .map(|(key, last_used)| (key.clone(), last_used))
    }
}

impl Default for CatalogSnapshots {
    fn default() -> Self {
        Self::new(CatalogCacheSettings::default())
    }
}

impl CatalogSnapshots {
    pub(crate) fn new(settings: CatalogCacheSettings) -> Self {
        Self {
            settings,
            home_rows: moka::sync::Cache::new(512),
            metadata: moka::sync::Cache::builder()
                .max_capacity((settings.max_bytes / 32).min(16 * 1024 * 1024))
                .weigher(|_, value: &SourceDocument| {
                    u32::try_from(value.json.len() + 128).unwrap_or(u32::MAX)
                })
                .time_to_live(settings.fresh_for.min(Duration::from_secs(300)))
                .build(),
            store: Arc::default(),
            cache: Mutex::default(),
            crowded: AtomicBool::default(),
            builds: InFlight::new(|error| Err(Arc::new(ApplicationError::Internal(error.into())))),
            shared: SharedListings::default(),
            revisions: Mutex::default(),
            feed_sources: moka::future::Cache::builder()
                .max_capacity(256)
                .time_to_live(FEED_MAX_AGE.min(settings.max_age))
                .build(),
        }
    }

    pub(super) fn resume_scanned(&self, viewer: &str) {
        self.viewer(viewer, |revisions| revisions.resume_scan += 1);
    }

    pub(crate) fn document_identity(
        &self,
        indexer: &Indexer,
        request: &reqwest::Request,
        target: &crate::request::caller::AuthorizedTarget,
    ) -> Option<DocumentIdentity> {
        let (server, session) = (target.server(), target.session()?);
        let body = request.body();
        if !self.caching_enabled()
            || request.method() != reqwest::Method::GET
            || body.is_some_and(|body| body.as_bytes() != Some(&[]))
            || target.access_scope().is_none()
        {
            return None;
        }
        let account = indexer.account(session, server, true);
        let changed = |topic| account.as_ref().map_or(0, |on| on.revision(topic));
        let revision = self.observe(&session.user_id, account.iter());
        let mut hash = Sha256::new();
        hash.update(format!(
            "{}|{}|{}|{}|{}|{}",
            server.id,
            session.user_id,
            session.original_user_id,
            revision.inventory,
            changed(Topic::Items).max(changed(Topic::Libraries)),
            CatalogQuery::from_url(request.url()).metadata_identity()
        ));
        let key: [u8; 32] = hash.finalize().into();
        Some((key, (revision.user_data, revision.resume_scan)))
    }

    fn document(&self, (key, revision): DocumentIdentity) -> Option<SourceDocument> {
        let document = self.metadata.get(&key)?;
        let current = document
            .playback
            .is_none_or(|playback| playback == revision);
        current.then_some(document)
    }

    fn remember_document(&self, (key, revision): DocumentIdentity, json: Arc<str>, stable: bool) {
        let document = SourceDocument {
            stored_at: Instant::now(),
            json,
            playback: (!stable).then_some(revision),
        };
        self.metadata.insert(key, document);
    }

    /// Backend-owned playlist order and recommendations cannot be inferred
    /// from titles. Keep the untranslated result under its exact account,
    /// query and revisions, and translate it anew on each authorized read.
    pub(crate) fn source_page(&self, identity: DocumentIdentity) -> Option<Bytes> {
        self.document(identity)
            .filter(|document| document.stored_at.elapsed() < FEED_FRESH_FOR)
            .map(|document| Bytes::copy_from_slice(document.json.as_bytes()))
    }

    pub(crate) fn remember_source_page(&self, identity: DocumentIdentity, bytes: &[u8]) {
        if let Ok(text) = std::str::from_utf8(bytes) {
            self.remember_document(identity, text.into(), false);
        }
    }

    // Cache source documents before translation. Each read still checks access,
    // rewrites URLs for this session and reconciles the current playback source.
    pub(crate) async fn metadata(
        &self,
        state: &Services,
        request: reqwest::Request,
        target: &crate::request::caller::AuthorizedTarget,
        token: Option<&str>,
    ) -> Result<serde_json::Value, ApplicationError> {
        let server = target.server();
        let filters = request
            .url()
            .path_segments()
            .and_then(Iterator::last)
            .is_some_and(|path| matches_case_insensitive(path, &["Filters", "Filters2"]));
        let genres = match filters {
            true => listed_genres(request.url()),
            false => NamedKind::Genre,
        };
        let identity = self.document_identity(&state.indexer, &request, target);
        let cached = identity.and_then(|identity| self.document(identity));
        let hit = cached.is_some();
        let document: Arc<str> = match cached {
            Some(cached) => cached.json,
            None => crate::upstream::execute(&state.reqwest_client, request)
                .await?
                .into(),
        };
        let mut payload: serde_json::Value =
            serde_json::from_str(&document).map_err(ApplicationError::InvalidUpstreamJson)?;
        let translation = &state.translation;
        translation
            .genres_to_client(&mut payload, server, token, genres)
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
        if let Some(identity) = identity.filter(|_| !hit && complete) {
            self.remember_document(identity, document, stable);
        }
        Ok(payload)
    }

    pub(crate) fn caching_enabled(&self) -> bool {
        self.settings.max_bytes > 0
    }

    /// Whether a prepared listing did not find room since the last call.
    pub(super) fn was_crowded(&self) -> bool {
        self.crowded.swap(false, Ordering::AcqRel)
    }

    /// Bytes the cached listings may take.
    pub(super) fn budget(&self) -> usize {
        usize::try_from(self.settings.max_bytes).unwrap_or(usize::MAX)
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
    /// With `user_data`, only listings that show the viewer's state at that
    /// user-data revision.
    pub(super) fn indexed(
        &self,
        search: &SearchRequest,
        by_id: bool,
        user_data: Option<u64>,
    ) -> Vec<Arc<Snapshot>> {
        let mut matches = {
            let mut listings = self.cache();
            listings
                .entries
                .values_mut()
                .filter_map(|entry| {
                    let s = &entry.snapshot;
                    let (index, keys) = (s.listing.index()?, s.keys.as_ref()?);
                    let compatible = if by_id {
                        search.accepts_ids(&index, keys)
                    } else {
                        search.accepts(&index, keys)
                    };
                    let shows = |revision| s.viewed.is_some() || s.user_data_revision == revision;
                    (compatible
                        && user_data.is_none_or(shows)
                        && entry.inserted.elapsed() < entry.max_age
                        && !s.has_changed()
                        && ((search.home_key.is_some() && entry.inserted.elapsed() < FEED_MAX_AGE)
                            || !s.is_due()))
                    .then(|| {
                        // An index hit keeps its backing listing in the LRU.
                        if !by_id {
                            entry.last_used = Instant::now();
                        }
                        (entry.inserted, s.clone())
                    })
                })
                .collect::<Vec<_>>()
        };
        matches.sort_unstable_by_key(|(time, _)| std::cmp::Reverse(*time));
        matches.into_iter().map(|(_, snapshot)| snapshot).collect()
    }

    fn cache(&self) -> MutexGuard<'_, ListingCache> {
        self.cache.lock().expect("snapshot cache poisoned")
    }

    /// A cached listing that has not outlived `max_age`.
    pub(super) fn cached(&self, key: &str) -> Option<Arc<Snapshot>> {
        let mut cache = self.cache();
        let entry = cache.entries.get_mut(key)?;
        if entry.inserted.elapsed() >= entry.max_age {
            let expired = cache.remove(key);
            drop(cache);
            release(expired);
            return None;
        }
        entry.last_used = Instant::now();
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
    pub(super) fn remember_page(&self, key: &str, snapshot: u64, page: &ServedPage) {
        let budget = self.budget();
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
        if entry.snapshot.id != snapshot {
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
    /// the budget fits. If it `yields`, it goes itself before another one that
    /// was used recently. Victims are released outside the cache lock.
    fn admit(&self, key: String, snapshot: Arc<Snapshot>, max_age: Duration, yields: bool) {
        let budget = self.budget();
        let items = snapshot.listing.len();
        let bytes = snapshot.listing.own_bytes();
        // A listing that cannot fit even in an empty cache must not flush
        // every other viewer's listings first. The listing it replaces is out
        // of date, so it goes too.
        if snapshot.listing.standalone_bytes() > budget {
            tracing::info!(
                items,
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
            // A build that started before a change can finish after one that
            // started later. Keep the newer listing.
            let existing = cache.entries.get(&key);
            if existing.is_some_and(|existing| snapshot.is_replaced_by(&existing.snapshot)) {
                drop(cache);
                snapshot.listing.unmark_cached();
                return;
            }
            let replaced = cache.remove(&key);
            cache.listing_bytes += bytes;
            cache.entries.insert(
                key.clone(),
                CachedListing {
                    page: None,
                    snapshot,
                    inserted: Instant::now(),
                    max_age,
                    last_used: Instant::now(),
                    bytes,
                },
            );
            replaced
        };
        release(replaced);
        self.purge_expired();
        let stats = self.store.stats();
        tracing::debug!(
            items,
            own_bytes = bytes,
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
                let Some((victim, last_used)) = cache.least_recently_used(&key) else {
                    break;
                };
                if yields && last_used.elapsed() < READY_FOR {
                    self.crowded.store(true, Ordering::Release);
                    cache.remove(&key)
                } else {
                    cache.remove(&victim)
                }
            };
            release(victim);
        }
    }

    /// Hand out `listing` from now on. Viewers who are around get it when they
    /// ask or are prepared for, and use the one from before the change until
    /// then. Nobody else keeps that.
    pub(super) fn share(&self, listing: &Arc<SharedListing>) {
        self.shared.insert(listing);
        let outdated: Vec<_> = {
            let mut cache = self.cache();
            let keys = cache.entries.iter().filter(|(_, entry)| {
                let viewed = entry.snapshot.viewed.as_ref();
                viewed.is_some_and(|viewed| viewed.shared.is_replaced_by(listing))
                    && entry.last_used.elapsed() >= READY_FOR
            });
            let keys: Vec<_> = keys.map(|(key, _)| key.clone()).collect();
            let outdated = keys.iter().filter_map(|key| cache.remove(key));
            outdated.collect()
        };
        release(outdated);
    }

    /// Drop what is too old, and what viewers did who left. The latter is
    /// worked out again when they come back.
    pub(super) fn purge_expired(&self) {
        let expired = {
            let mut cache = self.cache();
            for entry in cache.entries.values() {
                let viewed = entry.snapshot.viewed.as_ref();
                if let Some(viewed) = viewed.filter(|_| entry.last_used.elapsed() >= READY_FOR) {
                    viewed.forget_view();
                }
            }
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

    /// Serve the cached listing, or build it. A stale hit also returns the
    /// rebuild it claimed, which starts when the caller drops it, so the
    /// rebuild does not compete with serving the page.
    pub(super) async fn get_or_build(
        self: &Arc<Self>,
        wanted: &Wanted,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> Result<(Arc<Snapshot>, Option<PendingRefresh>), ApplicationError> {
        let revision = wanted.user_data_revision;
        let hit = self
            .cached(&wanted.key)
            .filter(|snapshot| snapshot.matched == wanted.matched)
            .filter(|snapshot| !wanted.current_user_data || snapshot.reflects(revision));
        if let Some(snapshot) = hit {
            let outdated = wanted.prepares && snapshot.is_due();
            if snapshot.report.failure_count() == 0 && !outdated {
                // The library index usually has the current one in a moment.
                if snapshot.has_changed()
                    && snapshot.report.is_only_indexed()
                    && snapshot.claim_refresh()
                {
                    let rebuilt = self.start_build(wanted, build);
                    let rebuilt = tokio::time::timeout(REBUILT_WITHIN, rebuilt).await;
                    let current = rebuilt.ok().and_then(Result::ok);
                    return Ok((current.unwrap_or(snapshot), None));
                }
                let refresh = snapshot
                    .claim_refresh()
                    .then(|| self.refresh_later(wanted, &snapshot, build));
                return Ok((snapshot, refresh));
            }
            if snapshot.is_current(revision) {
                return Ok((snapshot, None));
            }
            // A due outage listing must be rebuilt before serving it. Leave its
            // deadline expired so concurrent readers join the build and failures retry.
        }
        let built = self.start_build(wanted, build).await;
        built
            .map(|snapshot| (snapshot, None))
            .map_err(ApplicationError::Shared)
    }

    /// Serve the stale listing now. The rebuild replaces it for later
    /// requests, and a failed or partial one leaves it alone.
    fn refresh_later(
        self: &Arc<Self>,
        wanted: &Wanted,
        stale: &Arc<Snapshot>,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> PendingRefresh {
        let (snapshots, wanted) = (Arc::clone(self), wanted.clone());
        let stale = Arc::clone(stale);
        PendingRefresh(Some(Box::new(move || {
            let build = async move {
                let result = build.await;
                stale.postpone_refresh();
                result
            };
            drop(snapshots.start_build(&wanted, build));
        })))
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

    /// Join the running build of `wanted`, or start one.
    fn start_build(
        self: &Arc<Self>,
        wanted: &Wanted,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> SharedWork<BuildOutcome> {
        let (snapshots, wanted) = (Arc::clone(self), wanted.clone());
        self.builds.join(wanted.build_key(), async move {
            let built = build.await;
            built
                .and_then(|built| snapshots.keep(wanted, built))
                .map_err(Arc::new)
        })
    }

    /// Store a finished build, and cache it if its sources answered.
    fn keep(
        self: &Arc<Self>,
        wanted: Wanted,
        SnapshotResponse { response, report }: SnapshotResponse,
    ) -> Result<Arc<Snapshot>, ApplicationError> {
        let freshness = wanted.freshness;
        let (listing, viewed) = match response {
            SnapshotBody::Shared(viewed) => (viewed.shared.listing.clone(), Some(viewed)),
            SnapshotBody::Stored(listing) => (listing, None),
            SnapshotBody::Json(value) => (self.store.store_json(value)?, None),
        };
        let cacheable = if freshness.bounded {
            report.can_cache_window()
        } else {
            report.can_cache_listing()
        };
        let revision = wanted.user_data_revision;
        let known = |follows: &Follows| follows.announced || report.is_only_indexed();
        let snapshot = Snapshot {
            keys: wanted.keys,
            matched: wanted.matched,
            viewed,
            follows: wanted.follows.filter(known),
            ..Snapshot::new(listing, report, revision, freshness.fresh_for)
        };
        let snapshot = Arc::new(snapshot);
        if cacheable && self.caching_enabled() {
            let (kept, yields) = (Arc::clone(&snapshot), wanted.prepares);
            self.admit(wanted.key, kept, freshness.max_age, yields);
        }
        Ok(snapshot)
    }

    pub(super) fn revisions(&self, viewer: &str) -> ViewerRevisions {
        self.viewer(viewer, |revisions| revisions.clone())
    }

    /// Take in what the indexer heard of the viewer's `accounts`.
    pub(super) fn observe<'a>(
        &self,
        viewer: &str,
        accounts: impl Iterator<Item = &'a Followed> + Clone,
    ) -> ViewerRevisions {
        let heard = [Topic::Access, Topic::UserData, Topic::Ratings].map(|topic| {
            let revisions = accounts.clone().map(|account| account.revision(topic));
            revisions.max().unwrap_or_default()
        });
        let access_changed = self.viewer(viewer, |revisions| {
            let [access, user_data, ratings] = [0, 1, 2].map(|topic| {
                let new = heard[topic] > revisions.heard[topic];
                revisions.heard[topic] = revisions.heard[topic].max(heard[topic]);
                new
            });
            revisions.user_data += u64::from(user_data);
            revisions.ratings += u64::from(ratings);
            access
        });
        if access_changed {
            self.invalidate_viewer(viewer);
        }
        self.revisions(viewer)
    }

    fn viewer<T>(&self, viewer: &str, update: impl FnOnce(&mut ViewerRevisions) -> T) -> T {
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        update(revisions.entry(viewer.to_owned()).or_default())
    }

    /// Note the servers a request of the viewer can use, and return the
    /// viewer's outage revision. A server that came back may merge items under
    /// new IDs, so listings built without it must not outlive its return.
    pub(super) fn observe_servers(&self, viewer: &str, usable: HashSet<ServerId>) -> u64 {
        self.viewer(viewer, |revisions| {
            if !usable.is_subset(&revisions.usable) {
                revisions.outage += 1;
            }
            revisions.usable = usable;
            revisions.outage
        })
    }

    /// A build that used `servers` ended. If one of them has become
    /// unavailable since, listings built without it may already be cached and
    /// predate the IDs this build merged.
    pub(super) fn build_ended(&self, viewer: &str, servers: &[ServerId]) {
        self.viewer(viewer, |revisions| {
            if servers.iter().any(|id| !revisions.usable.contains(id)) {
                revisions.outage += 1;
            }
        });
    }

    /// The viewer's inventory or access changed. A revision also fences off
    /// builds that were in flight during the write.
    pub(crate) fn invalidate_viewer(&self, viewer: &str) {
        self.viewer(viewer, |revisions| {
            revisions.inventory += 1;
            revisions.user_data += 1;
            revisions.ratings += 1;
        });
    }

    /// Copies were matched that listings from before can show side by side.
    pub(super) fn rematched(&self, viewer: &str) {
        self.viewer(viewer, |revisions| revisions.matched += 1);
    }

    /// Only the viewer's watched, favorite or progress state changed. Listings
    /// keep their inventory and refresh the user data of the page they serve.
    pub(crate) fn user_data_changed(&self, viewer: &str) {
        self.viewer(viewer, |revisions| {
            revisions.user_data += 1;
            revisions.ratings += 1;
        });
    }

    /// Like [`Self::user_data_changed`], but no favorite or rating changed.
    pub(crate) fn playback_changed(&self, viewer: &str) {
        self.viewer(viewer, |revisions| revisions.user_data += 1);
    }

    /// Registry changes affect every viewer. Registering revisions at read time
    /// also fences builders that started before this mutation, not just entries
    /// already present in the cache.
    pub(crate) fn invalidate_all(&self) {
        let mut revisions = self.revisions.lock().expect("snapshot revisions poisoned");
        for revision in revisions.values_mut() {
            revision.inventory += 1;
            revision.user_data += 1;
            revision.ratings += 1;
        }
        drop(revisions);
        self.metadata.invalidate_all();
        self.clear();
    }

    fn clear(&self) {
        self.shared.clear();
        let dropped = std::mem::take(&mut *self.cache());
        release(dropped.entries.into_values().map(|entry| entry.snapshot));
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

#[cfg(test)]
impl CatalogSnapshots {
    pub(crate) fn expire(&self) {
        self.metadata.invalidate_all();
        self.feed_sources.invalidate_all();
        self.clear();
    }

    /// Make every cached snapshot due for a rebuild.
    pub(crate) fn age(&self) {
        let now = Instant::now();
        for entry in self.cache().entries.values() {
            *entry.snapshot.refresh_at() = now;
        }
    }

    /// The number of rows of each cached listing.
    pub(crate) fn cached_rows(&self) -> Vec<usize> {
        let snapshots = self.cached_snapshots().into_iter();
        snapshots.map(|snapshot| snapshot.listing.len()).collect()
    }

    /// How many snapshots show each shared listing.
    pub(crate) fn viewers_by_listing(&self) -> Vec<usize> {
        let mut viewers = HashMap::<_, usize>::new();
        for snapshot in self.cached_snapshots() {
            if let Some(viewed) = &snapshot.viewed {
                *viewers.entry(Arc::as_ptr(&viewed.shared)).or_default() += 1;
            }
        }
        viewers.into_values().collect()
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
                .running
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
    /// Others with the same access get the same.
    Shared(Viewed),
}

impl SnapshotBody {
    /// The whole response. Shared listings are only built to be kept.
    pub(super) fn into_json(self) -> serde_json::Value {
        let listing = match self {
            Self::Json(value) => return value,
            Self::Stored(listing) => listing,
            Self::Shared(viewed) => viewed.shared.listing.clone(),
        };
        listing.page(Pagination::unbounded())
    }
}

impl From<serde_json::Value> for SnapshotBody {
    fn from(value: serde_json::Value) -> Self {
        Self::Json(value)
    }
}

pub(crate) struct SnapshotResponse {
    pub(crate) response: SnapshotBody,
    pub(crate) report: CatalogReport,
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
mod tests {
    use super::*;

    #[test]
    fn work_can_be_asked_for_while_the_runtime_shuts_down() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let handle = runtime.handle().clone();
        drop(runtime);
        let _runtime = handle.enter();
        let work = InFlight::new(|error| error.is_cancelled());
        let cancelled = work.join("key".into(), async { false });
        assert_eq!(cancelled.now_or_never(), Some(true));
    }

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
