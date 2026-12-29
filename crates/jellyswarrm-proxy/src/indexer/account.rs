//! One backend account: who uses it, what it may see and what it has watched.
//!
//! The watched state is the only part of a library that differs between
//! accounts with the same access. It is loaded on the first read that needs it,
//! then kept current by the changes its own connection announces.
use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, PoisonError, RwLock,
    },
    time::{Duration, Instant},
};

use http::StatusCode;
use jellyswarrm_index::{access::View, WatchedItems};
use jellyswarrm_media::{PersonalData, UserData};
use tokio::sync::watch;

use super::{
    lock, next_revision,
    scan::{Pages, Scan},
    socket::Event,
    ItemId,
};
use crate::{
    auth::service::AuthorizationSession, error::ApplicationError,
    media::storage::ReconciliationGeneration, servers::Server, services::Services,
};

/// How long after its last use an account counts as active. Its watched state
/// is followed until then.
pub(super) const ACTIVE_FOR: Duration = Duration::from_secs(3600);
/// How long after a failure to ask for the watched state again.
const RETRY_AFTER: Duration = Duration::from_secs(10);
/// Episodes that were started but neither finished nor left to resume.
/// Jellyfin has no filter for them, but lists them first by date.
const STARTED_EPISODES: &[(&str, &str)] = &[
    ("Recursive", "true"),
    ("IncludeItemTypes", "Episode"),
    ("Filters", "IsUnplayed"),
    ("SortBy", "DatePlayed"),
    ("SortOrder", "Descending"),
    ("Limit", "100"),
];
/// Keep request URLs short. After a few distinct windows, use the same
/// filtered history as a personal sort, bounding calls for deep scrolling.
const IDS_PER_BATCH: usize = 100;
const MAX_BATCHES: usize = 3;
/// Jellyfin announces a change of the watched state within half a second.
const ANNOUNCED_WITHIN: Duration = Duration::from_secs(3);

/// What an account did with the items of its backend.
#[derive(Clone)]
pub(crate) struct Watched {
    /// Another one means that something changed.
    pub(crate) version: u64,
    /// Without `Key` and `ItemId`, which are the item's. Items that the account
    /// never touched are left out.
    pub(crate) items: WatchedItems,
    /// Absent once a history query covers the whole account.
    pages: Option<PagesRead>,
}

#[derive(Clone, Default)]
struct PagesRead {
    /// Includes items with no personal state, so overlaps are free.
    known: HashSet<ItemId>,
    batches: usize,
}

impl PagesRead {
    /// None selects filtered history. An empty batch is a cache hit.
    fn missing(pages: Option<&Self>, ids: &[ItemId]) -> Option<Vec<ItemId>> {
        let remaining = MAX_BATCHES - pages.map_or(0, |p| p.batches);
        let mut missing = Vec::new();
        for &id in ids {
            if pages.is_some_and(|p| p.known.contains(&id)) {
                continue;
            }
            if missing.len() == remaining * IDS_PER_BATCH {
                return None;
            }
            missing.push(id);
        }
        Some(missing)
    }
}

impl Watched {
    pub(crate) fn complete(&self) -> bool {
        self.pages.is_none()
    }

    /// The aggregate depends on both episode changes and library membership.
    fn invalidate_counts(&mut self) {
        if let Some(pages) = &mut self.pages {
            self.items.retain(|id, data| {
                if data.unplayed_item_count.is_none() {
                    return true;
                }
                pages.known.remove(id);
                false
            });
        }
    }

    #[cfg(test)]
    pub(super) fn iter(&self) -> impl Iterator<Item = (&ItemId, &Arc<PersonalData>)> {
        self.items.iter()
    }
}

fn state_only(state: UserData) -> Arc<PersonalData> {
    Arc::new(state.into())
}

/// What of an account can change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Topic {
    /// The items in its libraries.
    Items,
    /// The people, genres and so on that these mention.
    Directories,
    /// The list of its libraries.
    Libraries,
    /// What it may see at all. Older listings can show too much.
    Access,
    /// Its watched state, favorites and ratings.
    UserData,
    /// Only favorites and ratings, which people and artists have, too.
    Ratings,
}

