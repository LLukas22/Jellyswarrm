//! Shared storage for the items of cached catalog listings.
//!
//! A [`StoredListing`](crate::StoredListing) keeps an ordered list of handles instead of its own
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
//! Records never change. They are matched by exact content, including which
//! fields are present: a response that requested fewer fields gets its own
//! record and never renders fields it did not receive.
//!
//! A record is JSON text. Once the store has seen enough records, it trains
//! a zstd dictionary on them and compresses each further record with it, on
//! its own, so any record can still be read alone. An
//! episode then takes about 200 bytes instead of about 2 KB as a parsed
//! tree. Reading a record back costs a few microseconds, which only the
//! items of a served page pay.
mod records;

use crate::CatalogError;
use jellyswarrm_media::MediaItem;
pub(crate) use records::{Handle, Records};
use serde_json::{Map, Value};
use std::{
    cell::RefCell,
    hash::{Hash, Hasher},
    sync::{Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};
use zstd::zstd_safe::{CCtx, CDict, DCtx, DDict};

pub(crate) const USER_DATA: &str = "UserData";
/// Records the dictionary is trained on, and its size.
// Training holds a second copy of the samples and leaves those first
// records uncompressed. Start packing even on smaller libraries.
pub(crate) const TRAINING_RECORDS: usize = 512;
const DICTIONARY_BYTES: usize = 16 * 1024;
/// As small as higher levels with a dictionary, and faster.
const COMPRESSION_LEVEL: i32 = 1;

/// A record's content: JSON text, compressed with the store's dictionary
/// once it has one. Equal content always has equal bytes, because records
/// are compressed with one dictionary and setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Encoded {
    Json(Box<[u8]>),
    Packed(Box<[u8]>),
}

impl Encoded {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Json(bytes) | Self::Packed(bytes) => bytes.len(),
        }
    }
}
/// An item converted to records with their content hashes, not yet referenced
/// by a listing.
pub(crate) struct PendingEntry {
    pub(crate) item: (Encoded, u64),
    /// The viewer's part of the item, as a JSON object.
    pub(crate) overlay: Option<(Encoded, u64)>,
    /// The overlay replaces fields of the item.
    pub(crate) overrides: bool,
}

/// The store's compression dictionary, trained on the first items it saw.
pub(crate) struct Dictionary {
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

/// Retained size of the shared records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub records: usize,
    pub bytes: usize,
    /// Bytes of the records that cached listings reference. Records held only
    /// by running scans or by readers of evicted listings are not included.
    pub cached_bytes: usize,
}

/// Holds each listed item once, in the memory-saving form listings point at.
#[derive(Default)]
pub struct ItemStore {
    records: RwLock<Records>,
    /// Set once trained; `None` if training failed.
    dictionary: OnceLock<Option<Dictionary>>,
    /// Item JSON collected for training, until the dictionary exists.
    samples: Mutex<Vec<Vec<u8>>>,
}

impl ItemStore {
    pub fn stats(&self) -> StoreStats {
        let records = self.read();
        StoreStats {
            records: records.records,
            bytes: records.bytes,
            cached_bytes: records.cached_bytes,
        }
    }

    pub(crate) fn read(&self) -> RwLockReadGuard<'_, Records> {
        // Records are only mutated in short sections that cannot panic halfway.
        self.records.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn write(&self) -> RwLockWriteGuard<'_, Records> {
        self.records.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn dictionary(&self) -> Option<&Dictionary> {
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

    fn encode_json(&self, json: Vec<u8>) -> Encoded {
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
    pub(crate) fn json<'a>(&self, value: &'a Encoded) -> std::borrow::Cow<'a, [u8]> {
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
    pub(crate) fn owned_json(&self, value: Encoded) -> Vec<u8> {
        match value {
            Encoded::Json(json) => json.into_vec(),
            packed => self.json(&packed).into_owned(),
        }
    }

    /// Separate an item's `UserData` object, which is personal, from the rest.
    pub(crate) fn split(&self, item: Value) -> PendingEntry {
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
        PendingEntry {
            item: encode(&item),
            overlay: user_data.map(|user_data| {
                encode(&Value::Object(Map::from_iter([(
                    USER_DATA.into(),
                    user_data,
                )])))
            }),
            overrides: false,
        }
    }
}

/// Items converted to records, not yet added to a listing. Converting is the
/// expensive part and takes no lock, so scans do it as pages arrive, in
/// parallel, and only add the records in order.
pub struct PreparedItems(pub(crate) Vec<PendingEntry>);

impl ItemStore {
    /// Convert translated items. `renamed` gives fields this listing presents
    /// differently. They go to the overlay, next to the viewer's `UserData`,
    /// so other listings still share the record.
    pub fn prepare(
        &self,
        items: Vec<MediaItem>,
        renamed: impl Fn(&MediaItem) -> Map<String, Value>,
    ) -> Result<PreparedItems, CatalogError> {
        items
            .into_iter()
            .map(|mut item| {
                let mut overlay = renamed(&item);
                let overrides = !overlay.is_empty();
                if let Some(user_data) = item.user_data.take() {
                    overlay.insert(USER_DATA.into(), serde_json::to_value(user_data)?);
                }
                let overlay = (!overlay.is_empty())
                    .then(|| self.encode(&Value::Object(overlay)))
                    .transpose()?;
                Ok(PendingEntry {
                    item: self.encode(&serde_json::to_value(item)?)?,
                    overlay,
                    overrides,
                })
            })
            .collect::<Result<_, serde_json::Error>>()
            .map(PreparedItems)
            .map_err(CatalogError::Serialization)
    }
}
