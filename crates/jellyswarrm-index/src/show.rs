//! What a show or season holds if several servers have a copy of it. Each episode
//! counts once, whichever servers have it.
use std::{borrow::Borrow, collections::HashMap, sync::Arc};

use jellyswarrm_media::{
    BaseItemKind, MediaAlias, MediaItem, PersonalData, Playback, SeriesPosition,
};

use crate::digest;

/// The same for all copies of an episode or season of one show. One without a
/// number is told apart as it is when copies are merged, by any of its provider
/// IDs. The others of these come second.
pub(crate) fn place(item: &MediaItem) -> (u64, Vec<u64>) {
    if let Some(position) = SeriesPosition::of(item) {
        return (digest(position), Vec::new());
    }
    let mut aliases = MediaAlias::from_item(item).into_iter().map(digest);
    let first = aliases.next().unwrap_or_else(|| digest(&item.id));
    (first, aliases.collect())
}

/// Leads from the places that turned out to be the same as another one to that.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SamePlaces(HashMap<u64, u64>);

impl SamePlaces {
    fn first(&self, mut place: u64) -> u64 {
        while let Some(earlier) = self.0.get(&place) {
            place = *earlier;
        }
        place
    }

    fn join(&mut self, one: u64, other: u64) {
        let (one, other) = (self.first(one), self.first(other));
        if one != other {
            self.0.insert(other, one);
        }
    }
}

/// What one server has of a show or season.
#[derive(Default)]
pub struct Contents {
    pub(crate) seasons: Vec<u64>,
    /// With what the viewer did, if it was read for one.
    pub(crate) episodes: Vec<(u64, Option<Arc<PersonalData>>)>,
    /// Places of these with another provider ID that means the same.
    pub(crate) aliases: Vec<(u64, u64)>,
}

/// What all servers together have of a show or season.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub seasons: u32,
    pub episodes: u32,
    pub played: u32,
    same: SamePlaces,
}

impl Counts {
    pub fn of<C: Borrow<Contents>>(copies: &[C]) -> Self {
        let copies: Vec<_> = copies.iter().map(Borrow::borrow).collect();
        let mut same = SamePlaces::default();
        for (place, alias) in copies.iter().flat_map(|copy| &copy.aliases) {
            same.join(*place, *alias);
        }
        let mut seasons = Vec::<u64>::new();
        let mut episodes = Episodes::default();
        for copy in &copies {
            seasons.extend(&copy.seasons);
            for (place, data) in &copy.episodes {
                episodes.add(same.first(*place), data.as_ref());
            }
        }
        seasons.sort_unstable();
        seasons.dedup();
        Self {
            seasons: seasons.len() as u32,
            episodes: episodes.0.len() as u32,
            played: episodes.played(),
            same,
        }
    }

    /// The one place that all copies of the episode at `place` have in common.
    pub(crate) fn place(&self, place: u64) -> u64 {
        self.same.first(place)
    }

    /// Set the fields of `item` that say how much is in it.
    pub fn apply(&self, item: &mut MediaItem) {
        let children = match item.item_type {
            BaseItemKind::Series => self.seasons,
            _ => self.episodes,
        };
        if let Some(count) = &mut item.child_count {
            *count = children.try_into().unwrap_or(i32::MAX);
        }
        if let Some(count) = item.extra.get_mut("RecursiveItemCount") {
            *count = self.episodes.into();
        }
        if let Some(data) = &mut item.user_data {
            let mut progress = data.take_personal().unwrap_or_default();
            show_progress(&mut progress, self.played, self.episodes);
            data.put_personal(&progress);
        }
    }
}

/// Episodes by their place, with the state that decides if several copies of one
/// were played.
#[derive(Default)]
pub(crate) struct Episodes(HashMap<u64, Option<Arc<PersonalData>>>);

impl Episodes {
    pub(crate) fn add(&mut self, place: u64, data: Option<&Arc<PersonalData>>) {
        let known = self.0.entry(place).or_default();
        let later = |data: &&Arc<PersonalData>| {
            known
                .as_ref()
                .is_none_or(|known| data.rank() > known.rank())
        };
        if let Some(data) = data.filter(later) {
            *known = Some(Arc::clone(data));
        }
    }

    pub(crate) fn played(&self) -> u32 {
        let states = self.0.values().flatten();
        states.filter(|data| data.played).count() as u32
    }
}

/// The state of a show or season follows from its episodes.
pub(crate) fn show_progress(data: &mut PersonalData, played: u32, all: u32) {
    data.unplayed_item_count = i32::try_from(all - played).ok();
    data.played = all > 0 && played == all;
    data.played_percentage = (all > 0).then(|| f64::from(played) / f64::from(all) * 100.0);
}
