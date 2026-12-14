//! Own persisted media storage, its caches, and narrow mapping/version/inventory exports.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use sqlx::{sqlite::SqliteRow, Row, SqlitePool};
use tracing::{debug, trace};

use crate::domain::ids::{BackendItemId, ServerId, VirtualItemId};
use crate::persistence::epochs::EpochCache;
use crate::servers::storage::Server;
use crate::{
    domain::security::generate_token,
    media::identity::{MediaAlias, MediaKind, MediaObservation, StableMediaGroup},
    media::scope::MediaCatalogScope,
};
use moka::future::Cache;

mod models;
pub(crate) use models::{
    InventorySourceEvidence, InventorySourceStatus, InventoryUpdate, MappedMember,
    MediaCatalogSnapshot, MediaMapping, MediaVersionGroup, MediaVersionSourceObservation,
    MediaVersionSourceRoute, ReconciliationGeneration,
};

#[derive(Debug)]
struct ActiveMediaMember {
    mapping_id: i64,
    virtual_media_id: VirtualItemId,
    server_id: ServerId,
    group_id: Option<i64>,
    aliases: BTreeSet<MediaAlias>,
}

#[derive(Debug, Clone)]
pub(crate) struct MediaStorageService {
    pool: SqlitePool,
    // Hot individual lookups only. Bulk scans keep their own page mappings.
    original_mapping_cache: Cache<String, MediaMapping>,
    /// ID-shaped strings translation does not map, such as server IDs, so a
    /// page that contains them is not taken for one with new items.
    unmapped_ids: Cache<String, ()>,
    media_version_reconciliation: Arc<tokio::sync::Mutex<()>>,
    /// Reconciliation generations handed out from a block reserved in the
    /// persistent clock, so starting a scan does not write.
    generations: Arc<tokio::sync::Mutex<GenerationBlock>>,
    /// Read-through caches for lookups every routed request makes. Mapping
    /// rows never change, but deleting a server deletes its mappings and the
    /// joined server rows can change, so these follow the server registry.
    by_virtual: EpochCache<String, Option<MediaMapping>>,
    with_server: EpochCache<String, Option<(MediaMapping, Server)>>,
    version_groups: EpochCache<String, Option<MediaVersionGroup>>,
    version_members: EpochCache<i64, Arc<[MappedMember]>>,
    source_routes: EpochCache<(i64, String), Option<MediaVersionSourceRoute>>,
    episode_series: EpochCache<(String, String), Option<String>>,
    detail_routes: EpochCache<(String, String), Option<(MediaVersionGroup, MediaMapping)>>,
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
const VERSION_DOMAINS: &[&crate::persistence::epochs::Epoch] = &[
    &crate::persistence::epochs::SERVERS,
    &crate::persistence::epochs::MEDIA_VERSIONS,
];

mod inventory;
mod mappings;
pub(crate) use mappings::PageMappings;
mod versions;

impl MediaStorageService {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            original_mapping_cache: Cache::builder()
                .time_to_live(Duration::from_secs(60 * 30))
                .max_capacity(4096)
                .build(),
            unmapped_ids: Cache::builder()
                .time_to_live(Duration::from_secs(60 * 30))
                .max_capacity(4096)
                .build(),
            media_version_reconciliation: Arc::new(tokio::sync::Mutex::new(())),
            generations: Arc::default(),
            by_virtual: EpochCache::new(MAPPING_DOMAINS, 200_000, IDLE),
            with_server: EpochCache::new(MAPPING_DOMAINS, 50_000, IDLE),
            version_groups: EpochCache::new(VERSION_DOMAINS, 100_000, IDLE),
            version_members: EpochCache::new(VERSION_DOMAINS, 50_000, IDLE),
            source_routes: EpochCache::new(VERSION_DOMAINS, 50_000, IDLE),
            episode_series: EpochCache::new(VERSION_DOMAINS, 50_000, IDLE),
            detail_routes: EpochCache::new(VERSION_DOMAINS, 50_000, IDLE),
        }
    }

    /// Call after a committed write to version, alias, sighting or route rows.
    fn versions_changed() {
        crate::persistence::epochs::MEDIA_VERSIONS.bump();
    }
}

const IDLE: Duration = Duration::from_secs(60 * 30);

fn find_index(parents: &mut [usize], index: usize) -> usize {
    if parents[index] != index {
        parents[index] = find_index(parents, parents[index]);
    }
    parents[index]
}

fn union_indexes(parents: &mut [usize], left: usize, right: usize) {
    let left = find_index(parents, left);
    let right = find_index(parents, right);
    if left != right {
        let (root, child) = if left < right {
            (left, right)
        } else {
            (right, left)
        };
        parents[child] = root;
    }
}

#[cfg(test)]
mod tests;
