//! Know who uses a backend, and hear from it what changed.
//!
//! This decides who reads what whenever that can have changed: somebody signs
//! in, comes back after a while or gets other permissions, or there is a new
//! library. It connects to Jellyfin as every account that reads a library, and
//! as those in use, because only they hear of their own watched state.
use std::{
    cmp::Reverse,
    collections::HashMap,
    sync::{Arc, PoisonError},
    time::{Duration, Instant},
};

use jellyswarrm_index::access::{CopyKey, Source};
use tokio::{sync::mpsc, task::AbortHandle};

use super::{
    account::Account,
    plan::{own_settings, Plan, Rules},
    socket::{listen, Event},
    wait, Backend, CopyState, TICK,
};
use crate::{
    auth::{mapping_authentication::UncommittedLogin, service::AuthorizationSession},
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
        borrowed: None,
        connections: HashMap::new(),
        report,
    };
    loop {
        follow.update().await;
        tokio::select! {
            Some((account, event)) = events.recv() => follow.hear(&account, event),
            () = follow.backend.replan.notified() => {
                follow.reload_soon(Reload::Accounts, Duration::ZERO);
            }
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
    /// the accounts were rejected.
    known: Option<(Stamp, usize)>,
    /// A login of our own, while no client has one. Password logins end with
    /// their guard.
    borrowed: Option<Option<UncommittedLogin>>,
    connections: HashMap<String, Connection>,
    report: mpsc::UnboundedSender<(Arc<Account>, Event)>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reload {
    /// What each account may see.
    Accounts,
    /// The libraries, too.
    All,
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
    /// Keep one shared reader in place when viewers arrive. Switching readers
    /// opens a new connection and makes the index recheck every library.
    pub(super) fn participants(&self) -> Vec<Arc<Account>> {
        let plan = self.plan();
        let readers = plan
            .iter()
            .filter(|p| p.key.source != Source::Own)
            .map(|p| &p.reader.id);
        let reader = readers.clone().next();
        let mut accounts = self.accounts();
        accounts.retain(|account| !account.is_rejected());
        let mut selected: Vec<_> = accounts
            .iter()
            .filter(|account| account.is_active() || reader == Some(&account.id))
            .cloned()
            .collect();
        if selected.is_empty() {
            // A saved login can start the shared scan without activating a viewer.
            let fallback = accounts.iter().min_by_key(|account| {
                (
                    Reverse(account.last_used()),
                    Reverse(account.saved_use),
                    &account.id,
                )
            });
            selected.extend(fallback.cloned());
        } else {
            // Preserve the order of previous readers. Snapshot each timestamp
            // once because clients can use an account during the sort.
            selected.sort_by_cached_key(|account| {
                let position = readers.clone().position(|id| id == &account.id);
                (
                    position.unwrap_or(usize::MAX),
                    Reverse(account.last_used()),
                    account.id.clone(),
                )
            });
        }
        selected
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
            Event::Disconnected | Event::UserData(_) => {}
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
            self.give_up();
            if !self.connections.is_empty() {
                // Connect at once when it is back, whatever the last pause was.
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
        self.return_login();
        self.poll().await;
        let due = self.reload.is_some() && self.reload_at <= Instant::now();
        if !due && self.rules.is_none() {
            // The last attempt failed. Nobody should wait for the next one.
            self.give_up();
        }
        if due {
            let what = self.reload.take();
            let accounts = self.backend.participants();
            if accounts.is_empty() {
                self.connections.clear();
                self.give_up();
                return;
            }
            self.asked = Some(Instant::now());
            let known = self.rules.take().filter(|_| what == Some(Reload::Accounts));
            match Rules::load(&self.state, &self.backend.server, &accounts, known).await {
                Ok(rules) => self.rules = Some(rules),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        server = %self.backend.server.name,
                        "Could not find out who sees which library"
                    );
                    // Another login may still be good.
                    let rejected = accounts.iter().any(|account| account.is_rejected());
                    let pause = if rejected {
                        Duration::ZERO
                    } else {
                        RETRY_AFTER
                    };
                    self.reload_soon(Reload::All, pause);
                    self.give_up();
                    return;
                }
            }
        }
        if due || self.reviewed.elapsed() >= REVIEW {
            self.reviewed = Instant::now();
            self.assign();
            let accounts = self.backend.accounts();
            let idle = accounts.iter().filter(|account| !account.is_active());
            idle.for_each(|account| account.forget_watched());
        }
    }

    /// Take in who is signed in.
    async fn update_accounts(&mut self) -> Result<(), sqlx::Error> {
        let known = self.backend.accounts();
        let rejected = known.iter().filter(|account| account.is_rejected());
        let known = (epochs::stamp(&[&epochs::AUTH]), rejected.count());
        if self.known == Some(known) {
            return Ok(());
        }
        let rejected = self.known.is_some_and(|(_, before)| known.1 > before);
        let server = &self.backend.server;
        let auth = &self.state.user_authorization;
        let mut sessions = auth.sessions_on(server.id).await?;
        if sessions.is_empty() && self.backend.copies().is_empty() {
            // Read the libraries once, so that the first login finds an index.
            if let Some((session, login)) = self.borrow_login().await? {
                self.borrowed = Some(login);
                sessions.push((session, None));
            }
        }
        self.known = Some(known);
        let mut accounts = self
            .backend
            .accounts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        // The most recent login of each account comes first.
        let mut logins: HashMap<String, Vec<(AuthorizationSession, Option<Instant>)>> =
            HashMap::new();
        for (session, used) in sessions {
            let account = logins.entry(session.original_user_id.clone());
            account.or_default().push((session, used));
        }
        let before = accounts.len();
        if self.borrowed.is_none() || !logins.is_empty() {
            accounts.retain(|id, _| logins.contains_key(id));
        }
        let mut changed = rejected || accounts.len() != before;
        for (id, mut logins) in logins {
            match accounts.get(&id) {
                Some(account) => {
                    let ended = account.session().jellyfin_token;
                    if account.is_rejected() {
                        logins.retain(|(session, _)| session.jellyfin_token != ended);
                    }
                    let current =
                        |(session, _): &(AuthorizationSession, _)| session.jellyfin_token == ended;
                    if logins.iter().any(current) {
                        continue;
                    }
                    if let Some((session, _)) = logins.into_iter().next() {
                        account.sign_in(session);
                        self.connections.remove(&id);
                        changed = true;
                    }
                }
                None => {
                    let (session, used) = logins.swap_remove(0);
                    accounts.insert(id, Arc::new(Account::new(session, used)));
                    // An unused login does not change an existing plan.
                    changed |= self.rules.is_none();
                }
            }
        }
        drop(accounts);
        if changed {
            self.reload_soon(Reload::Accounts, Duration::ZERO);
        }
        Ok(())
    }

    /// Everything is read once. Whoever signs in next goes on from there.
    fn return_login(&mut self) {
        let copies = self.backend.copies();
        let reading = |state: &CopyState| matches!(state, CopyState::Reading);
        let done = !copies.is_empty() && !copies.values().any(reading);
        drop(copies);
        if done && self.borrowed.take().is_some() {
            // Without a login there is nothing to update either.
            self.known = None;
        }
    }

    async fn borrow_login(
        &self,
    ) -> Result<Option<(AuthorizationSession, Option<UncommittedLogin>)>, sqlx::Error> {
        let server = &self.backend.server;
        let auth = &self.state.user_authorization;
        for user in auth.list_users().await? {
            let mappings = auth.list_server_mappings(&user.id).await?;
            for mapping in mappings.iter().filter(|m| m.server_id == server.id) {
                let authenticator = &self.state.mapping_authenticator;
                if let Some(login) = authenticator.index_login(&user, server, mapping).await? {
                    return Ok(Some(login));
                }
            }
        }
        Ok(None)
    }

    /// While the backend is in use, look now and then at what it does not
    /// announce. Without connections, that is everything.
    async fn poll(&mut self) {
        let fresh_for = self.state.indexer.settings.fresh_for;
        let accounts = self.backend.accounts();
        if self.polled.elapsed() >= fresh_for {
            let plan = self.backend.plan();
            let mut active = accounts.iter().filter(|account| account.is_active());
            let deaf = plan.iter().any(|planned| !planned.reader.is_connected())
                || active.any(|account| !account.is_connected());
            if !plan.is_empty() && deaf && self.backend.is_in_use() {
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
    fn give_up(&self) {
        for account in self.backend.accounts() {
            if !account.is_planned() || account.is_rejected() {
                account.forget_view();
            }
        }
        self.backend.progress.send_replace(());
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
        self.publish(plan);
        for account in self.backend.accounts() {
            account.set_view(views.remove(&account.id), rules.as_of);
        }
        self.backend.progress.send_replace(());
        self.backend.resync.notify_one();
        self.state.indexer.changed.send_replace(());
        self.connect(&accounts);
    }

    fn publish(&self, plan: Plan) {
        let before = self.backend.plan();
        let added = |key: &CopyKey| !before.iter().any(|planned| planned.key == *key);
        let mut new = plan.iter().filter(|planned| added(&planned.key)).peekable();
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
        let mut copies = self
            .backend
            .copies
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        copies.retain(|key, _| plan.iter().any(|planned| planned.key == *key));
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
    fn connect(&mut self, accounts: &[Arc<Account>]) {
        let plan = self.backend.plan();
        let listens = |account: &&Arc<Account>| {
            let reads = plan.iter().any(|planned| planned.reader.id == account.id);
            reads || account.is_active()
        };
        let wanted: Vec<_> = accounts.iter().filter(listens).collect();
        self.connections.retain(|_, connection| {
            let mut wanted = wanted.iter();
            wanted.any(|account| Arc::ptr_eq(account, &connection.account))
        });
        for account in wanted {
            let connection = self.connections.entry(account.id.clone());
            connection.or_insert_with(|| {
                let (backend, report) = (Arc::clone(&self.backend), self.report.clone());
                let (state, account) = (self.state.clone(), Arc::clone(account));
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
    loop {
        let began = Instant::now();
        let session = account.session();
        let refused = listen(&backend.server, &session, |event| {
            let _ = report.send((Arc::clone(&account), event));
        });
        if refused.await {
            // Something in between may just not know WebSockets.
            let _ = own_settings(&state, &backend.server, &account).await;
            if account.is_rejected() {
                return;
            }
        }
        if began.elapsed() > MAX_RECONNECT_AFTER {
            pause = RECONNECT_AFTER;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_RECONNECT_AFTER);
    }
}
