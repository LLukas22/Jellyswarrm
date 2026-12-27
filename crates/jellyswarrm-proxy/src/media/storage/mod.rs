//! Own persisted media storage, its caches, and narrow mapping/version/inventory exports.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use sqlx::{sqlite::SqliteRow, Row, SqlitePool};
use tracing::debug;

use crate::domain::ids::BackendItemId;
use crate::domain::security::generate_token;
use crate::persistence::epochs::EpochCache;
use crate::servers::storage::Server;
use jellyswarrm_media::{
    MediaAlias, MediaKind, MediaObservation, MediaProvider, NamedEntry, ServerId, VirtualItemId,
};
use moka::future::Cache;

mod models;
pub(crate) use models::{
    Access, Indexed, InventorySourceEvidence, InventorySourceStatus, InventoryUpdate, MappedMember,
    MediaCatalogSnapshot, MediaMapping, MediaVersionGroup, MediaVersionSourceObservation,
    PublishedInventory, ReconciliationGeneration, VersionCoverage,
};

/// The backend items behind one virtual ID.
pub(crate) type Copies = Arc<[MappedMember]>;

/// The preferred copy on each server, best server first. A server that spells a
/// name in two ways has two copies of that entry.
pub(crate) fn best_per_server(copies: &[MappedMember]) -> Copies {
    let mut copies = copies.to_vec();
    copies.sort_by(|a, b| b.compare_route(a));
    let mut servers = HashSet::new();
    copies.retain(|copy| servers.insert(copy.server.id));
    copies.into()
}

#[derive(Debug, Clone)]
pub(crate) struct MediaStorageService {
    pool: SqlitePool,
    /// Virtual IDs by backend ID and server, for the documents clients ask for.
    virtual_ids: Cache<String, VirtualId>,
    media_version_reconciliation: Arc<tokio::sync::Mutex<()>>,
    /// Reconciliation generations handed out from a block reserved in the
    /// persistent clock, so starting a scan does not write.
    generations: Arc<tokio::sync::Mutex<GenerationBlock>>,
    /// Read-through caches for lookups every routed request makes. Mapping
    /// rows never change, but deleting a server deletes its mappings and the
    /// joined server rows can change, so these follow the server registry.
    items: EpochCache<String, Copies>,
    named_entries: EpochCache<String, Copies>,
    version_groups: EpochCache<String, Option<MediaVersionGroup>>,
    version_members: EpochCache<(i64, Option<String>), Copies>,
    source_routes: EpochCache<(i64, String), Option<MediaMapping>>,
    episode_series: EpochCache<(String, String), Option<String>>,
    detail_routes: EpochCache<(String, String), Option<(MediaVersionGroup, MediaMapping)>>,
    /// How often items that were stored apart turned out to be one title.
    matches: Arc<AtomicU64>,
}

#[derive(Debug, Default)]
struct GenerationBlock {
    next: i64,
    limit: i64,
}

/// Generations reserved per write to the persistent clock.
const GENERATION_BLOCK: i64 = 4096;

const MAPPING_DOMAINS: &[&crate::persistence::epochs::Epoch] =
    &[&crate::persistence::epochs::SERVERS];
const NAMED_ENTRY_DOMAINS: &[&crate::persistence::epochs::Epoch] = &[
    &crate::persistence::epochs::SERVERS,
    &crate::persistence::epochs::NAMED_ENTRIES,
];
const VERSION_DOMAINS: &[&crate::persistence::epochs::Epoch] = &[
    &crate::persistence::epochs::SERVERS,
    &crate::persistence::epochs::MEDIA_VERSIONS,
];

mod inventory;
mod mappings;
pub(crate) use mappings::NamedIds;
use mappings::VirtualId;
mod versions;

impl MediaStorageService {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            virtual_ids: Cache::builder()
                .time_to_live(Duration::from_secs(60 * 30))
                .max_capacity(4096)
                .build(),
            media_version_reconciliation: Arc::new(tokio::sync::Mutex::new(())),
            generations: Arc::default(),
            items: EpochCache::new(MAPPING_DOMAINS, 100_000, IDLE),
            named_entries: EpochCache::new(NAMED_ENTRY_DOMAINS, 50_000, IDLE),
            version_groups: EpochCache::new(VERSION_DOMAINS, 100_000, IDLE),
            version_members: EpochCache::new(VERSION_DOMAINS, 50_000, IDLE),
            source_routes: EpochCache::new(VERSION_DOMAINS, 50_000, IDLE),
            episode_series: EpochCache::new(VERSION_DOMAINS, 50_000, IDLE),
            detail_routes: EpochCache::new(VERSION_DOMAINS, 50_000, IDLE),
            matches: Arc::default(),
        }
    }

    /// Changes when listings from before can show copies of one title side by side.
    pub(crate) fn matches(&self) -> u64 {
        self.matches.load(Ordering::Acquire)
    }

    /// Call after a committed write to version, alias, sighting or route rows.
    fn versions_changed() {
        crate::persistence::epochs::MEDIA_VERSIONS.bump();
    }
}

const IDLE: Duration = Duration::from_secs(60 * 30);

#[cfg(test)]
mod sharing_tests;
#[cfg(test)]
mod tests;
