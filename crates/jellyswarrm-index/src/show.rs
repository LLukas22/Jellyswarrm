//! What a show or season holds if several servers have a copy of it. Each episode
//! counts once, whichever servers have it.
use std::{collections::HashMap, sync::Arc};

use jellyswarrm_media::{
    BaseItemKind, MediaAlias, MediaItem, PersonalData, Playback, SeriesPosition,
};

use crate::digest;

/// The same for all copies of an episode or season of one show.
pub(crate) fn place(item: &MediaItem) -> u64 {
    if let Some(position) = SeriesPosition::of(item) {
        return digest(position);
    }
    // Without a number it is told apart as it is when copies are merged.
    match MediaAlias::from_item(item).first() {
        Some(alias) => digest(alias),
        None => digest(&item.id),
    }
}

/// What one server has of a show or season.
#[derive(Default)]
pub struct Contents {
    pub(crate) seasons: Vec<u64>,
    /// With what the viewer did, if it was read for one.
    pub(crate) episodes: Vec<(u64, Option<Arc<PersonalData>>)>,
}

/// What all servers together have of a show or season.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub seasons: u32,
    pub episodes: u32,
    pub played: u32,
}

impl Counts {
    pub fn of<'a>(copies: impl IntoIterator<Item = &'a Contents>) -> Self {
        let mut seasons = Vec::<u64>::new();
        let mut episodes = Episodes::default();
        for copy in copies {
            seasons.extend(&copy.seasons);
            for (place, data) in &copy.episodes {
                episodes.add(*place, data.as_ref());
            }
        }
        seasons.sort_unstable();
        seasons.dedup();
        Self {
            seasons: seasons.len() as u32,
            episodes: episodes.0.len() as u32,
            played: episodes.played(),
        }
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
