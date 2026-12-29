//! Reading the backends' libraries. Apart from requests that a client waits
//! for, everything the proxy asks a backend about its library is asked here.
//!
//! ```text
//! follow ── who reads what (plan) ──▶ sync ── one copy per library ──▶ read ──▶ crate::index
//!    ▲                                 ▲
//!    └── Jellyfin's WebSockets ────────┘  what changed
//! ```
//!
//! `jellyswarrm-index` owns the access rules, library data and query coverage.
//! This module supplies live accounts and keeps the copies current.
//!
//! Everything is read when the proxy starts, with the logins of the linked
//! accounts. Until that is done no client gets an answer ([`Indexer::is_ready`]),
//! a new user waits for all of their servers, and a server that joins later shows
//! up once it is read ([`Indexer::admit`]).
//!
//! Each backend has two tasks:
//! - [`follow`] knows the accounts and what each may see ([`plan`]). It picks
//!   one account to read each library for everyone with the same access, and
//!   listens to what Jellyfin announces ([`socket`]).
//! - [`sync`] keeps a [`copy`] of each library. It reads a library once from
//!   start to end ([`scan`]) and from then on only what changed, also after a
//!   restart, because the copies are kept on [`disk`].
//!
//! [`crate::index`] builds its listings from the copies through
//! [`Indexer::find`]. What the viewer has watched is added when somebody looks at
//! them ([`Followed::watched`]). If a library cannot be read, it asks the
//! backend itself.
mod account;
mod copy;
mod disk;
mod follow;
mod plan;
mod read;
pub(crate) mod scan;
mod socket;
mod sync;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, PoisonError, RwLock, RwLockReadGuard,
    },
    time::{Duration, Instant},
};

use http::header::{self, HeaderValue};
use jellyswarrm_catalog::ItemStore;
use jellyswarrm_index::{
    access::{CopyKey, Source, View},
    digest,
};
use jellyswarrm_media::{ItemId, ServerId};
use tokio::{
    sync::{watch, Notify, Semaphore},
    task::JoinSet,
};

pub(crate) use account::{Topic, Watched};
pub(crate) use read::Found;

use crate::{
    auth::service::AuthorizationSession, config::CatalogCacheSettings, error::ApplicationError,
    persistence::epochs, protocol::url::join_server_url, servers::Server, services::Services,
    statistics::inventory::Index,
};
use account::Account;
use copy::SourceCopy;
use disk::Disk;
use plan::Plan;
use sync::Pending;

/// How often to look for new servers, logins and accounts that went idle.
/// This asks no backend.
const TICK: Duration = wait(2);
/// Jellyfin sorts the whole library for each page, and searches all of it for a list
/// of people or genres. It goes on with that if nobody waits any more, so asking again
/// only adds to its work. Give it this many times the configured timeout.
const PATIENCE: u32 = 3;
/// How long a new user waits until it is known what they may see.
const ADMIT_WITHIN: Duration = Duration::from_secs(20);
/// How long to leave a backend alone after one of its tasks broke down, which
/// can happen again.
const RESTART_AFTER: Duration = wait(60);

/// Seconds of waiting for something that is not due yet. Tests wait less.
pub(crate) const fn wait(seconds: u64) -> Duration {
    Duration::from_millis(seconds * if cfg!(test) { 20 } else { 1000 })
}

/// Whether an account can use its server.
enum Admission {
    /// Its libraries are being read for the first time.
    Unread,
    /// From now on, if its user does not have to wait for other servers.
    Read(Arc<Account>),
    Admitted,
}

pub(crate) struct Indexer {
    /// Shared with the viewers' listings, so that they hold no second copy of
    /// an unchanged item.
    store: Arc<ItemStore>,
    settings: CatalogCacheSettings,
    /// Empty until [`run`] starts.
    backends: RwLock<HashMap<ServerId, Arc<Backend>>>,
    /// Pages in flight against each backend, across all scans.
    scan_permits: Mutex<HashMap<ServerId, Arc<Semaphore>>>,
    /// Ticks when an account's items or watched state changed.
    changed: watch::Sender<()>,
    /// Whether the proxy keeps an index at all. Not so in tests of the rest.
    started: AtomicBool,
    /// Whether everything that was online at the start was read, or could not be.
    ready: AtomicBool,
}

