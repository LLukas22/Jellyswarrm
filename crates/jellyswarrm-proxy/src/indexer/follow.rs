//! Know who uses a backend, and hear from it what changed.
//!
//! This decides who reads what whenever that can have changed: at startup, when
//! an account is linked, comes back after a while or gets other permissions, or
//! when there is a new library. Every access that a linked account has is read,
//! also if nobody is signed in with it: then the proxy signs in itself.
//!
//! It connects to Jellyfin as every account that reads a library, and as those
//! in use, because only they hear of their own watched state.
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    sync::{atomic::Ordering, Arc, PoisonError},
    time::{Duration, Instant},
};

use jellyswarrm_index::access::{Source, View};
use tokio::{sync::mpsc, task::AbortHandle};

use super::{
    account::Account,
    plan::{known_accounts, own_settings, Plan, Planned, Rules},
    socket::{listen, Event, Failure},
    wait, Backend, CopyState, TICK,
};
use crate::{
    auth::{
        mapping_authentication::UncommittedLogin,
        service::{AuthorizationSession, ServerMapping},
    },
    error::ApplicationError,
    media::storage::ReconciliationGeneration,
    persistence::epochs::{self, Stamp},
    servers::storage::ServerHealthStatus,
    services::Services,
};

/// Several announcements often belong to one change.
const SETTLE: Duration = wait(2);
const RETRY_AFTER: Duration = wait(60);
const RECONNECT_AFTER: Duration = wait(5);
const MAX_RECONNECT_AFTER: Duration = wait(300);
/// How often to look for accounts that are no longer in use.
const REVIEW: Duration = Duration::from_secs(60);
/// How often to tell that our own logins are still in use.
const RENEW: Duration = Duration::from_secs(20 * 60);
/// The first version of Jellyfin that tells an account when an administrator
/// changes what it may see. Older ones only tell when it is renamed.
const ANNOUNCES_ACCESS: [u32; 2] = [12, 1];

pub(super) async fn run(state: Services, backend: Arc<Backend>) {
    let (report, mut events) = mpsc::unbounded_channel();
    let mut follow = Follow {
        state,
        backend,
        rules: None,
        reload: Some(Reload::All),
        reload_at: Instant::now(),
        reviewed: Instant::now(),
        polled: Instant::now(),
        asked: None,
        known: None,
        links: Vec::new(),
        own: HashMap::new(),
        renewed: Instant::now(),
        refused: HashSet::new(),
        next_views: Vec::new(),
        connections: HashMap::new(),
        is_reading: false,
        report,
    };
    let mut progress = follow.backend.progress.subscribe();
    loop {
        follow.update().await;
        follow.show_new_libraries();
        follow.tell_clients();
        follow.renew_logins().await;
        tokio::select! {
            Some((account, event)) = events.recv() => follow.hear(&account, event),
            () = follow.backend.replan.notified() => {
                follow.reload_soon(Reload::Accounts, Duration::ZERO);
            }
            Ok(()) = progress.changed() => {}
            () = tokio::time::sleep(TICK) => {}
        }
    }
}

