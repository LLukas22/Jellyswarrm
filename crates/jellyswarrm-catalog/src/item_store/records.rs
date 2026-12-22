//! The records behind an [`ItemStore`](super::ItemStore): reference-counted
//! slots, found again by content or by an item's identity.
use super::Encoded;
use jellyswarrm_media::ServerId;
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    num::NonZeroU32,
};

/// An item's registered identity: the backend, the response shape and a
/// 128-bit digest of the item's backend ID, which no two items share in
/// practice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ItemKey {
    server: ServerId,
    shape: u64,
    id: u128,
}

impl ItemKey {
    pub(crate) fn new(server: ServerId, shape: u64, id: &str) -> Self {
        let half = |seed: u8| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            seed.hash(&mut hasher);
            id.hash(&mut hasher);
            hasher.finish()
        };
        Self {
            server,
            shape,
            id: (u128::from(half(0)) << 64) | u128::from(half(1)),
        }
    }

    fn hash_value(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

/// Index of an occupied slot. Debug builds also check the slot's generation,
/// so a released record can never be read through a stale handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    generation: u32,
    references: u32,
    /// References held by listings that are in the cache.
    cached: u32,
    /// Content hash, or the identity's hash of a registered record.
    hash: u64,
    /// Next slot with the same hash in the same index.
    next: Option<NonZeroU32>,
    bytes: usize,
    value: Option<Encoded>,
    link: Link,
}

/// How a slot is found.
enum Link {
    /// By content, through `Records::index`.
    Content,
    /// By identity, through `Records::keyed`.
    Keyed(Box<Keyed>),
    /// No longer found: a registered record whose identity was forgotten.
    Detached,
}

struct Keyed {
    key: ItemKey,
    /// Hash of the backend's `Etag` for the stored version.
    etag: u64,
}

/// Accounted per record in addition to its value: the slot and its share of
/// the hash index.
const SLOT_OVERHEAD: usize = std::mem::size_of::<Slot>() + 24;