/// How the proxy learns of changes on a server.
#[derive(Debug, PartialEq)]
pub(crate) enum Announcements {
    /// It is about to connect.
    Connecting,
    /// The server announces them over WebSockets.
    Heard,
    /// It has to look for them, because there is no WebSocket.
    Polled {
        reason: String,
        every: Duration,
        /// How long ago it last did.
        checked: Option<Duration>,
    },
}

/// What the admin statistics count, by server.
pub(crate) struct Libraries(HashMap<ServerId, Vec<Arc<SourceCopy>>>);

impl Libraries {
    /// These change with every item.
    pub(crate) fn versions(&self) -> Vec<u64> {
        let copies = self.0.values().flatten();
        let mut versions: Vec<_> = copies.map(|copy| copy.version).collect();
        versions.sort_unstable();
        versions
    }

    /// `None` until the server was read. Blocking.
    pub(crate) fn index(&self, server: ServerId) -> std::io::Result<Option<Index>> {
        let Some(copies) = self.0.get(&server) else {
            return Ok(None);
        };
        let mut index = Index::new();
        for copy in copies {
            copy.index(&mut index).map_err(std::io::Error::other)?;
        }
        Ok(Some(index))
    }
}

/// What the indexer knows about one backend.
struct Backend {
    server: Server,
    /// Digest of the settings that shape the stored items.
    shape: u64,
    /// How long a look at everything counts without WebSockets.
    fresh_for: Duration,
    /// By the backend's ID.
    accounts: RwLock<HashMap<String, Arc<Account>>>,
    plan: RwLock<Arc<Plan>>,
    /// Whether there is a first plan, or no way to get one.
    attempted: AtomicBool,
    copies: RwLock<HashMap<CopyKey, CopyState>>,
    pending: Mutex<Pending>,
    /// Wakes [`follow`]: an account needs a plan.
    replan: Notify,
    /// Wakes [`sync`]: there is something pending.
    resync: Notify,
    /// The last client write that the copies reflect, except for those that
    /// say otherwise.
    reflected: AtomicU64,
    /// The last library that was asked for did not come. Nobody waits for the
    /// others then.
    unreachable: AtomicBool,
    /// Ticks when a read that waits should look again.
    progress: watch::Sender<()>,
    /// When all copies were last compared with the backend.
    checked: Mutex<Option<Instant>>,
    /// The server was removed or changed, or a task broke down. Nothing here
    /// moves any more.
    retired: AtomicBool,
}

enum CopyState {
    /// Being read for the first time.
    Reading,
    Ready(Arc<SourceCopy>),
    /// Not available for now.
    Failed,
}

impl CopyState {
    fn ready(&self) -> Option<Arc<SourceCopy>> {
        match self {
            Self::Ready(copy) => Some(Arc::clone(copy)),
            _ => None,
        }
    }
}

/// An account on a backend that the indexer follows. Tells what was built from
/// its items when they changed.
#[derive(Clone)]
pub(crate) struct Followed {
    backend: Arc<Backend>,
    account: Arc<Account>,
}

impl Followed {
    /// Changes with what `topic` is about. A later change has a higher number,
    /// also compared with other accounts.
    pub(crate) fn revision(&self, topic: Topic) -> u64 {
        self.account.revision(topic)
    }

    /// Whether the revisions can be relied on: the backend would have told
    /// about a change, or was asked a moment ago.
    pub(crate) fn hears_changes(&self) -> bool {
        let Self { backend, account } = self;
        let checked = *lock(&backend.checked);
        let recently = checked.is_some_and(|checked| checked.elapsed() < backend.fresh_for);
        let connected = || {
            let plan = backend.plan();
            let mut readers = plan.iter().map(|planned| &planned.reader);
            account.is_connected() && readers.all(|reader| reader.is_connected())
        };
        !backend.is_retired()
            && account.is_planned()
            && account.view().is_some()
            && (recently || connected())
    }

    /// Whether Latest leaves out what the account has played. `None` if the
    /// backend did not tell.
    pub(crate) fn hides_played(&self) -> Option<bool> {
        Some(self.account.view()?.hides_played())
    }

