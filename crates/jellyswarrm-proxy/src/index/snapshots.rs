//! Cache and materialize catalog snapshots with query-aware pagination and refresh policy.
//!
//! A snapshot is the processed listing of one query, built from what the
//! indexer knows of every backend ([`crate::indexer`]) or from the backends
//! themselves. A client that gives up does not cancel the build, and concurrent
//! requests share one. A snapshot stays fresh until the indexer hears of a
//! change ([`Follows`]), or for [`CatalogCacheSettings::fresh_for`] if it would
//! not. Then the next request starts a rebuild. The client waits a moment for one
//! from the library index ([`REBUILT_WITHIN`]), and is served the old snapshot
//! otherwise, up to [`CatalogCacheSettings::max_age`]. A rebuild that fails or
//! comes back partial keeps the old one, and the next attempt waits another
//! freshness period.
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
//! Home rows that the servers answer are cached briefly per window, and so are
//! library roots.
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
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use futures_util::future::{BoxFuture, FutureExt, Shared};
use hyper::body::Bytes;
use jellyswarrm_catalog::{
    CatalogQuery, ItemStore, Pagination, ScopeKeys, SearchRequest, StoredListing,
};
use jellyswarrm_media::{NamedKind, ServerId};
use sha2::{Digest, Sha256};

use crate::{
    config::CatalogCacheSettings,
    error::ApplicationError,
    index::{
        inventory::Basis,
        report::CatalogReport,
        shared::{SharedListings, View, Viewed},
    },
    indexer::{Followed, Indexer, Topic},
    protocol::url::{matches_case_insensitive, query_list},
    services::Services,
};

/// A source document's cache key, and the playback revisions it reflects.
pub(crate) type DocumentIdentity = ([u8; 32], (u64, u64));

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
    metadata: moka::sync::Cache<[u8; 32], SourceDocument>,
    pub(crate) settings: CatalogCacheSettings,
    /// Shared with the indexer, so that items are not kept twice.
    pub(crate) store: Arc<ItemStore>,
    cache: Mutex<ListingCache>,
    builds: InFlight<BuildOutcome>,
    /// What viewers did with the items of a page, on its way to the snapshot.
    pub(super) lookups: InFlight<()>,
    /// What snapshots of several viewers show.
    pub(super) shared: SharedListings,
    revisions: Mutex<HashMap<String, ViewerRevisions>>,
    /// See [`Self::matched`].
    matched: Mutex<HashMap<String, Basis>>,
}

/// How long after a viewer's last request to keep what they did at hand, and
/// listings that a change made outdated.
const READY_FOR: Duration = Duration::from_secs(10 * 60);
/// Serve the listing from before a change if the library index does not have the
/// new one within this time. The rebuild goes on for the next request.
const REBUILT_WITHIN: Duration = Duration::from_secs(1);
/// The same for listings that need the servers, and show something wrong or
/// lack a server until then.
pub(super) const FEED_WAIT: Duration = Duration::from_secs(5);
/// Playback writes and backend events invalidate feeds immediately. Poll
/// only as a fallback for changes we did not observe.
const FEED_FRESH_FOR: Duration = Duration::from_secs(30);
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
    pub(super) user_data: u64,
    /// The part of `user_data` that concerns favorites and ratings.
    pub(super) ratings: u64,
}

pub(crate) struct Snapshot {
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
    /// See [`SnapshotResponse::matches`].
    matches: Option<u64>,
    /// When a hit should start a rebuild. Pushed back by each attempt, so a
    /// failing rebuild is retried once per freshness period, not per request.
    refresh_at: Mutex<Instant>,
    /// What makes the listing out of date before it is too old.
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
    /// How often titles were matched. An earlier listing can show their copies
    /// side by side, so it is built again before serving.
    pub(super) matches: u64,
    /// The key leaves out the user-data revision, but this page cannot be
    /// refreshed item by item: a snapshot older than the viewer's latest
    /// user-data change is rebuilt before serving.
    pub(super) current_user_data: bool,
    /// The build itself applies the page window.
    pub(super) windowed: bool,
    pub(super) freshness: Freshness,
    /// What makes the listing out of date.
    pub(super) follows: Option<Follows>,
    /// It is only built from the library index. If that lacks something, there
    /// is no listing, so requests that can ask the backends do not join.
    pub(super) only_indexed: bool,
    /// Never one from before a change, however long the rebuild takes.
    pub(super) current: bool,
}

/// The accounts a listing is built from, and what about them it depends on.
#[derive(Clone)]
pub(super) struct Follows {
    accounts: Arc<[Followed]>,
    topic: Topic,
    /// The last change before the build started.
    seen: u64,
}

impl Follows {
    pub(super) fn new(accounts: Arc<[Followed]>, topic: Topic) -> Self {
        let mut follows = Self {
            accounts,
            topic,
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
        let indexed = if self.only_indexed { "indexed|" } else { "" };
        let (user_data, matches) = (self.user_data_revision, self.matches);
        format!("{indexed}{}@{user_data}@{matches}", self.key)
    }
}

pub(super) type SharedWork<T> = Shared<BoxFuture<'static, T>>;

/// Work and when it started.
type Running<T> = (SharedWork<T>, Instant);

/// Work that everyone who asks for its key while it runs shares. It runs to
/// completion even if they all go away.
pub(super) struct InFlight<T> {
    running: Arc<Mutex<HashMap<String, Running<T>>>>,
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

