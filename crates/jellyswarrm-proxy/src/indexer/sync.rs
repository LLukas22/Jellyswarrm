//! Keep the copies of one backend up to date with as few requests as possible.
//!
//! A library is read from start to end once. After that a change costs two
//! requests per library it is in: one for the items saved since the last look,
//! one for how many there are. The count shows whether something is missing or
//! was removed without a word, and only then the library is read again. One more
//! makes sure that the account that asked may still speak for the others.
//!
//! What to look at comes from [`super::follow`], which hears Jellyfin's
//! announcements, and from clients that change something through the proxy.
//!
//! After a restart, a copy comes from [`super::disk`] and is brought up to date
//! in the same way before anybody reads it.
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, PoisonError,
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use futures_util::{stream, StreamExt};
use jellyswarrm_catalog::CREDITS_SOURCES;
use jellyswarrm_index::{
    access::{CopyKey, Source, View, DIRECTORIES},
    LibraryCopy, Reach, DIRECTORY_FIELDS, FIELDS, PRIVATE_TYPES,
};

use super::{
    account::{Account, Topic},
    blocking,
    copy::{ScanBatch, SourceCopy},
    disk::Disk,
    get, lock, patient_timeout,
    plan::{self, Planned},
    scan::counts_rows,
    socket::LibraryChange,
    wait, Backend, CopyState, ItemId, TICK,
};
use crate::{
    error::ApplicationError, media::storage::ReconciliationGeneration, protocol::url::remove_query,
    services::Services, upstream::execute_json_request,
};

/// Jellyfin announces one change to each of its connections, one by one.
const SETTLE: Duration = wait(1);
/// While nobody uses the backend, changes can wait and be read together.
const SETTLE_IDLE: Duration = Duration::from_secs(300);
/// Reading a list of people or genres again is only worth it now and then.
const DIRECTORY_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// A library scan of the backend can be half way through. Count again after it.
const RECOUNT_AFTER: Duration = wait(60);
const RETRY_AFTER: Duration = wait(60);
const MAX_RETRY_AFTER: Duration = wait(3600);
/// Changes that were being saved during the last look.
const OVERLAP: TimeDelta = TimeDelta::seconds(10);
/// How long to rely on the measured difference to the backend's clock.
const CLOCK_INTERVAL: Duration = Duration::from_secs(3600);
/// Saving a copy writes all of it, however little changed. It only spares reading
/// the library again after a restart, and the backend is then asked for what
/// it lacks.
const SAVE_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// After this many reads in a row took too long, nobody waits for the rest.
const MAX_TIMEOUTS: u32 = 2;
/// How long to leave the backend alone after one. It still works on what nobody waits
/// for any more.
const REST: Duration = wait(60);
/// Accounts whose own items are read at the same time. Libraries are read one by one.
const CONCURRENT_ACCOUNTS: usize = 3;

/// What has to be looked at next.
#[derive(Default)]
pub(super) struct Pending {
    copies: HashSet<CopyKey>,
    removed: HashSet<ItemId>,
    /// Announced without telling which library they are in.
    unknown: HashSet<ItemId>,
    since: Option<Instant>,
    /// A client waits for this.
    urgent: bool,
    /// The last client write in here.
    write: u64,
    /// Items that turned out to be in no library, such as the folder that
    /// holds the playlists. Their next announcement says nothing new.
    foreign: HashSet<ItemId>,
}

