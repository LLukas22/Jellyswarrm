//! What every host holds, for the admin statistics. Counts and titles follow
//! the catalog index; explicit scans add file sizes and video formats.

pub(crate) mod inventory;
pub(crate) mod rankings;
mod storage;

pub(crate) use storage::StatisticsService;

use inventory::LibrarySize;
use rankings::RankedTitle;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Item types the statistics count, with their display names.
pub(crate) const KINDS: [(&str, &str); 7] = [
    ("Movie", "Movies"),
    ("Series", "Series"),
    ("Episode", "Episodes"),
    ("MusicArtist", "Artists"),
    ("MusicAlbum", "Albums"),
    ("Audio", "Songs"),
    ("Book", "Ebooks"),
];

#[derive(Default)]
pub(crate) struct Statistics {
    pub(crate) hosts: Vec<HostReport>,
    /// Movies and series on any host, the most widely available first.
    pub(crate) titles: Vec<RankedTitle>,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Totals {
    pub(crate) counts: BTreeMap<String, u64>,
    pub(crate) bytes: u64,
    pub(crate) missing_sizes: u64,
    /// Known only through linked users, who may not see every library.
    pub(crate) partial: bool,
}

/// A host's live figures, and what its scans recorded.
#[derive(Default)]
pub(crate) struct HostReport {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) totals: Totals,
    /// A linked account's library is in the catalog index.
    pub(crate) indexed: bool,
    pub(crate) scanned_at: Option<String>,
    /// Why the last scan failed.
    pub(crate) issue: Option<String>,
    pub(crate) libraries: Vec<LibrarySize>,
    /// Figures at the scan before the last one.
    pub(crate) previous_totals: Option<Totals>,
}

impl HostReport {
    pub(crate) fn scanned(&self) -> bool {
        self.scanned_at.is_some()
    }

    pub(crate) fn has_data(&self) -> bool {
        self.indexed || self.scanned()
    }
}