impl Topic {
    pub(crate) const ALL: [Self; 6] = [
        Self::Items,
        Self::Directories,
        Self::Libraries,
        Self::Access,
        Self::UserData,
        Self::Ratings,
    ];
}

pub(super) struct Account {
    /// The backend's ID of the account.
    pub(super) id: String,
    session: RwLock<AuthorizationSession>,
    used: Mutex<Option<Instant>>,
    /// What it may see. `None` if that is not known.
    view: RwLock<Option<Arc<View>>>,
    /// The last view that was known.
    known_view: Mutex<Option<Arc<View>>>,
    /// When its access was last found to be another one. What the backend told
    /// it before that may be hidden now.
    access_since: Mutex<Option<ReconciliationGeneration>>,
    /// `view` is up to date, also if there is none.
    planned: AtomicBool,
    /// All of its libraries were read once, and clients can see them.
    admitted: AtomicBool,
    /// By [`Topic`].
    revisions: [AtomicU64; Topic::ALL.len()],
    /// The number of its latest change to the library, see [`super::sync`].
    write: AtomicU64,
    connected: watch::Sender<bool>,
    /// Why the last attempt to connect failed, or the last connection ended.
    connection_failure: Mutex<Option<String>>,
    /// Tokens of sessions that the backend refused, with those before this one:
    /// another login may still be good, but these never are again.
    refused: Mutex<HashSet<String>>,
    watched: Mutex<WatchedState>,
    /// Held while the watched state is loaded.
    loading: tokio::sync::Mutex<()>,
    expecting: watch::Sender<Expecting>,
}

/// What clients changed of the watched state, until Jellyfin announces it.
#[derive(Default)]
struct Expecting {
    changes: Vec<Expected>,
    /// The number of the last change.
    last: u64,
}

struct Expected {
    number: u64,
    /// The item, if its own state is announced.
    item: Option<ItemId>,
    until: Instant,
}

#[derive(Default)]
struct WatchedState {
    loaded: Option<Loaded>,
    /// What was announced during a load, which may have read the state from
    /// before that.
    news: Vec<UserData>,
    /// Something may have been missed during a load.
    missed: bool,
    /// When the last load failed.
    failed: Option<Instant>,
}

struct Loaded {
    watched: Arc<Watched>,
    at: Instant,
    /// A change may have been missed.
    stale: bool,
}

impl Loaded {
    fn fresh(&self, connected: bool, fresh_for: Duration) -> bool {
        !self.stale && (connected || self.at.elapsed() < fresh_for)
    }

    /// Returns whether favorites or ratings are among the changes.
    fn apply(&mut self, changes: &[UserData]) -> bool {
        let mut rated = false;
        if changes.is_empty() {
            return self.stale;
        }
        let watched = Arc::make_mut(&mut self.watched);
        watched.version = next_revision();
        watched.invalidate_counts();
        let items = &mut watched.items;
        for change in changes {
            let Some(id) = change.item_id.as_deref().map(ItemId::new) else {
                self.stale = true;
                continue;
            };
            if watched
                .pages
                .as_ref()
                .is_some_and(|p| !p.known.contains(&id))
            {
                rated = true;
                continue;
            }
            let before = if is_blank(change) {
                items.remove(&id)
            } else {
                items.insert(id, state_only(change.clone()))
            };
            rated |=
                ratings(before.as_deref()) != (change.is_favorite, change.likes, change.rating);
        }
        // There is no telling what else changed.
        rated || self.stale
    }
}

impl Account {
    pub(super) fn new(session: AuthorizationSession) -> Self {
        Self {
            id: session.original_user_id.clone(),
            session: RwLock::new(session),
            used: Mutex::default(),
            view: RwLock::default(),
            known_view: Mutex::default(),
            access_since: Mutex::default(),
            planned: AtomicBool::default(),
            admitted: AtomicBool::default(),
            revisions: Default::default(),
            write: AtomicU64::default(),
            connected: watch::channel(false).0,
            connection_failure: Mutex::default(),
            refused: Mutex::default(),
            watched: Mutex::default(),
            loading: tokio::sync::Mutex::default(),
            expecting: watch::Sender::default(),
        }
    }

