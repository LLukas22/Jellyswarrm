//! Items in the store, in the order they were added. This is what listings
//! are made of.
use crate::{
    item_store::{Encoded, Handle, ItemStore, PendingEntry, PreparedItems, Records},
    page::merge_fields,
    rows::row_number,
    search::State,
    CatalogError, ResponseShape, SearchScope, SortKey, StoredListing,
};
use jellyswarrm_media::{MediaItem, PersonalData};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

/// Items converted or interned per lock acquisition, so a large listing
/// never blocks other readers or writers for long.
pub(crate) const CHUNK: usize = 1024;

/// One listed item, by its records.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub(crate) item: Handle,
    /// Fields that some listings show in place of the item's own.
    pub(crate) overlay: Option<Handle>,
}

impl Entry {
    pub(crate) fn records(self) -> impl Iterator<Item = Handle> {
        std::iter::once(self.item).chain(self.overlay)
    }
}

/// Items collected in any order. [`Self::finish`] makes a listing of them.
pub struct ItemList {
    store: Arc<ItemStore>,
    entries: Vec<Entry>,
    /// What the viewer did with some of the items, in their order.
    personal: Vec<(u32, Arc<PersonalData>)>,
    /// Whether the cache currently charges these records.
    cached: AtomicBool,
}

impl ItemList {
    pub fn new(store: Arc<ItemStore>) -> Self {
        Self {
            store,
            entries: Vec::new(),
            personal: Vec::new(),
            cached: AtomicBool::new(false),
        }
    }

