//! Shared storage for the items of cached catalog listings.
//!
//! A listing keeps an ordered list of [`Entry`] handles instead of its own
//! copy of every item. Items are stored once as records in a reference-counted
//! slab, so two sorts of one library, two devices of one
//! viewer, or two viewers who see the same episode share its record. What
//! belongs to the viewer, such as `UserData`, is a separate overlay record,
//! so viewers with different watched state still share the rest of the item.
//!
//! Records are freed when the last listing referencing them is dropped, which
//! happens when the cache evicts or replaces it. The store therefore knows its
//! exact retained size, and the cache charges shared records once.
//!
//! Items of scans that share data between viewers are registered under
//! their identity: backend, response shape and backend ID, see
//! [`super::shared_items`]. Every listing of such an item points at the one
//! registered record, which a later scan of any viewer replaces in place when
//! the backend reports a new version, so every listing serves the newest
//! data anyone fetched. Other records are matched by exact content,
//! including which fields are present. A response that requested fewer
//! fields gets its own record and never renders fields it did not receive.
//!
//! A record is JSON text. Once the store has seen enough records, it trains
//! a zstd dictionary on them and compresses each further record with it, on
//! its own, so any record can still be read alone. An
//! episode then takes about 200 bytes instead of about 2 KB as a parsed
//! tree. Reading a record back costs a few microseconds, which only the
//! items of a served page pay.
use crate::application::error::ApplicationError;
use serde_json::{Map, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    hash::{Hash, Hasher},
    num::NonZeroU32,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
    },
};
use zstd::zstd_safe::{CCtx, CDict, DCtx, DDict};

use super::postprocessing::Pagination;
use super::shared_items::PageRecords;
use crate::{domain::ids::ServerId, protocol::models::MediaItem};

/// Items converted or interned per lock acquisition, so a large listing
/// never blocks other readers or writers for long.
const CHUNK: usize = 1024;
const USER_DATA: &str = "UserData";
/// Records the dictionary is trained on, and its size.
// Training holds a second copy of the samples and leaves those first
// records uncompressed. Start packing even on smaller libraries.
const TRAINING_RECORDS: usize = 512;
const DICTIONARY_BYTES: usize = 16 * 1024;
/// As small as higher levels with a dictionary, and faster.
const COMPRESSION_LEVEL: i32 = 1;

/// A record's content: JSON text, compressed with the store's dictionary
/// once it has one. Equal content always has equal bytes, because records
/// are compressed with one dictionary and setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Encoded {
    Json(Box<[u8]>),
    Packed(Box<[u8]>),
}

impl Encoded {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Json(bytes) | Self::Packed(bytes) => bytes.len(),
        }
    }
}

/// An item's registered identity: the backend, the response shape and a
/// 128-bit digest of the item's backend ID, which no two items share in
/// practice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct ItemKey {
    server: ServerId,
    shape: u64,
    id: u128,
}