impl Backend {
    /// Take in what the connection of `account` announced. Returns whether
    /// there can be new libraries, or some are gone.
    pub(super) fn library_announced(&self, account: &Account, change: &LibraryChange) -> bool {
        let Some(view) = account.view() else {
            return false;
        };
        let ids = |ids: &[String]| ids.iter().map(|id| ItemId::new(id)).collect::<Vec<_>>();
        let mut removed = ids(&change.removed);
        let mut named = ids(&change.updated);
        // New items are unknown. Where they went usually is not.
        let libraries = match change.added.is_empty() {
            true => Vec::new(),
            false => ids(&change.libraries),
        };
        if libraries.is_empty() || !libraries.iter().all(|id| view.is_library(*id)) {
            let parents = Some(&change.parents).filter(|parents| !parents.is_empty());
            named.extend(ids(parents.unwrap_or(&change.added)));
        }
        let folders = [&change.updated, &change.parents, &change.emptied];
        let mut folders = folders.into_iter().flatten().map(|id| ItemId::new(id));
        let libraries_changed = folders.any(|id| view.is_root(id));
        named.retain(|id| !view.is_root(*id));
        // A client may have removed it through the proxy, so that no copy
        // knows it any more. Only a removed library is news then.
        removed.retain(|id| view.is_library(*id) || self.copies_know(*id));
        named.extend(&removed);
        let visible: Vec<_> = self
            .copies()
            .iter()
            .filter(|(key, _)| view.uses(key))
            .filter_map(|(key, state)| match state {
                CopyState::Ready(copy) => Some((key.clone(), Some(Arc::clone(copy)))),
                // It may already have read past the change.
                CopyState::Reading => Some((key.clone(), None)),
                CopyState::Failed => None,
            })
            .filter(|(key, _)| !matches!(key.source, Source::Directory(_)))
            .collect();
        let mut pending = lock(&self.pending);
        let mut unknown: Vec<_> = named
            .iter()
            .filter(|id| !pending.foreign.contains(id))
            .copied()
            .collect();
        let (mut touched, mut rest) = (Vec::new(), Vec::new());
        for (key, copy) in visible {
            let Some(copy) = copy else {
                touched.push(key);
                continue;
            };
            unknown.retain(|id| !copy.data.knows(*id));
            let library = match &key.source {
                Source::Library(id) => Some(ItemId::new(id)),
                _ => None,
            };
            if named.iter().any(|id| copy.data.knows(*id))
                || library.is_some_and(|id| libraries.contains(&id))
            {
                touched.push(key);
            } else {
                rest.push(key);
            }
        }
        // It can be in any of them.
        if !unknown.is_empty() {
            touched.append(&mut rest);
        }
        // Accounts with the same access hear the same. One of them is enough.
        let plan = self.plan();
        let reads = |key: &CopyKey| {
            let mut plan = plan.iter();
            plan.any(|planned| planned.key == *key && planned.reader.id == account.id)
        };
        touched.retain(reads);
        if !touched.is_empty() {
            pending.copies.extend(touched);
            pending.removed.extend(removed);
            pending.unknown.extend(&unknown);
            pending.since.get_or_insert_with(Instant::now);
            drop(pending);
            self.resync.notify_one();
        }
        libraries_changed || !unknown.is_empty()
    }

    /// Look again at everything `account` reads, or at everything.
    pub(super) fn announcements_missed(&self, account: Option<&Account>) {
        let plan = self.plan();
        let read: Vec<_> = plan
            .iter()
            .filter(|planned| account.is_none_or(|account| planned.reader.id == account.id))
            .map(|planned| &planned.key)
            .filter(|key| !matches!(key.source, Source::Directory(_)))
            // The first read waits for the connection.
            .filter(|key| {
                let state = self.copies();
                let state = state.get(key);
                matches!(state, Some(CopyState::Ready(_)))
            })
            .cloned()
            .collect();
        if read.is_empty() {
            return;
        }
        let mut pending = lock(&self.pending);
        pending.copies.extend(read);
        pending.since.get_or_insert_with(Instant::now);
        drop(pending);
        self.resync.notify_one();
    }

    /// A client of `account` changed the library.
    pub(super) fn expect_changes(&self, account: &Account, removed: impl Iterator<Item = ItemId>) {
        let Some(view) = account.view() else {
            return;
        };
        let removed: Vec<_> = removed.collect();
        // What is deleted is gone for everyone, whatever they may see.
        let holds_removed = |key: &CopyKey| {
            let copy = self.copy(key);
            copy.is_some_and(|copy| removed.iter().any(|id| copy.data.knows(*id)))
        };
        let plan = self.plan();
        let keys = plan.iter().map(|planned| &planned.key);
        let affected: Vec<_> = keys
            .filter(|key| !matches!(key.source, Source::Directory(_)))
            .filter(|key| view.uses(key) || holds_removed(key))
            .cloned()
            .collect();
        let mut pending = lock(&self.pending);
        pending.copies.extend(affected);
        pending.removed.extend(removed);
        pending.since.get_or_insert_with(Instant::now);
        pending.urgent = true;
        pending.write += 1;
        account.wrote(pending.write);
        drop(pending);
        self.resync.notify_one();
    }

    /// The account changed something that its copies do not reflect yet.
    pub(super) fn is_behind(&self, account: &Account) -> bool {
        account.last_write() > self.reflected.load(Ordering::Acquire)
    }

    fn is_listening(&self, account: &str) -> bool {
        let accounts = self.accounts.read().unwrap_or_else(PoisonError::into_inner);
        accounts
            .get(account)
            .is_some_and(|account| account.is_connected())
    }

