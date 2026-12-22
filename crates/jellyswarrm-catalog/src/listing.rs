//! The ordered items of one cached listing.
use crate::{
    item_store::{Encoded, Handle, ItemStore, PendingEntry, PreparedItems, Records},
    page::merge_fields,
    search::Index,
    CatalogError, Pagination, RawPage, ResponseShape, SearchRequest, SearchScope, SortKey,
    SortPolicy,
};
use jellyswarrm_media::MediaItem;
use serde_json::{Map, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// Items converted or interned per lock acquisition, so a large listing
/// never blocks other readers or writers for long.
const CHUNK: usize = 1024;

/// One listed item: its shared record and the viewer's overlay, if any.
#[derive(Clone, Copy, Debug)]
struct Entry {
    item: Handle,
    overlay: Option<Handle>,
    /// The overlay replaces fields of the item, so the two cannot simply be
    /// concatenated.
    overrides: bool,
}

/// The ordered items of one cached listing, plus its response envelope.
pub struct StoredListing {
    /// Positions in here are positions in `entries`. Only [`Self::finish`]
    /// attaches an index, once the entries are final.
    index: Option<Box<Index>>,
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
    pub fn new(store: Arc<ItemStore>) -> Self {
        Self {
            store,
            index: None,
            envelope: None,
            entries: Vec::new(),
            new_bytes: 0,
            referenced_bytes: 0,
            cached: AtomicBool::new(false),
        }
    }

    /// The items at `rows`, as they were stored.
    pub fn media_items(
        &self,
        rows: impl IntoIterator<Item = usize>,
    ) -> impl Iterator<Item = Result<MediaItem, CatalogError>> {
        let entries: Vec<_> = rows.into_iter().map(|row| self.entries[row]).collect();
        let page = self.render(&entries, Pagination::unbounded());
        page.items
            .into_iter()
            .map(|item| serde_json::from_slice(&item).map_err(CatalogError::Serialization))
    }

    pub fn media_item(&self, index: usize) -> Result<MediaItem, CatalogError> {
        let mut items = self.media_items([index]);
        items.next().expect("one row was selected")
    }

    pub fn extend_values(
        &mut self,
        mut items: impl Iterator<Item = Result<Value, serde_json::Error>>,
    ) -> Result<(), CatalogError> {
        loop {
            // Convert outside the lock, then intern the batch. The listing owns
            // the references it acquired even if a later conversion fails.
            let batch = items
                .by_ref()
                .take(CHUNK)
                .map(|item| item.map(|item| self.store.split(item)))
                .collect::<Result<Vec<_>, _>>()
                .map_err(CatalogError::Serialization)?;
            if batch.is_empty() {
                return Ok(());
            }
            self.intern_batch(batch);
        }
    }

    fn intern_batch(&mut self, batch: Vec<PendingEntry>) {
        let store = Arc::clone(&self.store);
        let mut records = store.write();
        let mut acquire = |(value, hash)| {
            let (handle, bytes) = records.acquire(value, hash, |stored, value| {
                // Only records stored before the dictionary existed differ in
                // encoding from equal content.
                std::mem::discriminant(stored) != std::mem::discriminant(value)
                    && store.json(stored) == store.json(value)
            });
            self.new_bytes += bytes;
            self.referenced_bytes += records.size(handle);
            handle
        };
        self.entries.extend(batch.into_iter().map(|entry| Entry {
            item: acquire(entry.item),
            overlay: entry.overlay.map(&mut acquire),
            overrides: entry.overrides,
        }));
    }

    /// Add items prepared by [`ItemStore::prepare`] on the same store.
    pub fn extend_prepared(&mut self, items: PreparedItems) {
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
        self.entries.append(&mut source.entries);
        self.new_bytes += source.new_bytes;
        self.referenced_bytes += source.referenced_bytes;
    }

    /// A new listing of the rows `keep` selects. Their records are shared, not
    /// copied.
    pub fn retained(&self, keep: impl Fn(usize) -> bool) -> Self {
        let mut next = Self::new(Arc::clone(&self.store));
        for (chunk, entries) in self.entries.chunks(CHUNK).enumerate() {
            let mut records = self.store.write();
            for (offset, entry) in entries.iter().enumerate() {
                if !keep(chunk * CHUNK + offset) {
                    continue;
                }
                for handle in std::iter::once(entry.item).chain(entry.overlay) {
                    records.retain(handle);
                    next.referenced_bytes += records.size(handle);
                }
                next.entries.push(*entry);
            }
        }
        next
    }

    /// Whether row `index` is the same item with the same content as row
    /// `other_index` of `other`.
    pub fn same_row(&self, index: usize, other: &Self, other_index: usize) -> bool {
        // One store holds equal content only once.
        debug_assert!(Arc::ptr_eq(&self.store, &other.store));
        let (row, other) = (self.entries[index], other.entries[other_index]);
        row.item == other.item && row.overlay == other.overlay
    }

    /// Finish a listing whose entries were collected in any order. `rows` holds
    /// the positions to show, in order ([`SortPolicy::arrange`]); entries it
    /// leaves out, such as copies merged into another row, are released.
    /// `total` counts the rows before they were cut to a page. With a `scope`,
    /// every key needs its title.
    pub fn finish(
        mut self,
        rows: Vec<(usize, SortKey)>,
        total: usize,
        shape: ResponseShape,
        scope: Option<SearchScope>,
    ) -> Self {
        let order = rows
            .iter()
            .map(|(position, _)| *position)
            .collect::<Vec<_>>();
        // Consume sort keys as we index. A second vector of pending titles
        // would keep hundreds of MiB live on a multi-million-item inventory.
        let index = scope.map(|scope| {
            let titles = rows
                .into_iter()
                .map(|(_, key)| key.title.expect("indexed sort key"));
            Index::new(scope, titles)
        });
        self.select(order);
        if let Some(index) = index {
            assert_eq!(index.len(), self.len(), "index and rows must align");
            self.index = Some(Box::new(index));
        }
        if shape == ResponseShape::Counted {
            self.envelope = Some(Map::from_iter([
                (
                    "TotalRecordCount".to_string(),
                    Value::from(total.min(i32::MAX as usize)),
                ),
                ("StartIndex".to_string(), Value::from(0)),
            ]));
        }
        self
    }

    /// Apply a permutation or subset of the source entries and transfer ownership
    /// of the selected records to the finished listing.
    fn select(&mut self, order: Vec<usize>) {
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
                    self.referenced_bytes -= records.size(handle);
                    records.release(handle);
                }
            }
        }
    }

    /// The local index over these rows, if the listing can answer other reads.
    pub fn index(&self) -> Option<&Index> {
        self.index.as_deref()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Bytes owned by the listing itself, excluding shared records.
    pub fn own_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.index.as_ref().map_or(0, |index| index.bytes())
            + self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.envelope.as_ref().map_or(0, |envelope| {
                Value::Object(envelope.clone()).to_string().len()
            })
    }

    /// Bytes the listing would retain if it shared no record.
    pub fn standalone_bytes(&self) -> usize {
        self.own_bytes() + self.referenced_bytes
    }

    /// Bytes `listings` of one store take together. Records they share count
    /// once.
    pub fn joint_bytes(listings: &[&Self]) -> usize {
        let Some(first) = listings.first() else {
            return 0;
        };
        let entries = listings.iter().flat_map(|listing| &listing.entries);
        let handles = entries.flat_map(|entry| std::iter::once(entry.item).chain(entry.overlay));
        let records = first.store.read().distinct_bytes(handles);
        records
            + listings
                .iter()
                .map(|listing| listing.own_bytes())
                .sum::<usize>()
    }

    /// Bytes of the records this listing added to the store when it was built.
    #[cfg(test)]
    pub(crate) fn new_record_bytes(&self) -> usize {
        self.new_bytes
    }

    /// Render one page with the same envelope as the stored response.
    pub fn page(&self, pagination: Pagination) -> Value {
        serde_json::from_slice(&self.raw_page(pagination).into_bytes())
            .expect("pages are valid JSON")
    }

    /// [`Self::page`] as JSON text. Records are copied into the page as
    /// stored; only items with a per-viewer overlay are re-encoded.
    pub fn raw_page(&self, pagination: Pagination) -> RawPage {
        let start = pagination.start_index.min(self.entries.len());
        let end = pagination.limit.map_or(self.entries.len(), |limit| {
            start.saturating_add(limit).min(self.entries.len())
        });
        self.render(&self.entries[start..end], pagination)
    }

    pub fn by_ids(&self, ids: &[String]) -> Option<RawPage> {
        let index = self.index()?;
        let entries = ids
            .iter()
            .filter_map(|id| index.position(id))
            .map(|i| self.entries[i])
            .collect::<Vec<_>>();
        Some(self.render(&entries, Pagination::unbounded()))
    }

    /// The rows of the requested page in the requested order, and how many rows
    /// match in total. `None` when the listing has no index or lacks what the
    /// request needs. Ask [`SearchRequest::accepts`] first.
    pub fn search_positions(&self, request: &SearchRequest) -> Option<(Vec<usize>, usize)> {
        let pagination = request.page;
        let index = self.index()?;
        let sort = &request.scope.sort;
        let (positions, total) = if *sort == SortPolicy::Random {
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

    /// Render rows found by [`Self::search_positions`], without the fields and
    /// images the request did not ask for.
    pub fn render_search_page(
        &self,
        request: &SearchRequest,
        positions: Vec<usize>,
        total: usize,
    ) -> Option<RawPage> {
        let pagination = request.page;
        let index = self.index()?;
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
    pub fn mark_cached(&self) {
        if !self.cached.swap(true, Ordering::AcqRel) {
            self.update_cached(Records::retain_cached);
        }
    }

    /// Stop charging this listing's records to the cache. Idempotent. Readers
    /// may keep the listing alive; its records then count only as store bytes.
    pub fn unmark_cached(&self) {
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
    pub(crate) fn write_items(&self, mut out: impl std::io::Write) -> std::io::Result<()> {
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
fn copy_entry(records: &Records, entry: Entry) -> (Encoded, Option<Encoded>, bool) {
    (
        records.get(entry.item).clone(),
        entry.overlay.map(|overlay| records.get(overlay).clone()),
        entry.overrides,
    )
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

/// Building listings from whole responses.
impl ItemStore {
    /// Store a finished response in the order it lists its items: an array of
    /// items, or an object with one under `Items`.
    pub fn store_json(self: &Arc<Self>, response: Value) -> Result<StoredListing, CatalogError> {
        match response {
            Value::Array(items) => self.store_items(None, items.into_iter().map(Ok)),
            Value::Object(mut envelope) => match envelope.remove("Items") {
                Some(Value::Array(items)) => {
                    self.store_items(Some(envelope), items.into_iter().map(Ok))
                }
                _ => Err(CatalogError::InvalidListing(
                    "materialized catalog Items must be an array",
                )),
            },
            _ => Err(CatalogError::InvalidListing(
                "invalid materialized catalog envelope",
            )),
        }
    }

    fn store_items(
        self: &Arc<Self>,
        envelope: Option<Map<String, Value>>,
        items: impl ExactSizeIterator<Item = Result<Value, serde_json::Error>>,
    ) -> Result<StoredListing, CatalogError> {
        let mut listing = StoredListing::new(self.clone());
        listing.envelope = envelope;
        listing.entries.reserve_exact(items.len());
        listing.extend_values(items)?;
        Ok(listing)
    }

    /// Read a listing written by [`StoredListing::write_items`], interning
    /// items a chunk at a time as they are parsed.
    pub(crate) fn read_listing(
        self: &Arc<Self>,
        envelope: Option<Map<String, Value>>,
        items: &[u8],
    ) -> Result<StoredListing, CatalogError> {
        use serde::de::DeserializeSeed;
        let mut listing = StoredListing::new(self.clone());
        listing.envelope = envelope;
        let mut deserializer = serde_json::Deserializer::from_slice(items);
        ItemsSeed(&mut listing)
            .deserialize(&mut deserializer)
            .and_then(|()| deserializer.end())
            .map_err(CatalogError::Serialization)?;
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

#[cfg(test)]
mod tests;
