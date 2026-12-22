//! Own persisted media storage, its caches, and narrow mapping/version/inventory exports.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use sqlx::{sqlite::SqliteRow, Row, SqlitePool};
use tracing::debug;

use crate::domain::ids::BackendItemId;
use crate::persistence::epochs::EpochCache;
use crate::servers::storage::Server;
use crate::{domain::security::generate_token, media::scope::MediaCatalogScope};
use jellyswarrm_media::{
    MediaAlias, MediaKind, MediaObservation, ServerId, StableMediaGroup, VirtualItemId,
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
    /// Virtual IDs by backend ID and server, for the documents clients ask for.
    virtual_ids: Cache<String, String>,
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

#[cfg(test)]
mod tests;