    /// Whether this is no longer how the indexer knows the account, because the
    /// server was changed or everybody signed out. Then it never tells of a
    /// change again.
    pub(crate) fn is_gone(&self) -> bool {
        let accounts = self.backend.accounts.read();
        let accounts = accounts.unwrap_or_else(PoisonError::into_inner);
        let known = accounts.get(&self.account.id);
        self.backend.is_retired() || known.is_none_or(|known| !Arc::ptr_eq(known, &self.account))
    }

    /// What the account has watched, if that is at hand. Otherwise it is loaded
    /// in the background, so that later requests find it.
    pub(crate) fn watched_or_load(&self, state: &Services) -> Option<Arc<Watched>> {
        if self.is_gone() {
            return None;
        }
        let known = self.account.cached_watched(self.backend.fresh_for);
        if known.is_none() && !self.account.is_loading() {
            let (followed, state) = (self.clone(), state.clone());
            tokio::spawn(async move { followed.watched(&state).await.is_ok() });
        }
        known
    }

    /// What the account has watched. It is loaded when somebody asks, and then
    /// followed for as long as the account is in use.
    pub(crate) async fn watched(&self, state: &Services) -> Result<Arc<Watched>, ApplicationError> {
        self.watched_for(state, None).await
    }

    pub(crate) async fn watched_for(
        &self,
        state: &Services,
        ids: Option<Vec<ItemId>>,
    ) -> Result<Arc<Watched>, ApplicationError> {
        if self.is_gone() {
            return Err(ApplicationError::NotIndexed);
        }
        let (Self { backend, account }, state) = (self.clone(), state.clone());
        // It is loaded to the end, whoever still waits for it.
        let watched = tokio::spawn(async move {
            let watched =
                account.watched_for(&state, &backend.server, backend.fresh_for, ids.as_deref());
            watched.await
        });
        watched
            .await
            .map_err(|error| ApplicationError::Internal(error.into()))?
    }

    pub(crate) fn session(&self) -> AuthorizationSession {
        self.account.session()
    }

    /// Whether all of the account's items are at hand, with every change it made.
    #[cfg(test)]
    pub(crate) fn has_items(&self) -> bool {
        let view = self.account.view().filter(|_| self.account.is_planned());
        view.is_some_and(|view| {
            let write = self.account.last_write();
            let holds = |copy: Arc<SourceCopy>| !copy.lacks(write);
            view.all().is_some_and(|mut copies| {
                copies.all(|key| self.backend.copy(key).is_some_and(holds))
            })
        })
    }
}

impl Indexer {
    pub(crate) fn new(store: Arc<ItemStore>, settings: CatalogCacheSettings) -> Self {
        Self {
            store,
            settings,
            backends: RwLock::default(),
            scan_permits: Mutex::default(),
            changed: watch::channel(()).0,
            started: AtomicBool::default(),
            ready: AtomicBool::new(true),
        }
    }

    /// Refuse clients from now on, until [`Self::open`].
    pub(crate) fn start(&self) {
        self.started.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
    }

    /// Whoever has an account already does not wait for what joins later.
    pub(crate) fn open(&self) {
        let backends = self.backends.read().unwrap_or_else(PoisonError::into_inner);
        for backend in backends.values() {
            for account in backend.accounts() {
                if account
                    .view()
                    .is_some_and(|view| !backend.is_reading(&view))
                {
                    account.admit();
                }
            }
        }
        drop(backends);
        self.ready.store(true, Ordering::Release);
    }

    /// Whether clients get answers.
    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Wait until everything that is online was read, or could not be.
    pub(crate) async fn read_all(&self, state: &Services) {
        let mut changes = self.changes();
        loop {
            changes.borrow_and_update();
            if self.has_read_all(state).await {
                return;
            }
            let _ = tokio::time::timeout(TICK, changes.changed()).await;
        }
    }

    async fn has_read_all(&self, state: &Services) -> bool {
        let Ok(servers) = state.server_storage.list_servers().await else {
            return false;
        };
        for server in servers {
            if state.server_storage.is_online(server.id).await {
                let backend = self.known(&server);
                if !backend.is_some_and(|backend| backend.is_retired() || backend.has_read_all()) {
                    return false;
                }
            }
        }
        true
    }

