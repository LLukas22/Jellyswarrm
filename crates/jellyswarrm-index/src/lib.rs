//! Shared library data for the background indexer and catalog reads.
//!
//! * [Access rules](access) determine which libraries two accounts can share.
//! * A [batch](Batch) of translated pages builds or updates a [library copy](LibraryCopy).
//! * A [question](Question) names the copies needed for a listing. The caller
//!   checks availability and freshness before selecting an [answer](Answer).
//! * Once the catalog has merged and ordered those answers, a [row map](RowMap)
//!   applies each viewer's progress without rebuilding the listing.
//!
//! The proxy owns sessions, network and file access, and reconciliation with
//! persistent IDs. This crate works only with the data it receives.
pub mod access;
mod copy;
mod query;
mod rows;
mod show;
mod viewer;

#[cfg(test)]
mod tests;

use std::hash::{DefaultHasher, Hash, Hasher};

pub use copy::{
    BackendIds, Batch, LibraryCopy, PreparedPage, Reach, DIRECTORY_FIELDS, FIELDS, PRIVATE_TYPES,
};
pub use query::{Answer, Missing, Page, Question, Resolved};
pub use show::{Contents, Counts};
pub use viewer::{Copies, RowMap, Touched, WatchedItems};

/// Fingerprint used for copy identities in memory and on disk.
pub fn digest(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}
