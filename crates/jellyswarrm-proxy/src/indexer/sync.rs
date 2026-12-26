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
    sync::{atomic::Ordering, Arc, PoisonError},
    time::{Duration, Instant},
};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use futures_util::StreamExt;
use jellyswarrm_index::{
    access::{CopyKey, Source, View, DIRECTORIES},
    LibraryCopy, Reach, FIELDS, PRIVATE_TYPES,
};

use super::{
    account::{Account, Topic},
    blocking,
    copy::{ScanBatch, SourceCopy},
    disk::Disk,
    get, lock,
    plan::{self, Planned},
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
/// Saving a copy or the statistics writes all of it. After a restart, the
/// backend is asked for what a saved copy lacks.
const SAVE_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Copies that are read at the same time.
const CONCURRENT_COPIES: usize = 3;
/// Share of the cache budget the copies may take. The rest is for listings.
const BUDGET_SHARE: usize = 2;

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
                CopyState::TooLarge => Some((key.clone(), None)),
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
                matches!(state, Some(CopyState::Ready(_) | CopyState::TooLarge))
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
        statistics_due: None,
        statistics_saved: None,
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
    /// When to save the statistics, if a library changed since.
    statistics_due: Option<Instant>,
    statistics_saved: Option<Instant>,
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
    async fn wait(&mut self) {
        loop {
            let plan = self.backend.plan();
            let planned = |key: &CopyKey| plan.iter().any(|planned| planned.key == *key);
            self.tracks.retain(|key, _| planned(key));
            for Planned { key, reader, .. } in plan.iter() {
                let track = self.tracks.entry(key.clone()).or_default();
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
            let tracks = self.tracks.values();
            let due = tracks
                .flat_map(|track| [track.due, track.saves_at()])
                .flatten();
            let due = due.chain(settled).chain(self.statistics_due).min();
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
        let is_due = |key: &CopyKey| {
            let track = self.tracks.get(key);
            track.is_some_and(|track| track.due.is_some_and(|due| due <= now))
        };
        let plan = self.backend.plan();
        let due = plan.iter().filter(|planned| is_due(&planned.key));
        let mut due: Vec<_> = due.cloned().collect();
        if !due.is_empty() {
            self.set_clock(&due[0].reader).await;
        }
        // Libraries first: clients wait for them.
        due.sort_by_key(|planned| matches!(planned.key.source, Source::Directory(_)));
        let mut requests = 0;
        let (mut changed, mut restored) = (Vec::new(), Vec::new());
        let mut tracks = Vec::new();
        {
            let this = &*self;
            let removed = &pending.removed;
            let looks = due.into_iter().map(|planned: Planned| async move {
                let session = planned.reader.session();
                let look = this.look(&planned.key, &planned.reader, removed).await;
                let look = match look {
                    Ok(look) => this.confirm(&planned, look).await,
                    failed => failed,
                };
                (planned, session, look)
            });
            let looks = futures_util::stream::iter(looks).buffer_unordered(CONCURRENT_COPIES);
            let mut looks = std::pin::pin!(looks);
            while let Some((planned, session, look)) = looks.next().await {
                let track = match look {
                    Ok(mut look) => {
                        requests += look.requests;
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
                            this.keep(&planned, copy).await;
                        } else if let Some(as_of) = look.current {
                            let copy = this.backend.copy(&planned.key);
                            copy.inspect(|copy| copy.is_current(as_of));
                        }
                        look.track
                    }
                    Err(error) => {
                        planned.reader.note_failure(session, &error);
                        let write = pending
                            .copies
                            .contains(&planned.key)
                            .then_some(pending.write);
                        this.failed(&planned, &error, removed, write)
                    }
                };
                tracks.push((planned.key, track));
                this.backend.progress.send_replace(());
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
        let foreign = pending.unknown.into_iter();
        let foreign: Vec<_> = foreign
            .filter(|id| !self.backend.copies_know(*id))
            .collect();
        lock(&self.backend.pending).foreign.extend(foreign);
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
        self.save_statistics().await;
        self.save_copies().await;
    }

    /// Compare one copy with the backend, or read it for the first time.
    async fn look(
        &self,
        key: &CopyKey,
        reader: &Arc<Account>,
        removed: &HashSet<ItemId>,
    ) -> Result<Look, ApplicationError> {
        let mut track = self.tracks.get(key).cloned().unwrap_or_default();
        let too_large = matches!(self.backend.copies().get(key), Some(CopyState::TooLarge));
        if too_large {
            // Whoever lists it has to read it. Only tell that it changed.
            self.backend.publish(key, CopyState::TooLarge);
            return Ok(Look {
                copy: None,
                restored: false,
                current: None,
                track: Track {
                    due: None,
                    looked: Some(Instant::now()),
                    ..track
                },
                requests: 0,
            });
        }
        // Listen before reading, so that no change falls between the two. If
        // that takes too long, look once more afterwards.
        let missed = track.read.is_none() && !reader.await_connection().await;
        let mut copy = self.backend.copy(key);
        let restored = match track.read {
            None => self.restore(key).await,
            Some(_) => None,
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
                self.update(reader, id, &copy, removed, track).await?
            }
            (Source::Library(id), None) => self.read_library(reader, id, track).await?,
            (Source::Directory(path), copy) => {
                let parameter = DIRECTORIES.iter().find(|(name, _)| name == path);
                let parameter = parameter.and_then(|(_, parameter)| *parameter);
                let request = |fields| {
                    let mut query = vec![("Fields", fields), ("SortBy", "SortName")];
                    query.extend(parameter);
                    get(&reader.session(), &self.backend.server, path, &query)
                };
                match copy {
                    Some(copy) if self.count(request("")).await? == copy.data.len() => Look {
                        copy: None,
                        restored: false,
                        current: None,
                        track,
                        requests: 1,
                    },
                    _ => self.read(request(FIELDS), track).await?,
                }
            }
            (Source::Own, _) => {
                let query = [
                    ("Recursive", "true"),
                    ("IncludeItemTypes", PRIVATE_TYPES),
                    ("Fields", FIELDS),
                    ("SortBy", "SortName"),
                ];
                let request = get(&reader.session(), &self.backend.server, "Items", &query);
                self.read(request, track).await?
            }
        };
        if let (None, Some((_, restored))) = (&look.copy, restored) {
            look.copy = Some(restored);
            look.restored = true;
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
        let Planned { key, reader, .. } = planned;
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
        let server = &self.backend.server;
        if !plan::may_read(&self.state, server, reader, key).await? {
            self.backend.replan.notify_one();
            return Err(ApplicationError::Conflict("the reader has another access"));
        }
        look.requests += 1;
        Ok(look)
    }

    async fn read(
        &self,
        request: reqwest::Request,
        track: Track,
    ) -> Result<Look, ApplicationError> {
        let batch = ScanBatch::read(&self.state, &self.backend.server, request).await?;
        let requests = batch.requests;
        Ok(Look {
            copy: Some(blocking(move || batch.finish(None)).await?),
            restored: false,
            current: None,
            track: Track {
                read: Some(self.now()),
                ..track
            },
            requests,
        })
    }

    fn library(&self, reader: &Account, id: &str) -> reqwest::Request {
        let query = [
            ("ParentId", id),
            ("ExcludeItemTypes", PRIVATE_TYPES),
            ("Recursive", "true"),
            ("CollapseBoxSetItems", "false"),
            ("Fields", FIELDS),
            ("SortBy", "SortName"),
        ];
        get(&reader.session(), &self.backend.server, "Items", &query)
    }

    async fn read_library(
        &self,
        reader: &Account,
        id: &str,
        track: Track,
    ) -> Result<Look, ApplicationError> {
        let until = self.now();
        let request = self.library(reader, id);
        let batch = ScanBatch::read(&self.state, &self.backend.server, request).await?;
        let mut grouped = self.library(reader, id);
        remove_query(grouped.url_mut(), &["CollapseBoxSetItems"]);
        let grouped = self.count(grouped).await?;
        let requests = batch.requests + 1;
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

    /// Read what changed in a library since the last look.
    async fn update(
        &self,
        reader: &Account,
        id: &str,
        copy: &Arc<SourceCopy>,
        removed: &HashSet<ItemId>,
        track: Track,
    ) -> Result<Look, ApplicationError> {
        let until = self.now();
        let since = (track.until - OVERLAP).to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut changed = self.library(reader, id);
        changed
            .url_mut()
            .query_pairs_mut()
            .append_pair("MinDateLastSaved", &since);
        let batch = ScanBatch::read(&self.state, &self.backend.server, changed).await?;
        let count = self.count(self.library(reader, id)).await?;
        let requests = batch.requests + 1;
        let as_of = batch.as_of;
        let (old, removed) = (Arc::clone(copy), removed.clone());
        let next = blocking(move || old.data.updated(&removed, batch.data)).await?;
        let items = next.as_ref().map_or(copy.data.len(), LibraryCopy::len);
        let missing = count as i64 - items as i64;
        if missing != 0 && missing == track.missing {
            tracing::info!(
                server = %self.backend.server.name,
                library = id,
                missing,
                "The library index misses changes. Reading the library again"
            );
            let mut look = self.read_library(reader, id, track).await?;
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
    fn failed(
        &self,
        planned: &Planned,
        error: &ApplicationError,
        removed: &HashSet<ItemId>,
        write: Option<u64>,
    ) -> Track {
        let Planned { key, name, reader } = planned;
        if reader.is_rejected() {
            self.backend.replan.notify_one();
        }
        let mut track = self.tracks.get(key).cloned().unwrap_or_default();
        track.failures += 1;
        track.removed.extend(removed);
        let pause = RETRY_AFTER * 2u32.saturating_pow(track.failures - 1);
        track.due = Some(Instant::now() + pause.min(MAX_RETRY_AFTER));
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
            None => self.backend.publish(key, CopyState::Failed),
        }
        track
    }

    /// Use `copy` from now on, if there is room for it.
    async fn keep(&self, planned: &Planned, copy: Arc<SourceCopy>) {
        let indexer = &self.state.indexer;
        let _admission = indexer.admission.lock().await;
        let previous = self.backend.copy(&planned.key);
        let mut copies = indexer.copies();
        copies.retain(|other| !previous.as_ref().is_some_and(|p| Arc::ptr_eq(p, other)));
        copies.push(Arc::clone(&copy));
        let bytes = blocking(move || {
            LibraryCopy::joint_bytes(copies.iter().map(|copy| copy.data.as_ref()))
        })
        .await;
        let bytes = bytes.unwrap_or(usize::MAX);
        let budget = usize::try_from(indexer.settings.max_bytes).unwrap_or(usize::MAX);
        let state = if bytes > budget / BUDGET_SHARE {
            tracing::warn!(
                server = %self.backend.server.name,
                copy = planned.name,
                items = copy.data.len(),
                bytes,
                budget = budget / BUDGET_SHARE,
                "The catalog cache is too small for this library. Its listings are read from the backend"
            );
            CopyState::TooLarge
        } else {
            copy.data.items().mark_cached();
            CopyState::Ready(copy)
        };
        self.backend.publish(&planned.key, state);
        if let Some(previous) = previous {
            previous.data.items().unmark_cached();
        }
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
        let saved = self.statistics_saved;
        let due = saved.map_or_else(Instant::now, |saved| saved + SAVE_INTERVAL);
        self.statistics_due.get_or_insert(due);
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

    /// The statistics count what the libraries hold for anyone.
    async fn save_statistics(&mut self) {
        if self.statistics_due.is_none_or(|due| due > Instant::now()) {
            return;
        }
        self.statistics_due = None;
        let plan = self.backend.plan();
        let mut libraries = plan
            .iter()
            .filter(|planned| matches!(planned.key.source, Source::Library(_)));
        // Without all of them, titles would seem to be gone. The one that is
        // missing gets here again.
        let Some(libraries): Option<Vec<_>> =
            libraries.try_fold(Vec::new(), |mut libraries, planned| {
                libraries.push(self.backend.copy(&planned.key)?);
                Some(libraries)
            })
        else {
            return;
        };
        let items = blocking(move || {
            let mut seen = HashSet::new();
            let mut items = Vec::new();
            for library in libraries {
                let mut indexed = library.indexed_items()?;
                indexed.retain(|item| seen.insert(item.id().to_owned()));
                items.append(&mut indexed);
            }
            Ok::<_, ApplicationError>(items)
        });
        let server = &self.backend.server;
        let saved = match items.await.and_then(|items| items) {
            Ok(items) => {
                let saved = self.state.statistics.save_index(server.id, items).await;
                saved.map_err(|error| error.to_string())
            }
            Err(error) => Err(error.to_string()),
        };
        match saved {
            Ok(()) => self.statistics_saved = Some(Instant::now()),
            Err(error) => {
                tracing::warn!(error, server = %server.name, "Could not update library statistics");
            }
        }
    }
}