    /// Those of `sessions` whose servers were read. A server that joins later is
    /// left out meanwhile. A user who was not served yet waits for all of them
    /// instead (`None`): what a listing shows, down to the IDs of its libraries,
    /// depends on which servers are in it, and clients keep it.
    pub(crate) async fn admit(
        &self,
        sessions: Vec<(AuthorizationSession, Server)>,
        is_listing: bool,
    ) -> Option<Vec<(AuthorizationSession, Server)>> {
        let count = sessions.len();
        let mut is_new = true;
        let mut read = Vec::new();
        let mut usable = Vec::with_capacity(count);
        for (session, server) in sessions {
            match self.admission(&session, &server).await {
                Admission::Unread => continue,
                Admission::Read(account) => read.push(account),
                Admission::Admitted => is_new = false,
            }
            usable.push((session, server));
        }
        let is_partial = usable.len() < count;
        if is_partial && (usable.is_empty() || is_new && is_listing) {
            return None;
        }
        if !(is_partial && is_new) {
            read.iter().for_each(|account| account.admit());
        }
        Some(usable)
    }

    /// Waits until it is known what the account behind `session` can see.
    async fn admission(&self, session: &AuthorizationSession, server: &Server) -> Admission {
        if !self.started.load(Ordering::Acquire) {
            return Admission::Admitted;
        }
        let Some(backend) = self.known(server) else {
            return Admission::Unread;
        };
        let mut progress = backend.progress.subscribe();
        let until = tokio::time::Instant::now() + ADMIT_WITHIN;
        loop {
            progress.borrow_and_update();
            // Another one, if everybody signed out in between.
            let account = backend.account(session);
            if account.is_admitted() {
                return Admission::Admitted;
            }
            if backend.is_retired() {
                // It broke down. Reads go to the backend meanwhile.
                return Admission::Read(account);
            }
            if !backend.attempted.load(Ordering::Acquire) {
                return Admission::Unread;
            }
            if account.is_planned() {
                // Without a view nobody can tell what it may see, so nothing is read.
                let is_reading = account.view().is_some_and(|view| backend.is_reading(&view));
                return match is_reading {
                    true => Admission::Unread,
                    false => Admission::Read(account),
                };
            }
            backend.replan.notify_one();
            let changed = tokio::time::timeout_at(until, progress.changed()).await;
            if !matches!(changed, Ok(Ok(()))) {
                return Admission::Unread;
            }
        }
    }

    pub(crate) fn scan_permits(&self, server: ServerId) -> Arc<Semaphore> {
        let mut permits = lock(&self.scan_permits);
        let permits = permits.entry(server);
        Arc::clone(permits.or_insert_with(|| Arc::new(Semaphore::new(scan::PAGES_PER_BACKEND))))
    }

    /// Resolves when an account's items or watched state changed since the
    /// last call on the same receiver.
    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// `None` also while it is broken.
    fn backend(&self, server: &Server) -> Option<Arc<Backend>> {
        self.known(server).filter(|backend| !backend.is_retired())
    }

    fn known(&self, server: &Server) -> Option<Arc<Backend>> {
        let backends = self.backends.read().unwrap_or_else(PoisonError::into_inner);
        let backend = backends.get(&server.id);
        backend
            .filter(|backend| backend.server.url == server.url)
            .cloned()
    }

    /// Every library and directory that is held, of all backends.
    #[cfg(test)]
    fn copies(&self) -> Vec<Arc<SourceCopy>> {
        let backends = self.backends.read().unwrap_or_else(PoisonError::into_inner);
        let mut held = Vec::new();
        for backend in backends.values() {
            held.extend(backend.copies().values().filter_map(CopyState::ready));
        }
        held
    }

    /// The libraries of every backend that were all read. Without one of them,
    /// titles would seem to be gone.
    pub(crate) fn libraries(&self) -> Libraries {
        let backends = self.backends.read().unwrap_or_else(PoisonError::into_inner);
        let read = backends.iter().filter_map(|(server, backend)| {
            let plan = backend.plan();
            let keys = plan.iter().map(|planned| &planned.key);
            let mut libraries = keys.filter(|key| matches!(key.source, Source::Library(_)));
            let copies = libraries.try_fold(Vec::new(), |mut copies, key| {
                copies.push(backend.copy(key)?);
                Some(copies)
            })?;
            (!copies.is_empty()).then_some((*server, copies))
        });
        Libraries(read.collect())
    }

