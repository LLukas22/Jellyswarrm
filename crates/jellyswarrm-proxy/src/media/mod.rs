//! Media grouping rules, with persisted inventory and mappings.

mod disjoint;
pub(crate) mod grouping;
pub(crate) mod scope;
pub(crate) mod storage;
pub(crate) mod version_preference;

pub(crate) use storage::MediaStorageService;
