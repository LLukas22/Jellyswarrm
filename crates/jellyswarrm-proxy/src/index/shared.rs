//! Listings that everybody with the same access shares.
//!
//! What a library holds does not depend on who looks at it. A listing that the
//! library index holds completely is therefore built once, as somebody gets it
//! who never touched any of its items. [`Viewed`] is the little that one viewer
//! adds: what they did with some of the items. It is worked out when they come to
//! look, and again after they did something else.
//!
//! A viewer gets a shared listing only if they would build exactly the same one:
//! from the same copies, with the same titles merged. Who may read it is checked
//! before, as for any listing.
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::Instant,
};

use futures_util::future::try_join_all;
use jellyswarrm_catalog::{ResponseShape, StoredListing};
use jellyswarrm_index::{Answer, RowMap, Touched};
use jellyswarrm_media::{ItemId, VirtualItemId};
use sha2::{Digest, Sha256};

use crate::{
    error::ApplicationError,
    index::{
        build::{self, Built},
        fetch::{read_answer, Fetched, FetchedSource, Requests, SharedSource},
        merge::{shows_as_matched, MatchedShows, RowReader},
        report::{CatalogReport, FetchOutcome, SourceOutcome},
        snapshots::{InFlight, SnapshotBody, SnapshotResponse},
    },
    indexer::{blocking, Followed},
    media::storage::{Indexed, PublishedInventory, ReconciliationGeneration},
    request::ClientRequest,
    services::Services,
};

/// A listing as somebody gets it who never touched any of its items.
pub(super) struct SharedListing {
    version: Version,
    built: Instant,
    pub(super) listing: StoredListing,
    sources: Vec<Source>,
    rows: RowMap,
    published: Option<Published>,
}

/// Tells shared listings apart.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Version {
    /// Digest of everything that decides what is listed, except for changes.
    identity: [u8; 32],
    /// The last change. Later ones have a higher number.
    change: u64,
}

struct Source {
    items: Arc<Answer>,
    /// What storage knows of the items is from then.
    as_of: ReconciliationGeneration,
}

/// What storage knows of a listing that merges copies.
pub(super) struct Published {
    pub(super) inventory: PublishedInventory,
    /// The merged item of each listed copy that is part of one.
    pub(super) merged: HashMap<ItemId, ItemId>,
    /// The shows that its seasons and episodes were identified by.
    pub(super) shows: MatchedShows,
}

type SharedBuild = Result<Arc<SharedListing>, Arc<ApplicationError>>;

/// The shared listings in use.
pub(super) struct SharedListings {
    known: Mutex<HashMap<[u8; 32], Weak<SharedListing>>>,
    builds: InFlight<SharedBuild>,
}

impl Default for SharedListings {
    fn default() -> Self {
        Self {
            known: Mutex::default(),
            builds: InFlight::new(|error| Err(Arc::new(ApplicationError::Internal(error.into())))),
        }
    }
}

impl SharedListings {
    fn known(&self) -> MutexGuard<'_, HashMap<[u8; 32], Weak<SharedListing>>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, version: Version) -> Option<Arc<SharedListing>> {
        let known = self.known().get(&version.identity)?.upgrade();
        known.filter(|known| known.version == version)
    }

    /// Hand out `listing` from now on, unless there is a later one.
    pub(super) fn insert(&self, listing: &Arc<SharedListing>) {
        let mut known = self.known();
        known.retain(|_, listing| listing.strong_count() > 0);
        let identity = listing.version.identity;
        let other = known.get(&identity).and_then(Weak::upgrade);
        if !other.is_some_and(|other| listing.is_replaced_by(&other)) {
            known.insert(identity, Arc::downgrade(listing));
        }
    }

    pub(super) fn clear(&self) {
        self.known().clear();
    }
}