    /// The backend account behind `session`. `None` if the indexer does not
    /// follow `server`. `in_use` if a client sent the request.
    pub(crate) fn account(
        &self,
        session: &AuthorizationSession,
        server: &Server,
        in_use: bool,
    ) -> Option<Followed> {
        let backend = self.backend(server)?;
        let account = backend.account(session);
        if in_use && account.touch() {
            // Its access may have changed while nobody listened.
            account.await_plan();
            backend.replan.notify_one();
        }
        Some(Followed { backend, account })
    }

    /// `None` if nobody uses `server`, so that there is nothing to hear.
    pub(crate) fn announcements(&self, server: ServerId) -> Option<Announcements> {
        let backends = self.backends.read().unwrap_or_else(PoisonError::into_inner);
        let backend = backends.get(&server).filter(|b| !b.is_retired())?;
        let mut deaf = backend.listeners();
        if deaf.is_empty() {
            return None;
        }
        // One that is missing is enough to look for changes.
        deaf.retain(|account| !account.is_connected());
        if deaf.is_empty() {
            return Some(Announcements::Heard);
        }
        let polled = |reason| Announcements::Polled {
            reason,
            every: backend.fresh_for,
            checked: lock(&backend.checked).map(|checked| checked.elapsed()),
        };
        let failure = deaf.iter().find_map(|account| account.connection_failure());
        Some(failure.map_or(Announcements::Connecting, polled))
    }

    /// Changes with the libraries of `server`, whoever can see them.
    pub(crate) fn library_revision(&self, server: ServerId) -> u64 {
        let backends = self.backends.read().unwrap_or_else(PoisonError::into_inner);
        let accounts = backends.get(&server).map(|backend| backend.accounts());
        let accounts = accounts.unwrap_or_default().into_iter();
        let revision = |account: Arc<Account>| {
            let topics = [Topic::Items, Topic::Libraries];
            topics.map(|topic| account.revision(topic))
        };
        accounts.flat_map(revision).max().unwrap_or_default()
    }

    /// A client changed something in the library other than its watched
    /// state. Later reads of this account wait until that is taken in.
    /// `removed` names deleted items by the backend's IDs.
    pub(crate) fn library_written(
        &self,
        session: &AuthorizationSession,
        server: &Server,
        removed: &[String],
    ) {
        let Some(backend) = self.backend(server) else {
            return;
        };
        let account = backend.account(session);
        backend.expect_changes(&account, removed.iter().map(|id| ItemId::new(id)));
    }

    /// A client changed its watched state of `item`, named by the backend's ID.
    /// Later reads wait for the result.
    pub(crate) fn watched_state_written(
        &self,
        session: &AuthorizationSession,
        server: &Server,
        item: Option<&str>,
    ) {
        if let Some(backend) = self.backend(server) {
            // For a show, Jellyfin announces its episodes.
            let item = item.map(ItemId::new).filter(|item| {
                let copies = backend.copies();
                let mut copies = copies.values().filter_map(CopyState::ready);
                copies.any(|copy| copy.data.is_watched_alone(*item))
            });
            backend.account(session).expect_change(item);
        }
    }

    /// A client reported that it played `item`, named by the backend's ID, up to
    /// a position.
    pub(crate) fn progress_reported(
        &self,
        session: &AuthorizationSession,
        server: &Server,
        item: &str,
        ticks: i64,
    ) {
        if let Some(backend) = self.backend(server) {
            let account = backend.account(session);
            account.progressed(ItemId::new(item), ticks);
        }
    }

    /// A client changed the settings of its account or of another one, which
    /// Jellyfin does not always announce. Later reads of this account wait for
    /// the result.
    pub(crate) fn accounts_written(&self, session: &AuthorizationSession, server: &Server) {
        if let Some(backend) = self.backend(server) {
            backend.account(session).await_plan();
            backend.replan.notify_one();
        }
    }
}

impl Backend {
    fn new(server: Server, shape: u64, fresh_for: Duration) -> Self {
        Self {
            server,
            shape,
            fresh_for,
            accounts: RwLock::default(),
            plan: RwLock::default(),
            attempted: AtomicBool::default(),
            copies: RwLock::default(),
            pending: Mutex::default(),
            replan: Notify::new(),
            resync: Notify::new(),
            reflected: AtomicU64::default(),
            unreachable: AtomicBool::default(),
            progress: watch::channel(()).0,
            checked: Mutex::default(),
            retired: AtomicBool::default(),
        }
    }

