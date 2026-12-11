//! Own persisted media storage, its caches, and narrow mapping/version/inventory exports.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use sqlx::{sqlite::SqliteRow, Row, SqlitePool};
use tracing::{debug, trace};

use crate::domain::ids::{BackendItemId, ServerId, VirtualItemId};
use crate::servers::storage::Server;
use crate::{
    domain::security::generate_token,
    media::identity::{MediaAlias, MediaKind, MediaObservation, StableMediaGroup},
    media::scope::MediaCatalogScope,
};
use moka::future::Cache;

mod models;
pub(crate) use models::{
    InventorySourceEvidence, InventorySourceStatus, InventoryUpdate, MediaCatalogSnapshot,
    MediaMapping, MediaVersionGroup, MediaVersionMember, MediaVersionSourceObservation,
    MediaVersionSourceRoute, ReconciliationGeneration, ReconciliationMode,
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
    original_mapping_cache: Cache<String, MediaMapping>,
    media_version_reconciliation: Arc<tokio::sync::Mutex<()>>,
    /// Reconciliation generations reserved from the database clock but not
    /// yet handed out: `(next, end)`, end exclusive.
    generation_block: Arc<tokio::sync::Mutex<(i64, i64)>>,
    /// Last reconciled observations per catalog scope (see
    /// `apply_inventory_update`): fingerprint and the groups they produced.
    unchanged_observations: Cache<String, Arc<ReconciledObservations>>,
}

/// Fingerprint of a scope's last reconciled observations and its groups.
type ReconciledObservations = (u64, HashMap<VirtualItemId, StableMediaGroup>);

mod inventory;
mod mappings;
mod versions;

impl MediaStorageService {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            original_mapping_cache: Cache::builder()
                .time_to_live(Duration::from_secs(60 * 30))
                .max_capacity(100_000)
                .build(),
            media_version_reconciliation: Arc::new(tokio::sync::Mutex::new(())),
            generation_block: Arc::new(tokio::sync::Mutex::new((0, 0))),
            unchanged_observations: Cache::builder()
                .time_to_live(inventory::UNCHANGED_OBSERVATIONS_TTL)
                .max_capacity(4_096)
                .build(),
        }
    }
}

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