    /// Join the work running for `key`, or start `work`. Also returns when it
    /// started, so that readers who only wait for so long do not each wait anew.
    pub(super) fn join(
        &self,
        key: String,
        work: impl std::future::Future<Output = T> + Send + 'static,
    ) -> Running<T> {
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
        let work = (work.boxed().shared(), Instant::now());
        running.insert(key, work.clone());
        work
    }
}

/// Unregisters work when its task ends, even by panicking, so a failure is
/// never handed to later requests.
struct Slot<T> {
    running: Arc<Mutex<HashMap<String, Running<T>>>>,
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

impl Snapshot {
    pub(super) fn is_shared(&self) -> bool {
        self.viewed.is_some()
    }

    /// See [`Viewed::view`].
    pub(super) async fn view(
        &self,
        state: &Services,
        revision: u64,
        waits: bool,
        positions: Option<&[usize]>,
    ) -> View {
        let view = match &self.viewed {
            Some(viewed) => viewed.view(state, revision, waits, positions).await,
            None => None,
        };
        view.unwrap_or_else(|| self.built())
    }

    /// The listing as it was built.
    pub(super) fn built(&self) -> View {
        View {
            listing: self.listing.clone(),
            reflects: self.viewed.is_none().then_some(self.user_data_revision),
        }
    }

    /// Whether it shows what the viewer did until `user_data_revision`.
    pub(super) fn reflects(&self, user_data_revision: u64) -> bool {
        self.viewed.is_some() || self.user_data_revision >= user_data_revision
    }

    /// Whether its index covers `search`.
    pub(super) fn answers(&self, search: &SearchRequest, by_id: bool) -> bool {
        let (Some(index), Some(keys)) = (self.listing.index(), &self.keys) else {
            return false;
        };
        if by_id {
            search.accepts_ids(&index, keys)
        } else {
            search.accepts(&index, keys)
        }
    }

    /// Whether it merges the copies that were found until `matches`.
    pub(super) fn is_matched(&self, matches: u64) -> bool {
        self.matches.is_none_or(|shown| shown >= matches)
    }

    /// Rows without `UserData` have one that only the backend knows.
    pub(super) fn may_lack_user_data(&self) -> bool {
        self.report.is_indexed()
    }

    /// A rebuild could bring something new.
    fn is_due(&self) -> bool {
        self.has_changed() || (*self.refresh_at() <= Instant::now() && !self.hears_changes())
    }

    /// Nothing can change the listing without being announced. A backend
    /// announces its libraries and items, but not all that its own answer to a
    /// query can depend on.
    fn hears_changes(&self) -> bool {
        let announced = |follows: &Follows| {
            self.report.is_only_indexed() || matches!(follows.topic, Topic::Libraries)
        };
        let follows = self.follows.as_ref().filter(|follows| announced(follows));
        follows.is_some_and(Follows::hears_changes)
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
                (self.matches, self.user_data_revision) < (other.matches, other.user_data_revision)
            }
        }
    }

    fn refresh_at(&self) -> MutexGuard<'_, Instant> {
        self.refresh_at.lock().expect("snapshot refresh poisoned")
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
    /// Listings that are larger than the whole budget.
    oversized: HashSet<String>,
}

