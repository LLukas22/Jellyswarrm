//! Catalog listings kept on disk, so a restart does not make every library
//! cold again.
//!
//! Only complete item listings whose membership and order do not depend on the
//! viewer's watched state are written, after they are admitted to the memory
//! cache. A file holds the listing as compressed JSON under the listing's
//! revision-free key, in a directory per viewer. Listings are built with
//! [`SHARED_TOKEN`](super::snapshots::SHARED_TOKEN) in place of any caller's
//! token, so no credential is ever written.
//!
//! Invalidating a viewer deletes their directory. Writes and invalidations
//! take the same lock, and a write commits only if the viewer's inventory
//! revision is still the one its build started at, so a build that raced an
//! invalidation can never leave its listing behind.
//!
//! Files are read only when a listing is requested and not in memory. The
//! total size is bounded; the least recently used files are deleted first.
use super::item_store::{ItemStore, StoredListing};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAGIC: &[u8] = b"JSWCAT1\n";
const EXTENSION: &str = "snap";
const TRASH_PREFIX: &str = ".trash-";
/// Fast and still small: listings are mostly repeated field names and IDs.
const COMPRESSION_LEVEL: i32 = 3;

/// Where one listing is persisted, and the viewer's inventory revision when
/// its build started.
#[derive(Clone, Debug)]
pub(crate) struct PersistTarget {
    pub(crate) viewer: String,
    pub(crate) key: String,
    pub(crate) inventory: u64,
}

#[derive(Serialize, Deserialize)]
struct Header {
    key: String,
    built_at: u64,
    envelope: Option<serde_json::Map<String, serde_json::Value>>,
}

pub(crate) struct DiskCache {
    dir: PathBuf,
    budget: u64,
    /// Serializes committing a file with removing a viewer's files.
    lock: Mutex<()>,
    /// Bytes of committed files. Removals subtract what they delete.
    used: AtomicU64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn is_snapshot(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == EXTENSION)
}

/// Every snapshot file below `dir`, with its size and modification time.
fn snapshot_files(dir: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut files = Vec::new();
    let Ok(viewers) = fs::read_dir(dir) else {
        return files;
    };
    for viewer in viewers.flatten() {
        let Ok(entries) = fs::read_dir(viewer.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_snapshot(&path) {
                continue;
            }
            if let Ok(metadata) = entry.metadata() {
                files.push((
                    path,
                    metadata.len(),
                    metadata.modified().unwrap_or(UNIX_EPOCH),
                ));
            }
        }
    }
    files
}

/// Size of every file below `dir`.
fn tree_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => tree_size(&entry.path()),
            _ => entry.metadata().map_or(0, |metadata| metadata.len()),
        })
        .sum()
}