    /// Whether a copy lists the item, or lists something in it.
    fn copies_know(&self, id: ItemId) -> bool {
        let copies = self.copies();
        let mut copies = copies.values().filter_map(CopyState::ready);
        copies.any(|copy| copy.data.knows(id))
    }

    /// Replace a copy, and tell everyone who uses it.
    fn publish(&self, key: &CopyKey, state: CopyState) {
        // The plan can have changed since it was asked for.
        if !self.plan().iter().any(|planned| planned.key == *key) {
            return;
        }
        let mut copies = self.copies.write().unwrap_or_else(PoisonError::into_inner);
        copies.insert(key.clone(), state);
        drop(copies);
        let topic = match key.source {
            Source::Library(_) | Source::Own => Topic::Items,
            Source::Directory(_) => Topic::Directories,
        };
        for account in self.accounts() {
            if account.view().is_some_and(|view| view.uses(key)) {
                account.changed(topic);
            }
        }
    }
}

pub(super) async fn run(state: Services, backend: Arc<Backend>, disk: Option<Arc<Disk>>) {
    let mut sync = Sync {
        state,
        backend,
        disk,
        tracks: HashMap::new(),
        clock: None,
        timeouts: 0,
        rests_until: None,
    };
    loop {
        sync.wait().await;
        sync.pass().await;
    }
}

struct Sync {
    state: Services,
    backend: Arc<Backend>,
    disk: Option<Arc<Disk>>,
    tracks: HashMap<CopyKey, Track>,
    /// How far the backend's clock is ahead, and when that was measured.
    clock: Option<(TimeDelta, Instant)>,
    /// How many reads in a row took too long.
    timeouts: u32,
    /// Nothing is read for everybody until then.
    rests_until: Option<Instant>,
}

/// What is known about the state of one copy.
#[derive(Clone, Default)]
struct Track {
    /// The account that reads it.
    reader: String,
    /// Look at it then, even if nothing is announced.
    due: Option<Instant>,
    looked: Option<Instant>,
    /// When it was last read from start to end.
    read: Option<DateTime<Utc>>,
    /// Everything the backend saved until then is in.
    until: DateTime<Utc>,
    /// Items the backend has more than the copy. Seen twice, it is an error.
    missing: i64,
    failures: u32,
    /// Items that were removed according to an announcement or a client, while
    /// looking failed.
    removed: HashSet<ItemId>,
    /// When to save it, if it changed since the last time.
    save_due: Option<Instant>,
    /// When it was written, or found on disk.
    saved: Option<Instant>,
}

/// The outcome of a look at one copy.
struct Look {
    /// `None` if nothing changed.
    copy: Option<Arc<SourceCopy>>,
    /// `copy` is what was on disk. Nothing was saved since.
    restored: bool,
    /// The copy so far held everything then.
    current: Option<ReconciliationGeneration>,
    track: Track,
    requests: usize,
}

impl Track {
    fn save_soon(&mut self) {
        let due = self.saved.map(|saved| saved + SAVE_INTERVAL);
        self.save_due
            .get_or_insert_with(|| due.unwrap_or_else(Instant::now));
    }

    /// After a restart, a saved copy counts as complete up to `until`. So one
    /// that misses something waits until it has that.
    fn saves_at(&self) -> Option<Instant> {
        self.save_due.filter(|_| self.missing == 0)
    }
}

impl Sync {
    /// When to look at a copy. `None` also while its reader has no login, because there
    /// is nothing to do until the next plan.
    fn due(&self, planned: &Planned) -> Option<Instant> {
        let due = self.tracks.get(&planned.key)?.due;
        let due = due.filter(|_| !planned.reader.is_rejected())?;
        let rests = planned.key.source != Source::Own;
        Some(
            self.rests_until
                .filter(|_| rests)
                .map_or(due, |rests| due.max(rests)),
        )
    }

