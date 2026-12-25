//! Map progress on individual copies back to the rows of a merged listing.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use jellyswarrm_catalog::{CatalogError, StoredListing};
use jellyswarrm_media::{merge_playback_user_data, ItemId, PersonalData, VirtualItemId};

use crate::Answer;

/// Personal state keyed by the original item ID on one backend.
pub type WatchedItems = HashMap<ItemId, Arc<PersonalData>>;

/// An item that no row shows.
const NOT_SHOWN: u32 = u32::MAX;

/// Where items from each source ended up after sorting and merging.
pub struct RowMap {
    /// The row that shows an item, by the item's number across all sources.
    rows: Box<[u32]>,
    /// First input item for each visible row. Four bytes per shared row.
    origins: Box<[u32]>,
    /// For rows with several copies: those that decide the watched state, the
    /// best one first.
    copies: HashMap<u32, Vec<usize>>,
}

/// A viewer's listing and the progress needed to route resume requests.
pub struct Touched {
    pub listing: StoredListing,
    /// Items in progress, with the account that plays them.
    pub started: Vec<(usize, VirtualItemId, Arc<PersonalData>)>,
}

impl RowMap {
    /// All input items come first, followed by one item per rewrite. The
    /// sort can omit either, so map only positions in the final order.
    pub fn new(
        total: usize,
        order: impl IntoIterator<Item = usize>,
        mut rewrites: Vec<Vec<usize>>,
    ) -> Self {
        let items = total - rewrites.len();
        let mut rows = vec![NOT_SHOWN; items].into_boxed_slice();
        let mut copies = HashMap::new();
        let order = order.into_iter();
        let mut origins = Vec::with_capacity(order.size_hint().0);
        for (row, item) in (0..).zip(order) {
            if item >= items {
                let shown = std::mem::take(&mut rewrites[item - items]);
                origins.push(shown.first().map_or(NOT_SHOWN, |&i| i as u32));
                for item in &shown {
                    rows[*item] = row;
                }
                if shown.len() > 1 {
                    copies.insert(row, shown);
                }
            } else {
                origins.push(item as u32);
                rows[item] = row;
            }
        }
        Self {
            rows,
            origins: origins.into_boxed_slice(),
            copies,
        }
    }

    /// Resolve a window after filtering and sorting. Include every copy that
    /// can win playback, using only the sources of this authorized listing.
    pub fn page_ids<'a>(
        &self,
        positions: &[usize],
        sources: impl Iterator<Item = &'a Answer>,
    ) -> Option<Vec<Vec<ItemId>>> {
        let mut end = 0;
        let sources: Vec<_> = sources
            .map(|source| {
                end += source.len();
                (end, source)
            })
            .collect();
        let mut ids = vec![Vec::new(); sources.len()];
        for &row in positions {
            let first = *self.origins.get(row)? as usize;
            let copies = self
                .copies
                .get(&(row as u32))
                .map_or(std::slice::from_ref(&first), Vec::as_slice);
            for &number in copies {
                let index = sources.partition_point(|(end, _)| *end <= number);
                let (_, source) = *sources.get(index)?;
                if source.needs_user_data() {
                    let start = if index == 0 { 0 } else { sources[index - 1].0 };
                    ids[index].push(source.page_id(number - start)?);
                }
            }
        }
        Some(ids)
    }

    /// Add what the accounts with this watched state did with the items.
    /// Supply the answers in the order used to build the listing.
    pub fn for_viewer<'a>(
        &self,
        listing: &StoredListing,
        sources: impl Iterator<Item = (&'a Answer, &'a WatchedItems, bool)>,
    ) -> Result<Touched, CatalogError> {
        let mut rows = Vec::new();
        let mut merged = HashSet::new();
        let mut touched = HashMap::new();
        let mut started = Vec::new();
        let mut first = 0;
        for (account, (source, watched, complete)) in sources.enumerate() {
            for (number, data) in source.touched(watched, complete) {
                if data.playback_position_ticks > 0 {
                    let id = source.public_id(number)?;
                    started.push((account, id.into(), Arc::clone(&data)));
                }
                let number = first + number;
                let row = self.rows[number];
                if row == NOT_SHOWN {
                    continue;
                }
                if self.copies.contains_key(&row) {
                    merged.insert(row);
                    touched.insert(number, data);
                } else {
                    rows.push((row as usize, data));
                }
            }
            first += source.len();
        }
        for row in merged {
            if let Some(data) = merge(&self.copies[&row], &touched) {
                rows.push((row as usize, data));
            }
        }
        Ok(Touched {
            listing: listing.for_viewer(rows),
            started,
        })
    }
}

/// What a viewer did with a merged item who `touched` some of its copies.
fn merge(
    copies: &[usize],
    touched: &HashMap<usize, Arc<PersonalData>>,
) -> Option<Arc<PersonalData>> {
    let mut states = copies.iter().map(|copy| touched.get(copy).map(Arc::as_ref));
    let mut data = Some(states.next()?.cloned().unwrap_or_default());
    merge_playback_user_data(&mut data, states);
    let data = data?;
    // Usually it is what they did with a single copy.
    let known = copies
        .iter()
        .filter_map(|copy| touched.get(copy))
        .find(|known| ***known == data);
    Some(known.cloned().unwrap_or_else(|| Arc::new(data)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merged_item_shows_the_latest_playback_of_its_copies() {
        let state = |date: &str, favorite| {
            Arc::new(PersonalData {
                played: true,
                is_favorite: favorite,
                last_played_date: Some(format!("2026-12-{date}T00:00:00Z")),
                ..PersonalData::default()
            })
        };
        let (old, new) = (state("01", true), state("02", false));
        // The best copy comes first, whatever its number.
        let merged = |touched: &[(usize, &Arc<PersonalData>)]| {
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
