//! What a copy knows of each item besides the item itself. There is a row for
//! every item on every server, so they are kept small: rows that belong to the
//! same season or folder share that, and IDs are found by a binary search.
use std::collections::HashMap;

use jellyswarrm_media::ItemId;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Row {
    pub(super) id: ItemId,
    pub(super) series: ItemId,
    pub(super) season: ItemId,
    pub(super) parent: ItemId,
    /// Position in the kinds of the copy.
    pub(super) kind: usize,
    /// See [`crate::show::place`]. 0 for anything but episodes and seasons.
    pub(super) place: u64,
    /// Counts for the progress of its show and season.
    pub(super) playable_episode: bool,
    /// Only UUIDs can be reconstructed from their compact index key.
    #[serde(default)]
    pub(super) addressable: bool,
    pub(super) state: State,
}

/// Where a row's watched state comes from.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum State {
    /// The account's own state of the item.
    Item,
    /// How many of its episodes are played.
    Episodes,
    /// How many of its items are played, which only the backend can tell.
    Backend,
}

impl Row {
    pub(super) fn count_episode(&self, counts: &mut HashMap<ItemId, u32>) {
        if self.playable_episode {
            for id in [self.series, self.season] {
                if id != ItemId::NONE {
                    *counts.entry(id).or_default() += 1;
                }
            }
        }
    }

    pub(super) fn parents(&self) -> impl Iterator<Item = ItemId> {
        let parents = [self.series, self.season, self.parent];
        parents.into_iter().filter(|id| *id != ItemId::NONE)
    }
}

#[derive(Hash)]
pub(super) struct Rows {
    ids: Box<[ItemId]>,
    packed: Box<[Packed]>,
    /// The series, season and parent of rows.
    parents: Box<[[ItemId; 3]]>,
    /// The positions in the order of their IDs.
    by_id: Box<[u32]>,
}

/// A row without its ID.
#[derive(Hash)]
struct Packed {
    place: u64,
    /// Position in [`Rows::parents`].
    parents: u32,
    /// The kind above [`KIND_SHIFT`], and flags.
    about: u32,
}

const EPISODES: u32 = 1;
const BACKEND: u32 = 1 << 1;
const PLAYABLE_EPISODE: u32 = 1 << 2;
const ADDRESSABLE: u32 = 1 << 3;
const KIND_SHIFT: u32 = 4;

impl Packed {
    fn new(row: &Row, parents: u32) -> Self {
        let kind = u32::try_from(row.kind).expect("backends know few kinds of items");
        let state = match row.state {
            State::Item => 0,
            State::Episodes => EPISODES,
            State::Backend => BACKEND,
        };
        let playable = u32::from(row.playable_episode) * PLAYABLE_EPISODE;
        let addressable = u32::from(row.addressable) * ADDRESSABLE;
        Self {
            place: row.place,
            parents,
            about: kind << KIND_SHIFT | state | playable | addressable,
        }
    }

    fn has(&self, flag: u32) -> bool {
        self.about & flag != 0
    }
}

/// Like a list of [`Row`]s, which is larger.
impl Serialize for Rows {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl Rows {
    pub(super) fn new(rows: &[Row]) -> Self {
        let mut known = HashMap::new();
        let mut parents = Vec::new();
        let pack = |row: &Row| {
            let of_row = [row.series, row.season, row.parent];
            let position = *known.entry(of_row).or_insert_with(|| {
                parents.push(of_row);
                u32::try_from(parents.len() - 1).expect("rows are numbered by u32")
            });
            Packed::new(row, position)
        };
        let packed = rows.iter().map(pack).collect();
        let mut by_id: Box<[u32]> = (0..).take(rows.len()).collect();
        by_id.sort_by_key(|position| rows[*position as usize].id);
        Self {
            ids: rows.iter().map(|row| row.id).collect(),
            packed,
            parents: parents.into(),
            by_id,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.ids.len()
    }

    pub(super) fn id(&self, position: u32) -> ItemId {
        self.ids[position as usize]
    }

    pub(super) fn get(&self, position: u32) -> Row {
        let packed = &self.packed[position as usize];
        let [series, season, parent] = self.parents[packed.parents as usize];
        Row {
            id: self.id(position),
            series,
            season,
            parent,
            kind: (packed.about >> KIND_SHIFT) as usize,
            place: packed.place,
            playable_episode: packed.has(PLAYABLE_EPISODE),
            addressable: packed.has(ADDRESSABLE),
            state: if packed.has(EPISODES) {
                State::Episodes
            } else if packed.has(BACKEND) {
                State::Backend
            } else {
                State::Item
            },
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = Row> + '_ {
        (0..self.len() as u32).map(|position| self.get(position))
    }

    /// Everything that rows belong to.
    pub(super) fn parents(&self) -> impl Iterator<Item = ItemId> + '_ {
        let parents = self.parents.iter().flatten();
        parents.copied().filter(|id| *id != ItemId::NONE)
    }

    /// Where the item with this ID is, the last one if a backend repeats it.
    pub(super) fn position(&self, id: ItemId) -> Option<u32> {
        let after = self.by_id.partition_point(|at| self.id(*at) <= id);
        let position = *self.by_id.get(after.checked_sub(1)?)?;
        (self.id(position) == id).then_some(position)
    }

    /// The item with this ID.
    pub(super) fn find(&self, id: ItemId) -> Option<Row> {
        self.position(id).map(|position| self.get(position))
    }
}