    async fn wait(&mut self) {
        loop {
            let plan = self.backend.plan();
            let planned = |key: &CopyKey| plan.iter().any(|planned| planned.key == *key);
            self.tracks.retain(|key, _| planned(key));
            for Planned { key, reader, .. } in plan.iter() {
                let track = self.tracks.entry(key.clone()).or_default();
                if self.backend.copy(key).is_none() {
                    // It was dropped meanwhile, and is planned again.
                    track.due.get_or_insert_with(Instant::now);
                }
                if track.reader != reader.id {
                    let before = std::mem::replace(&mut track.reader, reader.id.clone());
                    // Nobody took in what was announced after that one was gone.
                    let missed = !matches!(key.source, Source::Directory(_))
                        && !self.backend.is_listening(&before);
                    if missed || track.read.is_none() || track.failures > 0 {
                        track.due = Some(Instant::now());
                    }
                }
            }
            let settled = {
                let pending = lock(&self.backend.pending);
                let settle = match pending.urgent {
                    true => Duration::ZERO,
                    false if self.backend.is_in_use() => SETTLE,
                    false => SETTLE_IDLE,
                };
                pending.since.map(|since| since + settle)
            };
            let due = plan.iter().filter_map(|planned| self.due(planned));
            let saves = self.tracks.values().filter_map(Track::saves_at);
            let due = due.chain(saves).chain(settled).min();
            if due.is_some_and(|due| due <= Instant::now()) {
                return;
            }
            // Look again even if nothing is due. The backend may be in use now.
            let next = due.map_or(TICK, |due| {
                due.saturating_duration_since(Instant::now()).min(TICK)
            });
            tokio::select! {
                () = tokio::time::sleep(next) => {}
                () = self.backend.resync.notified() => {}
            }
        }
    }