/// The listing that `requests` ask for, if it can be shared.
pub(super) async fn listing(
    state: &Services,
    request: &ClientRequest,
    requests: &Requests,
    reader: &RowReader,
    generation: ReconciliationGeneration,
) -> Result<Option<SnapshotResponse>, ApplicationError> {
    let policy = &reader.policy;
    if policy.search.is_none() || policy.sort.is_personal() {
        return Ok(None);
    }
    let Some(sources) = requests.shared() else {
        return Ok(None);
    };
    let skipped = requests.skipped();
    let merges = reader.merging.as_ref().is_some_and(|m| m.deduplicate);
    let matches = state.media_storage.matches();
    let version = version(reader, &sources, skipped);
    let snapshots = &state.catalog_snapshots;
    let response = |listing: Arc<SharedListing>| {
        let as_of = listing.sources.iter().map(|source| source.as_of);
        let report = report(&sources, as_of, skipped);
        let accounts = sources.iter().map(|source| source.found.account().clone());
        let viewed = Viewed::new(listing, accounts.collect());
        let response = SnapshotBody::Shared(viewed);
        SnapshotResponse {
            response,
            report,
            matches: merges.then_some(matches),
        }
    };

    let known = snapshots.shared.get(version);
    let known = known.filter(|known| known.built.elapsed() < snapshots.settings.max_age);
    if let Some(known) = known {
        if known.is_matched(state, reader).await?
            && known
                .adopt(state, request, reader, &sources, generation)
                .await?
        {
            return Ok(Some(response(known)));
        }
    }
    let build = {
        let http = request.http.try_clone();
        let http = http.ok_or(ApplicationError::MissingIdentity("cloneable catalog read"))?;
        let request = ClientRequest::new(http, request.context.clone());
        let reader = RowReader {
            for_everybody: true,
            ..reader.clone()
        };
        let (state, sources) = (state.clone(), sources.clone());
        async move {
            let built = {
                let as_of = sources.iter().map(|source| source.found.indexed().as_of);
                let report = report(&sources, as_of, skipped);
                SharedListing::build(
                    &state, &request, sources, report, reader, generation, version,
                )
            };
            let listing = Arc::new(built.await?);
            state.catalog_snapshots.shared.insert(&listing);
            Ok(listing)
        }
    };
    let key = hex::encode(version.identity);
    let key = format!("{key}@{}@{matches}", version.change);
    let built = snapshots.shared.builds.join(key, build).0.await;
    let built = built.map_err(ApplicationError::Shared)?;
    // Who gets other copies as one title than the others builds a listing of
    // their own.
    let same = built.adopt(state, request, reader, &sources, generation);
    if !same.await? {
        let viewer = request.context.viewer_key();
        tracing::debug!(viewer, "A viewer needs a listing of their own");
        return Ok(None);
    }
    Ok(Some(response(built)))
}

/// What `sources` returned, with items that are known `as_of` then.
fn report(
    sources: &[SharedSource],
    as_of: impl Iterator<Item = ReconciliationGeneration>,
    skipped: usize,
) -> CatalogReport {
    let outcomes = sources.iter().zip(as_of).map(|(source, as_of)| {
        let access = source.found.indexed().access;
        SourceOutcome {
            server_id: source.server.id,
            parent_id: source.parent.clone(),
            outcome: FetchOutcome::Indexed(Indexed { as_of, access }),
        }
    });
    CatalogReport::new(outcomes.collect(), skipped)
}

fn version(reader: &RowReader, sources: &[SharedSource], skipped: usize) -> Version {
    let policy = &reader.policy;
    let mut identity = Sha256::new();
    identity.update(format!(
        "{:?}",
        (
            (reader.names, &reader.merging, skipped),
            (&policy.search, &policy.sort, &policy.inventory_types),
            &policy.episode_start_id,
        )
    ));
    for source in sources {
        let server = &source.server;
        let server = (server.id, &server.name, server.priority);
        identity.update(format!(
            "{:?}",
            (server, &source.parent, source.found.identity())
        ));
    }
    let changes = sources.iter().map(|source| source.found.version);
    Version {
        identity: identity.finalize().into(),
        change: changes.max().unwrap_or_default(),
    }
}

impl SharedListing {
    /// Whether `other` is the same listing after a change.
    pub(super) fn is_replaced_by(&self, other: &Self) -> bool {
        self.version.identity == other.version.identity
            && self.version.change < other.version.change
    }