#[derive(Default)]
pub(crate) struct Records {
    /// Existing listings can change only when a registered item is replaced.
    pub(super) revision: u64,
    slots: Slab,
    free: Vec<u32>,
    /// First slot of each content hash chain.
    index: HashMap<u64, NonZeroU32>,
    /// First slot of each identity hash chain.
    keyed: HashMap<u64, NonZeroU32>,
    /// Registered records per backend and response shape.
    shapes: HashMap<(ServerId, u64), usize>,
    pub(super) bytes: usize,
    pub(super) records: usize,
    pub(super) keyed_records: usize,
    /// Bytes of the records referenced by at least one cached listing.
    pub(super) cached_bytes: usize,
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

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut Slot> {
        self.chunks.iter_mut().flatten()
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

/// Remove `target` from the hash chain of `hash` in `index`.
fn unlink(
    slots: &mut Slab,
    index: &mut HashMap<u64, NonZeroU32>,
    hash: u64,
    target: NonZeroU32,
    next: Option<NonZeroU32>,
) {
    let head = index.get(&hash).copied();
    if head == Some(target) {
        match next {
            Some(next) => {
                index.insert(hash, next);
            }
            None => {
                index.remove(&hash);
            }
        }
        return;
    }
    let mut cursor = head;
    while let Some(index) = cursor {
        let previous = &mut slots[index.get() as usize - 1];
        if previous.next == Some(target) {
            previous.next = next;
            return;
        }
        cursor = previous.next;
    }
}

impl Records {
    /// Reference an existing record with this exact content or add it.
    /// Returns the handle and the bytes newly allocated for it.
    /// `same` compares the content of records in different encodings.
    pub(crate) fn acquire(
        &mut self,
        value: Encoded,
        hash: u64,
        same: impl Fn(&Encoded, &Encoded) -> bool,
    ) -> (Handle, usize) {
        let mut cursor = self.index.get(&hash).copied();
        while let Some(index) = cursor {
            let slot = &mut self.slots[index.get() as usize - 1];
            if slot
                .value
                .as_ref()
                .is_some_and(|stored| *stored == value || same(stored, &value))
            {
                slot.references += 1;
                return (
                    Handle {
                        index,
                        #[cfg(debug_assertions)]
                        generation: slot.generation,
                    },
                    0,
                );
            }
            cursor = slot.next;
        }
        let bytes = SLOT_OVERHEAD + value.len();
        self.allocate(value, hash, Link::Content, bytes)
    }

    fn handle(&self, index: NonZeroU32) -> Handle {
        Handle {
            index,
            #[cfg(debug_assertions)]
            generation: self.slots[index.get() as usize - 1].generation,
        }
    }

    /// The registered record of `key`.
    fn find_keyed(&self, key: &ItemKey, hash: u64) -> Option<NonZeroU32> {
        let mut cursor = self.keyed.get(&hash).copied();
        while let Some(index) = cursor {
            let slot = &self.slots[index.get() as usize - 1];
            if matches!(&slot.link, Link::Keyed(keyed) if keyed.key == *key) {
                return Some(index);
            }
            cursor = slot.next;
        }
        None
    }

    /// Reference the record registered under `key`, or register `value`.
    /// A record of another version is replaced in place, so every listing
    /// referencing it serves `value` from now on, unless `value` was read
    /// from the registry: the record then changed since and is newer.
    /// Returns the handle and the bytes newly allocated for it.
    pub(crate) fn acquire_keyed(
        &mut self,
        key: ItemKey,
        etag: u64,
        value: Encoded,
        known: bool,
    ) -> (Handle, usize) {
        let hash = key.hash_value();
        let bytes = SLOT_OVERHEAD + std::mem::size_of::<Keyed>() + value.len();
        let Some(index) = self.find_keyed(&key, hash) else {
            let shape = (key.server, key.shape);
            let link = Link::Keyed(Box::new(Keyed { key, etag }));
            *self.shapes.entry(shape).or_default() += 1;
            self.keyed_records += 1;
            return self.allocate(value, hash, link, bytes);
        };
        let slot = &mut self.slots[index.get() as usize - 1];
        slot.references += 1;
        let Link::Keyed(keyed) = &mut slot.link else {
            unreachable!("registered records are keyed");
        };
        let mut added = 0;
        if !known && keyed.etag != etag {
            self.revision = self.revision.wrapping_add(1);
            keyed.etag = etag;
            let previous = std::mem::replace(&mut slot.bytes, bytes);
            slot.value = Some(value);
            self.bytes = self.bytes - previous + bytes;
            if slot.cached > 0 {
                self.cached_bytes = self.cached_bytes - previous + bytes;
            }
            added = bytes;
        }
        (self.handle(index), added)
    }

    /// Whether items of this backend and response shape are registered.
    pub(super) fn has_shape(&self, server: ServerId, shape: u64) -> bool {
        self.shapes.contains_key(&(server, shape))
    }

    /// The record registered under `key`, if its version is still `etag`.
    pub(crate) fn current(&self, key: &ItemKey, etag: u64) -> Option<&Encoded> {
        let index = self.find_keyed(key, key.hash_value())?;
        let slot = &self.slots[index.get() as usize - 1];
        match &slot.link {
            Link::Keyed(keyed) if keyed.etag == etag => slot.value.as_ref(),
            _ => None,
        }
    }

    /// Stop finding registered records by identity. Listings keep them.
    pub(crate) fn detach_keys(&mut self) {
        for slot in self.slots.iter_mut() {
            if matches!(slot.link, Link::Keyed(_)) {
                slot.link = Link::Detached;
                slot.next = None;
            }
        }
        self.keyed.clear();
        self.shapes.clear();
        self.keyed_records = 0;
    }

    fn allocate(&mut self, value: Encoded, hash: u64, link: Link, bytes: usize) -> (Handle, usize) {
        let index_map = match link {
            Link::Keyed(_) => &self.keyed,
            _ => &self.index,
        };
        let next = index_map.get(&hash).copied();
        let position = match self.free.pop() {
            Some(position) => position as usize,
            None => {
                self.slots.push(Slot {
                    generation: 0,
                    references: 0,
                    cached: 0,
                    hash: 0,
                    next: None,
                    bytes: 0,
                    value: None,
                    link: Link::Content,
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
        let keyed = matches!(link, Link::Keyed(_));
        slot.link = link;
        if keyed {
            self.keyed.insert(hash, index);
        } else {
            self.index.insert(hash, index);
        }
        self.bytes += bytes;
        self.records += 1;
        (
            Handle {
                index,
                #[cfg(debug_assertions)]
                generation: slot.generation,
            },
            bytes,
        )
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
        let (hash, next) = (slot.hash, slot.next.take());
        let link = std::mem::replace(&mut slot.link, Link::Content);
        self.bytes -= slot.bytes;
        self.records -= 1;
        slot.value = None;
        slot.bytes = 0;
        slot.generation = slot.generation.wrapping_add(1);
        match link {
            Link::Content => unlink(&mut self.slots, &mut self.index, hash, handle.index, next),
            Link::Keyed(keyed) => {
                unlink(&mut self.slots, &mut self.keyed, hash, handle.index, next);
                self.keyed_records -= 1;
                let shape = (keyed.key.server, keyed.key.shape);
                if let Some(count) = self.shapes.get_mut(&shape) {
                    *count -= 1;
                    if *count == 0 {
                        self.shapes.remove(&shape);
                    }
                }
            }
            Link::Detached => {}
        }
        self.free.push(position as u32);
        // Let a store that shrank a lot return its slab to the allocator.
        if self.records == 0 {
            self.slots = Slab::default();
            self.free = Vec::new();
            self.index = HashMap::new();
            self.keyed = HashMap::new();
            self.shapes = HashMap::new();
        }
    }

    /// Bytes accounted to a record.
    pub(crate) fn size(&self, handle: Handle) -> usize {
        self.slots[handle.slot()].bytes
    }

    /// Count a cached listing's reference. A record shared by several cached
    /// listings is charged once.
    pub(crate) fn retain_cached(&mut self, handle: Handle) {
        let slot = &mut self.slots[handle.slot()];
        slot.cached += 1;
        if slot.cached == 1 {
            self.cached_bytes += slot.bytes;
        }
    }

    pub(crate) fn release_cached(&mut self, handle: Handle) {
        let slot = &mut self.slots[handle.slot()];
        slot.cached = slot
            .cached
            .checked_sub(1)
            .expect("cached record released more often than retained");
        if slot.cached == 0 {
            self.cached_bytes -= slot.bytes;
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
            .map(|value| records.acquire(value, 7, |_, _| false).0)
            .collect::<Vec<_>>();
        records.release(handles[1]);
        assert_eq!(records.records, 2);
        assert_eq!(records.get(handles[0]), &text("a"));
        assert_eq!(records.get(handles[2]), &text("c"));
        let (again, _) = records.acquire(text("a"), 7, |_, _| false);
        assert_eq!(again.index, handles[0].index);
        let (reused, _) = records.acquire(text("d"), 7, |_, _| false);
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
        let (old, _) = records.acquire(text("old"), 1, |_, _| false);
        let (_keep, _) = records.acquire(text("keep"), 2, |_, _| false);
        records.release(old);
        let _ = records.acquire(text("new"), 3, |_, _| false);
        let _ = records.get(old);
    }
}