    /// Look at every copy that is due.
    async fn pass(&mut self) {
        let began = Instant::now();
        let pending = {
            let mut pending = lock(&self.backend.pending);
            let foreign = std::mem::take(&mut pending.foreign);
            let write = pending.write;
            std::mem::replace(
                &mut *pending,
                Pending {
                    foreign,
                    write,
                    ..Pending::default()
                },
            )
        };
        let now = Instant::now();
        for key in &pending.copies {
            if let Some(track) = self.tracks.get_mut(key) {
                track.due = Some(now);
            }
        }
        let plan = self.backend.plan();
        let due = plan.iter();
        let due = due.filter(|planned| self.due(planned).is_some_and(|due| due <= now));
        let mut due: Vec<_> = due.cloned().collect();
        // What failed before waits until everything else had its turn, unless there
        // is news.
        let is_retry = |planned: &Planned| {
            self.tracks[&planned.key].failures > 0 && !pending.copies.contains(&planned.key)
        };
        if !due.iter().all(is_retry) {
            due.retain(|planned| !is_retry(planned));
        }
        due.sort_by_key(|planned| self.tracks[&planned.key].due);
        // Clients wait for the libraries. Each directory is as much work for the backend
        // as a library, so they follow one by one, each in its own pass.
        let is_directory = |planned: &Planned| matches!(planned.key.source, Source::Directory(_));
        if due.iter().all(is_directory) {
            due.truncate(1);
        } else {
            due.retain(|planned| !is_directory(planned));
            self.set_clock(&due[0].reader).await;
        }
        let (mut timeouts, mut rests_until) = (self.timeouts, self.rests_until);
        let mut requests = 0;
        let (mut changed, mut restored) = (Vec::new(), Vec::new());
        let mut tracks = Vec::new();
        let mut current = HashSet::new();
        {
            let this = &*self;
            let removed = &pending.removed;
            let timed_out = AtomicBool::new(false);
            let look = |planned: Planned| async move {
                let session = planned.reader.session();
                let look = this.look(&planned, removed).await;
                let look = match look {
                    Ok(look) => this.confirm(&planned, look).await,
                    failed => failed,
                };
                (planned, session, look)
            };
            let (own, shared): (Vec<_>, Vec<_>) = due
                .into_iter()
                .partition(|planned| planned.key.source == Source::Own);
            let own = stream::iter(own.into_iter().map(look)).buffer_unordered(CONCURRENT_ACCOUNTS);
            let goes_on = |_: &Planned| std::future::ready(!timed_out.load(Ordering::Acquire));
            let shared = stream::iter(shared).take_while(goes_on).then(look);
            let mut looks = std::pin::pin!(stream::select(shared, own));
            while let Some((planned, session, look)) = looks.next().await {
                let lost = look.as_ref().is_err_and(ApplicationError::is_unreachable);
                this.backend.unreachable.store(lost, Ordering::Release);
                // An account's own items tell nothing about the libraries.
                if planned.key.source != Source::Own {
                    let is_timeout = look.as_ref().is_err_and(ApplicationError::is_timeout);
                    timeouts = if is_timeout { timeouts + 1 } else { 0 };
                    if is_timeout {
                        timed_out.store(true, Ordering::Release);
                        rests_until = Some(Instant::now() + REST);
                    }
                    if is_timeout && timeouts >= MAX_TIMEOUTS {
                        let is_shared = |planned: &Planned| planned.key.source != Source::Own;
                        this.backend.give_up_unread(is_shared);
                    }
                }
                let track = match look {
                    Ok(mut look) => {
                        requests += look.requests;
                        current.insert(planned.key.clone());
                        if let Some(copy) = look.copy {
                            if look.restored {
                                restored.push(format!("{} ({})", planned.name, copy.data.len()));
                            } else {
                                changed.push((planned.clone(), copy.data.len()));
                                // An account's own items are read again when
                                // it comes back.
                                if this.disk.is_some() && planned.key.source != Source::Own {
                                    look.track.save_soon();
                                }
                            }
                            this.backend.publish(&planned.key, CopyState::Ready(copy));
                        } else if let Some(as_of) = look.current {
                            let copy = this.backend.copy(&planned.key);
                            copy.inspect(|copy| copy.is_current(as_of));
                        }
                        look.track
                    }
                    Err(error) => {
                        planned.reader.note_failure(session, &error);
                        let is_refused = error.is_rejected_login();
                        let write = pending
                            .copies
                            .contains(&planned.key)
                            .then_some(pending.write);
                        this.failed(&planned, &error, is_refused, removed, write)
                    }
                };
                tracks.push((planned.key, track));
                this.backend.progress.send_replace(());
                this.state.indexer.changed.send_replace(());
            }
        }
        self.timeouts = timeouts;
        self.rests_until = rests_until;
        // What has no login, or did not get its turn, is looked at later.
        let reflected = self.backend.reflected.load(Ordering::Acquire);
        let is_looked_at = |key: &CopyKey| tracks.iter().any(|(looked, _)| looked == key);
        for key in pending.copies.iter().filter(|key| !is_looked_at(key)) {
            if let Some(track) = self.tracks.get_mut(key) {
                track.removed.extend(&pending.removed);
            }
            if pending.write > reflected {
                let copy = self.backend.copy(key);
                copy.inspect(|copy| copy.missed(reflected + 1));
            }
        }
        self.tracks.extend(tracks);
        if !restored.is_empty() {
            tracing::info!(
                server = %self.backend.server.name,
                copies = restored.join(", "),
                elapsed_ms = began.elapsed().as_millis(),
                "Loaded the library index from disk"
            );
        }
        if !changed.is_empty() {
            let libraries: Vec<_> = changed
                .iter()
                .map(|(planned, _)| &planned.key)
                .filter(|key| matches!(key.source, Source::Library(_)))
                .collect();
            if !libraries.is_empty() {
                self.libraries_changed(&libraries);
            }
            let copies: Vec<_> = changed
                .iter()
                .map(|(planned, items)| format!("{} ({items})", planned.name))
                .collect();
            tracing::info!(
                server = %self.backend.server.name,
                copies = copies.join(", "),
                requests,
                elapsed_ms = began.elapsed().as_millis(),
                "Updated the library index"
            );
        } else if requests > 0 {
            tracing::debug!(server = %self.backend.server.name, requests, "The library index is up to date");
        }
        // What was not looked at may still turn out to hold them.
        if pending.copies.is_subset(&current) {
            let foreign = pending.unknown.into_iter();
            let foreign: Vec<_> = foreign
                .filter(|id| !self.backend.copies_know(*id))
                .collect();
            lock(&self.backend.pending).foreign.extend(foreign);
        }
        self.backend
            .reflected
            .store(pending.write, Ordering::Release);
        let mut looked = self
            .tracks
            .iter()
            .filter(|(key, _)| !matches!(key.source, Source::Directory(_)))
            .map(|(_, track)| track.looked.filter(|_| track.failures == 0));
        let oldest = looked.try_fold(began, |oldest, looked| Some(oldest.min(looked?)));
        *lock(&self.backend.checked) = oldest;
        self.backend.progress.send_replace(());
        self.state.indexer.changed.send_replace(());
        self.save_copies().await;
    }