    /// Its tasks are gone. Reads that wait for them go to the backend.
    fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.progress.send_replace(());
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn account(&self, session: &AuthorizationSession) -> Arc<Account> {
        let id = &session.original_user_id;
        let known = self.accounts.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(account) = known.get(id) {
            return Arc::clone(account);
        }
        drop(known);
        let mut accounts = self
            .accounts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let account = accounts.entry(id.clone());
        Arc::clone(account.or_insert_with(|| Arc::new(Account::new(session.clone()))))
    }

    /// Every account, in no particular order.
    fn accounts(&self) -> Vec<Arc<Account>> {
        let accounts = self.accounts.read().unwrap_or_else(PoisonError::into_inner);
        accounts.values().cloned().collect()
    }

    fn is_in_use(&self) -> bool {
        let accounts = self.accounts.read().unwrap_or_else(PoisonError::into_inner);
        accounts.values().any(|account| account.is_active())
    }

    /// Why an account that should hear of changes does not.
    fn connection_failure(&self) -> Option<String> {
        let listeners = self.listeners().into_iter();
        let mut deaf = listeners.filter(|account| !account.is_connected());
        deaf.find_map(|account| account.connection_failure())
    }

    fn plan(&self) -> Arc<Plan> {
        let plan = self.plan.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&plan)
    }

    fn copies(&self) -> RwLockReadGuard<'_, HashMap<CopyKey, CopyState>> {
        self.copies.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn copy(&self, key: &CopyKey) -> Option<Arc<SourceCopy>> {
        self.copies().get(key)?.ready()
    }

    /// Whether something that everybody with this view shares is being read for
    /// the first time.
    fn is_reading(&self, view: &View) -> bool {
        let copies = self.copies();
        let mut shared = view.shared();
        shared.any(|key| matches!(copies.get(&key), Some(CopyState::Reading)))
    }

    /// Nobody waits any more for the first read of what `is_lost`. It can still
    /// come later. Returns whether there was any.
    fn give_up_unread(&self, is_lost: impl Fn(&plan::Planned) -> bool) -> bool {
        let plan = self.plan();
        let mut copies = self.copies.write().unwrap_or_else(PoisonError::into_inner);
        let mut gave_up = false;
        for planned in plan.iter().filter(|planned| is_lost(planned)) {
            if let Some(state @ CopyState::Reading) = copies.get_mut(&planned.key) {
                *state = CopyState::Failed;
                gave_up = true;
            }
        }
        gave_up
    }

    /// Whether every library was read, or could not be.
    fn has_read_all(&self) -> bool {
        let copies = self.copies();
        let mut copies = copies.iter().filter(|(key, _)| key.source != Source::Own);
        self.attempted.load(Ordering::Acquire)
            && (self.unreachable.load(Ordering::Acquire)
                || !copies.any(|(_, state)| matches!(state, CopyState::Reading)))
    }
}

