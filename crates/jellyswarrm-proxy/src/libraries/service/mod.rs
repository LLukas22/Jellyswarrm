//! Own virtual-library dependencies and coordinate discovery, membership, and resolution operations.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use sqlx::{Sqlite, SqlitePool, Transaction};
use tokio::sync::Mutex;
use tracing::debug;
use uuid::Uuid;

use crate::persistence::epochs::EpochCache;
use crate::{
    domain::ids::ServerId, media::storage::MediaStorageService,
    servers::storage::ServerStorageService,
};

pub(crate) fn normalize_library_id(id: &str) -> String {
    match Uuid::parse_str(id) {
        Ok(uuid) => uuid.simple().to_string(),
        Err(_) => id.to_string(),
    }
}

pub(crate) use super::models::{
    AssignLibraryError, AutomaticVirtualLibrary, DiscoveredLibrary, LibraryAssignment,
    LibraryGroup, LibraryGroupMemberRecord, LibraryGrouping, ResolvedVirtualLibrary,
    VirtualLibraryAccessScope, VirtualLibraryMember, VirtualLibraryResolution,
};

#[derive(Debug, Default)]
struct AutomaticRefreshGeneration {
    latest_started: u64,
    latest_committed: u64,
}

/// Declared first in every function that writes library groups, members,
/// discovered libraries or viewer inventories: dropped last, after the
/// commit, it discards cached resolutions.
pub(super) struct LibraryChange;

impl Drop for LibraryChange {
    fn drop(&mut self) {
        crate::persistence::epochs::LIBRARIES.bump();
    }
}

const LIBRARY_DOMAINS: &[&crate::persistence::epochs::Epoch] = &[
    &crate::persistence::epochs::LIBRARIES,
    &crate::persistence::epochs::SERVERS,
];

type ResolutionKey = (String, Option<VirtualLibraryAccessScope>);

#[derive(Debug, Clone)]
pub(crate) struct VirtualLibraryService {
    pool: SqlitePool,
    server_storage: ServerStorageService,
    media_storage: MediaStorageService,
    automatic_refresh_generations: Arc<Mutex<HashMap<String, AutomaticRefreshGeneration>>>,
    /// Bumped by every administrator change to library groups, so cached
    /// library roots that present the groups are not served after one.
    assignments_revision: Arc<AtomicU64>,
    /// Every routed request with a library or unknown ID resolves it.
    resolutions: EpochCache<ResolutionKey, VirtualLibraryResolution>,
    has_groups: EpochCache<(), bool>,
}

mod discovery;
mod membership;
mod resolution;

impl VirtualLibraryService {
    pub(crate) fn new(
        pool: SqlitePool,
        server_storage: ServerStorageService,
        media_storage: MediaStorageService,
    ) -> Self {
        Self {
            pool,
            server_storage,
            media_storage,
            automatic_refresh_generations: Arc::new(Mutex::new(HashMap::new())),
            assignments_revision: Arc::default(),
            resolutions: EpochCache::new(
                LIBRARY_DOMAINS,
                20_000,
                std::time::Duration::from_secs(30 * 60),
            ),
            has_groups: EpochCache::new(LIBRARY_DOMAINS, 1, std::time::Duration::from_secs(3600)),
        }
    }

    pub(crate) fn assignments_revision(&self) -> u64 {
        self.assignments_revision.load(Ordering::Acquire)
    }

    fn assignments_changed(&self) {
        self.assignments_revision.fetch_add(1, Ordering::AcqRel);
    }
}

async fn reset_empty_group_type(
    tx: &mut Transaction<'_, Sqlite>,
    group_virtual_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE library_groups SET collection_type = NULL \
         WHERE virtual_id = ? \
           AND NOT EXISTS ( \
               SELECT 1 FROM library_group_members WHERE group_virtual_id = ? \
           )",
    )
    .bind(group_virtual_id)
    .bind(group_virtual_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Record libraries a backend listed. Rows that would not change are left
/// alone, so listing the same libraries again writes nothing. Returns whether
/// any row was added or changed.
async fn upsert_discovered_libraries(
    tx: &mut Transaction<'_, Sqlite>,
    libraries: &[DiscoveredLibrary],
) -> Result<bool, sqlx::Error> {
    let mut changed = false;
    for library in libraries {
        changed |= sqlx::query(
            "INSERT INTO discovered_libraries \
             (server_id, original_library_id, name, collection_type, last_seen_at) \
             VALUES (?, ?, ?, ?, CURRENT_TIMESTAMP) \
             ON CONFLICT(server_id, original_library_id) DO UPDATE SET \
                 name = excluded.name, \
                  collection_type = CASE WHEN TRIM(excluded.collection_type) = '' \
                      THEN discovered_libraries.collection_type ELSE excluded.collection_type END, \
                 last_seen_at = CURRENT_TIMESTAMP \
             WHERE discovered_libraries.name IS NOT excluded.name \
                OR (TRIM(excluded.collection_type) != '' \
                    AND discovered_libraries.collection_type IS NOT excluded.collection_type)",
        )
        .bind(library.server_id.as_i64())
        .bind(normalize_library_id(&library.original_library_id))
        .bind(&library.name)
        .bind(library.collection_type.trim().to_ascii_lowercase())
        .execute(&mut **tx)
        .await?
        .rows_affected()
            > 0;
    }
    Ok(changed)
}

fn resolution(
    name: String,
    members: Vec<VirtualLibraryMember>,
    catalog_scope_key: String,
) -> VirtualLibraryResolution {
    if members.is_empty() {
        VirtualLibraryResolution::Empty { name }
    } else {
        VirtualLibraryResolution::Resolved(ResolvedVirtualLibrary {
            name,
            members,
            catalog_scope_key,
        })
    }
}

#[cfg(test)]
mod tests;