struct Follow {
    state: Services,
    backend: Arc<Backend>,
    rules: Option<Rules>,
    /// What to ask the backend for again, and from when on.
    reload: Option<Reload>,
    reload_at: Instant,
    reviewed: Instant,
    /// When everything was last looked at without an announcement.
    polled: Instant,
    /// When the backend was last asked what each account may see.
    asked: Option<Instant>,
    /// State of the logins when `accounts` was last updated, and how many of
    /// them were refused.
    known: Option<(Stamp, usize)>,
    /// The accounts that are linked to this backend.
    links: Vec<ServerMapping>,
    /// Our own logins by account, for as long as it reads something.
    own: HashMap<String, OwnLogin>,
    renewed: Instant,
    /// Links whose login was refused right away. Another one would be, too.
    refused: HashSet<i64>,
    /// What accounts see as soon as it is read, and when that was planned.
    next_views: Vec<(Arc<Account>, Arc<View>, ReconciliationGeneration)>,
    connections: HashMap<String, Connection>,
    /// Whether something was being read for the first time at the last look.
    is_reading: bool,
    report: mpsc::UnboundedSender<(Arc<Account>, Event)>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reload {
    /// What each account may see.
    Accounts,
    /// The libraries, too.
    All,
}

struct OwnLogin {
    session: AuthorizationSession,
    link: ServerMapping,
    /// Password logins end with it.
    guard: Option<UncommittedLogin>,
    since: Instant,
}

/// A connection as one account, for as long as this exists.
struct Connection {
    account: Arc<Account>,
    task: AbortHandle,
    report: mpsc::UnboundedSender<(Arc<Account>, Event)>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self
            .report
            .send((Arc::clone(&self.account), Event::Disconnected));
    }
}

impl Backend {
    /// The accounts that can be asked, in the order they are chosen to read for
    /// everybody. Whoever does so already stays: another reader has to connect,
    /// and compare every library again.
    pub(super) fn participants(&self) -> Vec<Arc<Account>> {
        let plan = self.plan();
        let mut accounts = self.accounts();
        accounts.retain(|account| !account.is_rejected());
        // Clients can use an account during the sort.
        accounts.sort_by_cached_key(|account| {
            let shared = |planned: &&Planned| planned.key.source != Source::Own;
            let mut shared = plan.iter().filter(shared);
            let position = shared.position(|planned| planned.reader.id == account.id);
            (
                position.unwrap_or(usize::MAX),
                Reverse(account.last_used()),
                account.id.clone(),
            )
        });
        accounts
    }

    /// The accounts that have to hear of changes: those that read for everybody,
    /// and those in use.
    pub(super) fn listeners(&self) -> Vec<Arc<Account>> {
        let plan = self.plan();
        let mut accounts = self.participants();
        accounts.retain(|account| {
            let reads = plan.iter().any(|planned| planned.reader.id == account.id);
            reads || account.is_active()
        });
        accounts
    }
}

impl Follow {
    fn hear(&mut self, account: &Arc<Account>, event: Event) {
        let changed = account.hear(&event);
        match event {
            // What happened before that was not announced.
            Event::Connected => {
                self.backend.announcements_missed(Some(account));
                // The first connections follow right after a plan. Later ones
                // often come together, once the backend is back.
                if self.asked.is_none_or(|asked| asked.elapsed() >= SETTLE) {
                    account.await_plan();
                    self.reload_soon(Reload::All, SETTLE);
                }
            }
            Event::Permissions => self.reload_soon(Reload::Accounts, SETTLE),
            Event::Library(change) => {
                let libraries_changed = match change {
                    Some(change) => self.backend.library_announced(account, &change),
                    None => {
                        self.backend.announcements_missed(Some(account));
                        true
                    }
                };
                if libraries_changed {
                    self.reload_soon(Reload::All, SETTLE);
                }
            }
            Event::Disconnected | Event::Failed(_) | Event::UserData(_) => {}
        }
        if changed {
            self.state.indexer.changed.send_replace(());
        }
    }

    fn reload_soon(&mut self, what: Reload, settle: Duration) {
        let at = Instant::now() + settle;
        self.reload_at = match self.reload {
            Some(_) => self.reload_at.max(at),
            None => at,
        };
        self.reload = self.reload.max(Some(what));
    }

