//! The records behind an [`ItemStore`](super::ItemStore): reference-counted
//! slots, found again by content.
use super::Encoded;
use crate::search::Title;
use std::{collections::HashMap, num::NonZeroU32, sync::Arc};

/// Index of an occupied slot. Debug builds also check the slot's generation,
/// so a released record can never be read through a stale handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Handle {
    index: NonZeroU32,
    #[cfg(debug_assertions)]
    generation: u32,
}

impl Handle {
    fn slot(self) -> usize {
        self.index.get() as usize - 1
    }
}

struct Slot {
    #[cfg(debug_assertions)]
    generation: u32,
    references: u32,
    /// References held by listings that are in the cache.
    cached: u32,
    /// References held by lists that stay in memory anyway.
    pinned: u32,
    /// Content hash.
    hash: u64,
    /// Next slot with the same hash.
    next: Option<NonZeroU32>,
    bytes: usize,
    value: Option<Encoded>,
    /// What indexes hold of the item, once one lists it.
    title: Option<Arc<Title>>,
}

impl Slot {
    /// Whether it is only kept for cached listings.
    fn is_charged(&self) -> bool {
        self.cached > 0 && self.pinned == 0
    }
}

/// Accounted per record in addition to its value: the slot and its share of
/// the hash index.
const SLOT_OVERHEAD: usize = std::mem::size_of::<Slot>() + 24;

#[derive(Default)]
pub(crate) struct Records {
    slots: Slab,
    free: Vec<u32>,
    /// First slot of each content hash chain.
    index: HashMap<u64, NonZeroU32>,
    pub(super) bytes: usize,
    pub(super) records: usize,
    /// Bytes of the records that are only kept for cached listings, and of the
    /// rows that these share.
    pub(crate) cached_bytes: usize,
}

/// Slots in fixed-size chunks. A large store grows by one chunk at a time
/// instead of doubling, which would copy every slot under the write lock and
/// leave up to half of the allocation unused.
#[derive(Default)]
struct Slab {
    chunks: Vec<Vec<Slot>>,
    len: usize,
}

const SLAB_CHUNK: usize = 4096;

impl Slab {
    fn len(&self) -> usize {
        self.len
    }

    fn push(&mut self, slot: Slot) {
        if self.len.is_multiple_of(SLAB_CHUNK) {
            self.chunks.push(Vec::with_capacity(SLAB_CHUNK));
        }
        self.chunks
            .last_mut()
            .expect("a chunk with room exists")
            .push(slot);
        self.len += 1;
    }
}

impl std::ops::Index<usize> for Slab {
    type Output = Slot;
    fn index(&self, index: usize) -> &Slot {
        &self.chunks[index / SLAB_CHUNK][index % SLAB_CHUNK]
    }
}

impl std::ops::IndexMut<usize> for Slab {
    fn index_mut(&mut self, index: usize) -> &mut Slot {
        &mut self.chunks[index / SLAB_CHUNK][index % SLAB_CHUNK]
    }
}

impl Records {
    /// Remove `target` from the chain of `hash`.
    fn unlink(&mut self, hash: u64, target: NonZeroU32, next: Option<NonZeroU32>) {
        let mut cursor = self.index.get(&hash).copied();
        if cursor == Some(target) {
            match next {
                Some(next) => self.index.insert(hash, next),
                None => self.index.remove(&hash),
            };
            return;
        }
        while let Some(index) = cursor {
            let previous = &mut self.slots[index.get() as usize - 1];
            if previous.next == Some(target) {
                previous.next = next;
                return;
            }
            cursor = previous.next;
        }
    }

    /// Add a reference to a record that is already referenced.
    pub(crate) fn retain(&mut self, handle: Handle) {
        self.slots[handle.slot()].references += 1;
    }

    /// Reference an existing record with this exact content or add it.
    /// `same` compares the content of records in different encodings.
    pub(crate) fn acquire(
        &mut self,
        value: Encoded,
        hash: u64,
        same: impl Fn(&Encoded, &Encoded) -> bool,
    ) -> Handle {
        let mut cursor = self.index.get(&hash).copied();
        while let Some(index) = cursor {
            let slot = &mut self.slots[index.get() as usize - 1];
            if slot
                .value
                .as_ref()
                .is_some_and(|stored| *stored == value || same(stored, &value))
            {
                slot.references += 1;
                return Handle {
                    index,
                    #[cfg(debug_assertions)]
                    generation: slot.generation,
                };
            }
            cursor = slot.next;
        }
        self.allocate(value, hash)
    }

    fn allocate(&mut self, value: Encoded, hash: u64) -> Handle {
        let bytes = SLOT_OVERHEAD + value.len();
        let next = self.index.get(&hash).copied();
        let position = match self.free.pop() {
            Some(position) => position as usize,
            None => {
                self.slots.push(Slot {
                    #[cfg(debug_assertions)]
                    generation: 0,
                    references: 0,
                    cached: 0,
                    pinned: 0,
                    hash: 0,
                    next: None,
                    bytes: 0,
                    value: None,
                    title: None,
                });
                self.slots.len() - 1
            }
        };
        let index = NonZeroU32::new(
            u32::try_from(position + 1).expect("item store exceeds u32::MAX records"),
        )
        .expect("slot indexes start at one");
        let slot = &mut self.slots[position];
        slot.references = 1;
        slot.cached = 0;
        slot.hash = hash;
        slot.next = next;
        slot.bytes = bytes;
        slot.value = Some(value);
        self.index.insert(hash, index);
        self.bytes += bytes;
        self.records += 1;
        Handle {
            index,
            #[cfg(debug_assertions)]
            generation: slot.generation,
        }
    }

