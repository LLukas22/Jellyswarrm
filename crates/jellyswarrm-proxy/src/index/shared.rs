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
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, Instant},
};

use futures_util::future::try_join_all;
use jellyswarrm_catalog::{ResponseShape, StoredListing};
use jellyswarrm_media::{ItemId, UserData, VirtualItemId};
use sha2::{Digest, Sha256};

use crate::{
    error::ApplicationError,
    index::{
        build::{self, Built},
        fetch::{read_answer, Fetched, FetchedSource, Requests, SharedSource},
        merge::RowReader,
        report::{CatalogReport, FetchOutcome, SourceOutcome},
        snapshots::{next_id, InFlight, SnapshotBody, SnapshotResponse},
    },
    indexer::{blocking, Answer, Followed, Watched},
    media::{
        grouping::merge_playback_user_data,
        storage::{Indexed, PublishedInventory, ReconciliationGeneration},
    },
    request::ClientRequest,
    services::Services,
};

/// A listing as somebody gets it who never touched any of its items.
pub(super) struct SharedListing {
    version: Version,
    built: Instant,
    pub(super) listing: StoredListing,
    sources: Vec<Source>,
    /// The row that shows an item, by the item's number across all sources.
    rows: Box<[u32]>,
    /// For rows with several copies: those that decide the watched state, the
    /// best one first.
    copies: HashMap<u32, Vec<usize>>,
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
}

/// Wait this long for what a viewer did before showing what is known of it.
pub(super) const WATCHED_WITHIN: Duration = Duration::from_secs(2);
/// An item that no row shows.
const NOT_SHOWN: u32 = u32::MAX;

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
    let version = version(reader, &sources, skipped);
    let snapshots = &state.catalog_snapshots;
    let response = |listing: Arc<SharedListing>| {
        let as_of = listing.sources.iter().map(|source| source.as_of);
        let report = report(&sources, as_of, skipped);
        let accounts = sources.iter().map(|source| source.found.account().clone());
        let viewed = Viewed::new(listing, accounts.collect());
        let response = SnapshotBody::Shared(viewed);
        SnapshotResponse { response, report }
    };

    let known = snapshots.shared.get(version);
    let known = known.filter(|known| known.built.elapsed() < snapshots.settings.max_age);
    if let Some(known) = known {
        if known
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
            state.catalog_snapshots.share(&listing);
            Ok(listing)
        }
    };
    let key = format!("{}@{}", hex::encode(version.identity), version.change);
    let built = snapshots.shared.builds.join(key, build).await;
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
            order,
            copies: mut merged,
            published,
            ..
        } = built.await?;
        let items: usize = sources.iter().map(|source| source.items.len()).sum();
        let mut rows = vec![NOT_SHOWN; items].into_boxed_slice();
        let mut copies = HashMap::new();
        for (row, item) in (0..).zip(order) {
            let shown = merged.remove(&item).unwrap_or_else(|| vec![item]);
            for item in &shown {
                rows[*item] = row;
            }
            if shown.len() > 1 {
                copies.insert(row, shown);
            }
        }
        Ok(Self {
            version,
            built: Instant::now(),
            listing,
            sources,
            rows,
            copies,
            published,
        })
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
        let access = sources.iter().map(|source| source.found.indexed().access);
        let inventory = published.inventory.clone().seen_with(access);
        let stored = storage.adopt_inventory(scope, viewer, generation, &inventory);
        Ok(stored.await? && self.merges_like(&storage.merged_ids(scope, viewer).await?))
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

    /// Add what the accounts with this watched state did with the items.
    fn with_watched(&self, watched: &[Arc<Watched>]) -> Result<Touched, ApplicationError> {
        let mut touched = HashMap::<u32, HashMap<usize, Arc<UserData>>>::new();
        let mut started = Vec::new();
        let mut first = 0;
        for (account, (source, watched)) in self.sources.iter().zip(watched).enumerate() {
            for (number, data) in source.items.touched(watched) {
                if data.playback_position_ticks > 0 {
                    let id = source.items.public_id(number)?;
                    started.push((account, id.into(), Arc::clone(&data)));
                }
                let number = first + number;
                let row = self.rows[number];
                if row != NOT_SHOWN {
                    touched.entry(row).or_default().insert(number, data);
                }
            }
            first += source.items.len();
        }
        let rows = touched.into_iter().filter_map(|(row, touched)| {
            let data = match self.copies.get(&row) {
                Some(copies) => merge(copies, &touched)?,
                None => touched.into_values().next()?,
            };
            Some((row as usize, data))
        });
        Ok(Touched {
            listing: self.listing.for_viewer(rows),
            started,
        })
    }
}