    async fn build(
        state: &Services,
        request: &ClientRequest,
        sources: Vec<SharedSource>,
        report: CatalogReport,
        reader: RowReader,
        generation: ReconciliationGeneration,
        version: Version,
    ) -> Result<Self, Arc<ApplicationError>> {
        let read = sources
            .into_iter()
            .map(|source| read(state, source, &reader));
        let (sources, fetched): (Vec<_>, Vec<_>) = try_join_all(read).await?.into_iter().unzip();
        let fetched = Fetched {
            sources: fetched,
            shape: ResponseShape::Counted,
            report,
        };
        let built = build::build(state, request, fetched, reader, generation);
        let Built {
            listing,
            rows,
            published,
            ..
        } = built.await?;
        let rows = rows.expect("shared build tracks the source of each row");
        Ok(Self {
            version,
            built: Instant::now(),
            listing,
            sources,
            rows,
            published,
        })
    }

    /// Whether its seasons and episodes would still be merged like this. It may
    /// have been built before their shows were matched.
    async fn is_matched(&self, state: &Services, reader: &RowReader) -> Result<bool, sqlx::Error> {
        let (Some(published), Some(merging)) = (&self.published, &reader.merging) else {
            return Ok(true);
        };
        let shows = published.shows.keys().map(|show| show.to_string().into());
        let shows: HashSet<VirtualItemId> = shows.collect();
        let scopes = merging.scopes();
        let merged = &state.media_storage;
        let merged = merged
            .media_parent_groups(shows.clone(), None, &scopes)
            .await?;
        Ok(shows_as_matched(&shows, &merged) == published.shows)
    }

    /// Let the viewer of `request` have the items, as if they had built the
    /// listing. Returns false if theirs would be another one.
    async fn adopt(
        &self,
        state: &Services,
        request: &ClientRequest,
        reader: &RowReader,
        sources: &[SharedSource],
        generation: ReconciliationGeneration,
    ) -> Result<bool, ApplicationError> {
        let (Some(published), Some(merging)) = (&self.published, &reader.merging) else {
            return Ok(true);
        };
        let storage = &state.media_storage;
        let (scope, viewer) = (&merging.scope, request.context.viewer_key());
        let home = merging.home.as_deref();
        let access = sources.iter().map(|source| source.found.indexed().access);
        let inventory = published.inventory.clone().seen_with(access);
        let stored = storage.adopt_inventory(scope, viewer, generation, &inventory);
        Ok(stored.await? && self.merges_like(&storage.merged_ids(scope, home, viewer).await?))
    }

    /// Whether the same listed copies are part of the same merged items.
    fn merges_like(&self, merged: &HashMap<VirtualItemId, VirtualItemId>) -> bool {
        let own = self.published.as_ref().map(|published| &published.merged);
        let (Some(own), Some(index)) = (own, self.listing.index()) else {
            return true;
        };
        let mut same = 0;
        for (copy, item) in merged {
            match own.get(&ItemId::new(copy.as_str())) {
                Some(own) if *own == ItemId::new(item.as_str()) => same += 1,
                None if index.position(copy.as_str()).is_none() => {}
                _ => return false,
            }
        }
        same == own.len()
    }
}

/// The items of one source as nobody touched them.
async fn read(
    state: &Services,
    source: SharedSource,
    reader: &RowReader,
) -> Result<(Source, FetchedSource<super::merge::Rows>), ApplicationError> {
    let SharedSource {
        server,
        parent,
        found,
    } = source;
    let items = Arc::new(found.for_everybody().await?);
    let store = Arc::clone(&state.catalog_snapshots.store);
    let rows = read_answer(Arc::clone(&items), &server.name, store, reader).await?;
    let fetched = FetchedSource {
        server,
        parent,
        items: rows,
        outcome: FetchOutcome::Indexed(found.indexed()),
        shape: ResponseShape::Counted,
    };
    let as_of = found.indexed().as_of;
    Ok((Source { items, as_of }, fetched))
}

/// A shared listing for one viewer.
pub(crate) struct Viewed {
    pub(super) shared: Arc<SharedListing>,
    /// The viewer's account on each source.
    accounts: Vec<Followed>,
    /// As they last saw it.
    seen: tokio::sync::Mutex<Option<Seen>>,
}

