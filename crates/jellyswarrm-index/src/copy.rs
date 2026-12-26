//! One version of a library. All accounts with the same access can read
//! the same items. Only the progress supplied at read time is personal.
use std::{
    collections::{HashMap, HashSet},
    io,
    sync::Arc,
};

use chrono::{DateTime, Utc};
use jellyswarrm_catalog::{CatalogError, ItemList, ItemStore, PreparedItems, SavedItems};
use jellyswarrm_media::{ItemId, MediaItem, PersonalData, UserData};
use serde::{Deserialize, Serialize};
use serde_json::Map;

use crate::{
    digest,
    show::{place, show_progress, Contents},
    WatchedItems,
};

/// The backend's own IDs of an item and of what it belongs to. Translation
/// replaces them.
#[derive(Default)]
pub struct BackendIds {
    pub id: String,
    series: Option<String>,
    season: Option<String>,
    parent: Option<String>,
}

impl BackendIds {
    pub fn of(item: &MediaItem) -> Self {
        Self {
            id: item.id.clone(),
            series: item.series_id.clone(),
            season: item.season_id.clone(),
            parent: item.parent_id.clone(),
        }
    }
}

/// How far a saved copy goes, by the backend's clock.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Reach {
    /// When it was read from start to end.
    pub read: DateTime<Utc>,
    /// Everything the backend saved until then is in.
    pub until: DateTime<Utc>,
}

/// These belong to the account's own scan, even if a backend also lists
/// them inside a library.
pub const PRIVATE_TYPES: &str = "Playlist,TvChannel";

/// Everything a listing can ask for that does not depend on the account and
/// stays small. Details like streams are not in here.
pub const FIELDS: &str = "CanDelete,DateCreated,Genres,ItemCounts,MediaSourceCount,\
    OriginalTitle,Overview,ParentId,Path,PrimaryImageAspectRatio,ProviderIds,SortName,Tags";

/// A version of a copy. It never changes: updates make a new one, which
/// shares the unchanged items.
pub struct LibraryCopy {
    items: ItemList,
    /// In the same order as `items`.
    rows: Box<[Row]>,
    kinds: Vec<Kind>,
    positions: HashMap<ItemId, u32>,
    /// What rows belong to but is not listed itself, such as directories.
    folders: HashSet<ItemId>,
    /// The number of episodes in each show and season.
    episodes: HashMap<ItemId, u32>,
    /// The number of seasons in each show that have episodes.
    seasons: HashMap<ItemId, u32>,
    aliases: Aliases,
    /// This server lists a collection in place of its movies unless told
    /// otherwise, which the copy does not.
    pub(super) groups_collections: bool,
}

/// What else [`place`] is known by, for the few episodes without a number that
/// have several provider IDs.
type Aliases = HashMap<u64, HashSet<u64>>;

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct Kind {
    /// `Movie`, `Episode`, …
    pub(super) name: String,
    /// `Video`, `Audio`, …
    pub(super) media: Option<String>,
}