    async fn update(&mut self) {
        let server = &self.backend.server;
        if !self.state.server_storage.is_online(server.id).await {
            // Once it is back, nobody sees it before it is read.
            if self.rules.is_none() {
                self.backend.attempted.store(false, Ordering::Release);
            }
            self.give_up();
            let unknown = self.rules.is_none() && self.reload.is_none();
            if unknown || !self.connections.is_empty() {
                // Ask at once when it is back, whatever the last pause was.
                self.connections.clear();
                self.reload_soon(Reload::All, Duration::ZERO);
            }
            return;
        }
        if let Err(error) = self.update_accounts().await {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "Could not list logins"
            );
            return;
        }
        self.poll().await;
        let due = self.is_reload_due();
        if !due && self.rules.is_none() {
            // The last attempt failed. Nobody should wait for the next one.
            self.give_up();
        }
        if due {
            let what = self.reload.take();
            self.asked = Some(Instant::now());
            let known = self.rules.take();
            let refusals = self.refusals();
            match self.load_rules(known, what == Some(Reload::All)).await {
                Ok(rules) => self.rules = rules,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        server = %self.backend.server.name,
                        "Could not find out who sees which library"
                    );
                    // Another login may still be good.
                    let pause = if self.refusals() > refusals {
                        Duration::ZERO
                    } else {
                        RETRY_AFTER
                    };
                    self.reload_soon(Reload::All, pause);
                }
            }
            if self.rules.is_none() {
                self.give_up();
            }
        }
        if due || self.reviewed.elapsed() >= REVIEW {
            self.reviewed = Instant::now();
            self.assign();
            let accounts = self.backend.accounts();
            let idle = accounts.iter().filter(|account| !account.is_active());
            idle.for_each(|account| account.forget_watched());
        }
        if self.is_reload_due() {
            // Another login is tried next, so it is too early to tell.
            return;
        }
        if self.rules.is_none() {
            // Nobody took over from a reader whose login ended.
            let is_lost = |planned: &Planned| planned.reader.is_rejected();
            if self.backend.give_up_unread(is_lost) {
                self.tell();
            }
        }
        if due && !self.backend.attempted.swap(true, Ordering::AcqRel) {
            self.tell();
        }
    }

    /// How many sessions of the known accounts were refused.
    fn refusals(&self) -> usize {
        let accounts = self.backend.accounts();
        accounts.iter().map(|account| account.refusals()).sum()
    }

    fn is_reload_due(&self) -> bool {
        self.reload.is_some() && self.reload_at <= Instant::now()
    }

    /// Whoever waits for something should look again.
    fn tell(&self) {
        self.backend.progress.send_replace(());
        self.state.indexer.changed.send_replace(());
    }

    /// What the linked accounts may see. `None` if there is no way to ask.
    async fn load_rules(
        &mut self,
        before: Option<Rules>,
        all: bool,
    ) -> Result<Option<Rules>, ApplicationError> {
        let links = self.links.clone();
        if self.backend.participants().is_empty() {
            for link in &links {
                if self.sign_in(link).await? {
                    break;
                }
            }
        }
        let accounts = self.backend.participants();
        if accounts.is_empty() {
            return Ok(None);
        }
        let (state, server) = (&self.state, &self.backend.server);
        let known = known_accounts(state, server, &accounts, before.as_ref()).await?;
        let read = accounts.iter().filter_map(|account| known.access(account));
        let mut read: HashSet<_> = read.collect();
        for link in &links {
            let Some(access) = known.linked(&link.auth) else {
                continue;
            };
            if read.contains(&access) {
                continue;
            }
            match self.sign_in(link).await {
                Ok(true) => _ = read.insert(access),
                Ok(false) => {}
                Err(error) => {
                    // Read what others can. Each of them could take as long.
                    let error = &error as &dyn std::error::Error;
                    tracing::warn!(error, server = %self.backend.server.name, "Could not sign in to read libraries");
                    break;
                }
            }
        }
        let accounts = self.backend.participants();
        let before = before.filter(|_| !all);
        let (state, server) = (&self.state, &self.backend.server);
        let rules = Rules::load(state, server, &accounts, known, before);
        rules.await.map(Some)
    }

    /// Sign in as a linked account to read what it sees. Returns whether that
    /// was possible.
    async fn sign_in(&mut self, link: &ServerMapping) -> Result<bool, ApplicationError> {
        if self.refused.contains(&link.id) {
            return Ok(false);
        }
        let users = &self.state.user_authorization;
        let Some(user) = users.get_user_by_id(&link.user_id).await? else {
            return Ok(false);
        };
        let server = &self.backend.server;
        let authenticator = &self.state.mapping_authenticator;
        let login = authenticator.index_login(&user, server, link).await?;
        let Some((session, guard)) = login else {
            return Ok(false);
        };
        let account = self.backend.account(&session);
        if account.refuses(&session) {
            return Ok(false);
        }
        if account.session().jellyfin_token != session.jellyfin_token {
            account.sign_in(session.clone());
            self.connections.remove(&account.id);
        }
        let login = OwnLogin {
            session,
            link: link.clone(),
            guard,
            since: Instant::now(),
        };
        self.own.insert(account.id.clone(), login);
        Ok(true)
    }

    /// Take in who is signed in, and which accounts are linked.
    async fn update_accounts(&mut self) -> Result<(), sqlx::Error> {
        let known = (epochs::stamp(&[&epochs::AUTH]), self.refusals());
        if self.known == Some(known) {
            return Ok(());
        }
        let refused = self.known.is_some_and(|(_, before)| known.1 > before);
        let server = &self.backend.server;
        let auth = &self.state.user_authorization;
        let sessions = auth.sessions_on(server.id).await?;
        let links = auth.mappings_on(server.id).await?;
        let is_linked = |link: &ServerMapping, links: &[ServerMapping]| {
            let mut links = links.iter();
            links.any(|other| other.id == link.id && other.auth == link.auth)
        };
        let new_links = !links.iter().all(|link| is_linked(link, &self.links));
        if new_links {
            self.refused.clear();
        }
        let mut changed = refused || new_links;
        self.links = links;
        let mut accounts = self
            .backend
            .accounts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        self.own.retain(|id, own| {
            let refused = accounts.get(id).is_some_and(|a| a.refuses(&own.session));
            if refused && own.since.elapsed() < RENEW {
                self.refused.insert(own.link.id);
            }
            is_linked(&own.link, &self.links) && !refused
        });
        // The most recent login of each account comes first.
        let mut logins: HashMap<String, Vec<AuthorizationSession>> = HashMap::new();
        let own = self.own.values().map(|own| own.session.clone());
        for session in sessions.into_iter().chain(own) {
            let account = logins.entry(session.original_user_id.clone());
            account.or_default().push(session);
        }
        let before = accounts.len();
        accounts.retain(|id, _| logins.contains_key(id));
        let gone = accounts.len() != before;
        changed |= gone;
        for (id, mut logins) in logins {
            match accounts.get(&id) {
                Some(account) => {
                    logins.retain(|session| !account.refuses(session));
                    let used = account.session().jellyfin_token;
                    if logins.iter().any(|session| session.jellyfin_token == used) {
                        continue;
                    }
                    if let Some(session) = logins.into_iter().next() {
                        account.sign_in(session);
                        self.connections.remove(&id);
                        changed = true;
                    }
                }
                None => {
                    accounts.insert(id, Arc::new(Account::new(logins.swap_remove(0))));
                    // An unused login does not change an existing plan.
                    changed |= self.rules.is_none();
                }
            }
        }
        drop(accounts);
        // Without those of the accounts that are gone.
        self.known = Some((known.0, self.refusals()));
        if gone {
            self.tell();
        }
        if changed {
            self.reload_soon(Reload::Accounts, Duration::ZERO);
        }
        Ok(())
    }

    async fn renew_logins(&mut self) {
        if self.renewed.elapsed() < RENEW {
            return;
        }
        self.renewed = Instant::now();
        for guard in self.own.values().filter_map(|own| own.guard.as_ref()) {
            if let Err(error) = guard.stay_signed_in().await {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Could not keep the library index signed in"
                );
            }
        }
    }

    /// While the backend is in use, look now and then at what it does not
    /// announce. Without connections, that is everything.
    async fn poll(&mut self) {
        let fresh_for = self.state.indexer.settings.fresh_for;
        let accounts = self.backend.accounts();
        if self.polled.elapsed() >= fresh_for {
            let listeners = self.backend.listeners();
            let deaf = listeners.iter().any(|account| !account.is_connected());
            if !self.backend.plan().is_empty() && deaf && self.backend.is_in_use() {
                self.polled = Instant::now();
                self.reload_soon(Reload::All, Duration::ZERO);
                self.backend.announcements_missed(None);
            }
        }
        let outdated = self.asked.is_some_and(|asked| {
            let used = |account: &Arc<Account>| account.last_used() > Some(asked);
            asked.elapsed() >= fresh_for && accounts.iter().any(used)
        });
        if outdated && self.reload.is_none() && !self.announces_access().await {
            self.reload_soon(Reload::Accounts, Duration::ZERO);
        }
    }

    async fn announces_access(&self) -> bool {
        let servers = &self.state.server_storage;
        let status = servers.server_status(self.backend.server.id).await;
        let ServerHealthStatus::Healthy(info) = status else {
            return false;
        };
        let version = info.version.unwrap_or_default();
        let numbers = version.split('.').map_while(|number| number.parse().ok());
        numbers.take(2).collect::<Vec<u32>>().as_slice() >= ANNOUNCES_ACCESS.as_slice()
    }

    /// Nobody can tell what the accounts may see. Let reads go to the backend.
    fn give_up(&mut self) {
        let mut accounts = self.backend.accounts();
        accounts.retain(|account| {
            let known = account.is_rejected() && account.view().is_some();
            known || !account.is_planned()
        });
        if !accounts.is_empty() {
            accounts.iter().for_each(|account| account.forget_view());
            self.tell();
        }
    }

    fn assign(&mut self) {
        let Some(rules) = &self.rules else {
            return;
        };
        let accounts = self.backend.participants();
        if accounts.is_empty() {
            // Keep the copies for the next login.
            self.connections.clear();
            return;
        }
        let (plan, mut views) = rules.assign(&accounts);
        // Whoever signed in meanwhile may read instead.
        let logins = self.own.len();
        let reads = |id: &String| plan.iter().any(|planned| planned.reader.id == *id);
        self.own.retain(|id, _| reads(id));
        if self.own.len() != logins {
            self.known = None;
        }
        self.publish(plan);
        self.next_views.clear();
        for account in self.backend.accounts() {
            let next = views.remove(&account.id);
            // A new library shows up once it is read.
            let current = account.view();
            let adds = |next: &Arc<View>| current.is_some_and(|current| next.extends(&current));
            match next {
                Some(next) if adds(&next) && self.backend.is_reading(&next) => {
                    account.confirm_view();
                    self.next_views.push((account, next, rules.as_of));
                }
                next => account.set_view(next, rules.as_of),
            }
        }
        self.drop_unused_copies();
        self.tell();
        self.backend.resync.notify_one();
        self.connect();
    }

    fn show_new_libraries(&mut self) {
        let backend = &self.backend;
        let read = |(_, view, _): &mut (_, Arc<View>, _)| !backend.is_reading(view);
        let read: Vec<_> = self.next_views.extract_if(.., read).collect();
        if read.is_empty() {
            return;
        }
        for (account, view, as_of) in read {
            // Another plan is on its way otherwise.
            if account.is_planned() {
                account.set_view(Some(view), as_of);
            }
        }
        self.drop_unused_copies();
        self.tell();
    }

    /// Clients that looked before everything was read did not see it. Let those of
    /// the linked users look again.
    fn tell_clients(&mut self) {
        let is_reading = !self.backend.has_read_all();
        if !std::mem::replace(&mut self.is_reading, is_reading) || is_reading {
            return;
        }
        let users: HashSet<_> = self.links.iter().map(|link| &link.user_id).collect();
        for user in users {
            let changes = &self.state.user_authorization.library_changes;
            let _ = changes.send((user.to_string(), None));
        }
    }

    /// Keep what is planned, and what somebody still sees.
    fn drop_unused_copies(&self) {
        let (plan, accounts) = (self.backend.plan(), self.backend.accounts());
        let views = accounts.iter().filter_map(|account| account.view());
        let views: Vec<_> = views.collect();
        let mut copies = self
            .backend
            .copies
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        copies.retain(|key, _| {
            let is_shared = key.source != Source::Own;
            plan.iter().any(|planned| planned.key == *key)
                || is_shared && views.iter().any(|view| view.uses(key))
        });
    }

    fn publish(&self, plan: Plan) {
        let before = self.backend.plan();
        let mut copies = self
            .backend
            .copies
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let is_new = |planned: &&Planned| !before.iter().any(|other| other.key == planned.key);
        let mut new = plan.iter().filter(is_new).peekable();
        if new.peek().is_some() {
            let libraries = plan.iter().filter_map(|planned| match planned.key.source {
                Source::Library(_) => Some(format!("{} as {}", planned.name, planned.reader.id)),
                Source::Directory(_) | Source::Own => None,
            });
            tracing::info!(
                server = %self.backend.server.name,
                accounts = self.backend.accounts().len(),
                libraries = libraries.collect::<Vec<_>>().join(", "),
                "Planned the library index"
            );
        }
        for planned in new {
            let state = copies.entry(planned.key.clone());
            state.or_insert(CopyState::Reading);
        }
        drop(copies);
        let mut current = self
            .backend
            .plan
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *current = Arc::new(plan);
    }

    /// Connect as the readers and as the accounts in use.
    fn connect(&mut self) {
        let wanted = self.backend.listeners();
        self.connections.retain(|_, connection| {
            let mut wanted = wanted.iter();
            wanted.any(|account| Arc::ptr_eq(account, &connection.account))
        });
        for account in wanted {
            let connection = self.connections.entry(account.id.clone());
            connection.or_insert_with(|| {
                let (backend, report) = (Arc::clone(&self.backend), self.report.clone());
                let (state, account) = (self.state.clone(), Arc::clone(&account));
                let listener = keep_listening(state, backend, account.clone(), report.clone());
                Connection {
                    account,
                    task: tokio::spawn(listener).abort_handle(),
                    report,
                }
            });
        }
    }
}

/// Listen as `account` for as long as its session lasts.
async fn keep_listening(
    state: Services,
    backend: Arc<Backend>,
    account: Arc<Account>,
    report: mpsc::UnboundedSender<(Arc<Account>, Event)>,
) {
    let mut pause = RECONNECT_AFTER;
    let mut logged = None;
    loop {
        let began = Instant::now();
        let session = account.session();
        let failure = listen(&backend.server, &session, |event| {
            let _ = report.send((Arc::clone(&account), event));
        });
        let Failure { reason, refused } = failure.await;
        if began.elapsed() > MAX_RECONNECT_AFTER {
            pause = RECONNECT_AFTER;
            logged = None;
        }
        if refused {
            // Something in between may just not know WebSockets.
            let _ = own_settings(&state, &backend.server, &account).await;
            if account.is_rejected() {
                return;
            }
        }
        // Every attempt can fail for the same reason.
        if logged.as_ref() != Some(&reason) {
            tracing::warn!(
                server = %backend.server.name,
                reason,
                "No WebSocket connection. Looking for changes regularly instead"
            );
            logged = Some(reason.clone());
        }
        let _ = report.send((Arc::clone(&account), Event::Failed(reason)));
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_RECONNECT_AFTER);
    }
}