    /// Compare one copy with the backend, or read it for the first time.
    async fn look(
        &self,
        planned: &Planned,
        removed: &HashSet<ItemId>,
    ) -> Result<Look, ApplicationError> {
        let Planned { key, reader, .. } = planned;
        let mut track = self.tracks.get(key).cloned().unwrap_or_default();
        // Listen before reading, so that no change falls between the two. If
        // that takes too long, look once more afterwards. Do not try what fails
        // for others.
        let hopeless = !reader.is_connected() && self.backend.connection_failure().is_some();
        // Directories are never announced.
        let missed = track.read.is_none()
            && !matches!(key.source, Source::Directory(_))
            && (hopeless || !reader.await_connection().await);
        let mut copy = self.backend.copy(key);
        let restored = match track.read {
            None if key.source != Source::Own => self.restore(key).await,
            _ => None,
        };
        if let Some((reach, restored)) = &restored {
            track.read = Some(reach.read);
            track.until = reach.until;
            copy = Some(Arc::clone(restored));
        }
        let removed = &(removed | &track.removed);
        let track = Track {
            due: missed.then(|| Instant::now() + RECOUNT_AFTER),
            looked: Some(Instant::now()),
            failures: 0,
            removed: HashSet::new(),
            ..track
        };
        let max_age = self.state.indexer.settings.max_age.max(CLOCK_INTERVAL);
        let is_recent =
            |read: DateTime<Utc>| (self.now() - read).to_std().is_ok_and(|age| age < max_age);
        let current = copy.filter(|_| track.read.is_some_and(is_recent));
        let mut look = match (&key.source, current) {
            (Source::Library(id), Some(copy)) => {
                let restored = restored.is_some();
                self.update(planned, id, &copy, removed, track, restored)
                    .await?
            }
            (Source::Library(id), None) => self.read_library(planned, id, track).await?,
            (Source::Directory(path), copy) => {
                let parameter = DIRECTORIES.iter().find(|(name, _)| name == path);
                let parameter = parameter.and_then(|(_, parameter)| *parameter);
                let timeout = patient_timeout(&self.state).await;
                let request = || {
                    let mut query = vec![("Fields", DIRECTORY_FIELDS), ("SortBy", "SortName")];
                    query.extend(parameter);
                    let mut request = get(&reader.session(), &self.backend.server, path, &query);
                    *request.timeout_mut() = Some(timeout);
                    request
                };
                match copy {
                    Some(copy)
                        if counts_rows(request().url())
                            && self.count(request()).await? == copy.data.len() =>
                    {
                        Look {
                            copy: None,
                            restored: false,
                            current: None,
                            track,
                            requests: 1,
                        }
                    }
                    copy => self.read(request(), copy, track).await?,
                }
            }
            (Source::Own, copy) => {
                let query = [
                    ("Recursive", "true"),
                    ("IncludeItemTypes", PRIVATE_TYPES),
                    ("Fields", FIELDS),
                    ("SortBy", "SortName"),
                ];
                let mut request = get(&reader.session(), &self.backend.server, "Items", &query);
                *request.timeout_mut() = Some(patient_timeout(&self.state).await);
                self.read(request, copy, track).await?
            }
        };
        if let Some((reach, restored)) = restored {
            // If it had to be read again, so would the next start without a new file.
            if look.track.read == Some(reach.read) {
                look.track.saved = Some(Instant::now());
            }
            if look.copy.is_none() {
                look.copy = Some(restored);
                look.restored = true;
            }
        }
        Ok(look)
    }

    /// The copy that an earlier run saved. It is still to be compared.
    async fn restore(&self, key: &CopyKey) -> Option<(Reach, Arc<SourceCopy>)> {
        let disk = Arc::clone(self.disk.as_ref()?);
        let storage = &self.state.media_storage;
        let as_of = storage.begin_media_reconciliation().await.ok()?;
        let (backend, key) = (Arc::clone(&self.backend), key.clone());
        let store = Arc::clone(&self.state.indexer.store);
        let saved = blocking(move || disk.load(&backend, &key, &store, as_of)).await;
        saved.ok()?.map(|(reach, copy)| (reach, Arc::new(copy)))
    }

    /// The copy is for everybody with the access its reader had when the plan
    /// was drawn. Make sure that this is still what the reader has: Jellyfin
    /// can announce a new access late or not at all.
    async fn confirm(&self, planned: &Planned, mut look: Look) -> Result<Look, ApplicationError> {
        let key = &planned.key;
        let differs = look.copy.is_some() || look.track.missing != 0;
        if !differs || key.source == Source::Own {
            return Ok(look);
        }
        if look
            .copy
            .as_ref()
            .is_some_and(|copy| !copy.data.is_shareable())
        {
            return Err(ApplicationError::InvalidUpstreamPayload(
                "a shared library contains account-specific items",
            ));
        }
        self.check_reader(planned).await?;
        look.requests += 1;
        Ok(look)
    }

    /// Fails if the reader cannot sign in any more, or sees something else than
    /// those it reads for. Another plan is on its way then.
    async fn check_reader(&self, planned: &Planned) -> Result<(), ApplicationError> {
        if plan::may_read(&self.state, &self.backend.server, planned).await? {
            return Ok(());
        }
        self.backend.replan.notify_one();
        Err(ApplicationError::Conflict("the reader has another access"))
    }