/// What a viewer did with a merged item who `touched` some of its copies.
fn merge(copies: &[usize], touched: &HashMap<usize, Arc<UserData>>) -> Option<Arc<UserData>> {
    let mut states = copies.iter().map(|copy| touched.get(copy).map(Arc::as_ref));
    let mut data = Some(states.next()?.cloned().unwrap_or_default());
    merge_playback_user_data(&mut data, states);
    let data = data?;
    // Usually it is what they did with a single copy.
    let known = touched.values().find(|known| ***known == data);
    Some(known.cloned().unwrap_or_else(|| Arc::new(data)))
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

struct Touched {
    listing: StoredListing,
    /// Items in progress, with the account that plays them.
    started: Vec<(usize, VirtualItemId, Arc<UserData>)>,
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
    /// Changes with what the viewer did.
    pub(super) id: u64,
    pub(super) listing: StoredListing,
    /// The viewer's user-data revision that it shows. `None` if it is not known
    /// what they did.
    pub(super) reflects: Option<u64>,
}

struct Seen {
    view: View,
    /// Of the watched state on each account.
    versions: Vec<u64>,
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
    /// backends do not tell that `within` this time, it is the last one that is
    /// known.
    pub(super) async fn view(
        &self,
        state: &Services,
        revision: u64,
        within: Duration,
    ) -> Option<View> {
        let watched = self.accounts.iter().map(|account| account.watched(state));
        let watched = tokio::time::timeout(within, try_join_all(watched)).await;
        let mut seen = self.seen.lock().await;
        let Ok(Ok(watched)) = watched else {
            return seen.as_ref().map(|seen| seen.view.clone());
        };
        let versions: Vec<_> = watched.iter().map(|watched| watched.version).collect();
        if let Some(seen) = seen.as_mut().filter(|seen| seen.versions == versions) {
            seen.view.reflects = seen.view.reflects.max(Some(revision));
            return Some(seen.view.clone());
        }
        let shared = Arc::clone(&self.shared);
        let touched = blocking(move || shared.with_watched(&watched)).await;
        let Ok(Ok(Touched { listing, started })) = touched else {
            return None;
        };
        for (account, id, data) in started {
            // Jellyfin owns progress. Rebuild routing after a restart or
            // playback outside this proxy.
            let session = self.accounts[account].session();
            let registry = &state.playback_registry;
            registry.observe_resume(&session, &id, &data).await;
        }
        let view = View {
            id: next_id(),
            listing,
            reflects: Some(revision),
        };
        *seen = Some(Seen {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merged_item_shows_the_latest_playback_of_its_copies() {
        let state = |date: &str, favorite| {
            Arc::new(UserData {
                played: true,
                is_favorite: favorite,
                last_played_date: Some(format!("2026-12-{date}T00:00:00Z")),
                ..UserData::default()
            })
        };
        let (old, new) = (state("01", true), state("02", false));
        // The best copy comes first, whatever its number.
        let merged = |touched: &[(usize, &Arc<UserData>)]| {
            let touched = touched.iter().map(|(copy, data)| (*copy, Arc::clone(data)));
            merge(&[5, 2], &touched.collect()).unwrap()
        };
        assert!(Arc::ptr_eq(&merged(&[(5, &old)]), &old));
        assert!(Arc::ptr_eq(&merged(&[(2, &new)]), &new));
        assert!(Arc::ptr_eq(&merged(&[(5, &new), (2, &old)]), &new));
        // Favorites are those of the best copy.
        let both = merged(&[(5, &old), (2, &new)]);
        assert_eq!(both.last_played_date, new.last_played_date);
        assert!(both.is_favorite);
    }
}