impl Kind {
    fn intern(self, kinds: &mut Vec<Self>) -> usize {
        kinds
            .iter()
            .position(|kind| *kind == self)
            .unwrap_or_else(|| {
                kinds.push(self);
                kinds.len() - 1
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Row {
    id: ItemId,
    series: ItemId,
    season: ItemId,
    parent: ItemId,
    /// Position in [`LibraryCopy::kinds`].
    kind: usize,
    /// See [`place`]. 0 for anything but episodes and seasons.
    place: u64,
    /// Counts for the progress of its show and season.
    playable_episode: bool,
    /// Only UUIDs can be reconstructed from their compact index key.
    #[serde(default)]
    addressable: bool,
    state: State,
}

/// Where a row's watched state comes from.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
enum State {
    /// The account's own state of the item.
    Item,
    /// How many of its episodes are played.
    Episodes,
    /// How many of its items are played, which only the backend can tell.
    Backend,
}

/// Items read from the backend, not yet part of a copy.
pub struct Batch {
    items: ItemList,
    rows: Vec<Row>,
    kinds: Vec<Kind>,
    aliases: Aliases,
    /// Compare Jellyfin's counts with the reader's unplayed episodes once
    /// all pages have arrived. Neither belongs in the shared copy.
    reported: Vec<(usize, i32)>,
    unplayed: HashMap<ItemId, u32>,
}

/// What a page task takes from an item before it goes to the store.
struct Facts {
    kind: Kind,
    place: u64,
    aliases: Vec<u64>,
    playable_episode: bool,
    /// What the reading account has watched.
    played: bool,
    unplayed: Option<i32>,
}

/// A translated page with the reader's personal fields removed.
pub struct PreparedPage {
    facts: Vec<Facts>,
    items: PreparedItems,
}

impl PreparedPage {
    pub fn new(store: &ItemStore, mut items: Vec<MediaItem>) -> Result<Self, CatalogError> {
        let facts = items.iter_mut().map(Facts::take).collect();
        let items = items.into_iter().map(|item| (item, None));
        let items = store.prepare(items, |_| Map::new())?;
        Ok(Self { facts, items })
    }
}

impl Batch {
    pub fn new(store: Arc<ItemStore>) -> Self {
        Self {
            items: ItemList::new(store),
            rows: Vec::new(),
            kinds: Vec::new(),
            aliases: Aliases::new(),
            reported: Vec::new(),
            unplayed: HashMap::new(),
        }
    }

    /// Append a validated page with the original IDs in the same order.
    pub fn append(&mut self, ids: Vec<BackendIds>, page: PreparedPage) {
        assert_eq!(ids.len(), page.facts.len(), "every item has backend IDs");
        self.items.extend_prepared(page.items);
        self.rows.reserve(ids.len());
        for (ids, facts) in ids.into_iter().zip(page.facts) {
            let row = Row {
                id: ItemId::new(&ids.id),
                addressable: ids.id.len() == 32 && ids.id.bytes().all(|b| b.is_ascii_hexdigit()),
                series: ItemId::of(ids.series.as_deref()),
                season: ItemId::of(ids.season.as_deref()),
                parent: ItemId::of(ids.parent.as_deref()),
                kind: facts.kind.intern(&mut self.kinds),
                place: facts.place,
                playable_episode: facts.playable_episode,
                state: State::Item,
            };
            if !facts.aliases.is_empty() {
                self.aliases
                    .entry(row.place)
                    .or_default()
                    .extend(facts.aliases);
            }
            if !facts.played {
                row.count_episode(&mut self.unplayed);
            }
            if let Some(count) = facts.unplayed {
                self.reported.push((self.rows.len(), count));
            }
            self.rows.push(row);
        }
    }

    /// A delta only sees some episodes. Keep the decision from the full
    /// scan for existing shows. Only derive counts that agree with Jellyfin.
    fn finish(
        mut self,
        previous: Option<&LibraryCopy>,
    ) -> (ItemList, Vec<Row>, Vec<Kind>, Aliases) {
        for (position, count) in self.reported {
            let row = &mut self.rows[position];
            let known = previous.and_then(|copy| {
                let old = &copy.rows[*copy.positions.get(&row.id)? as usize];
                (old.state != State::Item && copy.kinds[old.kind] == self.kinds[row.kind])
                    .then_some(old.state)
            });
            row.state = known.unwrap_or_else(|| {
                let kind = &self.kinds[row.kind];
                let unplayed = self.unplayed.get(&row.id).copied().unwrap_or_default();
                if matches!(kind.name.as_str(), "Series" | "Season")
                    && u32::try_from(count) == Ok(unplayed)
                {
                    State::Episodes
                } else {
                    State::Backend
                }
            });
        }
        if let Some(copy) = previous {
            let mut kinds = copy.kinds.clone();
            let indices: Vec<_> = self
                .kinds
                .into_iter()
                .map(|kind| kind.intern(&mut kinds))
                .collect();
            for row in &mut self.rows {
                row.kind = indices[row.kind];
            }
            self.kinds = kinds;
        }
        (self.items, self.rows, self.kinds, self.aliases)
    }
}

impl Facts {
    /// Leaves an item without anything that is only true for the reader.
    fn take(item: &mut MediaItem) -> Self {
        let text = |name: &str| item.extra.get(name).and_then(|value| value.as_str());
        let name = item.item_type.as_str().to_owned();
        let (place, aliases) = match name.as_str() {
            "Episode" | "Season" => place(item),
            _ => (0, Vec::new()),
        };
        let facts = Self {
            place,
            aliases,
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
        item.user_data.as_mut().and_then(UserData::take_personal);
        // What a channel shows right now is outdated by the next programme.
        item.extra.remove("CurrentProgram");
        facts
    }
}

impl LibraryCopy {
    /// A different count with Jellyfin's default grouping means the copy
    /// can only answer requests that explicitly disable collection grouping.
    pub fn new(batch: Batch, grouped_count: Option<usize>) -> Self {
        let (items, rows, kinds, aliases) = batch.finish(None);
        let mut copy = Self::from_rows(items, rows, kinds, aliases);
        copy.groups_collections = grouped_count.is_some_and(|count| count != copy.len());
        copy
    }

    fn from_rows(items: ItemList, rows: Vec<Row>, kinds: Vec<Kind>, aliases: Aliases) -> Self {
        assert_eq!(items.len(), rows.len(), "every item has a row");
        let positions: HashMap<_, _> = (0..).zip(&rows).map(|(i, row)| (row.id, i)).collect();
        let mut episodes = HashMap::new();
        let mut folders = HashSet::new();
        for row in &rows {
            row.count_episode(&mut episodes);
            folders.extend(row.parents().filter(|id| !positions.contains_key(id)));
        }
        let mut seasons = HashMap::new();
        for row in &rows {
            // Only seasons are in a show themselves and have episodes.
            if row.series != ItemId::NONE && episodes.contains_key(&row.id) {
                *seasons.entry(row.series).or_default() += 1;
            }
        }
        Self {
            episodes,
            seasons,
            aliases,
            items,
            rows: rows.into_boxed_slice(),
            kinds,
            positions,
            folders,
            groups_collections: false,
        }
    }

    /// Write the copy to `file` and return that.
    pub fn save<W: io::Write>(&self, reach: Reach, file: W) -> io::Result<W> {
        let kinds = (&self.kinds, &self.aliases);
        let about = (reach, self.groups_collections, kinds, &self.rows);
        self.items.save(&about, file)
    }

    /// Read a copy that was [saved](Self::save).
    pub fn load(file: impl io::BufRead, store: &Arc<ItemStore>) -> io::Result<(Reach, Self)> {
        let ((reach, groups_collections, (kinds, aliases), rows), items) =
            SavedItems::open::<(_, _, (Vec<Kind>, Aliases), Vec<Row>)>(file)?;
        if rows.iter().any(|row| row.kind >= kinds.len()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let items = items.load(store)?;
        if items.len() != rows.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let copy = Self {
            groups_collections,
            ..Self::from_rows(items, rows, kinds, aliases)
        };
        Ok((reach, copy))
    }

    /// The version after a change: without `removed` and what was in them, and
    /// with the items of `changed` in place of older ones. `None` if that
    /// makes no difference.
    pub fn updated(&self, removed: &HashSet<ItemId>, changed: Batch) -> Option<Self> {
        let mut gone: HashSet<ItemId> = removed
            .iter()
            .filter(|id| self.knows(**id))
            .copied()
            .collect();
        // A removed show takes its seasons along, and these their episodes.
        if !gone.is_empty() {
            loop {
                let before = gone.len();
                for row in &self.rows {
                    if row.parents().any(|parent| gone.contains(&parent)) {
                        gone.insert(row.id);
                    }
                }
                if gone.len() == before {
                    break;
                }
            }
        }
        if gone.is_empty() && changed.rows.is_empty() {
            return None;
        }
        let (changes, added, kinds, mut aliases) = changed.finish(Some(self));
        let unchanged = |(position, row): (usize, &Row)| {
            self.positions.get(&row.id).is_some_and(|&old| {
                self.rows[old as usize] == *row
                    && self.items.same_row(old as usize, &changes, position)
            })
        };
        let removes = gone.iter().any(|id| self.positions.contains_key(id));
        if !removes && added.iter().enumerate().all(unchanged) {
            return None;
        }
        gone.extend(added.iter().map(|row| row.id));
        let keep = |row: &Row| !gone.contains(&row.id);
        let mut items = self.items.retained(|position| keep(&self.rows[position]));
        items.append(changes);
        let mut rows = Vec::with_capacity(items.len());
        rows.extend(self.rows.iter().filter(|row| keep(row)).copied());
        for row in &rows {
            if let Some(others) = self.aliases.get(&row.place) {
                aliases.entry(row.place).or_default().extend(others);
            }
        }
        rows.extend(added);
        let mut next = Self::from_rows(items, rows, kinds, aliases);
        next.groups_collections = self.groups_collections;
        Some(next)
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The memory that `copies` take together. They share equal items.
    pub fn joint_bytes<'a>(copies: impl Iterator<Item = &'a Self>) -> usize {
        const ROW: usize = size_of::<Row>() + 2 * size_of::<(ItemId, u32)>();
        let items: Vec<_> = copies.map(|copy| &copy.items).collect();
        let rows: usize = items.iter().map(|items| items.len()).sum();
        ItemList::joint_bytes(&items) + rows * ROW
    }

    pub fn items(&self) -> &ItemList {
        &self.items
    }

    /// Check once before sharing a new or restored copy. A backend can
    /// return private items even when asked to exclude them.
    pub fn is_shareable(&self) -> bool {
        !self.kinds.iter().any(|kind| {
            PRIVATE_TYPES
                .split(',')
                .any(|name| kind.name.eq_ignore_ascii_case(name))
        })
    }

    pub fn id(&self, position: usize) -> ItemId {
        self.rows[position].id
    }

    pub(super) fn page_id(&self, position: u32) -> Option<ItemId> {
        let row = &self.rows[position as usize];
        row.addressable.then_some(row.id)
    }

    /// Whether the item is listed, or has listed items in it.
    pub fn knows(&self, id: ItemId) -> bool {
        self.positions.contains_key(&id) || self.folders.contains(&id)
    }

    /// Whether the item itself is listed.
    pub fn lists(&self, id: ItemId) -> bool {
        self.positions.contains_key(&id)
    }

    /// Whether the item is listed and has a watched state of its own, unlike a
    /// show, whose state is that of its episodes.
    pub fn is_watched_alone(&self, id: ItemId) -> bool {
        let row = self.positions.get(&id);
        row.is_some_and(|row| self.rows[*row as usize].state == State::Item)
    }

    /// The rows of the kinds that `wanted` accepts.
    pub(super) fn select(&self, wanted: impl Fn(&Kind) -> bool) -> Vec<u32> {
        let wanted: Vec<_> = self.kinds.iter().map(wanted).collect();
        if !wanted.contains(&true) {
            return Vec::new();
        }
        if !wanted.contains(&false) {
            return (0..self.rows.len() as u32).collect();
        }
        let rows = (0..).zip(&self.rows);
        rows.filter(|(_, row)| wanted[row.kind])
            .map(|(position, _)| position)
            .collect()
    }

    /// Digest of everything the copy holds. Copies with another one differ, for
    /// as long as they exist.
    pub fn digest(&self) -> u64 {
        digest((self.items.digest(), &self.rows, &self.kinds))
    }

    /// The items at `positions` as somebody gets them who never touched any.
    /// Those only the backend knows the state of come without one.
    pub(super) fn read(&self, positions: &[u32]) -> Result<Vec<MediaItem>, CatalogError> {
        let positions = || positions.iter().map(|position| *position as usize);
        let rows = positions().map(|position| &self.rows[position]);
        let items = self.items.media_items(positions()).zip(rows);
        items
            .map(|(item, row)| {
                let mut item = item?;
                match (row.state, &mut item.user_data) {
                    (State::Backend, data) => *data = None,
                    (State::Episodes, Some(data)) => {
                        let all = self.episodes.get(&row.id).copied();
                        let mut progress = PersonalData::default();
                        show_progress(&mut progress, 0, all.unwrap_or_default());
                        data.put_personal(&progress);
                    }
                    _ => {}
                }
                Ok(item)
            })
            .collect()
    }

    /// What an account with this watched state did with the items, by their
    /// position. Those only the backend knows the state of are left out.
    pub(super) fn touched(
        &self,
        watched: &WatchedItems,
        complete: bool,
    ) -> HashMap<u32, Arc<PersonalData>> {
        let mut touched = HashMap::new();
        let mut progress = HashMap::new();
        for (id, data) in watched.iter() {
            let Some(position) = self.positions.get(id) else {
                continue;
            };
            let row = &self.rows[*position as usize];
            if !complete || row.state != State::Backend {
                touched.insert(*position, Arc::clone(data));
            }
            if !complete {
                continue;
            }
            if data.played {
                row.count_episode(&mut progress);
            }
            if row.state == State::Episodes {
                progress.entry(row.id).or_default();
            }
        }
        for (id, played) in progress {
            let Some(&position) = self.positions.get(&id) else {
                continue;
            };
            if self.rows[position as usize].state == State::Episodes {
                let data = Arc::make_mut(touched.entry(position).or_default());
                let all = self.episodes.get(&id).copied().unwrap_or_default();
                show_progress(data, played, all);
            }
        }
        touched
    }

    /// How many seasons or episodes are directly in the show or season at
    /// `position`, and how many episodes in total. `None` for anything else.
    pub(super) fn sizes(&self, position: u32) -> Option<(u32, u32)> {
        let row = &self.rows[position as usize];
        let episodes = self.episodes.get(&row.id).copied().unwrap_or_default();
        match self.kinds[row.kind].name.as_str() {
            "Series" => Some((
                self.seasons.get(&row.id).copied().unwrap_or_default(),
                episodes,
            )),
            "Season" => Some((episodes, episodes)),
            _ => None,
        }
    }

    /// What is in the shows and seasons among `wanted`, by the number that each
    /// has there. Those only the backend knows the state of are left out.
    /// `state` tells what the viewer did with the item at a position.
    pub fn contents(
        &self,
        wanted: impl IntoIterator<Item = (ItemId, usize)>,
        state: impl Fn(u32, ItemId) -> Option<Arc<PersonalData>>,
    ) -> HashMap<usize, Contents> {
        let known = |id: &ItemId| {
            let position = self.positions.get(id);
            position.is_some_and(|row| self.rows[*row as usize].state == State::Episodes)
        };
        let wanted = wanted.into_iter().filter(|(id, _)| known(id));
        let wanted: HashMap<ItemId, usize> = wanted.collect();
        let mut contents = HashMap::<usize, Contents>::new();
        if wanted.is_empty() {
            return contents;
        }
        contents.extend(wanted.values().map(|number| (*number, Contents::default())));
        for (position, row) in (0..).zip(&self.rows) {
            if row.playable_episode {
                for number in [row.series, row.season]
                    .iter()
                    .filter_map(|id| wanted.get(id))
                {
                    let contents = contents.get_mut(number).expect("all wanted are there");
                    contents.episodes.push((row.place, state(position, row.id)));
                    let aliases = self.aliases.get(&row.place).into_iter().flatten();
                    let aliases = aliases.map(|alias| (row.place, *alias));
                    contents.aliases.extend(aliases);
                }
            } else if self.episodes.contains_key(&row.id) {
                if let Some(number) = wanted.get(&row.series) {
                    let contents = contents.get_mut(number).expect("all wanted are there");
                    contents.seasons.push(row.place);
                }
            }
        }
        contents
    }

    /// The watched episodes that count for listed shows and seasons: the
    /// position of each of these, the place in it and what the viewer did.
    pub(super) fn played_in<'a>(
        &'a self,
        watched: &'a WatchedItems,
    ) -> impl Iterator<Item = (u32, u64, &'a Arc<PersonalData>)> {
        watched.iter().flat_map(move |(id, data)| {
            let row = self.positions.get(id);
            let row = row.map(|position| &self.rows[*position as usize]);
            let row = row.filter(|row| row.playable_episode);
            let containers = row.map(|row| [row.series, row.season].map(|id| (id, row.place)));
            let containers = containers.into_iter().flatten();
            containers.filter_map(move |(id, place)| Some((*self.positions.get(&id)?, place, data)))
        })
    }

    /// The ID that clients know the item at `position` by.
    pub(super) fn public_id(&self, position: u32) -> Result<String, CatalogError> {
        Ok(self.items.media_item(position as usize)?.id)
    }
}

impl Row {
    fn count_episode(&self, counts: &mut HashMap<ItemId, u32>) {
        if self.playable_episode {
            for id in [self.series, self.season] {
                if id != ItemId::NONE {
                    *counts.entry(id).or_default() += 1;
                }
            }
        }
    }

    fn parents(&self) -> impl Iterator<Item = ItemId> {
        let parents = [self.series, self.season, self.parent];
        parents.into_iter().filter(|id| *id != ItemId::NONE)
    }
}