    pub(crate) fn store(&self) -> &Arc<ItemStore> {
        &self.store
    }

    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The items at `rows`, as they were added.
    pub fn media_items(
        &self,
        rows: impl IntoIterator<Item = usize>,
    ) -> impl Iterator<Item = Result<MediaItem, CatalogError>> + '_ {
        let rows: Vec<_> = rows.into_iter().collect();
        let entries: Vec<_> = rows.iter().map(|row| self.entries[*row]).collect();
        let items = self.store.render(&entries).into_iter().zip(rows);
        items.map(|(item, row)| {
            let mut item: MediaItem = serde_json::from_slice(&item)?;
            let personal = self
                .personal
                .binary_search_by_key(&row, |(row, _)| *row as usize);
            if let (Some(data), Ok(index)) = (&mut item.user_data, personal) {
                data.put_personal(&self.personal[index].1);
            }
            Ok(item)
        })
    }

    pub fn media_item(&self, index: usize) -> Result<MediaItem, CatalogError> {
        let mut items = self.media_items([index]);
        items.next().expect("one row was selected")
    }

    /// Add one item, and what the viewer did with it if the item itself does
    /// not tell.
    pub fn push(
        &mut self,
        item: MediaItem,
        personal: Option<PersonalData>,
    ) -> Result<(), CatalogError> {
        let store = Arc::clone(&self.store);
        let item = store.prepare([(item, personal)], |_| Map::new())?;
        self.extend_prepared(item);
        Ok(())
    }

    /// Add items exactly as they are.
    pub fn extend_values(
        &mut self,
        items: impl IntoIterator<Item = Value>,
    ) -> Result<(), CatalogError> {
        let mut items = items.into_iter().peekable();
        while items.peek().is_some() {
            // Convert outside the lock, then intern the batch. The list owns
            // the references it acquired even if a later conversion fails.
            let batch = items.by_ref().take(CHUNK).map(|item| {
                Ok(PendingEntry {
                    item: self.store.encode(&item)?,
                    overlay: None,
                    personal: None,
                })
            });
            let batch = batch.collect::<Result<_, serde_json::Error>>()?;
            self.intern_batch(batch);
        }
        Ok(())
    }

    pub(crate) fn intern_batch(&mut self, batch: Vec<PendingEntry>) {
        let store = Arc::clone(&self.store);
        let mut records = store.write();
        let mut acquire = |(value, hash)| {
            records.acquire(value, hash, |stored, value| {
                // Only records stored before the dictionary existed differ in
                // encoding from equal content.
                std::mem::discriminant(stored) != std::mem::discriminant(value)
                    && store.json(stored) == store.json(value)
            })
        };
        for entry in batch {
            if let Some(personal) = entry.personal {
                self.personal
                    .push((row_number(self.entries.len()), personal));
            }
            self.entries.push(Entry {
                item: acquire(entry.item),
                overlay: entry.overlay.map(&mut acquire),
            });
        }
    }

    /// Add items prepared by [`ItemStore::prepare`] on the same store.
    pub fn extend_prepared(&mut self, items: PreparedItems) {
        // A normal scan page fits in a single lock acquisition.
        if items.0.len() <= CHUNK {
            self.intern_batch(items.0);
            return;
        }
        let mut items = items.0.into_iter();
        loop {
            let batch = items.by_ref().take(CHUNK).collect::<Vec<_>>();
            if batch.is_empty() {
                return;
            }
            self.intern_batch(batch);
        }
    }

    pub fn append(&mut self, mut source: Self) {
        assert!(Arc::ptr_eq(&self.store, &source.store));
        let start = row_number(self.entries.len());
        let personal = std::mem::take(&mut source.personal).into_iter();
        self.personal
            .extend(personal.map(|(row, data)| (start + row, data)));
        self.entries.append(&mut source.entries);
    }

    /// A new list of the rows `keep` selects, without anything personal. Their
    /// records are shared, not copied.
    pub fn retained(&self, keep: impl Fn(usize) -> bool) -> Self {
        let mut next = Self::new(Arc::clone(&self.store));
        for (chunk, entries) in self.entries.chunks(CHUNK).enumerate() {
            let mut records = self.store.write();
            for (offset, entry) in entries.iter().enumerate() {
                if keep(chunk * CHUNK + offset) {
                    entry.records().for_each(|handle| records.retain(handle));
                    next.entries.push(*entry);
                }
            }
        }
        next
    }

    /// Digest of the items and their order. As long as this list exists, no
    /// other content of the same store has the same one.
    pub fn digest(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        for entry in &self.entries {
            entry.records().for_each(|record| record.hash(&mut hasher));
        }
        hasher.finish()
    }

    /// Whether row `index` is the same item with the same content as row
    /// `other_index` of `other`.
    pub fn same_row(&self, index: usize, other: &Self, other_index: usize) -> bool {
        // One store holds equal content only once.
        debug_assert!(Arc::ptr_eq(&self.store, &other.store));
        let (row, other) = (self.entries[index], other.entries[other_index]);
        row.records().eq(other.records())
    }

    /// Finish a listing whose entries were collected in any order. `rows` holds
    /// the positions to show, in order ([`SortPolicy::arrange`]); entries it
    /// leaves out, such as copies merged into another row, are released.
    /// `total` counts the rows before they were cut to a page. With a `scope`,
    /// every key needs its title.
    ///
    /// [`SortPolicy::arrange`]: crate::SortPolicy::arrange
    pub fn finish(
        mut self,
        rows: Vec<(usize, SortKey)>,
        total: usize,
        shape: ResponseShape,
        scope: Option<SearchScope>,
    ) -> StoredListing {
        let order = rows.iter().map(|(position, _)| *position);
        let personal = if order.len() == self.len() && order.clone().eq(0..self.len()) {
            std::mem::take(&mut self.personal)
        } else {
            self.select(order)
        };
        let total = Value::from(total.min(i32::MAX as usize));
        let envelope = (shape == ResponseShape::Counted).then(|| {
            let start = ("StartIndex".to_owned(), Value::from(0));
            [("TotalRecordCount".to_owned(), total), start]
                .into_iter()
                .collect()
        });
        // Consume sort keys as we index. A second vector of titles would keep
        // hundreds of MiB live on a multi-million-item inventory.
        let mut played = personal.iter().map(|(row, _)| *row as usize).peekable();
        let mut titles = rows.into_iter().enumerate().map(|(row, (_, key))| {
            let mut title = key.title.expect("indexed sort key");
            if played.next_if_eq(&row).is_some() {
                // The item is stored as nobody touched it.
                title.state = Some(State::default());
            }
            title
        });
        let index = scope.map(|scope| (scope, &mut titles as &mut dyn ExactSizeIterator<Item = _>));
        let listing = StoredListing::new(self, index, envelope);
        listing.with_personal(personal)
    }

    /// Apply a permutation or subset of the entries and release the others.
    /// Returns what the viewer did with those that are left.
    fn select(&mut self, order: impl Iterator<Item = usize>) -> Vec<(u32, Arc<PersonalData>)> {
        let mut source = self.entries.iter().copied().map(Some).collect::<Vec<_>>();
        let personal = std::mem::take(&mut self.personal);
        let mut personal: HashMap<_, _> = personal.into_iter().collect();
        let mut selected = Vec::with_capacity(personal.len());
        let rows = order.enumerate().map(|(row, index)| {
            if let Some(data) = personal.remove(&row_number(index)) {
                selected.push((row_number(row), data));
            }
            source[index]
                .take()
                .expect("listing selected an entry twice")
        });
        self.entries = rows.collect();
        for chunk in source.chunks(CHUNK) {
            let mut records = self.store.write();
            let left_out = chunk.iter().flatten();
            left_out
                .flat_map(|entry| entry.records())
                .for_each(|handle| records.release(handle));
        }
        selected
    }

    /// Without room for more items.
    pub(crate) fn shrunk(mut self) -> Self {
        self.entries.shrink_to_fit();
        self
    }

    /// Bytes of the list itself, excluding the records.
    pub(crate) fn own_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.entries.capacity() * std::mem::size_of::<Entry>()
    }

    /// Bytes of every record in the list, as if unshared.
    pub(crate) fn record_bytes(&self) -> usize {
        let sizes = self.entries.chunks(CHUNK).map(|chunk| {
            let records = self.store.read();
            let handles = chunk.iter().flat_map(|entry| entry.records());
            handles.map(|handle| records.size(handle)).sum::<usize>()
        });
        sizes.sum()
    }

    /// Bytes `lists` of one store take together. Records they share count once.
    pub fn joint_bytes(lists: &[&Self]) -> usize {
        let Some(first) = lists.first() else {
            return 0;
        };
        let entries = lists.iter().flat_map(|list| &list.entries);
        let handles = entries.flat_map(|entry| entry.records());
        let records = first.store.read().distinct_bytes(handles);
        records + lists.iter().map(|list| list.own_bytes()).sum::<usize>()
    }

    /// Charge the records to the cache. Idempotent.
    pub fn mark_cached(&self) {
        if !self.cached.swap(true, Ordering::AcqRel) {
            self.update_cached(Records::retain_cached);
        }
    }

    /// Stop charging the records to the cache. Idempotent. Readers may keep the
    /// list alive; its records then count only as store bytes.
    pub fn unmark_cached(&self) {
        if self.cached.swap(false, Ordering::AcqRel) {
            self.update_cached(Records::release_cached);
        }
    }

    fn update_cached(&self, update: fn(&mut Records, Handle)) {
        for chunk in self.entries.chunks(CHUNK) {
            let mut records = self.store.write();
            let handles = chunk.iter().flat_map(|entry| entry.records());
            handles.for_each(|handle| update(&mut records, handle));
        }
    }
}