    /// Read a short list from start to end, and compare it with the copy so far.
    async fn read(
        &self,
        request: reqwest::Request,
        before: Option<Arc<SourceCopy>>,
        track: Track,
    ) -> Result<Look, ApplicationError> {
        let batch = ScanBatch::read(&self.state, &self.backend.server, request).await?;
        let requests = batch.requests;
        let as_of = batch.as_of;
        let (copy, is_same) = blocking(move || {
            let copy = batch.finish(None);
            let is_same = before.is_some_and(|before| before.data.is_same(&copy.data));
            (copy, is_same)
        })
        .await?;
        if is_same {
            return Ok(Look {
                copy: None,
                restored: false,
                current: Some(as_of),
                track,
                requests,
            });
        }
        Ok(Look {
            copy: Some(copy),
            restored: false,
            current: None,
            track: Track {
                read: Some(self.now()),
                ..track
            },
            requests,
        })
    }

    async fn library(&self, planned: &Planned, id: &str) -> reqwest::Request {
        let mut fields = FIELDS.to_owned();
        if planned.has_movies {
            fields = format!("{FIELDS},{CREDITS_SOURCES}");
        }
        let query = [
            ("ParentId", id),
            ("ExcludeItemTypes", PRIVATE_TYPES),
            ("Recursive", "true"),
            ("CollapseBoxSetItems", "false"),
            ("Fields", &fields),
            ("SortBy", "SortName"),
        ];
        let session = planned.reader.session();
        let mut request = get(&session, &self.backend.server, "Items", &query);
        *request.timeout_mut() = Some(patient_timeout(&self.state).await);
        request
    }

    async fn read_library(
        &self,
        planned: &Planned,
        id: &str,
        track: Track,
    ) -> Result<Look, ApplicationError> {
        // Reading everything for nothing would be a lot of work for the backend.
        self.check_reader(planned).await?;
        let until = self.now();
        let request = self.library(planned, id).await;
        let batch = ScanBatch::read(&self.state, &self.backend.server, request).await?;
        let mut grouped = self.library(planned, id).await;
        remove_query(grouped.url_mut(), &["CollapseBoxSetItems"]);
        let grouped = self.count(grouped).await?;
        let requests = batch.requests + 2;
        let copy = blocking(move || batch.finish(Some(grouped)));
        Ok(Look {
            copy: Some(copy.await?),
            restored: false,
            current: None,
            track: Track {
                read: Some(until),
                until,
                missing: 0,
                ..track
            },
            requests,
        })
    }

    /// Read what changed in a library since the last look. The proxy did not
    /// run before if it is `restored`.
    async fn update(
        &self,
        planned: &Planned,
        id: &str,
        copy: &Arc<SourceCopy>,
        removed: &HashSet<ItemId>,
        track: Track,
        restored: bool,
    ) -> Result<Look, ApplicationError> {
        let until = self.now();
        let since = (track.until - OVERLAP).to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut changed = self.library(planned, id).await;
        changed
            .url_mut()
            .query_pairs_mut()
            .append_pair("MinDateLastSaved", &since);
        let batch = ScanBatch::read(&self.state, &self.backend.server, changed).await?;
        let count = self.count(self.library(planned, id).await).await?;
        let requests = batch.requests + 1;
        let as_of = batch.as_of;
        let (old, removed) = (Arc::clone(copy), removed.clone());
        let next = blocking(move || old.data.updated(&removed, batch.data)).await?;
        let items = next.as_ref().map_or(copy.data.len(), LibraryCopy::len);
        let missing = count as i64 - items as i64;
        if missing != 0 && (restored || missing == track.missing) {
            tracing::info!(
                server = %self.backend.server.name,
                library = id,
                missing,
                "The library index misses changes. Reading the library again"
            );
            let mut look = self.read_library(planned, id, track).await?;
            look.requests += requests;
            return Ok(look);
        }
        Ok(Look {
            copy: next.map(|data| Arc::new(SourceCopy::new(data, as_of))),
            restored: false,
            current: (missing == 0).then_some(as_of),
            track: Track {
                due: (missing != 0).then(|| Instant::now() + RECOUNT_AFTER),
                until,
                missing,
                ..track
            },
            requests,
        })
    }

    /// How many items a listing has.
    async fn count(&self, mut request: reqwest::Request) -> Result<usize, ApplicationError> {
        #[derive(serde::Deserialize)]
        struct Counted {
            #[serde(rename = "TotalRecordCount")]
            total: usize,
        }
        remove_query(request.url_mut(), &["Fields", "SortBy"]);
        request.url_mut().query_pairs_mut().extend_pairs([
            ("Limit", "1"),
            ("EnableTotalRecordCount", "true"),
            ("EnableImages", "false"),
            ("EnableUserData", "false"),
        ]);
        let permits = self.state.indexer.scan_permits(self.backend.server.id);
        let _permit = permits.acquire().await;
        let counted: Counted = execute_json_request(&self.state.reqwest_client, request).await?;
        Ok(counted.total)
    }

