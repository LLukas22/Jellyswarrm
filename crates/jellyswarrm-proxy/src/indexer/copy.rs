//! The proxy's copy of one listing of a backend, such as a library.
//!
//! It holds what is the same for everyone who sees the listing. The watched
//! state of the account that read it is dropped, and added for each reader
//! from what [`super::account`] knows.
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use jellyswarrm_catalog::{ItemStore, PreparedItems, StoredListing};
use jellyswarrm_media::{ItemsResponseVariants, MediaItem, UserData};
use serde_json::Map;

use super::{
    account::Watched,
    lock,
    scan::{BackendIds, Pages, Scan, PAGE_SIZE},
    ItemId,
};
use crate::{
    error::ApplicationError, media::storage::ReconciliationGeneration, servers::Server,
    services::Services, statistics::inventory::IndexedItem,
};

/// Everything a listing can ask for that does not depend on the account and
/// stays small. Details like streams are not in here.
pub(crate) const FIELDS: &str = "CanDelete,DateCreated,Genres,ItemCounts,MediaSourceCount,\
    Overview,ParentId,Path,PrimaryImageAspectRatio,ProviderIds,SortName,Tags";

/// A version of a copy. It never changes: updates make a new one, which
/// shares the unchanged items.
pub(super) struct SourceCopy {
    items: StoredListing,
    /// In the same order as `items`.
    rows: Vec<Row>,
    kinds: Vec<Kind>,
    positions: HashMap<ItemId, u32>,
    /// What rows belong to but is not listed itself, such as directories.
    folders: HashSet<ItemId>,
    /// This server lists a collection in place of its movies unless told
    /// otherwise, which the copy does not.
    pub(super) groups_collections: bool,
    /// When the backend was last known to hold exactly this.
    as_of: Mutex<ReconciliationGeneration>,
    /// The first client write that is not in here because the backend could
    /// not be asked about it. The highest number if there is none.
    lacks: AtomicU64,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Kind {
    /// `Movie`, `Episode`, …
    pub(super) name: String,
    /// `Video`, `Audio`, …
    pub(super) media: Option<String>,
}

#[derive(Clone, Copy)]
struct Row {
    id: ItemId,
    series: ItemId,
    season: ItemId,
    parent: ItemId,
    /// Position in [`SourceCopy::kinds`].
    kind: u16,
    /// Counts for the progress of its show and season.
    playable_episode: bool,
    state: State,
}

/// Where a row's watched state comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    /// The account's own state of the item.
    Item,
    /// How many of its episodes are played.
    Episodes,
    /// How many of its items are played, which only the backend can tell.
    Backend,
}

/// Items read from the backend, not yet part of a copy.
pub(super) struct Batch {
    items: StoredListing,
    rows: Vec<Read>,
    pub(super) requests: usize,
    /// From before the first request.
    pub(super) as_of: ReconciliationGeneration,
}

struct Read {
    ids: BackendIds,
    facts: Facts,
}

/// What a page task takes from an item before it goes to the store.
struct Facts {
    kind: Kind,
    playable_episode: bool,
    /// What the reading account has watched.
    played: bool,
    unplayed: Option<i32>,
}

impl Batch {
    /// Read `request` to its end. A page of a changing library can make this
    /// fail, and a later attempt succeed.
    pub(super) async fn read(
        state: &Services,
        server: &Server,
        store: &Arc<ItemStore>,
        request: reqwest::Request,
    ) -> Result<Self, ApplicationError> {
        let mut batch = Self {
            items: StoredListing::new(Arc::clone(store)),
            rows: Vec::new(),
            requests: 0,
            as_of: state.media_storage.begin_media_reconciliation().await?,
        };
        let scan = Scan {
            state,
            server,
            request,
            // Listings hold no delivery URLs, which would need one.
            token: None,
            pages: Pages::Translated,
        };
        let store = Arc::clone(store);
        let prepare = move |page: ItemsResponseVariants| prepare(&store, page.into_items());
        scan.run(prepare, |ids, (facts, items): (Vec<_>, _)| {
            batch.requests += 1;
            batch.items.extend_prepared(items);
            let rows = ids.into_iter().zip(facts);
            batch
                .rows
                .extend(rows.map(|(ids, facts)| Read { ids, facts }));
        })
        .await?;
        Ok(batch)
    }
}

fn prepare(
    store: &ItemStore,
    mut items: Vec<MediaItem>,
) -> Result<(Vec<Facts>, PreparedItems), ApplicationError> {
    let facts = items.iter_mut().map(Facts::take).collect();
    Ok((facts, store.prepare(items, |_| Map::new())?))
}