impl Drop for ItemList {
    fn drop(&mut self) {
        self.unmark_cached();
        self.update_cached(Records::release);
    }
}

impl ItemStore {
    /// The records of each entry, to decode without holding a lock.
    pub(crate) fn copy(&self, entries: &[Entry]) -> Vec<(Encoded, Option<Encoded>)> {
        let mut copies = Vec::with_capacity(entries.len());
        for chunk in entries.chunks(CHUNK) {
            let records = self.read();
            let copy = |handle| records.get(handle).clone();
            let chunk = chunk.iter();
            copies.extend(chunk.map(|entry| (copy(entry.item), entry.overlay.map(copy))));
        }
        copies
    }

    /// The JSON text of each entry.
    pub(crate) fn render(&self, entries: &[Entry]) -> Vec<Vec<u8>> {
        let items = self.copy(entries).into_iter().map(|(item, overlay)| {
            let item = self.owned_json(item);
            match overlay {
                Some(overlay) => merge_fields(item, &self.json(&overlay)),
                None => item,
            }
        });
        items.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreStats;
    use serde_json::json;

    fn list(store: &Arc<ItemStore>, items: &[(&str, bool)]) -> ItemList {
        let mut list = ItemList::new(Arc::clone(store));
        let items = items.iter().map(|(id, played)| {
            json!({"Id": id, "Type": "Episode", "Name": id, "UserData": {"Played": played, "PlaybackPositionTicks": 0, "IsFavorite": false, "PlayCount": 0}})
        });
        list.extend_values(items).unwrap();
        list
    }

    #[test]
    fn a_list_with_changed_rows_shares_the_others() {
        let store = Arc::new(ItemStore::default());
        let old = list(&store, &[("a", false), ("b", false), ("c", false)]);
        let changed = list(&store, &[("c", false), ("b", true), ("d", false)]);
        assert!(old.same_row(2, &changed, 0));
        assert!(!old.same_row(1, &changed, 1));

        let mut new = old.retained(|row| row == 0);
        new.append(changed);
        let joint = ItemList::joint_bytes(&[&old, &new]);
        let own = old.own_bytes() + new.own_bytes();
        assert_eq!(joint, own + store.stats().bytes);
        drop(old);
        let items = new.media_items(0..new.len()).map(Result::unwrap);
        let ids: Vec<_> = items.map(|item| item.id).collect();
        assert_eq!(ids, ["a", "c", "b", "d"]);
        drop(new);
        assert_eq!(store.stats(), StoreStats::default());
    }
}