/// A listing as its viewer gets it.
#[derive(Clone)]
pub(super) struct View {
    pub(super) listing: StoredListing,
    /// The viewer's user-data revision that it shows. `None` if it is not known
    /// what they did.
    pub(super) reflects: Option<u64>,
}

struct Seen {
    complete: bool,
    view: View,
    /// Of the watched state on each account.
    versions: Vec<Option<u64>>,
}

impl Viewed {
    fn new(shared: Arc<SharedListing>, accounts: Vec<Followed>) -> Self {
        Self {
            shared,
            accounts,
            seen: tokio::sync::Mutex::default(),
        }
    }

    /// Whether the indexer no longer follows an account of the viewer.
    pub(super) fn is_gone(&self) -> bool {
        self.accounts.iter().any(Followed::is_gone)
    }

    /// The listing with everything that the viewer did until `revision`. If the
    /// backends do not tell that, it is the last one that is known. Unless it
    /// `waits`, only history that is already in memory counts, and the rest is
    /// loaded for the next request.
    pub(super) async fn view(
        &self,
        state: &Services,
        revision: u64,
        waits: bool,
        positions: Option<&[usize]>,
    ) -> Option<View> {
        let sources = self
            .shared
            .sources
            .iter()
            .map(|source| source.items.as_ref());
        let mut ids = positions
            .and_then(|rows| self.shared.rows.page_ids(rows, sources))
            .map(Vec::into_iter);
        let watched = self
            .accounts
            .iter()
            .zip(&self.shared.sources)
            .map(|(account, source)| {
                let ids = ids.as_mut().and_then(Iterator::next);
                let known = (!waits && source.items.needs_user_data())
                    .then(|| account.watched_or_load(state));
                async move {
                    if !source.items.needs_user_data() || ids.as_ref().is_some_and(Vec::is_empty) {
                        return Ok(None);
                    }
                    if let Some(known) = known {
                        return known.map(Some).ok_or(ApplicationError::NotIndexed);
                    }
                    account.watched_for(state, ids).await.map(Some)
                }
            });
        let watched = try_join_all(watched).await;
        let mut seen = self.seen.lock().await;
        let Ok(watched) = watched else {
            if !waits {
                return None;
            }
            return seen
                .as_ref()
                .filter(|seen| seen.complete)
                .map(|seen| seen.view.clone());
        };
        let complete = watched
            .iter()
            .zip(&self.shared.sources)
            .all(|(watched, source)| {
                !source.items.needs_user_data() || watched.as_ref().is_some_and(|w| w.complete())
            });
        let versions: Vec<_> = watched
            .iter()
            .map(|watched| watched.as_ref().map(|w| w.version))
            .collect();
        if let Some(seen) = seen.as_mut().filter(|seen| seen.versions == versions) {
            seen.view.reflects = seen.view.reflects.max(Some(revision));
            return Some(seen.view.clone());
        }
        let shared = Arc::clone(&self.shared);
        let touched = blocking(move || {
            let empty = Default::default();
            let sources = shared
                .sources
                .iter()
                .zip(&watched)
                .map(|(source, watched)| {
                    (
                        source.items.as_ref(),
                        watched.as_ref().map_or(&empty, |w| &w.items),
                        watched.as_ref().is_none_or(|w| w.complete()),
                    )
                });
            shared.rows.for_viewer(&shared.listing, sources)
        })
        .await;
        let Ok(Ok(Touched { listing, started })) = touched else {
            return None;
        };
        for (account, id, data) in started {
            // Jellyfin owns progress. Rebuild routing after a restart or
            // playback outside this proxy.
            let session = self.accounts[account].session();
            let registry = &state.playback_registry;
            registry
                .observe_resume(
                    &session,
                    &id,
                    data.playback_position_ticks,
                    data.last_played_date.as_deref(),
                )
                .await;
        }
        let view = View {
            listing,
            reflects: Some(revision),
        };
        *seen = Some(Seen {
            complete,
            view: view.clone(),
            versions,
        });
        Some(view)
    }

    /// Free what the viewer adds. It is worked out again when they come back.
    pub(super) fn forget_view(&self) {
        if let Ok(mut seen) = self.seen.try_lock() {
            *seen = None;
        }
    }
}