    /// The backend's time. It decides what "saved since" means.
    fn now(&self) -> DateTime<Utc> {
        let ahead = self.clock.map(|(ahead, _)| ahead).unwrap_or_default();
        Utc::now() + ahead
    }

    async fn set_clock(&mut self, reader: &Account) {
        #[derive(serde::Deserialize)]
        struct Clock {
            #[serde(rename = "ResponseTransmissionTime")]
            time: DateTime<Utc>,
        }
        let measured = self.clock.map(|(_, measured)| measured);
        if measured.is_some_and(|measured| measured.elapsed() < CLOCK_INTERVAL) {
            return;
        }
        let request = get(&reader.session(), &self.backend.server, "GetUtcTime", &[]);
        let clock = execute_json_request::<Clock>(&self.state.reqwest_client, request).await;
        if let Ok(clock) = clock {
            self.clock = Some((clock.time - Utc::now(), Instant::now()));
        }
    }

    /// `removed` and the client writes up to `write` are still to be looked at.
    /// The login that was used has ended if it `is_refused`.
    fn failed(
        &self,
        planned: &Planned,
        error: &ApplicationError,
        is_refused: bool,
        removed: &HashSet<ItemId>,
        write: Option<u64>,
    ) -> Track {
        let Planned { key, name, .. } = planned;
        let mut track = self.tracks.get(key).cloned().unwrap_or_default();
        track.removed.extend(removed);
        if is_refused {
            // The backend is fine. Go on as soon as there is another login.
            self.backend.replan.notify_one();
            track.due = Some(Instant::now());
        } else {
            track.failures += 1;
            let pause = RETRY_AFTER * 2u32.saturating_pow(track.failures - 1);
            track.due = Some(Instant::now() + pause.min(MAX_RETRY_AFTER));
        }
        tracing::warn!(
            error = error as &dyn std::error::Error,
            server = %self.backend.server.name,
            copy = name,
            "Could not update the library index"
        );
        let reflected = self.backend.reflected.load(Ordering::Acquire);
        match self.backend.copy(key) {
            Some(copy) if write.is_some_and(|write| write > reflected) => {
                copy.missed(reflected + 1);
            }
            Some(_) => {}
            // Clients wait for the other login, too, unless there is none.
            None if is_refused => {}
            None => self.backend.publish(key, CopyState::Failed),
        }
        track
    }

    /// Directories list who and what the libraries mention.
    fn libraries_changed(&mut self, libraries: &[&CopyKey]) {
        for Planned { key, reader, .. } in self.backend.plan().iter() {
            let mentions = |view: Arc<View>| libraries.iter().any(|library| view.uses(library));
            let mentions = reader.view().is_some_and(mentions);
            if !mentions || !matches!(key.source, Source::Directory(_)) {
                continue;
            }
            if let Some(track) = self.tracks.get_mut(key) {
                let looked = track.looked.unwrap_or_else(Instant::now);
                track.due.get_or_insert(looked + DIRECTORY_INTERVAL);
            }
        }
    }

    /// Keep what changed for the next start.
    async fn save_copies(&mut self) {
        let Some(disk) = &self.disk else {
            return;
        };
        let now = Instant::now();
        let mut copies = Vec::new();
        for (key, track) in &mut self.tracks {
            if track.saves_at().is_none_or(|due| due > now) {
                continue;
            }
            track.save_due = None;
            track.saved = Some(now);
            if let (Some(copy), Some(read)) = (self.backend.copy(key), track.read) {
                let until = track.until;
                copies.push((key.clone(), copy, Reach { read, until }));
            }
        }
        if copies.is_empty() {
            return;
        }
        let Ok(newest) = self.state.media_storage.newest_item().await else {
            return;
        };
        let (disk, backend) = (Arc::clone(disk), Arc::clone(&self.backend));
        let saved = blocking(move || {
            for (key, copy, reach) in copies {
                if let Err(error) = disk.save(&backend, &key, &copy, reach, newest) {
                    let (server, items) = (&backend.server.name, copy.data.len());
                    tracing::warn!(%server, items, "Could not save a library to disk: {error}");
                }
            }
            disk.retain_planned(&backend);
        });
        let _ = saved.await;
    }
}
