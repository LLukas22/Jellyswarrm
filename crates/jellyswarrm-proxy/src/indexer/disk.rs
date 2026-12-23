//! The copies on disk, so that after a restart the backends are only asked for
//! what changed since.
//!
//! There is one file per copy, for everybody who reads it. Nothing in it
//! belongs to one account: what each may see is asked again after a restart,
//! and what it watched is loaded again. Files hold no credentials.
//!
//! A file is named `<server>-<digest>-<newest>.copy`. The digest covers all
//! that shapes the copy besides what the backend holds. `newest` numbers the
//! newest item in the database at the time. A database that has not got that
//! far is another one or an older backup, and does not know the IDs in the file.
use std::{
    fs,
    io::{self, BufReader, BufWriter},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Utc};
use jellyswarrm_catalog::ItemStore;
use jellyswarrm_media::ServerId;
use serde::{Deserialize, Serialize};

use super::{
    copy::{SourceCopy, FIELDS},
    digest, lock,
    plan::CopyKey,
    Backend, CopyState,
};
use crate::media::storage::ReconciliationGeneration;

/// Raise this when a copy keeps something else of an item. Files of another
/// release are not used either.
const VERSION: u32 = 1;
const EXTENSION: &str = "copy";

pub(super) struct Disk {
    dir: PathBuf,
    budget: u64,
    /// Held while a file is weighed against the others and takes its place.
    admission: Mutex<()>,
}

/// How far a saved copy goes, by the backend's clock.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Reach {
    /// When it was read from start to end.
    pub(super) read: DateTime<Utc>,
    /// Everything the backend saved until then is in.
    pub(super) until: DateTime<Utc>,
}

/// What the file names of a copy begin with.
fn prefix(backend: &Backend, key: &CopyKey) -> String {
    let Backend { server, shape, .. } = backend;
    let release = env!("CARGO_PKG_VERSION");
    let shaped_by = (VERSION, release, FIELDS, server.url.as_str(), shape, key);
    format!("{}-{:016x}-", server.id, digest(shaped_by))
}

impl Disk {
    /// Use `dir` for the copies, and remove what is of no use in it: files
    /// that a crash left unfinished, those that do not go with a database
    /// whose newest item is `newest`, and the listings that earlier releases
    /// kept for every user, in a directory each. Blocking.
    pub(super) fn open(dir: PathBuf, budget: u64, newest: i64) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        for path in files(&dir)? {
            if path.is_dir() {
                fs::remove_dir_all(path)?;
            } else if saved_with(&path).is_none_or(|saved_with| saved_with > newest) {
                fs::remove_file(path)?;
            }
        }
        Ok(Self {
            dir,
            budget,
            admission: Mutex::default(),
        })
    }

    /// The copy that was saved last. It counts as compared with the backend
    /// at `as_of`, which is still to be done. Blocking.
    pub(super) fn load(
        &self,
        backend: &Backend,
        key: &CopyKey,
        store: &Arc<ItemStore>,
        as_of: ReconciliationGeneration,
    ) -> Option<(Reach, SourceCopy)> {
        let prefix = prefix(backend, key);
        let path = self.copies(|name| name.starts_with(&prefix)).next()?;
        fs::File::open(&path)
            .and_then(|file| SourceCopy::load(BufReader::new(file), store, as_of))
            .inspect_err(|error| tracing::warn!(?path, "Could not read a saved library: {error}"))
            .ok()
    }

    /// Replace the file of a copy, read when the newest item in the database
    /// was `newest` or an older one. Blocking.
    pub(super) fn save(
        &self,
        backend: &Backend,
        key: &CopyKey,
        copy: &SourceCopy,
        reach: Reach,
        newest: i64,
    ) -> io::Result<()> {
        let prefix = prefix(backend, key);
        let path = self.dir.join(format!("{prefix}{newest}.{EXTENSION}"));
        let unfinished = path.with_extension(format!("{:016x}", rand::random::<u64>()));
        let saved = fs::File::create(&unfinished)
            .and_then(|file| copy.save(reach, BufWriter::new(file)))
            .and_then(|file| file.into_inner().map_err(io::IntoInnerError::into_error))
            .and_then(|file| Ok(file.metadata()?.len()))
            .and_then(|size| {
                let _admission = lock(&self.admission);
                let others = self.copies(|name| !name.starts_with(&prefix));
                let others = others.filter_map(|other| fs::metadata(other).ok());
                if others.map(|other| other.len()).sum::<u64>() + size > self.budget {
                    let error = "catalog_cache_disk_mb is too small for it";
                    return Err(io::Error::new(io::ErrorKind::StorageFull, error));
                }
                fs::rename(&unfinished, &path)?;
                let name = path.file_name().and_then(|name| name.to_str());
                self.remove(|other| other.starts_with(&prefix) && Some(other) != name);
                Ok(())
            });
        if saved.is_err() {
            let _ = fs::remove_file(&unfinished);
        }
        saved
    }

    /// Remove the files of copies that the backend's plan no longer has, or
    /// that do not fit into memory. Blocking.
    pub(super) fn retain_planned(&self, backend: &Backend) {
        let copies = backend.copies();
        let kept = copies
            .iter()
            .filter(|(_, state)| !matches!(state, CopyState::TooLarge))
            .map(|(key, _)| prefix(backend, key))
            .collect::<Vec<_>>();
        drop(copies);
        self.remove(|name| {
            belongs_to(name, backend.server.id)
                && !kept.iter().any(|prefix| name.starts_with(prefix))
        });
    }

    /// Remove the files of all other servers. Blocking.
    pub(super) fn retain_servers(&self, servers: &[ServerId]) {
        self.remove(|name| !servers.iter().any(|server| belongs_to(name, *server)));
    }

    fn remove(&self, is_unwanted: impl Fn(&str) -> bool) {
        for path in self.copies(is_unwanted) {
            let _ = fs::remove_file(path);
        }
    }

    /// The finished files whose name is `wanted`.
    fn copies(&self, wanted: impl Fn(&str) -> bool) -> impl Iterator<Item = PathBuf> {
        let files = files(&self.dir).into_iter().flatten();
        files.filter(move |path| {
            let name = path.file_name().and_then(|name| name.to_str());
            saved_with(path).is_some() && name.is_some_and(&wanted)
        })
    }
}

fn belongs_to(name: &str, server: ServerId) -> bool {
    let rest = name.strip_prefix(&server.to_string());
    rest.is_some_and(|rest| rest.starts_with('-'))
}

fn files(dir: &Path) -> io::Result<impl Iterator<Item = PathBuf>> {
    Ok(fs::read_dir(dir)?.flatten().map(|entry| entry.path()))
}

/// The number of the newest item when a copy was saved. `None` for any other
/// file.
fn saved_with(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?.strip_suffix(EXTENSION)?;
    let (_, newest) = name.strip_suffix('.')?.rsplit_once('-')?;
    newest.parse().ok()
}