struct CachedListing {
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
        Some(removed.snapshot)
    }

    fn least_recently_used(&self, except: &str) -> Option<String> {
        self.entries
            .iter()
            .filter(|(key, _)| key.as_str() != except)
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone())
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
            metadata: moka::sync::Cache::builder()
                .max_capacity((settings.max_bytes / 32).min(16 * 1024 * 1024))
                .weigher(|_, value: &SourceDocument| {
                    u32::try_from(value.json.len() + 128).unwrap_or(u32::MAX)
                })
                .time_to_live(settings.fresh_for.min(Duration::from_secs(300)))
                .build(),
            store: Arc::default(),
            cache: Mutex::default(),
            builds: InFlight::new(|error| Err(Arc::new(ApplicationError::Internal(error.into())))),
            lookups: InFlight::new(|_| ()),
            shared: SharedListings::default(),
            revisions: Mutex::default(),
            matched: Mutex::default(),
        }
    }

    /// What each viewer's titles were last matched from.
    pub(super) fn matched(&self) -> MutexGuard<'_, HashMap<String, Basis>> {
        self.matched.lock().expect("matched titles poisoned")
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
        if request.method() != reqwest::Method::GET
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

    /// Whether the listing would have to be built for each request.
    pub(super) fn is_oversized(&self, key: &str) -> bool {
        self.cache().oversized.contains(key)
    }

    /// Bytes the cached listings may take.
    pub(super) fn budget(&self) -> usize {
        usize::try_from(self.settings.max_bytes).unwrap_or(usize::MAX)
    }

    /// Fresh cached listings whose index can answer `search`, newest first.
    /// With `user_data`, only listings that show the viewer's state at that
    /// user-data revision.
    pub(super) fn indexed(
        &self,
        search: &SearchRequest,
        matches: u64,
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
                    let shows = |revision| s.viewed.is_some() || s.user_data_revision == revision;
                    (s.answers(search, by_id)
                        && user_data.is_none_or(shows)
                        && entry.inserted.elapsed() < entry.max_age
                        && s.is_matched(matches)
                        && !s.has_changed()
                        && ((search.is_home && entry.inserted.elapsed() < FEED_MAX_AGE)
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
        cache.listing_bytes + self.store.stats().cached_bytes
    }

    /// Cache a complete listing, evicting the least recently used ones until
    /// the budget fits. Victims are released outside the cache lock.
    fn admit(&self, key: String, snapshot: Arc<Snapshot>, max_age: Duration) {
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
            let mut cache = self.cache();
            let replaced = cache.remove(&key);
            cache.oversized.insert(key);
            drop(cache);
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
                let Some(victim) = cache.least_recently_used(&key) else {
                    break;
                };
                cache.remove(&victim)
            };
            release(victim);
        }
    }

    /// Drop what is too old, and what nobody asked for since it changed. What
    /// viewers did who left is worked out again when they come back.
    pub(super) fn purge_expired(&self) {
        let mut cache = self.cache();
        let mut expired = Vec::new();
        for (key, entry) in &cache.entries {
            let unused = entry.last_used.elapsed() >= READY_FOR;
            if entry.inserted.elapsed() >= entry.max_age || (unused && entry.snapshot.has_changed())
            {
                expired.push(key.clone());
            } else if let Some(viewed) = entry.snapshot.viewed.as_ref().filter(|_| unused) {
                viewed.forget_view();
            }
        }
        let expired: Vec<_> = expired.iter().filter_map(|key| cache.remove(key)).collect();
        drop(cache);
        release(expired);
    }

    /// Serve the cached listing, or build it. One that is outdated is built again,
    /// and served itself if the new one does not come in time. The build then goes
    /// on, so that a later request gets it. A partial one leaves it alone.
    pub(super) async fn get_or_build(
        self: &Arc<Self>,
        wanted: &Wanted,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> Result<Arc<Snapshot>, ApplicationError> {
        let Some(known) = self.cached(&wanted.key) else {
            return self.finish_build(wanted, build).await;
        };
        let right = known.is_matched(wanted.matches)
            && (!wanted.current_user_data || known.reflects(wanted.user_data_revision));
        if right && !known.is_due() {
            return Ok(known);
        }
        // Nobody can tell what the viewer may see until they are heard of.
        if wanted.only_indexed && (wanted.current || !known.hears_changes()) {
            return self.finish_build(wanted, build).await;
        }
        let needed = !right || known.report.failure_count() > 0;
        if !needed && !wanted.only_indexed && !known.claim_refresh() {
            return Ok(known);
        }
        let patience = if needed {
            FEED_WAIT
        } else if known.report.is_only_indexed() {
            REBUILT_WITHIN
        } else {
            Duration::ZERO
        };
        let (rebuilt, since) = self.start_build(wanted, build);
        match tokio::time::timeout_at((since + patience).into(), rebuilt).await {
            Ok(Ok(current)) => Ok(current),
            Ok(Err(error)) if needed || wanted.only_indexed => Err(ApplicationError::Shared(error)),
            _ => Ok(known),
        }
    }

    async fn finish_build(
        self: &Arc<Self>,
        wanted: &Wanted,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> Result<Arc<Snapshot>, ApplicationError> {
        let built = self.start_build(wanted, build).0.await;
        built.map_err(ApplicationError::Shared)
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
    ) -> Running<BuildOutcome> {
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
        SnapshotResponse {
            response,
            report,
            matches,
        }: SnapshotResponse,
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
        let snapshot = Arc::new(Snapshot {
            listing,
            keys: wanted.keys,
            viewed,
            report,
            user_data_revision: wanted.user_data_revision,
            matches,
            refresh_at: Mutex::new(Instant::now() + freshness.fresh_for),
            follows: wanted.follows,
            claimed: AtomicU64::default(),
            fresh_for: freshness.fresh_for,
            user_data: Mutex::default(),
        });
        if cacheable {
            self.admit(wanted.key, Arc::clone(&snapshot), freshness.max_age);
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

#[cfg(test)]
impl CatalogSnapshots {
    pub(crate) fn expire(&self) {
        self.metadata.invalidate_all();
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
            for (build, _) in running {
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
    /// How often titles had been matched when copies were merged. `None` if the
    /// listing merges none.
    pub(crate) matches: Option<u64>,
}

/// Stands in for the caller's token while a shared listing is built. Builds
/// write the token into delivery URLs; serving swaps in each caller's own.
/// Alphanumeric, so URL encoding leaves it unchanged.
pub(crate) const SHARED_TOKEN: &str = "jellyswarrmsharedlistingtoken7c1e04b9";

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
        assert_eq!(cancelled.0.now_or_never(), Some(true));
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