    pub(crate) fn get(&self, handle: Handle) -> &Encoded {
        let slot = &self.slots[handle.slot()];
        #[cfg(debug_assertions)]
        assert_eq!(slot.generation, handle.generation, "stale item handle");
        debug_assert!(slot.references > 0, "released item handle");
        slot.value
            .as_ref()
            .expect("referenced records are occupied")
    }

    /// Keep `title` with the item it describes, so that every index over the
    /// item shares it. Also returns the bytes of a title that is not kept there
    /// because the item has a different one: merged items can look the same but
    /// be found by other names, those of their copies.
    pub(crate) fn describe(&mut self, handle: Handle, title: Title) -> (Arc<Title>, usize) {
        let slot = &mut self.slots[handle.slot()];
        match &slot.title {
            Some(known) if **known == title => return (Arc::clone(known), 0),
            Some(_) => {
                let bytes = title.bytes();
                return (Arc::new(title), bytes);
            }
            None => {}
        }
        let bytes = title.bytes();
        slot.bytes += bytes;
        self.bytes += bytes;
        if slot.is_charged() {
            self.cached_bytes += bytes;
        }
        (Arc::clone(slot.title.insert(Arc::new(title))), 0)
    }

    pub(crate) fn release(&mut self, handle: Handle) {
        let position = handle.slot();
        let slot = &mut self.slots[position];
        #[cfg(debug_assertions)]
        assert_eq!(slot.generation, handle.generation, "stale item handle");
        slot.references = slot
            .references
            .checked_sub(1)
            .expect("item record released more often than acquired");
        if slot.references > 0 {
            return;
        }
        debug_assert_eq!(slot.cached, 0, "cached record released");
        debug_assert_eq!(slot.pinned, 0, "pinned record released");
        let (hash, next) = (slot.hash, slot.next.take());
        self.bytes -= slot.bytes;
        self.records -= 1;
        slot.value = None;
        slot.title = None;
        slot.bytes = 0;
        #[cfg(debug_assertions)]
        {
            slot.generation = slot.generation.wrapping_add(1);
        }
        self.unlink(hash, handle.index, next);
        self.free.push(position as u32);
        // Let a store that shrank a lot return its slab to the allocator.
        if self.records == 0 {
            self.slots = Slab::default();
            self.free = Vec::new();
            self.index = HashMap::new();
        }
    }

    /// Bytes a record takes on behalf of cached listings.
    pub(crate) fn unpinned_bytes(&self, handle: Handle) -> usize {
        let slot = &self.slots[handle.slot()];
        if slot.pinned > 0 {
            0
        } else {
            slot.bytes
        }
    }

    /// Count a cached listing's reference. A record shared by several cached
    /// listings is charged once, and one that is pinned not at all.
    pub(crate) fn retain_cached(&mut self, handle: Handle) {
        self.recount(handle, |slot| slot.cached += 1);
    }

    pub(crate) fn release_cached(&mut self, handle: Handle) {
        self.recount(handle, |slot| {
            let left = slot.cached.checked_sub(1);
            slot.cached = left.expect("cached record released more often than retained");
        });
    }

    /// The record stays in memory whatever is cached.
    pub(crate) fn pin(&mut self, handle: Handle) {
        self.recount(handle, |slot| slot.pinned += 1);
    }

    pub(crate) fn unpin(&mut self, handle: Handle) {
        self.recount(handle, |slot| {
            let left = slot.pinned.checked_sub(1);
            slot.pinned = left.expect("record unpinned more often than pinned");
        });
    }

    fn recount(&mut self, handle: Handle, change: impl FnOnce(&mut Slot)) {
        let slot = &mut self.slots[handle.slot()];
        let before = slot.is_charged();
        change(slot);
        match (before, slot.is_charged()) {
            (false, true) => self.cached_bytes += slot.bytes,
            (true, false) => self.cached_bytes -= slot.bytes,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freed_slots_are_reused_and_hash_chains_survive_removal() {
        let mut records = Records::default();
        // Force three different records into one hash chain.
        let text = |name: &str| Encoded::Json(name.as_bytes().into());
        let values = ["a", "b", "c"].map(text);
        let handles = values
            .into_iter()
            .map(|value| records.acquire(value, 7, |_, _| false))
            .collect::<Vec<_>>();
        records.release(handles[1]);
        assert_eq!(records.records, 2);
        assert_eq!(records.get(handles[0]), &text("a"));
        assert_eq!(records.get(handles[2]), &text("c"));
        let again = records.acquire(text("a"), 7, |_, _| false);
        assert_eq!(again.index, handles[0].index);
        let reused = records.acquire(text("d"), 7, |_, _| false);
        assert_eq!(reused.index, handles[1].index, "the freed slot is reused");
        assert_ne!(reused, handles[1], "with a new generation");
        for handle in [handles[0], again, handles[2], reused] {
            records.release(handle);
        }
        assert_eq!(records.records, 0);
        assert_eq!(records.bytes, 0);
        assert!(records.index.is_empty());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "stale item handle")]
    fn a_stale_handle_cannot_read_a_reused_slot() {
        let mut records = Records::default();
        let text = |name: &str| Encoded::Json(name.as_bytes().into());
        let old = records.acquire(text("old"), 1, |_, _| false);
        let _keep = records.acquire(text("keep"), 2, |_, _| false);
        records.release(old);
        let _ = records.acquire(text("new"), 3, |_, _| false);
        let _ = records.get(old);
    }
}