impl ItemKey {
    pub(super) fn new(server: ServerId, shape: u64, id: &str) -> Self {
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

/// An item converted to records, not yet referenced by a listing.
struct PendingEntry {
    item: PendingItem,
    /// The viewer's part of the item, as a JSON object.
    overlay: Option<(Encoded, u64)>,
    /// The overlay replaces fields of the item.
    overrides: bool,
}

enum PendingItem {
    /// Stored by content, with its content hash.
    Content(Encoded, u64),
    /// Registered under its identity.
    Keyed {
        key: ItemKey,
        /// Hash of the backend's `Etag`.
        etag: u64,
        value: Encoded,
        /// `value` is the registered record, read when the scan found it
        /// current.
        known: bool,
    },
}

/// The store's compression dictionary, trained on the first items it saw.
struct Dictionary {
    compress: CDict<'static>,
    decompress: DDict<'static>,
}

thread_local! {
    /// Compression contexts are expensive to create, so each thread keeps
    /// one. They hold no dictionary between calls.
    static COMPRESSOR: RefCell<CCtx<'static>> = RefCell::new(CCtx::create());
    static DECOMPRESSOR: RefCell<DCtx<'static>> = RefCell::new(DCtx::create());
}

fn content_hash(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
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

/// One listed item: its shared record and the viewer's overlay, if any.
#[derive(Clone, Copy, Debug)]
struct Entry {
    item: Handle,
    overlay: Option<Handle>,
    /// The overlay replaces fields of the item, so the two cannot simply be
    /// concatenated.
    overrides: bool,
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
struct Records {
    /// Existing listings can change only when a registered item is replaced.
    revision: u64,
    slots: Slab,
    free: Vec<u32>,
    /// First slot of each content hash chain.
    index: HashMap<u64, NonZeroU32>,
    /// First slot of each identity hash chain.
    keyed: HashMap<u64, NonZeroU32>,
    /// Registered records per backend and response shape.
    shapes: HashMap<(ServerId, u64), usize>,
    bytes: usize,
    records: usize,
    keyed_records: usize,
    /// Bytes of the records referenced by at least one cached listing.
    cached_bytes: usize,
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
    fn acquire(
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
    fn acquire_keyed(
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

    /// Registered records of `keys` whose version is still the given one.
    fn current(&self, key: &ItemKey, etag: u64) -> Option<&Encoded> {
        let index = self.find_keyed(key, key.hash_value())?;
        let slot = &self.slots[index.get() as usize - 1];
        match &slot.link {
            Link::Keyed(keyed) if keyed.etag == etag => slot.value.as_ref(),
            _ => None,
        }
    }

    /// Stop finding registered records by identity. Listings keep them.
    fn detach_keys(&mut self) {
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

    fn get(&self, handle: Handle) -> &Encoded {
        let slot = &self.slots[handle.slot()];
        #[cfg(debug_assertions)]
        assert_eq!(slot.generation, handle.generation, "stale item handle");
        debug_assert!(slot.references > 0, "released item handle");
        slot.value
            .as_ref()
            .expect("referenced records are occupied")
    }

    fn release(&mut self, handle: Handle) {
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

    /// Count a cached listing's reference. A record shared by several cached
    /// listings is charged once.
    fn retain_cached(&mut self, handle: Handle) {
        let slot = &mut self.slots[handle.slot()];
        slot.cached += 1;
        if slot.cached == 1 {
            self.cached_bytes += slot.bytes;
        }
    }

    fn release_cached(&mut self, handle: Handle) {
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

/// Retained size of the shared records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StoreStats {
    pub(crate) records: usize,
    /// Records registered under an item's identity.
    pub(crate) keyed: usize,
    pub(crate) bytes: usize,
    /// Bytes of the records that cached listings reference. Records held only
    /// by running scans or by readers of evicted listings are not included.
    pub(crate) cached_bytes: usize,
}

#[derive(Default)]
pub(crate) struct ItemStore {
    records: RwLock<Records>,
    /// Set once trained; `None` if training failed.
    dictionary: OnceLock<Option<Dictionary>>,
    /// Item JSON collected for training, until the dictionary exists.
    samples: Mutex<Vec<Vec<u8>>>,
}

impl ItemStore {
    pub(super) fn revision(&self) -> u64 {
        self.read().revision
    }

    pub(crate) fn stats(&self) -> StoreStats {
        let records = self.read();
        StoreStats {
            records: records.records,
            keyed: records.keyed_records,
            bytes: records.bytes,
            cached_bytes: records.cached_bytes,
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Records> {
        // Records are only mutated in short sections that cannot panic halfway.
        self.records.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Records> {
        self.records.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn dictionary(&self) -> Option<&Dictionary> {
        self.dictionary.get().and_then(Option::as_ref)
    }

    /// Note a record for training, and train once there are enough. Records
    /// encoded before that stay plain JSON.
    fn sample(&self, json: &[u8]) {
        if self.dictionary.get().is_some() {
            return;
        }
        let Ok(mut samples) = self.samples.try_lock() else {
            return;
        };
        if samples.len() < TRAINING_RECORDS {
            samples.push(json.to_vec());
        }
        if samples.len() < TRAINING_RECORDS || self.dictionary.get().is_some() {
            return;
        }
        let trained = zstd::dict::from_samples(&samples, DICTIONARY_BYTES)
            .inspect_err(|error| {
                tracing::debug!("Catalog records stay uncompressed: {error}");
            })
            .ok()
            .map(|dictionary| Dictionary {
                compress: CDict::create(&dictionary, COMPRESSION_LEVEL),
                decompress: DDict::create(&dictionary),
            });
        let _ = self.dictionary.set(trained);
        *samples = Vec::new();
    }

    /// Encode a record, compressed once the store has a dictionary.
    fn encode(&self, value: &Value) -> Result<(Encoded, u64), serde_json::Error> {
        let json = serde_json::to_vec(value)?;
        let hash = content_hash(&json);
        Ok((self.encode_json(json), hash))
    }

    /// Encode JSON text the way records are, for other item data kept in
    /// memory, such as the data shared between viewers.
    pub(super) fn encode_json(&self, json: Vec<u8>) -> Encoded {
        let Some(dictionary) = self.dictionary() else {
            self.sample(&json);
            return Encoded::Json(json.into_boxed_slice());
        };
        let packed = COMPRESSOR.with_borrow_mut(|context| {
            let mut packed = Vec::with_capacity(zstd::zstd_safe::compress_bound(json.len()));
            context
                .compress_using_cdict(&mut packed, &json, &dictionary.compress)
                .map(|_| packed)
        });
        match packed {
            Ok(packed) => Encoded::Packed(packed.into_boxed_slice()),
            Err(_) => Encoded::Json(json.into_boxed_slice()),
        }
    }

    /// The JSON text of a record.
    pub(super) fn json<'a>(&self, value: &'a Encoded) -> std::borrow::Cow<'a, [u8]> {
        match value {
            Encoded::Json(json) => std::borrow::Cow::Borrowed(json),
            Encoded::Packed(packed) => {
                let dictionary = self
                    .dictionary()
                    .expect("packed records were compressed with the store's dictionary");
                let size = zstd::zstd_safe::get_frame_content_size(packed)
                    .ok()
                    .flatten()
                    .expect("packed records record their size") as usize;
                DECOMPRESSOR.with_borrow_mut(|context| {
                    let mut json = Vec::with_capacity(size);
                    context
                        .decompress_using_ddict(&mut json, packed, &dictionary.decompress)
                        .expect("packed records decompress");
                    std::borrow::Cow::Owned(json)
                })
            }
        }
    }

    /// The JSON text of a record, taking the record's buffer when it is not packed.
    fn owned_json(&self, value: Encoded) -> Vec<u8> {
        match value {
            Encoded::Json(json) => json.into_vec(),
            packed => self.json(&packed).into_owned(),
        }
    }

    /// Move a materialized catalog response into shared records. Typed items
    /// are serialized and compacted one at a time, so the whole listing never
    /// exists as one JSON tree.
    pub(super) fn store_listing(
        self: &Arc<Self>,
        response: impl Into<super::snapshots::SnapshotBody>,
    ) -> Result<StoredListing, ApplicationError> {
        use crate::protocol::models::ItemsResponseVariants;
        match response.into() {
            super::snapshots::SnapshotBody::Stored(listing) => Ok(listing),
            super::snapshots::SnapshotBody::Items(ItemsResponseVariants::WithCount(counted)) => {
                let mut envelope = Map::new();
                envelope.insert("TotalRecordCount".into(), counted.total_record_count.into());
                envelope.insert("StartIndex".into(), counted.start_index.into());
                self.store_items(
                    Some(envelope),
                    counted.items.into_iter().map(serde_json::to_value),
                )
            }
            super::snapshots::SnapshotBody::Items(ItemsResponseVariants::Bare(items)) => {
                self.store_items(None, items.into_iter().map(serde_json::to_value))
            }
            super::snapshots::SnapshotBody::Json(Value::Array(items)) => {
                self.store_items(None, items.into_iter().map(Ok))
            }
            super::snapshots::SnapshotBody::Json(Value::Object(mut envelope)) => {
                match envelope.remove("Items") {
                    Some(Value::Array(items)) => {
                        self.store_items(Some(envelope), items.into_iter().map(Ok))
                    }
                    _ => Err(ApplicationError::Internal(anyhow::anyhow!(
                        "materialized catalog Items must be an array"
                    ))),
                }
            }
            super::snapshots::SnapshotBody::Json(_) => Err(ApplicationError::Internal(
                anyhow::anyhow!("invalid materialized catalog envelope"),
            )),
        }
    }

    fn store_items(
        self: &Arc<Self>,
        envelope: Option<Map<String, Value>>,
        items: impl ExactSizeIterator<Item = Result<Value, serde_json::Error>>,
    ) -> Result<StoredListing, ApplicationError> {
        let mut listing = StoredListing::new(self.clone());
        listing.envelope = envelope;
        listing.entries.reserve_exact(items.len());
        listing.extend_values(items)?;
        Ok(listing)
    }

    /// Separate an item's `UserData` object, which is personal, from the rest.
    fn split(&self, item: Value) -> PendingEntry {
        let (item, user_data) = match item {
            Value::Object(mut fields) => match fields.remove(USER_DATA) {
                Some(user_data @ Value::Object(_)) => (Value::Object(fields), Some(user_data)),
                Some(other) => {
                    fields.insert(USER_DATA.into(), other);
                    (Value::Object(fields), None)
                }
                None => (Value::Object(fields), None),
            },
            other => (other, None),
        };
        let encode = |value: &Value| self.encode(value).expect("JSON values always serialize");
        let (item, hash) = encode(&item);
        PendingEntry {
            item: PendingItem::Content(item, hash),
            overlay: user_data.map(|user_data| {
                encode(&Value::Object(Map::from_iter([(
                    USER_DATA.into(),
                    user_data,
                )])))
            }),
            overrides: false,
        }
    }

    /// The registered records of `items` that are still current, read under
    /// one lock.
    pub(super) fn current_records<'a>(
        &self,
        items: impl Iterator<Item = Option<(&'a ItemKey, u64)>>,
    ) -> Vec<Option<Encoded>> {
        let records = self.read();
        items
            .map(|item| item.and_then(|(key, etag)| records.current(key, etag).cloned()))
            .collect()
    }

    /// Whether items of this backend and response shape are registered.
    pub(super) fn has_shape(&self, server: ServerId, shape: u64) -> bool {
        self.read().shapes.contains_key(&(server, shape))
    }

    /// Stop finding registered records by identity, for example because the
    /// backends they came from changed. Listings keep serving them.
    pub(super) fn forget_identities(&self) {
        self.write().detach_keys();
    }
}

/// Items converted to records, not yet added to a listing. Converting is the
/// expensive part and takes no lock, so scans do it as pages arrive, in
/// parallel, and only add the records in order.
pub(super) struct PreparedItems(Vec<PendingEntry>);

impl ItemStore {
    /// Convert translated items. `records` registers the items of a scan
    /// that shares item data, and names the fields that go to each viewer's
    /// overlay. `renamed` gives fields this listing presents differently,
    /// which go to the overlay too, so the registered record stays as the
    /// backend described the item.
    pub(super) fn prepare(
        &self,
        items: Vec<MediaItem>,
        records: Option<PageRecords>,
        renamed: impl Fn(&MediaItem) -> Map<String, Value>,
    ) -> Result<PreparedItems, ApplicationError> {
        let (personal, mut records) = match records {
            Some(records) if records.items.len() == items.len() => {
                (records.personal, Some(records.items.into_iter()))
            }
            _ => (Arc::from([USER_DATA].as_slice()), None),
        };
        items
            .into_iter()
            .map(|mut item| {
                let renamed = renamed(&item);
                let mut overlay = take_overlay(&mut item, &personal)?;
                let item = match records.as_mut().and_then(Iterator::next).flatten() {
                    Some(record) => PendingItem::Keyed {
                        key: record.key,
                        etag: record.etag,
                        known: record.known.is_some(),
                        value: match record.known {
                            Some(value) => value,
                            None => {
                                self.encode_json(serde_json::to_vec(&serde_json::to_value(item)?)?)
                            }
                        },
                    },
                    None => {
                        let (value, hash) = self.encode(&serde_json::to_value(item)?)?;
                        PendingItem::Content(value, hash)
                    }
                };
                let overrides = !renamed.is_empty();
                overlay.extend(renamed);
                let overlay = (!overlay.is_empty())
                    .then(|| self.encode(&Value::Object(overlay)))
                    .transpose()?;
                Ok(PendingEntry {
                    item,
                    overlay,
                    overrides,
                })
            })
            .collect::<Result<_, serde_json::Error>>()
            .map(PreparedItems)
            .map_err(ApplicationError::Serialization)
    }
}

/// Move the `personal` fields out of a translated item, as a JSON object.
fn take_overlay(
    item: &mut MediaItem,
    personal: &[&'static str],
) -> Result<Map<String, Value>, serde_json::Error> {
    let mut overlay = Map::new();
    for field in personal {
        let value = match *field {
            USER_DATA => item
                .user_data
                .take()
                .map(serde_json::to_value)
                .transpose()?,
            "ChildCount" => item.child_count.take().map(Value::from),
            "CanDelete" => item.can_delete.take().map(Value::from),
            other => item.extra.remove(other),
        };
        if let Some(value) = value {
            overlay.insert((*field).to_string(), value);
        }
    }
    Ok(overlay)
}

/// The ordered items of one cached listing, plus its response envelope.
pub(crate) struct StoredListing {
    pub(super) search: Option<Box<super::search::Index>>,
    store: Arc<ItemStore>,
    /// `None` for a bare array response.
    envelope: Option<Map<String, Value>>,
    entries: Vec<Entry>,
    /// Bytes of the records this listing added to the store.
    new_bytes: usize,
    /// Bytes of every record this listing references, as if unshared.
    referenced_bytes: usize,
    /// Whether the cache currently charges this listing's records.
    cached: AtomicBool,
}

impl StoredListing {
    pub(super) fn new(store: Arc<ItemStore>) -> Self {
        Self {
            store,
            search: None,
            envelope: None,
            entries: Vec::new(),
            new_bytes: 0,
            referenced_bytes: 0,
            cached: AtomicBool::new(false),
        }
    }

    pub(super) fn media_item(&self, index: usize) -> Result<MediaItem, ApplicationError> {
        let page = self.render(&self.entries[index..=index], Pagination::unbounded());
        serde_json::from_slice(&page.items[0]).map_err(ApplicationError::Serialization)
    }

    pub(super) fn extend_values(
        &mut self,
        mut items: impl Iterator<Item = Result<Value, serde_json::Error>>,
    ) -> Result<(), ApplicationError> {
        loop {
            // Convert outside the lock, then intern the batch. The listing owns
            // the references it acquired even if a later conversion fails.
            let batch = items
                .by_ref()
                .take(CHUNK)
                .map(|item| item.map(|item| self.store.split(item)))
                .collect::<Result<Vec<_>, _>>()
                .map_err(ApplicationError::Serialization)?;
            if batch.is_empty() {
                return Ok(());
            }
            self.intern_batch(batch);
        }
    }

    fn intern_batch(&mut self, batch: Vec<PendingEntry>) {
        let store = Arc::clone(&self.store);
        let mut records = store.write();
        let mut acquire = |item| {
            let (handle, bytes) = match item {
                PendingItem::Content(value, hash) => {
                    records.acquire(value, hash, |stored, value| {
                        // Only records stored before the dictionary existed
                        // differ in encoding from equal content.
                        std::mem::discriminant(stored) != std::mem::discriminant(value)
                            && store.json(stored) == store.json(value)
                    })
                }
                PendingItem::Keyed {
                    key,
                    etag,
                    value,
                    known,
                } => records.acquire_keyed(key, etag, value, known),
            };
            self.new_bytes += bytes;
            self.referenced_bytes += records.slots[handle.slot()].bytes;
            handle
        };
        self.entries.extend(batch.into_iter().map(|entry| {
            Entry {
                item: acquire(entry.item),
                overlay: entry
                    .overlay
                    .map(|(value, hash)| acquire(PendingItem::Content(value, hash))),
                overrides: entry.overrides,
            }
        }));
    }

    /// Add items prepared by [`ItemStore::prepare`] on the same store.
    pub(super) fn extend_prepared(&mut self, items: PreparedItems) {
        let mut items = items.0.into_iter();
        loop {
            let batch = items.by_ref().take(CHUNK).collect::<Vec<_>>();
            if batch.is_empty() {
                return;
            }
            self.intern_batch(batch);
        }
    }

    pub(super) fn append(&mut self, mut source: Self) {
        assert!(Arc::ptr_eq(&self.store, &source.store));
        self.entries.append(&mut source.entries);
        self.new_bytes += source.new_bytes;
        self.referenced_bytes += source.referenced_bytes;
    }

    /// Release every entry but those at `positions`.
    pub(super) fn select(&mut self, positions: Vec<usize>) {
        self.finish(positions, super::postprocessing::ResponseShape::Bare);
    }

    /// Apply a permutation or subset of the source entries and transfer ownership
    /// of the selected records to the finished listing.
    pub(super) fn finish(
        &mut self,
        order: Vec<usize>,
        shape: super::postprocessing::ResponseShape,
    ) {
        let mut source = self.entries.iter().copied().map(Some).collect::<Vec<_>>();
        let entries = order
            .into_iter()
            .map(|index| {
                source[index]
                    .take()
                    .expect("listing selected an entry twice")
            })
            .collect();
        self.entries = entries;
        for chunk in source.chunks(CHUNK) {
            let mut records = self.store.write();
            for entry in chunk.iter().flatten() {
                for handle in std::iter::once(entry.item).chain(entry.overlay) {
                    // Registered records may have been replaced since.
                    self.referenced_bytes = self
                        .referenced_bytes
                        .saturating_sub(records.slots[handle.slot()].bytes);
                    records.release(handle);
                }
            }
        }
        if shape == super::postprocessing::ResponseShape::Counted {
            let count = self.len().min(i32::MAX as usize);
            self.envelope = Some(Map::from_iter([
                ("TotalRecordCount".to_string(), Value::from(count)),
                ("StartIndex".to_string(), Value::from(0)),
            ]));
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Bytes owned by the listing itself, excluding shared records.
    pub(crate) fn own_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.search.as_ref().map_or(0, |index| index.bytes())
            + self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.envelope.as_ref().map_or(0, |envelope| {
                Value::Object(envelope.clone()).to_string().len()
            })
    }

    /// Bytes the listing would retain if it shared no record.
    pub(crate) fn standalone_bytes(&self) -> usize {
        self.own_bytes() + self.referenced_bytes
    }

    /// Bytes of the records this listing added to the store when it was built.
    #[cfg(test)]
    pub(crate) fn new_record_bytes(&self) -> usize {
        self.new_bytes
    }

    /// Render one page with the same envelope as the stored response.
    pub(super) fn page(&self, pagination: Pagination) -> Value {
        serde_json::from_slice(&self.raw_page(pagination).into_bytes())
            .expect("pages are valid JSON")
    }

    /// [`Self::page`] as JSON text. Records are copied into the page as
    /// stored; only items with a per-viewer overlay are re-encoded.
    pub(super) fn raw_page(&self, pagination: Pagination) -> RawPage {
        let start = pagination.start_index.min(self.entries.len());
        let end = pagination.limit.map_or(self.entries.len(), |limit| {
            start.saturating_add(limit).min(self.entries.len())
        });
        self.render(&self.entries[start..end], pagination)
    }

    pub(super) fn by_ids(&self, ids: &[String]) -> Option<RawPage> {
        let index = self.search.as_ref()?;
        let entries = ids
            .iter()
            .filter_map(|id| index.position(id))
            .map(|i| self.entries[i])
            .collect::<Vec<_>>();
        Some(self.render(&entries, Pagination::unbounded()))
    }

    pub(super) fn search_positions(
        &self,
        request: &super::search::Request,
    ) -> Option<(Vec<usize>, usize)> {
        let pagination = request.page;
        let index = self.search.as_ref()?;
        let sort = &request.scope.sort;
        let (positions, total) = if *sort == super::postprocessing::SortPolicy::Random {
            use rand::seq::SliceRandom;
            let mut order = (0..self.len()).collect::<Vec<_>>();
            order.shuffle(&mut rand::rng());
            index.page(request, Some(&order))?
        } else if request.selection.is_some() || sort == &index.scope.sort {
            index.page(request, None)?
        } else {
            // Playback progress is already indexed. Sorting only the matching
            // items avoids decoding the entire library for Continue Watching.
            if request.is_resume() {
                if sort.is_recently_played() {
                    if let Some(order) = index.resume_order() {
                        return index.page(request, Some(order));
                    }
                }
                let (matches, total) = index.window(request, None, Pagination::unbounded())?;
                let mut keys = Vec::with_capacity(total);
                for chunk in matches.chunks(CHUNK) {
                    let entries = chunk.iter().map(|&i| self.entries[i]).collect::<Vec<_>>();
                    let page = self.render(&entries, Pagination::unbounded());
                    for (&pos, json) in chunk.iter().zip(page.items) {
                        let item = serde_json::from_slice(&json).ok()?;
                        keys.push((pos, sort.key(&item)));
                    }
                }
                sort.sort_compact(&mut keys);
                let positions = keys
                    .iter()
                    .skip(pagination.start_index)
                    .take(pagination.limit.unwrap_or(total))
                    .map(|(i, _)| *i)
                    .collect();
                return Some((positions, total));
            }
            // Keep only the last alternate order, never another copy of the media.
            let mut cached = index.order.lock().ok()?;
            if cached.as_ref().is_none_or(|(previous, _)| previous != sort) {
                let mut keys = Vec::with_capacity(self.len());
                for chunk in self.entries.chunks(CHUNK) {
                    for json in self.render(chunk, Pagination::unbounded()).items {
                        let item = serde_json::from_slice(&json).ok()?;
                        keys.push((keys.len(), sort.key(&item)));
                    }
                }
                sort.sort_compact(&mut keys);
                *cached = Some((sort.clone(), keys.iter().map(|(i, _)| *i).collect()));
            }
            index.page(request, Some(&cached.as_ref()?.1))?
        };
        Some((positions, total))
    }

    pub(super) fn render_search_page(
        &self,
        request: &super::search::Request,
        positions: Vec<usize>,
        total: usize,
    ) -> Option<RawPage> {
        let pagination = request.page;
        let index = self.search.as_ref()?;
        let entries = positions
            .into_iter()
            .map(|i| self.entries[i])
            .collect::<Vec<_>>();
        let mut page = self.render(&entries, pagination);
        if request.projects_fields(&index.scope) {
            for bytes in &mut page.items {
                let mut value = serde_json::from_slice(bytes).ok()?;
                request.project_item(&mut value, &index.scope);
                *bytes = serde_json::to_vec(&value).ok()?;
            }
        }
        page.envelope
            .as_mut()?
            .insert("TotalRecordCount".into(), total.into());
        Some(page)
    }

    fn render(&self, entries: &[Entry], pagination: Pagination) -> RawPage {
        // Copy the records out under the lock; decode them after it.
        let mut records = Vec::with_capacity(entries.len());
        for chunk in entries.chunks(CHUNK) {
            let store = self.store.read();
            records.extend(chunk.iter().map(|entry| copy_entry(&store, *entry)));
        }
        let items = records
            .into_iter()
            .map(|(item, overlay, _)| {
                let item = self.store.owned_json(item);
                match overlay {
                    Some(overlay) => merge_fields(item, &self.store.json(&overlay)),
                    None => item,
                }
            })
            .collect();
        let envelope = self.envelope.as_ref().map(|envelope| {
            let mut envelope = envelope.clone();
            envelope.insert(
                "StartIndex".into(),
                serde_json::json!(pagination.start_index.min(i32::MAX as usize)),
            );
            envelope
        });
        RawPage { envelope, items }
    }

    /// Charge this listing's records to the cache. Idempotent.
    pub(super) fn mark_cached(&self) {
        if !self.cached.swap(true, Ordering::AcqRel) {
            self.update_cached(Records::retain_cached);
        }
    }

    /// Stop charging this listing's records to the cache. Idempotent. Readers
    /// may keep the listing alive; its records then count only as store bytes.
    pub(super) fn unmark_cached(&self) {
        if self.cached.swap(false, Ordering::AcqRel) {
            self.update_cached(Records::release_cached);
        }
    }

    fn update_cached(&self, update: fn(&mut Records, Handle)) {
        for chunk in self.entries.chunks(CHUNK) {
            let mut records = self.store.write();
            for entry in chunk {
                for handle in std::iter::once(entry.item).chain(entry.overlay) {
                    update(&mut records, handle);
                }
            }
        }
    }

    /// The stored response envelope without its items.
    pub(crate) fn envelope(&self) -> Option<&Map<String, Value>> {
        self.envelope.as_ref()
    }

    /// Write the items as one JSON array, a chunk at a time, so a large
    /// listing never exists as one JSON tree. Locks are held only while a
    /// chunk is expanded, not while it is written.
    pub(super) fn write_items(&self, out: impl std::io::Write) -> std::io::Result<()> {
        self.write_entries(out, true)
    }

    /// [`Self::write_items`] without the names this listing presents
    /// differently: items keep the fields their records hold.
    pub(super) fn write_unpresented_items(&self, out: impl std::io::Write) -> std::io::Result<()> {
        self.write_entries(out, false)
    }

    fn write_entries(&self, mut out: impl std::io::Write, presented: bool) -> std::io::Result<()> {
        out.write_all(b"[")?;
        let mut first = true;
        for chunk in self.entries.chunks(CHUNK) {
            let records = {
                let store = self.store.read();
                chunk
                    .iter()
                    .map(|entry| copy_entry(&store, *entry))
                    .collect::<Vec<_>>()
            };
            for (item, overlay, overrides) in records {
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                let item = self.store.json(&item);
                let Some(overlay) = overlay else {
                    out.write_all(&item)?;
                    continue;
                };
                let overlay = self.store.json(&overlay);
                let objects = item.len() >= 2
                    && item.starts_with(b"{")
                    && overlay.len() >= 2
                    && overlay.starts_with(b"{");
                if overrides && objects && !presented {
                    // The item's own fields win over the overlay's.
                    write_merged(&mut out, &overlay, &item)?;
                    continue;
                }
                if overrides || !objects {
                    write_merged(&mut out, &item, &overlay)?;
                    continue;
                }
                // Put the overlay's fields into the item's object.
                out.write_all(&item[..item.len() - 1])?;
                if item.len() > 2 && overlay.len() > 2 {
                    out.write_all(b",")?;
                }
                out.write_all(&overlay[1..])?;
            }
        }
        out.write_all(b"]")
    }
}

/// Write an item with its overlay's fields replacing its own, splicing the
/// compact JSON of both without parsing values.
fn write_merged(out: &mut impl std::io::Write, item: &[u8], overlay: &[u8]) -> std::io::Result<()> {
    let (Some(fields), Some(overrides)) = (members(item), members(overlay)) else {
        // Not objects: keep the item as stored.
        return out.write_all(item);
    };
    out.write_all(b"{")?;
    let mut first = true;
    let kept = fields
        .iter()
        .filter(|(key, _)| !overrides.iter().any(|(other, _)| other == key));
    for (_, member) in kept.chain(overrides.iter()) {
        if !first {
            out.write_all(b",")?;
        }
        first = false;
        out.write_all(member)?;
    }
    out.write_all(b"}")
}

/// The top-level members of a JSON object as written by `serde_json`
/// without whitespace: each member's raw key and its `"key":value` bytes.
fn members(object: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    let inner = object.strip_prefix(b"{")?.strip_suffix(b"}")?;
    let mut members = Vec::new();
    let mut start = 0;
    let mut key_end = None;
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for (index, &byte) in inner.iter().enumerate() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => {
                    in_string = false;
                    if depth == 0 && key_end.is_none() {
                        key_end = Some(index);
                    }
                }
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.checked_sub(1)?,
            b',' if depth == 0 => {
                members.push((inner.get(start + 1..key_end?)?, &inner[start..index]));
                start = index + 1;
                key_end = None;
            }
            _ => {}
        }
    }
    if start < inner.len() {
        members.push((inner.get(start + 1..key_end?)?, &inner[start..]));
    }
    (depth == 0 && !in_string).then_some(members)
}

/// An entry's records, copied so they can be decoded without the lock.
/// One page of a stored listing as JSON text: the items, then the envelope
/// they are wrapped in when the response has one.
pub(crate) struct RawPage {
    envelope: Option<Map<String, Value>>,
    items: Vec<Vec<u8>>,
}

impl RawPage {
    /// Each item's `Id`, read without decoding the rest of the item.
    pub(crate) fn item_ids(&self) -> Vec<Option<String>> {
        #[derive(serde::Deserialize)]
        struct Identified<'a> {
            #[serde(rename = "Id", borrow)]
            id: Option<std::borrow::Cow<'a, str>>,
        }
        self.items
            .iter()
            .map(|item| {
                serde_json::from_slice::<Identified>(item)
                    .ok()
                    .and_then(|item| item.id.map(std::borrow::Cow::into_owned))
            })
            .collect()
    }

    /// Set one top-level field of item `index`, as `item[key] = value` would.
    pub(crate) fn set_item_field(&mut self, index: usize, key: &str, value: &Value) {
        let Some(item) = self.items.get_mut(index) else {
            return;
        };
        let field =
            serde_json::to_vec(&serde_json::json!({ key: value })).expect("JSON values serialize");
        *item = merge_fields(std::mem::take(item), &field);
    }

    /// The page as response JSON, identical to serializing [`StoredListing::page`].
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        let items_len = self.items.iter().map(|item| item.len() + 1).sum::<usize>();
        let mut out = Vec::with_capacity(items_len + 128);
        let Some(envelope) = &self.envelope else {
            write_array(&mut out, &self.items);
            return out;
        };
        // serde_json writes object keys in sorted order; `Items` goes in its place.
        let mut fields = envelope
            .iter()
            .map(|(key, value)| (key.as_str(), Some(value)))
            .collect::<std::collections::BTreeMap<_, _>>();
        fields.insert("Items", None);
        out.push(b'{');
        for (index, (key, value)) in fields.into_iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, key).expect("keys serialize");
            out.push(b':');
            match value {
                Some(value) => serde_json::to_writer(&mut out, value).expect("values serialize"),
                None => write_array(&mut out, &self.items),
            }
        }
        out.push(b'}');
        out
    }
}

/// Write a JSON array of already encoded elements.
fn write_array(out: &mut Vec<u8>, elements: &[Vec<u8>]) {
    out.push(b'[');
    for (index, element) in elements.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(element);
    }
    out.push(b']');
}

/// `item` with the top-level fields of `overlay` added or replaced, as
/// `Map::extend` does. Only the top level is parsed; field values are copied
/// as they are. A non-object item is returned unchanged.
fn merge_fields(item: Vec<u8>, overlay: &[u8]) -> Vec<u8> {
    use serde_json::value::RawValue;
    type Fields<'a> = std::collections::BTreeMap<&'a str, &'a RawValue>;
    let merged = match (
        serde_json::from_slice::<Fields>(&item),
        serde_json::from_slice::<Fields>(overlay),
    ) {
        (Ok(mut fields), Ok(extra)) => {
            fields.extend(extra);
            Some(serde_json::to_vec(&fields).expect("raw fields serialize"))
        }
        // Keys with escapes cannot be borrowed; merge those the slow way.
        _ => match (
            serde_json::from_slice::<Value>(&item),
            serde_json::from_slice::<Value>(overlay),
        ) {
            (Ok(Value::Object(mut fields)), Ok(Value::Object(extra))) => {
                fields.extend(extra);
                Some(serde_json::to_vec(&fields).expect("JSON values serialize"))
            }
            _ => None,
        },
    };
    merged.unwrap_or(item)
}

fn copy_entry(records: &Records, entry: Entry) -> (Encoded, Option<Encoded>, bool) {
    (
        records.get(entry.item).clone(),
        entry.overlay.map(|overlay| records.get(overlay).clone()),
        entry.overrides,
    )
}

impl ItemStore {
    /// Read a listing written by [`StoredListing::write_items`], interning
    /// items a chunk at a time as they are parsed.
    pub(super) fn read_listing(
        self: &Arc<Self>,
        envelope: Option<Map<String, Value>>,
        items: &[u8],
    ) -> Result<StoredListing, ApplicationError> {
        use serde::de::DeserializeSeed;
        let mut listing = StoredListing::new(self.clone());
        listing.envelope = envelope;
        let mut deserializer = serde_json::Deserializer::from_slice(items);
        ItemsSeed(&mut listing)
            .deserialize(&mut deserializer)
            .and_then(|()| deserializer.end())
            .map_err(ApplicationError::Serialization)?;
        Ok(listing)
    }
}

/// Feeds a JSON array of items into a listing in chunks.
struct ItemsSeed<'a>(&'a mut StoredListing);

impl<'de> serde::de::DeserializeSeed<'de> for ItemsSeed<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for ItemsSeed<'_> {
    type Value = ();
    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("an array of items")
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut batch = Vec::with_capacity(CHUNK);
        loop {
            let item = seq.next_element::<Value>()?;
            let done = item.is_none();
            batch.extend(item);
            if done || batch.len() == CHUNK {
                self.0
                    .extend_values(batch.drain(..).map(Ok))
                    .map_err(serde::de::Error::custom)?;
            }
            if done {
                return Ok(());
            }
        }
    }
}

impl Drop for StoredListing {
    fn drop(&mut self) {
        self.unmark_cached();
        for chunk in self.entries.chunks(CHUNK) {
            let mut records = self.store.write();
            for entry in chunk {
                records.release(entry.item);
                if let Some(overlay) = entry.overlay {
                    records.release(overlay);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all() -> Pagination {
        Pagination::unbounded()
    }

    fn episode(id: &str, played: bool) -> Value {
        json!({
            "Id": id,
            "Name": format!("Episode {id}"),
            "Type": "Episode",
            "IndexNumber": 3,
            "CommunityRating": 7.25,
            "RunTimeTicks": -1,
            "ProviderIds": {"Tvdb": "12"},
            "ImageBlurHashes": {"Primary": {"4f2a": "hash"}},
            "UserData": {"Played": played, "Key": format!("key-{id}"), "PlayCount": u8::from(played)},
        })
    }

    #[test]
    fn listings_render_exactly_what_was_stored() {
        let store = Arc::new(ItemStore::default());
        let response = json!({
            "Items": [episode("a", false), episode("b", true), {"Id": "c", "UserData": null}, 5, "x"],
            "TotalRecordCount": 5,
            "StartIndex": 0,
            "FutureEnvelope": {"kept": true},
        });
        let listing = store.store_listing(response.clone()).unwrap();
        assert_eq!(listing.page(all()), response);
        let page = listing.page(Pagination {
            start_index: 1,
            limit: Some(2),
        });
        assert_eq!(
            page["Items"],
            json!([episode("b", true), {"Id": "c", "UserData": null}])
        );
        assert_eq!(page["StartIndex"], 1);
        assert_eq!(page["TotalRecordCount"], 5);
        assert_eq!(page["FutureEnvelope"], json!({"kept": true}));
        let past_end = listing.page(Pagination {
            start_index: 10,
            limit: Some(2),
        });
        assert_eq!(past_end["Items"], json!([]));

        let bare = json!([episode("a", false)]);
        assert_eq!(store.store_listing(bare.clone()).unwrap().page(all()), bare);
    }

    #[test]
    fn raw_pages_are_the_serialized_pages_byte_for_byte() {
        let store = Arc::new(ItemStore::default());
        let shared = store
            .store_listing(json!({
                "Items": [episode("a", false), episode("b", false), 5],
                "TotalRecordCount": 3,
                "StartIndex": 0,
                "AFirst": 1,
                "Zed": [2],
            }))
            .unwrap();
        // The second viewer's "a" differs only in UserData: an overlay.
        let other_viewer = store
            .store_listing(json!({
                "Items": [episode("a", true), episode("b", false), 5],
                "TotalRecordCount": 3,
                "StartIndex": 0,
                "AFirst": 1,
                "Zed": [2],
            }))
            .unwrap();
        for listing in [&shared, &other_viewer] {
            for pagination in [
                all(),
                Pagination {
                    start_index: 1,
                    limit: Some(1),
                },
            ] {
                assert_eq!(
                    listing.raw_page(pagination).into_bytes(),
                    serde_json::to_vec(&listing.page(pagination)).unwrap()
                );
            }
        }
        assert_eq!(other_viewer.page(all())["Items"][0], episode("a", true));
        let bare = store.store_listing(json!([episode("a", false)])).unwrap();
        assert_eq!(
            bare.raw_page(all()).into_bytes(),
            serde_json::to_vec(&json!([episode("a", false)])).unwrap()
        );
    }

    #[test]
    fn raw_page_fields_change_like_json_values() {
        let store = Arc::new(ItemStore::default());
        let listing = store
            .store_listing(json!([episode("a", false), {"Name": "no id"}, 5]))
            .unwrap();
        let mut page = listing.raw_page(all());
        assert_eq!(page.item_ids(), vec![Some("a".into()), None, None]);
        let fresh = json!({"Played": true});
        page.set_item_field(0, "UserData", &fresh);
        page.set_item_field(2, "UserData", &fresh);
        let mut expected = episode("a", false);
        expected["UserData"] = fresh;
        assert_eq!(
            serde_json::from_slice::<Value>(&page.into_bytes()).unwrap(),
            json!([expected, {"Name": "no id"}, 5])
        );
    }

    #[test]
    fn overlays_merge_keys_with_escapes_too() {
        let merged = merge_fields(
            br#"{"a\nb":1,"keep":true,"over":"old"}"#.to_vec(),
            br#"{"over":"new","\u00e9":2}"#,
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&merged).unwrap(),
            json!({"a\nb": 1, "keep": true, "over": "new", "é": 2})
        );
        assert_eq!(merge_fields(b"[1]".to_vec(), br#"{"x":1}"#), b"[1]");
    }

    #[test]
    fn identical_items_are_stored_once_and_freed_with_their_last_listing() {
        let store = Arc::new(ItemStore::default());
        let by_name = store
            .store_listing(json!([episode("a", false), episode("b", false)]))
            .unwrap();
        let after_one = store.stats();
        // Same items in another order: no new records at all.
        let reversed = store
            .store_listing(json!([episode("b", false), episode("a", false)]))
            .unwrap();
        assert_eq!(store.stats(), after_one);
        assert_eq!(reversed.new_record_bytes(), 0);
        // Another viewer watched "a": only that UserData record is new.
        let other_viewer = store
            .store_listing(json!([episode("a", true), episode("b", false)]))
            .unwrap();
        assert_eq!(store.stats().records, after_one.records + 1);
        assert_eq!(
            other_viewer.page(all()),
            json!([episode("a", true), episode("b", false)])
        );
        drop(by_name);
        drop(reversed);
        // The unwatched UserData of "a" had no other owner and is gone.
        assert_eq!(store.stats().records, after_one.records);
        assert_eq!(
            other_viewer.page(all()),
            json!([episode("a", true), episode("b", false)])
        );
        drop(other_viewer);
        assert_eq!(store.stats(), StoreStats::default());
    }

    #[test]
    fn a_narrow_response_never_renders_fields_from_a_richer_one() {
        let store = Arc::new(ItemStore::default());
        let rich = store
            .store_listing(json!([{"Id": "a", "Name": "A", "Overview": "plot"}]))
            .unwrap();
        let narrow = store
            .store_listing(json!([{"Id": "a", "Name": "A"}]))
            .unwrap();
        assert_eq!(narrow.page(all()), json!([{"Id": "a", "Name": "A"}]));
        assert_eq!(
            rich.page(all()),
            json!([{"Id": "a", "Name": "A", "Overview": "plot"}])
        );
        // Numbers of different types are different values.
        let int = store
            .store_listing(json!([{"Id": "n", "Value": 1}]))
            .unwrap();
        let float = store
            .store_listing(json!([{"Id": "n", "Value": 1.0}]))
            .unwrap();
        assert_eq!(int.page(all()), json!([{"Id": "n", "Value": 1}]));
        assert_eq!(float.page(all()), json!([{"Id": "n", "Value": 1.0}]));
    }

    #[test]
    fn freed_slots_are_reused_and_hash_chains_survive_removal() {
        let store = Arc::new(ItemStore::default());
        let mut records = store.write();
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
        let store = Arc::new(ItemStore::default());
        let mut records = store.write();
        let text = |name: &str| Encoded::Json(name.as_bytes().into());
        let (old, _) = records.acquire(text("old"), 1, |_, _| false);
        let (_keep, _) = records.acquire(text("keep"), 2, |_, _| false);
        records.release(old);
        let _ = records.acquire(text("new"), 3, |_, _| false);
        let _ = records.get(old);
    }

    #[test]
    fn typed_listings_render_like_their_serialized_response() {
        use crate::protocol::models::{ItemsResponseVariants, ItemsResponseWithCount};
        let typed_item = |id: &str, played: bool| {
            let mut item = episode(id, played);
            item["UserData"] = json!({
                "PlaybackPositionTicks": 0,
                "PlayCount": u8::from(played),
                "IsFavorite": false,
                "Played": played,
                "Key": format!("key-{id}"),
                "ItemId": id,
            });
            item
        };
        let items = [
            typed_item("a", true),
            typed_item("b", false),
            json!({"Id": "c", "Type": "Movie"}),
        ]
        .into_iter()
        .map(|item| serde_json::from_value(item).unwrap())
        .collect::<Vec<crate::protocol::models::MediaItem>>();
        let store = Arc::new(ItemStore::default());
        for typed in [
            ItemsResponseVariants::WithCount(ItemsResponseWithCount {
                items: items.clone(),
                total_record_count: 3,
                start_index: 0,
            }),
            ItemsResponseVariants::Bare(items),
        ] {
            let expected = serde_json::to_value(&typed).unwrap();
            let listing = store
                .store_listing(crate::application::catalog::snapshots::SnapshotBody::Items(
                    typed,
                ))
                .unwrap();
            assert_eq!(listing.page(all()), expected);
        }
    }

    #[test]
    fn overlays_replace_item_fields_when_written() {
        let merged = |item: Value, overlay: Value| {
            let mut out = Vec::new();
            write_merged(
                &mut out,
                &serde_json::to_vec(&item).unwrap(),
                &serde_json::to_vec(&overlay).unwrap(),
            )
            .unwrap();
            serde_json::from_slice::<Value>(&out).unwrap()
        };
        let item = json!({
            "Id": "a", "Name": "Show, \"quoted\" }", "Nested": {"Name": [1, {"x": "]"}]},
            "Path": "C:\\", "SeriesName": "Show"
        });
        let overlay = json!({"Name": "Show [A]", "SeriesName": "Show [A]",
                             "UserData": {"Played": true}});
        let mut expected = item.clone();
        expected
            .as_object_mut()
            .unwrap()
            .extend(overlay.as_object().unwrap().clone());
        assert_eq!(merged(item, overlay), expected);
        assert_eq!(merged(json!({}), json!({"A": 1})), json!({"A": 1}));
        assert_eq!(merged(json!({"A": 1}), json!({})), json!({"A": 1}));
    }

    #[test]
    fn records_are_compressed_once_trained_and_read_back_exactly() {
        let store = Arc::new(ItemStore::default());
        let item = |index: usize| {
            json!({
                "Id": format!("{:032x}", index as u128 * 0x9e37_79b9_7f4a_7c15),
                "Name": format!("Episode {index}"), "Type": "Episode",
                "SeriesName": "Show", "RunTimeTicks": 1_200_000 + index,
                "ImageBlurHashes": {"Primary": {format!("{index:032x}"): "LKO2?U%2Tw=w]~RBVZRi};RPxuwH"}},
                "UserData": {"Played": index.is_multiple_of(2), "Key": format!("key-{index}")},
            })
        };
        let response = json!((0..TRAINING_RECORDS).map(item).collect::<Vec<_>>());
        let listing = store.store_listing(response.clone()).unwrap();
        assert!(store.dictionary().is_some());
        // Items after training are compressed, and everything reads back as
        // stored, also in the form written to disk.
        let records = store.read();
        let last = listing.entries.last().unwrap();
        assert!(matches!(records.get(last.item), Encoded::Packed(_)));
        drop(records);
        assert_eq!(listing.page(all()), response);
        let mut written = Vec::new();
        listing.write_items(&mut written).unwrap();
        let written: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(written, response);
        // The same items again are the same records.
        let before = store.stats();
        let again = store.store_listing(response).unwrap();
        assert_eq!(again.new_record_bytes(), 0);
        assert_eq!(store.stats().records, before.records);
        // Far smaller than the JSON text.
        let text = serde_json::to_vec(&item(TRAINING_RECORDS - 1))
            .unwrap()
            .len();
        let records = store.read();
        let last = records.get(listing.entries.last().unwrap().item).len();
        assert!(last * 2 < text, "{last} of {text} bytes");
    }
}