/// Follow every server until the proxy stops. The copies are kept in `dir`.
pub(crate) async fn run(state: Services, dir: PathBuf) {
    let disk = open_disk(&state, dir).await;
    let mut followed: HashMap<ServerId, (Arc<Backend>, JoinSet<()>)> = HashMap::new();
    let mut known = None;
    // Since when. They stay in `followed` until they start over.
    let mut broken: HashMap<ServerId, Instant> = HashMap::new();
    loop {
        // The tasks never end by themselves. What a broken one knew is lost, so
        // start over. Until then, clients read from the backend.
        for (id, (backend, tasks)) in &mut followed {
            if tasks.try_join_next().is_some() {
                tracing::error!(server = %backend.server.name, "The library index broke down. Starting it again soon");
                tasks.abort_all();
                tasks.detach_all();
                backend.retire();
                state.indexer.changed.send_replace(());
                broken.insert(*id, Instant::now());
            }
        }
        for (id, _) in broken.extract_if(|_, since| since.elapsed() >= RESTART_AFTER) {
            followed.remove(&id);
            known = None;
        }
        let settings = settings_digest(&state).await;
        let current = (epochs::stamp(&[&epochs::SERVERS]), settings);
        if known != Some(current) {
            if let Ok(servers) = state.server_storage.list_servers().await {
                known = Some(current);
                let shape = |server: &Server| digest((settings, server_digest(server)));
                followed.retain(|id, (backend, _)| {
                    let same = |server: &Server| {
                        server.id == *id
                            && server.url == backend.server.url
                            && shape(server) == backend.shape
                    };
                    let same = servers.iter().any(same);
                    if !same {
                        backend.retire();
                        broken.remove(id);
                    }
                    same
                });
                if let Some(disk) = disk.clone() {
                    let servers: Vec<_> = servers.iter().map(|server| server.id).collect();
                    let _ = blocking(move || disk.retain_servers(&servers)).await;
                }
                for server in servers {
                    followed.entry(server.id).or_insert_with(|| {
                        let fresh_for = state.indexer.settings.fresh_for;
                        let backend = Backend::new(server.clone(), shape(&server), fresh_for);
                        let backend = Arc::new(backend);
                        let mut tasks = JoinSet::new();
                        tasks.spawn(follow::run(state.clone(), Arc::clone(&backend)));
                        tasks.spawn(sync::run(state.clone(), Arc::clone(&backend), disk.clone()));
                        (backend, tasks)
                    });
                }
                let backends = followed
                    .iter()
                    .map(|(id, (backend, _))| (*id, Arc::clone(backend)));
                *state
                    .indexer
                    .backends
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = backends.collect();
            }
        }
        tokio::time::sleep(TICK).await;
    }
}

/// Keep the copies in `dir`, unless that is disabled or fails.
async fn open_disk(state: &Services, dir: PathBuf) -> Option<Arc<Disk>> {
    let budget = state.indexer.settings.disk_bytes;
    if budget == 0 {
        return None;
    }
    let opened = async {
        let newest = state.media_storage.newest_item().await?;
        let disk = blocking(move || Disk::open(dir, budget, newest)).await?;
        disk.map_err(|error| ApplicationError::Internal(error.into()))
    };
    opened
        .await
        .map(Arc::new)
        .inspect_err(|error| tracing::warn!("The library index is not kept on disk: {error}"))
        .ok()
}

/// Digest of everything besides the backend's answer that shapes an item.
async fn shape(state: &Services, server: &Server) -> u64 {
    digest((settings_digest(state).await, server_digest(server)))
}

fn server_digest(server: &Server) -> u64 {
    digest(server.media_streaming_mode.to_string())
}

/// The proxy's own identity is part of every translated item.
async fn settings_digest(state: &Services) -> u64 {
    let config = state.config.read().await;
    digest(format!(
        "{:?}|{:?}|{:?}|{:?}",
        config.url_prefix, config.public_address, config.server_id, config.server_name,
    ))
}

/// A `GET` as the account of `session`.
fn get(
    session: &AuthorizationSession,
    server: &Server,
    path: &str,
    query: &[(&str, &str)],
) -> reqwest::Request {
    let mut url = join_server_url(&server.url, &format!("/{path}"));
    url.query_pairs_mut()
        .append_pair("userId", &session.original_user_id)
        .extend_pairs(query);
    let mut request = reqwest::Request::new(reqwest::Method::GET, url);
    if let Some(value) = authorization(session) {
        request.headers_mut().insert(header::AUTHORIZATION, value);
    }
    request
}

/// How long the indexer waits for an answer.
async fn patient_timeout(state: &Services) -> Duration {
    let timeout = state.config.read().await.timeout.clamp(1, 300);
    Duration::from_secs(timeout) * PATIENCE
}

fn authorization(session: &AuthorizationSession) -> Option<HeaderValue> {
    let value = session.to_authorization().to_header_value();
    let mut value = HeaderValue::from_str(&value).ok()?;
    value.set_sensitive(true);
    Some(value)
}

/// Revisions grow across all accounts, so that two can be compared even if
/// they belong to different ones.
fn next_revision() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::AcqRel) + 1
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Run CPU-bound work off the async workers.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApplicationError> {
    let result = tokio::task::spawn_blocking(work).await;
    result.map_err(|error| ApplicationError::Internal(error.into()))
}