    pub(super) fn session(&self) -> AuthorizationSession {
        let session = self.session.read();
        session.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Use `session` from now on.
    pub(super) fn sign_in(&self, session: AuthorizationSession) {
        *self.session.write().unwrap_or_else(PoisonError::into_inner) = session;
        lock(&self.watched).failed = None;
    }

    pub(super) fn is_rejected(&self) -> bool {
        self.refuses(&self.session())
    }

    /// Whether the backend refused `session` before.
    pub(super) fn refuses(&self, session: &AuthorizationSession) -> bool {
        lock(&self.refused).contains(&session.jellyfin_token)
    }

    /// How many sessions the backend refused.
    pub(super) fn refusals(&self) -> usize {
        lock(&self.refused).len()
    }

    /// Note a request that failed as `session`, which can mean that this ended.
    pub(super) fn note_failure(&self, session: AuthorizationSession, error: &ApplicationError) {
        if matches!(
            error,
            ApplicationError::UpstreamStatus(StatusCode::UNAUTHORIZED)
        ) {
            lock(&self.refused).insert(session.jellyfin_token);
        }
    }

    /// Note a use by a client. Returns whether the account was idle.
    pub(super) fn touch(&self) -> bool {
        let mut used = lock(&self.used);
        let idle = used.is_none_or(|at| at.elapsed() >= ACTIVE_FOR);
        *used = Some(Instant::now());
        idle
    }

    #[cfg(test)]
    pub(super) fn go_idle(&self) {
        if let Some(at) = &mut *lock(&self.used) {
            *at -= ACTIVE_FOR;
        }
    }

    pub(super) fn last_used(&self) -> Option<Instant> {
        *lock(&self.used)
    }

    pub(super) fn is_active(&self) -> bool {
        self.last_used()
            .is_some_and(|used| used.elapsed() < ACTIVE_FOR)
    }

    pub(super) fn view(&self) -> Option<Arc<View>> {
        let view = self.view.read().unwrap_or_else(PoisonError::into_inner);
        view.clone()
    }

    pub(super) fn access_since(&self) -> Option<ReconciliationGeneration> {
        *lock(&self.access_since)
    }

    /// Take what a new plan found out at `as_of`. Listings follow if it is
    /// something else.
    pub(super) fn set_view(&self, view: Option<Arc<View>>, as_of: ReconciliationGeneration) {
        if let Some(view) = &view {
            let known = lock(&self.known_view).replace(Arc::clone(view));
            if known.is_some_and(|known| !known.has_same_access(view)) {
                *lock(&self.access_since) = Some(as_of);
                self.mark_stale();
                self.changed(Topic::Access);
            }
        }
        self.replace_view(view);
    }

    /// It may still see everything it did.
    pub(super) fn confirm_view(&self) {
        self.planned.store(true, Ordering::Release);
    }

    /// Nobody can tell what it may see.
    pub(super) fn forget_view(&self) {
        self.replace_view(None);
    }

    fn replace_view(&self, view: Option<Arc<View>>) {
        let mut current = self.view.write().unwrap_or_else(PoisonError::into_inner);
        let changed = *current != view;
        *current = view;
        drop(current);
        self.planned.store(true, Ordering::Release);
        if changed {
            for topic in [Topic::Libraries, Topic::Items, Topic::Directories] {
                self.changed(topic);
            }
        }
    }

    pub(super) fn is_planned(&self) -> bool {
        self.planned.load(Ordering::Acquire)
    }

    pub(super) fn is_admitted(&self) -> bool {
        self.admitted.load(Ordering::Acquire)
    }

    /// Clients see its server from now on.
    pub(super) fn admit(&self) {
        self.admitted.store(true, Ordering::Release);
    }

    /// Do not use the view until the next plan confirmed it.
    pub(super) fn await_plan(&self) {
        self.planned.store(false, Ordering::Release);
    }

    pub(super) fn is_connected(&self) -> bool {
        *self.connected.borrow()
    }

    /// Wait for the first connection, but not long: the backend may be behind
    /// a proxy that does not pass WebSockets on. Returns whether there is one.
    pub(super) async fn await_connection(&self) -> bool {
        let mut connected = self.connected.subscribe();
        let connected = connected.wait_for(|connected| *connected);
        let connected = tokio::time::timeout(ANNOUNCED_WITHIN, connected).await;
        matches!(connected, Ok(Ok(_)))
    }

    pub(super) fn connection_failure(&self) -> Option<String> {
        lock(&self.connection_failure).clone()
    }

    pub(super) fn wrote(&self, write: u64) {
        self.write.store(write, Ordering::Release);
    }

    pub(super) fn last_write(&self) -> u64 {
        self.write.load(Ordering::Acquire)
    }

    pub(super) fn changed(&self, topic: Topic) {
        if topic == Topic::Items {
            if let Some(loaded) = &mut lock(&self.watched).loaded {
                if !loaded.watched.complete() {
                    let watched = Arc::make_mut(&mut loaded.watched);
                    watched.invalidate_counts();
                    watched.version = next_revision();
                }
            }
        }
        self.revisions[topic as usize].store(next_revision(), Ordering::Release);
    }

    pub(super) fn revision(&self, topic: Topic) -> u64 {
        self.revisions[topic as usize].load(Ordering::Acquire)
    }

    /// Take in what the account's connection reports. Returns whether its
    /// access or watched state changed.
    pub(super) fn hear(&self, event: &Event) -> bool {
        match event {
            // What happened before the connection was not announced.
            Event::Connected | Event::Disconnected => {
                self.mark_stale();
                *lock(&self.connection_failure) = None;
                self.connected
                    .send_replace(matches!(event, Event::Connected));
                false
            }
            Event::UserData(changes) => {
                self.apply(changes);
                let names = |item| {
                    let mut ids = changes.iter().map(|change| change.item_id.as_deref());
                    changes.is_empty() || ids.any(|id| ItemId::of(id) == item)
                };
                self.expecting.send_modify(|expecting| {
                    let changes = &mut expecting.changes;
                    changes.retain(|change| change.item.is_some_and(|item| !names(item)));
                });
                true
            }
            // It may see less than before, also if nobody can tell for now.
            Event::Permissions => {
                self.await_plan();
                self.mark_stale();
                self.changed(Topic::Access);
                true
            }
            Event::Failed(reason) => {
                *lock(&self.connection_failure) = Some(reason.clone());
                false
            }
            Event::Library(_) => false,
        }
    }

    fn apply(&self, changes: &[UserData]) {
        if changes.is_empty() {
            self.mark_stale();
        }
        let mut watched = lock(&self.watched);
        // No load starts or ends while this holds `watched`.
        if self.loading.try_lock().is_err() {
            watched.news.extend_from_slice(changes);
        }
        // Unless the state is known, there is no telling what changed.
        let loaded = watched.loaded.as_mut();
        let rated = loaded.is_none_or(|loaded| loaded.apply(changes));
        drop(watched);
        self.changed(Topic::UserData);
        if rated {
            self.changed(Topic::Ratings);
        }
    }

    /// A client reported how far it has played. Jellyfin only announces that
    /// once playback ends, but an item it already lists to resume moves along.
    pub(super) fn progressed(&self, item: ItemId, ticks: i64) {
        let mut watched = lock(&self.watched);
        let Some(loaded) = &mut watched.loaded else {
            return;
        };
        let position = |data: &Arc<PersonalData>| data.playback_position_ticks;
        let before = loaded.watched.items.get(&item).map_or(0, position);
        if before <= 0 || before == ticks {
            return;
        }
        let current = Arc::make_mut(&mut loaded.watched);
        current.version = next_revision();
        let data = current.items.get_mut(&item).map(Arc::make_mut);
        let data = data.expect("the item has a position");
        data.playback_position_ticks = ticks;
        if let Some(percentage) = &mut data.played_percentage {
            *percentage = (*percentage * ticks as f64 / before as f64).min(100.0);
        }
        drop(watched);
        self.changed(Topic::UserData);
    }

    pub(super) fn mark_stale(&self) {
        let mut watched = lock(&self.watched);
        watched.missed = true;
        if let Some(loaded) = &mut watched.loaded {
            loaded.stale = true;
        }
    }

    /// Free the watched state. Whoever needs it again loads it.
    pub(super) fn forget_watched(&self) {
        if lock(&self.watched).loaded.take().is_some() {
            // Nobody hears of changes from now on.
            self.changed(Topic::UserData);
            self.changed(Topic::Ratings);
        }
    }

    /// A client changed the watched state through the proxy. Readers wait
    /// until the announcement of that change was taken in. Without `item`, any
    /// announcement can be it.
    pub(super) fn expect_change(&self, item: Option<ItemId>) {
        if self.is_connected() {
            self.expecting.send_modify(|expecting| {
                let now = Instant::now();
                let missed = |change: &mut Expected| change.until <= now;
                if expecting.changes.extract_if(.., missed).count() > 0 {
                    self.mark_stale();
                }
                expecting.last += 1;
                expecting.changes.push(Expected {
                    number: expecting.last,
                    item,
                    until: now + ANNOUNCED_WITHIN,
                });
            });
        } else {
            self.mark_stale();
        }
    }

    /// Wait for what clients changed until now. If that is not announced in
    /// time, the watched state has to be loaded again.
    async fn await_announcements(&self) {
        let mut expecting = self.expecting.subscribe();
        let (last, until) = {
            let expecting = expecting.borrow();
            let until = expecting.changes.iter().map(|change| change.until).max();
            (expecting.last, until)
        };
        let Some(until) = until else { return };
        let earlier = |change: &Expected| change.number <= last;
        let announced = expecting.wait_for(|expecting| !expecting.changes.iter().any(earlier));
        if tokio::time::timeout_at(until.into(), announced)
            .await
            .is_ok()
        {
            return;
        }
        // Whoever gives up first does so for all readers.
        self.expecting.send_if_modified(|expecting| {
            let before = expecting.changes.len();
            expecting.changes.retain(|change| !earlier(change));
            let missed = expecting.changes.len() != before;
            if missed {
                self.mark_stale();
            }
            missed
        });
    }

    pub(super) fn is_loading(&self) -> bool {
        self.loading.try_lock().is_err()
    }

    pub(super) fn cached_watched(&self, fresh_for: Duration) -> Option<Arc<Watched>> {
        if !self.expecting.borrow().changes.is_empty() {
            return None;
        }
        let watched = lock(&self.watched);
        let loaded = watched.loaded.as_ref()?;
        (loaded.fresh(self.is_connected(), fresh_for) && loaded.watched.complete())
            .then(|| Arc::clone(&loaded.watched))
    }

    /// The account's current watched state, loaded if it is not known.
    /// Without a connection it is loaded again after `fresh_for`.
    pub(super) async fn watched_for(
        &self,
        state: &Services,
        server: &Server,
        fresh_for: Duration,
        ids: Option<&[ItemId]>,
    ) -> Result<Arc<Watched>, ApplicationError> {
        self.await_announcements().await;
        let _loading = self.loading.lock().await;
        let missing = {
            let mut watched = lock(&self.watched);
            let current = watched
                .loaded
                .as_ref()
                .filter(|l| l.fresh(self.is_connected(), fresh_for));
            if let Some(loaded) = current.filter(|l| l.watched.complete()) {
                return Ok(Arc::clone(&loaded.watched));
            }
            let pages = current.and_then(|l| l.watched.pages.as_ref());
            let missing = ids.and_then(|ids| PagesRead::missing(pages, ids));
            if let (Some(loaded), Some([])) = (current, missing.as_deref()) {
                return Ok(Arc::clone(&loaded.watched));
            }
            if watched.failed.is_some_and(|at| at.elapsed() < RETRY_AFTER) {
                return Err(ApplicationError::NotIndexed);
            }
            watched.failed = None;
            watched.news.clear();
            watched.missed = false;
            missing
        };
        let at = Instant::now();
        let session = self.session();
        let items = match &missing {
            Some(ids) if ids.len() <= IDS_PER_BATCH => self.load_ids(state, server, ids).await,
            Some(ids) => {
                let batches = ids
                    .chunks(IDS_PER_BATCH)
                    .map(|ids| self.load_ids(state, server, ids));
                futures_util::future::try_join_all(batches)
                    .await
                    .map(|batches| batches.into_iter().flatten().collect())
            }
            None => self.load(state, server).await,
        }
        .inspect_err(|error| {
            tracing::debug!(server = %server.name, "Could not load watched state: {error}");
            lock(&self.watched).failed = Some(Instant::now());
            self.note_failure(session, error);
        })?;
        let mut watched = lock(&self.watched);
        let mut loaded = if let Some(ids) = missing {
            let prior = watched
                .loaded
                .take()
                .filter(|l| !l.watched.complete() && l.fresh(self.is_connected(), fresh_for));
            let mut loaded = prior.unwrap_or_else(|| Loaded {
                watched: Arc::new(Watched {
                    version: 0,
                    items: WatchedItems::new(),
                    pages: Some(PagesRead::default()),
                }),
                at,
                stale: false,
            });
            let data = Arc::make_mut(&mut loaded.watched);
            let pages = data
                .pages
                .as_mut()
                .expect("complete histories returned above");
            pages.batches += ids.len().div_ceil(IDS_PER_BATCH);
            pages.known.extend(ids);
            data.items.extend(items);
            data.version = next_revision();
            loaded.stale = watched.missed;
            loaded
        } else {
            // Reuse a complete version only when the full state is identical.
            let known = watched.loaded.as_ref().map(|loaded| &loaded.watched);
            let known = known
                .filter(|known| known.complete() && known.items == items)
                .cloned();
            Loaded {
                watched: known.unwrap_or_else(|| {
                    Arc::new(Watched {
                        version: next_revision(),
                        items,
                        pages: None,
                    })
                }),
                at,
                stale: watched.missed,
            }
        };
        loaded.apply(&std::mem::take(&mut watched.news));
        let current = Arc::clone(&loaded.watched);
        let incomplete = current.pages.as_ref().is_some_and(|pages| {
            loaded.stale || ids.is_none_or(|ids| !ids.iter().all(|id| pages.known.contains(id)))
        });
        let before = watched.loaded.replace(loaded);
        drop(watched);
        if before.is_some_and(|before| before.watched.version != current.version) {
            self.changed(Topic::UserData);
            self.changed(Topic::Ratings);
        }
        if incomplete {
            return Err(ApplicationError::NotIndexed);
        }
        Ok(current)
    }

    /// The answer to one query, decoding just the IDs and the personal fields.
    async fn load_page(
        &self,
        state: &Services,
        server: &Server,
        query: &[(&str, &str)],
    ) -> Result<Vec<(ItemId, Option<Arc<PersonalData>>)>, ApplicationError> {
        #[derive(serde::Deserialize)]
        struct Page {
            #[serde(rename = "Items", alias = "items")]
            items: Vec<Item>,
        }
        #[derive(serde::Deserialize)]
        struct Item {
            #[serde(rename = "Id", alias = "id")]
            id: String,
            #[serde(rename = "UserData", alias = "userData")]
            data: Option<PersonalData>,
        }
        let mut query = query.to_vec();
        query.extend([
            ("EnableUserData", "true"),
            ("EnableImages", "false"),
            ("EnableTotalRecordCount", "false"),
        ]);
        let request = super::get(&self.session(), server, "Items", &query);
        let permits = state.indexer.scan_permits(server.id);
        let _permit = permits.acquire().await;
        let timeout = Duration::from_secs(state.config.read().await.timeout.clamp(1, 300));
        let fetch = crate::upstream::execute_json_request(&state.reqwest_client, request);
        let page: Page = tokio::time::timeout(timeout, fetch).await??;
        let items = page.items.into_iter().map(|item| {
            let data = item.data.filter(|data| *data != PersonalData::default());
            (ItemId::new(&item.id), data.map(Arc::new))
        });
        Ok(items.collect())
    }

    async fn load_ids(
        &self,
        state: &Services,
        server: &Server,
        ids: &[ItemId],
    ) -> Result<WatchedItems, ApplicationError> {
        let mut pending: HashSet<_> = ids.iter().copied().collect();
        let mut names = String::with_capacity(pending.len() * 33);
        for id in &pending {
            if !names.is_empty() {
                names.push(',');
            }
            write!(names, "{id}").expect("writing to a string");
        }
        let limit = pending.len().to_string();
        let query = [("Ids", names.as_str()), ("Limit", &limit)];
        let mut items = WatchedItems::new();
        for (id, data) in self.load_page(state, server, &query).await? {
            if !pending.remove(&id) {
                return Err(ApplicationError::NotIndexed);
            }
            items.extend(data.map(|data| (id, data)));
        }
        if !pending.is_empty() {
            return Err(ApplicationError::NotIndexed);
        }
        Ok(items)
    }

    /// Ask only for items with a state. Few of a large library have one.
    async fn load(
        &self,
        state: &Services,
        server: &Server,
    ) -> Result<HashMap<ItemId, Arc<PersonalData>>, ApplicationError> {
        let session = &self.session();
        // Jellyfin only lists people when asked for them.
        let queries = [
            ("IsNotFolder,IsPlayed", None),
            ("IsNotFolder,IsResumable", None),
            ("IsFavorite", None),
            // There is no such filter for dislikes. They are known once they
            // are announced.
            ("Likes", None),
            (
                "IsFavorite",
                Some(("IncludeItemTypes", "Person,MusicArtist")),
            ),
        ];
        let queries = queries.map(|(filter, kinds)| async move {
            let mut query = vec![
                ("Recursive", "true"),
                ("Filters", filter),
                ("SortBy", "SortName"),
                ("CollapseBoxSetItems", "false"),
                ("EnableImages", "false"),
                ("EnableUserData", "true"),
            ];
            query.extend(kinds);
            let request = super::get(session, server, "Items", &query);
            let scan = Scan {
                state,
                server,
                request,
                token: None,
                pages: Pages::Raw,
            };
            let states = |page: jellyswarrm_media::ItemsResponseVariants| {
                let items = page.into_items().into_iter();
                let states = items.map(|item| item.user_data.map(state_only));
                Ok(states.collect::<Vec<_>>())
            };
            let mut found = Vec::new();
            scan.run(states, |ids, states| {
                let items = ids.iter().map(|item| ItemId::new(&item.id)).zip(states);
                found.extend(items.filter_map(|(id, state)| Some((id, state?))));
            })
            .await?;
            Ok::<_, ApplicationError>(found)
        });
        // Somebody waits for this.
        let (found, started) = tokio::try_join!(
            futures_util::future::try_join_all(queries),
            self.load_page(state, server, STARTED_EPISODES),
        )?;
        let started = started
            .into_iter()
            .filter_map(|(id, data)| Some((id, data?)));
        let watched: HashMap<_, _> = found.into_iter().flatten().chain(started).collect();
        tracing::debug!(server = %server.name, items = watched.len(), "Loaded an account's watched state");
        Ok(watched)
    }
}

fn ratings(state: Option<&PersonalData>) -> (bool, Option<bool>, Option<f64>) {
    state.map_or((false, None, None), |state| {
        (state.is_favorite, state.likes, state.rating)
    })
}

fn is_blank(state: &UserData) -> bool {
    !state.played
        && !state.is_favorite
        && state.playback_position_ticks == 0
        && state.play_count == 0
        && state.last_played_date.is_none()
        && state.likes.is_none()
        && state.rating.is_none()
}