impl Facts {
    /// Leaves an item without anything that is only true for the reader.
    fn take(item: &mut MediaItem) -> Self {
        let text = |name: &str| item.extra.get(name).and_then(|value| value.as_str());
        let name = item.item_type.as_str().to_owned();
        let facts = Self {
            playable_episode: name == "Episode" && text("LocationType") != Some("Virtual"),
            kind: Kind {
                media: text("MediaType").map(str::to_owned),
                name,
            },
            played: item.user_data.as_ref().is_some_and(|data| data.played),
            unplayed: item
                .user_data
                .as_ref()
                .and_then(|data| data.unplayed_item_count),
        };
        if let Some(data) = &mut item.user_data {
            *data = UserData {
                key: data.key.take(),
                item_id: data.item_id.take(),
                rating: None,
                likes: None,
                playback_position_ticks: 0,
                play_count: 0,
                is_favorite: false,
                played: false,
                played_percentage: None,
                last_played_date: None,
                unplayed_item_count: None,
            };
        }
        // What a channel shows right now is outdated by the next programme.
        item.extra.remove("CurrentProgram");
        facts
    }
}

/// Played and all episodes of shows and seasons.
pub(super) type Progress = HashMap<ItemId, (u32, u32)>;

fn count<'a>(episodes: impl Iterator<Item = (&'a Row, bool)>) -> Progress {
    let mut progress = Progress::new();
    for (row, played) in episodes.filter(|(row, _)| row.playable_episode) {
        for parent in [row.series, row.season] {
            let (seen, all) = progress.entry(parent).or_default();
            *seen += u32::from(played);
            *all += 1;
        }
    }
    progress
}

impl SourceCopy {
    pub(super) fn new(batch: Batch) -> Self {
        let mut kinds = Vec::new();
        let rows = batch.rows(&mut kinds, |_| None);
        Self::from_rows(batch.items, rows, kinds, batch.as_of)
    }

    fn from_rows(
        items: StoredListing,
        rows: Vec<Row>,
        kinds: Vec<Kind>,
        as_of: ReconciliationGeneration,
    ) -> Self {
        assert_eq!(items.len(), rows.len(), "every item has a row");
        let positions: HashMap<_, _> = (0..).zip(&rows).map(|(i, row)| (row.id, i)).collect();
        let parents = rows.iter().flat_map(Row::parents);
        let folders = parents.filter(|id| !positions.contains_key(id)).collect();
        Self {
            items,
            rows,
            kinds,
            positions,
            folders,
            groups_collections: false,
            as_of: Mutex::new(as_of),
            lacks: AtomicU64::new(u64::MAX),
        }
    }

    pub(super) fn as_of(&self) -> ReconciliationGeneration {
        *lock(&self.as_of)
    }

    /// The backend still held exactly this at `as_of`.
    pub(super) fn is_current(&self, as_of: ReconciliationGeneration) {
        *lock(&self.as_of) = as_of;
        self.lacks.store(u64::MAX, Ordering::Release);
    }

    /// The write numbered `write` and later ones are not in here.
    pub(super) fn missed(&self, write: u64) {
        self.lacks.fetch_min(write, Ordering::AcqRel);
    }

    /// Whether it can lack what an account did whose last write was `write`.
    pub(super) fn lacks(&self, write: u64) -> bool {
        self.lacks.load(Ordering::Acquire) <= write
    }