impl DiskCache {
    /// Open the cache in `dir`, finishing removals an earlier run did not
    /// complete and deleting files unused for `max_age`, which can no longer
    /// be served. `None` when `budget` is zero or the directory is unusable.
    pub(crate) fn open(dir: PathBuf, budget: u64, max_age: Duration) -> Option<Arc<Self>> {
        if budget == 0 {
            return None;
        }
        if let Err(error) = fs::create_dir_all(&dir) {
            tracing::warn!(?dir, "Catalog disk cache disabled: {error}");
            return None;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with(TRASH_PREFIX) {
                    let _ = fs::remove_dir_all(entry.path());
                } else if let Ok(files) = fs::read_dir(entry.path()) {
                    // Writes interrupted by a crash.
                    for file in files.flatten() {
                        if !is_snapshot(&file.path()) {
                            let _ = fs::remove_file(file.path());
                        }
                    }
                }
            }
        }
        let mut used = 0;
        for (path, size, modified) in snapshot_files(&dir) {
            let unused = modified.elapsed().unwrap_or_default();
            if unused >= max_age {
                let _ = fs::remove_file(path);
            } else {
                used += size;
            }
        }
        tracing::info!(?dir, used, budget, "Catalog disk cache opened");
        Some(Arc::new(Self {
            dir,
            budget,
            lock: Mutex::new(()),
            used: AtomicU64::new(used),
        }))
    }

    fn viewer_dir(&self, viewer: &str) -> PathBuf {
        let digest = hex::encode(Sha256::digest(viewer.as_bytes()));
        self.dir.join(&digest[..32])
    }

    fn path(&self, target: &PersistTarget) -> PathBuf {
        self.viewer_dir(&target.viewer)
            .join(format!("{}.{EXTENSION}", target.key))
    }

    /// Take the lock that orders commits against removals.
    pub(crate) fn fence(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Load a listing and its remaining lifetime if it is younger than `max_age`.
    /// Blocking. A damaged or outdated file is deleted.
    pub(crate) fn load(
        &self,
        target: &PersistTarget,
        max_age: Duration,
        store: &Arc<ItemStore>,
    ) -> Option<(StoredListing, Duration)> {
        let path = self.path(target);
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(?path, "Could not open cached catalog listing: {error}");
                return None;
            }
        };
        match Self::read(file, target, max_age, store, now_secs()) {
            Ok(Some(listing)) => {
                // Recently used files are evicted last.
                if let Ok(file) = fs::File::options().write(true).open(&path) {
                    let _ = file.set_modified(SystemTime::now());
                }
                Some(listing)
            }
            Ok(None) => {
                self.remove_file(&path);
                None
            }
            Err(error) => {
                tracing::warn!(
                    ?path,
                    "Discarding unreadable cached catalog listing: {error}"
                );
                self.remove_file(&path);
                None
            }
        }
    }

    fn read(
        file: fs::File,
        target: &PersistTarget,
        max_age: Duration,
        store: &Arc<ItemStore>,
        now: u64,
    ) -> io::Result<Option<(StoredListing, Duration)>> {
        let mut file = BufReader::new(file);
        let mut magic = [0; MAGIC.len()];
        file.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown format"));
        }
        let mut reader = BufReader::new(zstd::stream::read::Decoder::with_buffer(file)?);
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let header: Header = serde_json::from_str(&header)?;
        let age = Duration::from_secs(now.saturating_sub(header.built_at));
        if header.key != target.key || age >= max_age {
            return Ok(None);
        }
        // Parsing from memory is about twice as fast as from a reader, and
        // the compressed form keeps the buffer short-lived.
        let mut items = Vec::new();
        reader.read_to_end(&mut items)?;
        store
            .read_listing(header.envelope, &items)
            .map(|listing| Some((listing, max_age - age)))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
    }

    /// Write `listing` for `target`. Blocking. The file is committed only if
    /// `current` still holds under the fence, which removals also take.
    pub(crate) fn store(
        &self,
        target: &PersistTarget,
        listing: &StoredListing,
        current: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        let dir = self.viewer_dir(&target.viewer);
        fs::create_dir_all(&dir)?;
        let temporary = dir.join(format!("{}.{:016x}.tmp", target.key, rand::random::<u64>()));
        let written = self.write(&temporary, target, listing);
        let size = written.and_then(|()| Ok(fs::metadata(&temporary)?.len()));
        let committed = size.and_then(|size| {
            let path = self.path(target);
            let _fence = self.fence();
            if !current() {
                return Ok(false);
            }
            let replaced = fs::metadata(&path).map_or(0, |metadata| metadata.len());
            fs::rename(&temporary, &path)?;
            self.used.fetch_add(size, Ordering::AcqRel);
            self.used
                .fetch_sub(replaced.min(self.used()), Ordering::AcqRel);
            Ok(true)
        });
        if !matches!(committed, Ok(true)) {
            let _ = fs::remove_file(&temporary);
        }
        committed?;
        if self.used() > self.budget {
            self.evict();
        }
        Ok(())
    }

    fn write(
        &self,
        path: &Path,
        target: &PersistTarget,
        listing: &StoredListing,
    ) -> io::Result<()> {
        let mut file = BufWriter::new(fs::File::create(path)?);
        file.write_all(MAGIC)?;
        let mut encoder = zstd::stream::write::Encoder::new(file, COMPRESSION_LEVEL)?;
        serde_json::to_writer(
            &mut encoder,
            &Header {
                key: target.key.clone(),
                built_at: now_secs(),
                envelope: listing.envelope().cloned(),
            },
        )?;
        encoder.write_all(b"\n")?;
        listing.write_items(&mut encoder)?;
        encoder
            .finish()?
            .into_inner()
            .map_err(|error| error.into_error())?;
        Ok(())
    }

    fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    fn remove_file(&self, path: &Path) {
        let size = fs::metadata(path).map_or(0, |metadata| metadata.len());
        if fs::remove_file(path).is_ok() {
            self.used.fetch_sub(size.min(self.used()), Ordering::AcqRel);
        }
    }

    /// Delete the least recently used files until the cache is well under
    /// its budget, so eviction does not run on every write.
    fn evict(&self) {
        let mut files = snapshot_files(&self.dir);
        let total: u64 = files.iter().map(|(_, size, _)| size).sum();
        self.used.store(total, Ordering::Release);
        let target = self.budget / 10 * 9;
        files.sort_by_key(|(_, _, modified)| *modified);
        let mut remaining = total;
        for (path, size, _) in files {
            if remaining <= target {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                remaining -= size;
                self.used.fetch_sub(size.min(self.used()), Ordering::AcqRel);
            }
        }
        tracing::debug!(
            total,
            remaining,
            "Evicted cached catalog listings from disk"
        );
    }

    /// Remove every file of `viewer`. The caller holds the fence.
    pub(crate) fn remove_viewer(&self, viewer: &str) {
        self.discard(self.viewer_dir(viewer));
    }

    /// Remove every file. The caller holds the fence.
    pub(crate) fn clear(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(TRASH_PREFIX)
            {
                self.discard(entry.path());
            }
        }
    }

    /// Move `dir` aside at once, so no later read finds it, and delete it
    /// off the caller's thread.
    fn discard(&self, dir: PathBuf) {
        let trash = self
            .dir
            .join(format!("{TRASH_PREFIX}{:016x}", rand::random::<u64>()));
        if fs::rename(&dir, &trash).is_err() {
            return;
        }
        let size = tree_size(&trash);
        self.used.fetch_sub(size.min(self.used()), Ordering::AcqRel);
        let delete = move || {
            let _ = fs::remove_dir_all(&trash);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(delete)),
            Err(_) => delete(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn listing(store: &Arc<ItemStore>, ids: &[&str]) -> StoredListing {
        store
            .store_listing(json!({
                "Items": ids.iter().map(|id| json!({
                    "Id": id, "Type": "Movie", "Name": format!("Movie {id}"),
                    "UserData": {"Played": false}, "ImageTags": {"Primary": "tag"}
                })).collect::<Vec<_>>(),
                "TotalRecordCount": ids.len(),
                "StartIndex": 0
            }))
            .unwrap()
    }

    fn target(viewer: &str, key: &str) -> PersistTarget {
        PersistTarget {
            viewer: viewer.into(),
            key: key.into(),
            inventory: 0,
        }
    }

    #[test]
    fn listings_round_trip_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().join("catalog"), 1 << 30, DAY).unwrap();
        let store = Arc::new(ItemStore::default());
        let original = listing(&store, &["a", "b", "c"]);
        cache
            .store(&target("viewer", "key"), &original, || true)
            .unwrap();
        let (restored, _) = cache
            .load(&target("viewer", "key"), Duration::from_secs(60), &store)
            .unwrap();
        let unbounded = super::super::postprocessing::Pagination {
            start_index: 0,
            limit: None,
        };
        assert_eq!(restored.page(unbounded), original.page(unbounded));
        // A restart near expiry cannot give the listing a second lifetime.
        let key = target("viewer", "key");
        let (_, remaining) = DiskCache::read(
            fs::File::open(cache.path(&key)).unwrap(),
            &key,
            DAY,
            &store,
            now_secs() + 3600,
        )
        .unwrap()
        .unwrap();
        assert!(remaining <= DAY - Duration::from_secs(3600));
        // Another viewer or key finds nothing.
        assert!(cache
            .load(&target("other", "key"), Duration::from_secs(60), &store)
            .is_none());
        assert!(cache
            .load(&target("viewer", "other"), Duration::from_secs(60), &store)
            .is_none());
        // Too old to serve: deleted.
        assert!(cache
            .load(&target("viewer", "key"), Duration::ZERO, &store)
            .is_none());
        assert!(snapshot_files(&cache.dir).is_empty());
        assert_eq!(cache.used(), 0);
    }

    #[test]
    fn stale_writes_and_removed_viewers_leave_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().to_owned(), 1 << 30, DAY).unwrap();
        let store = Arc::new(ItemStore::default());
        let items = listing(&store, &["a"]);
        cache
            .store(&target("viewer", "key"), &items, || false)
            .unwrap();
        assert!(snapshot_files(&cache.dir).is_empty());
        cache
            .store(&target("viewer", "key"), &items, || true)
            .unwrap();
        cache
            .store(&target("other", "key"), &items, || true)
            .unwrap();
        {
            let _fence = cache.fence();
            cache.remove_viewer("viewer");
        }
        let max_age = Duration::from_secs(60);
        assert!(cache
            .load(&target("viewer", "key"), max_age, &store)
            .is_none());
        assert!(cache
            .load(&target("other", "key"), max_age, &store)
            .is_some());
        {
            let _fence = cache.fence();
            cache.clear();
        }
        assert!(cache
            .load(&target("other", "key"), max_age, &store)
            .is_none());
        assert_eq!(cache.used(), 0);
    }

    #[test]
    fn damaged_files_are_discarded_and_budget_evicts_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ItemStore::default());
        let items = listing(&store, &["a", "b"]);
        let probe = DiskCache::open(dir.path().join("probe"), 1 << 30, DAY).unwrap();
        probe
            .store(&target("viewer", "size"), &items, || true)
            .unwrap();
        let size = probe.used();
        // Room for two files, not three.
        let cache = DiskCache::open(dir.path().join("catalog"), size * 5 / 2, DAY).unwrap();
        for key in ["first", "second", "third"] {
            cache
                .store(&target("viewer", key), &items, || true)
                .unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let max_age = Duration::from_secs(60);
        assert!(cache
            .load(&target("viewer", "first"), max_age, &store)
            .is_none());
        assert!(cache
            .load(&target("viewer", "third"), max_age, &store)
            .is_some());
        let path = cache.path(&target("viewer", "third"));
        fs::write(&path, b"JSWCAT1\nnot zstd").unwrap();
        assert!(cache
            .load(&target("viewer", "third"), max_age, &store)
            .is_none());
        assert!(!path.exists());
        // Reopening keeps committed files and drops leftovers.
        fs::write(cache.viewer_dir("viewer").join("x.tmp"), b"partial").unwrap();
        let reopened = DiskCache::open(dir.path().join("catalog"), 1 << 30, DAY).unwrap();
        let second = fs::metadata(cache.path(&target("viewer", "second"))).unwrap();
        assert_eq!(reopened.used(), second.len());
        assert!(!cache.viewer_dir("viewer").join("x.tmp").exists());
        // Files unused for the maximum age are dropped when the cache opens.
        let expired = DiskCache::open(dir.path().join("catalog"), 1 << 30, Duration::ZERO).unwrap();
        assert_eq!(expired.used(), 0);
        assert!(snapshot_files(&expired.dir).is_empty());
    }
}