    /// The version after a change: without `removed` and what was in them, and
    /// with the items of `changed` in place of older ones. `None` if that
    /// makes no difference.
    pub(super) fn updated(&self, removed: &HashSet<ItemId>, changed: Batch) -> Option<Self> {
        let mut gone: HashSet<ItemId> = removed
            .iter()
            .filter(|id| self.knows(**id))
            .copied()
            .collect();
        // A removed show takes its seasons along, and these their episodes.
        let mut found = gone.len();
        while found > 0 {
            let before = gone.len();
            let inside = |row: &&Row| {
                !gone.contains(&row.id) && row.parents().any(|parent| gone.contains(&parent))
            };
            let inside: Vec<_> = self.rows.iter().filter(inside).map(|row| row.id).collect();
            gone.extend(inside);
            found = gone.len() - before;
        }
        let state = |id: ItemId| Some(self.rows[*self.positions.get(&id)? as usize].state);
        let mut kinds = self.kinds.clone();
        let added = changed.rows(&mut kinds, state);
        let unchanged = |(position, row): (usize, &Row)| {
            self.positions
                .get(&row.id)
                .is_some_and(|old| self.items.same_row(*old as usize, &changed.items, position))
        };
        let removes = gone.iter().any(|id| self.positions.contains_key(id));
        if !removes && added.iter().enumerate().all(unchanged) {
            return None;
        }
        gone.extend(added.iter().map(|row| row.id));
        let keep = |row: &Row| !gone.contains(&row.id);
        let mut items = self.items.retained(|position| keep(&self.rows[position]));
        items.append(changed.items);
        let kept = self.rows.iter().filter(|row| keep(row)).copied();
        let rows = kept.chain(added).collect();
        let mut next = Self::from_rows(items, rows, kinds, changed.as_of);
        next.groups_collections = self.groups_collections;
        Some(next)
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    /// The memory that `copies` take together. They share equal items.
    pub(super) fn joint_bytes(copies: &[Arc<Self>]) -> usize {
        const ROW: usize = size_of::<Row>() + 2 * size_of::<(ItemId, u32)>();
        let items: Vec<_> = copies.iter().map(|copy| &copy.items).collect();
        let rows: usize = copies.iter().map(|copy| copy.rows.len()).sum();
        StoredListing::joint_bytes(&items) + rows * ROW
    }

    pub(super) fn items(&self) -> &StoredListing {
        &self.items
    }

    pub(super) fn id(&self, position: u32) -> ItemId {
        self.rows[position as usize].id
    }

    /// Whether the item is listed, or has listed items in it.
    pub(super) fn knows(&self, id: ItemId) -> bool {
        self.positions.contains_key(&id) || self.folders.contains(&id)
    }

    /// Whether the item is listed and has a watched state of its own, unlike a
    /// show, whose state is that of its episodes.
    pub(super) fn is_watched_alone(&self, id: ItemId) -> bool {
        let row = self.positions.get(&id);
        row.is_some_and(|row| self.rows[*row as usize].state == State::Item)
    }

    /// The rows of the kinds that `wanted` accepts.
    pub(super) fn select(&self, wanted: impl Fn(&Kind) -> bool) -> Vec<u32> {
        let wanted: Vec<_> = self.kinds.iter().map(wanted).collect();
        let rows = (0..).zip(&self.rows);
        rows.filter(|(_, row)| wanted[usize::from(row.kind)])
            .map(|(position, _)| position)
            .collect()
    }

    pub(super) fn progress(&self, watched: &Watched) -> Progress {
        let played = |row: &Row| watched.get(&row.id).is_some_and(|state| state.played);
        count(self.rows.iter().map(|row| (row, played(row))))
    }

    /// The items at `positions` as an account with this watched state gets
    /// them. Those only the backend knows the state of come without one.
    pub(super) fn read(
        &self,
        positions: &[u32],
        watched: &Watched,
        progress: &Progress,
    ) -> Result<Vec<MediaItem>, ApplicationError> {
        let positions = || positions.iter().map(|position| *position as usize);
        let rows = positions().map(|position| &self.rows[position]);
        let items = self.items.media_items(positions()).zip(rows);
        items
            .map(|(item, row)| {
                let mut item = item?;
                if let Some(data) = &mut item.user_data {
                    if row.state == State::Backend {
                        item.user_data = None;
                    } else {
                        if let Some(own) = watched.get(&row.id) {
                            *data = UserData {
                                key: data.key.take(),
                                item_id: data.item_id.take(),
                                ..own.clone()
                            };
                        }
                        if row.state == State::Episodes {
                            let (played, all) = progress.get(&row.id).copied().unwrap_or_default();
                            data.unplayed_item_count = i32::try_from(all - played).ok();
                            data.played = played == all;
                            data.played_percentage =
                                (all > 0).then(|| f64::from(played) / f64::from(all) * 100.0);
                        }
                    }
                }
                Ok(item)
            })
            .collect()
    }

    /// What the admin statistics count.
    pub(super) fn indexed_items(&self) -> Result<Vec<IndexedItem>, ApplicationError> {
        let mut indexed = Vec::with_capacity(self.len());
        // Decoding everything at once would hold the library twice.
        for start in (0..self.len()).step_by(PAGE_SIZE) {
            let rows = start..self.len().min(start + PAGE_SIZE);
            let items = self.items.media_items(rows.clone());
            for (item, row) in items.zip(&self.rows[rows]) {
                indexed.extend(IndexedItem::new(&row.id.to_string(), &item?));
            }
        }
        Ok(indexed)
    }
}

impl Batch {
    /// `known` is the state of rows that an earlier version has.
    fn rows(&self, kinds: &mut Vec<Kind>, known: impl Fn(ItemId) -> Option<State>) -> Vec<Row> {
        let mut rows: Vec<_> = self
            .rows
            .iter()
            .map(|Read { ids, facts }| {
                let kind = kinds.iter().position(|kind| *kind == facts.kind);
                Row {
                    id: ItemId::new(&ids.id),
                    series: ItemId::of(ids.series.as_deref()),
                    season: ItemId::of(ids.season.as_deref()),
                    parent: ItemId::of(ids.parent.as_deref()),
                    kind: kind.unwrap_or_else(|| {
                        kinds.push(facts.kind.clone());
                        kinds.len() - 1
                    }) as u16,
                    playable_episode: facts.playable_episode,
                    state: State::Item,
                }
            })
            .collect();
        // Jellyfin counts what it lists as two shows together, and other
        // folders through links that are not listed. Only derive what comes
        // out as it did for the account that read the items.
        let played = self.rows.iter().map(|read| read.facts.played);
        let progress = count(rows.iter().zip(played));
        for (row, read) in rows.iter_mut().zip(&self.rows) {
            let Some(unplayed) = read.facts.unplayed else {
                continue;
            };
            row.state = known(row.id).unwrap_or_else(|| {
                let show = matches!(read.facts.kind.name.as_str(), "Series" | "Season");
                let (played, all) = progress.get(&row.id).copied().unwrap_or_default();
                if show && i64::from(unplayed) == i64::from(all - played) {
                    State::Episodes
                } else {
                    State::Backend
                }
            });
        }
        rows
    }
}

impl Row {
    fn parents(&self) -> impl Iterator<Item = ItemId> {
        let parents = [self.series, self.season, self.parent];
        parents.into_iter().filter(|id| *id != ItemId::NONE)
    }
}
