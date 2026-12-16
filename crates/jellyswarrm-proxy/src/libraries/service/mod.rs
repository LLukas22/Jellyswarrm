//! Own virtual-library dependencies and coordinate discovery, membership, and resolution operations.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use sqlx::{Sqlite, SqlitePool, Transaction};
use tracing::debug;
use uuid::Uuid;

use crate::persistence::epochs::EpochCache;
use crate::{
    domain::ids::ServerId,
    media::storage::{MappedMember, MediaStorageService},
    servers::storage::ServerStorageService,
};

pub(crate) fn normalize_library_id(id: &str) -> String {
    match Uuid::parse_str(id) {
        Ok(uuid) => uuid.simple().to_string(),
        Err(_) => id.to_string(),
    }
}

#[cfg(test)]
pub(crate) use super::models::MIXED_COLLECTION_TYPE;
pub(crate) use super::models::{
    collection_types_compatible, display_collection_type, effective_group_collection_type,
    merged_group_collection_type, AssignLibraryError, AutomaticVirtualLibrary, DiscoveredLibrary,
    LibraryGroup, LibraryGroupMemberRecord, ResolvedVirtualLibrary, VirtualLibraryAccessScope,
    VirtualLibraryResolution,
};

pub(crate) fn automatic_library_key(kind: &str, name: &str) -> String {
    format!(
        "{}:{}",
        kind.trim().to_ascii_lowercase(),
        name.trim().to_lowercase()
    )
}

const GROUP_DOMAINS: &[&crate::persistence::epochs::Epoch] = &[
    &crate::persistence::epochs::LIBRARY_GROUPS,
    &crate::persistence::epochs::LIBRARIES,
    &crate::persistence::epochs::SERVERS,
];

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
    /// Bumped by every administrator change to library groups, so cached
    /// library roots that present the groups are not served after one.
    assignments_revision: Arc<AtomicU64>,
    /// Every routed request with a library or unknown ID resolves it.
    resolutions: EpochCache<ResolutionKey, VirtualLibraryResolution>,
    index: EpochCache<(), Arc<LibraryIndex>>,
}

mod discovery;
mod membership;
mod resolution;
pub(crate) use membership::LibraryIndex;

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
            assignments_revision: Arc::default(),
            resolutions: EpochCache::new(
                LIBRARY_DOMAINS,
                20_000,
                std::time::Duration::from_secs(30 * 60),
            ),
            index: EpochCache::new(GROUP_DOMAINS, 1, std::time::Duration::from_secs(3600)),
        }
    }

    pub(crate) fn assignments_revision(&self) -> u64 {
        self.assignments_revision.load(Ordering::Acquire)
    }

    fn assignments_changed(&self) {
        crate::persistence::epochs::LIBRARY_GROUPS.bump();
        crate::persistence::epochs::LIBRARIES.bump();
        self.assignments_revision.fetch_add(1, Ordering::AcqRel);
    }
}

async fn recompute_group_collection_type(
    tx: &mut Transaction<'_, Sqlite>,
    group_virtual_id: &str,
) -> Result<(), sqlx::Error> {
    let member_types: Vec<(Option<String>,)> = sqlx::query_as(
        "SELECT d.collection_type \
         FROM library_group_members m \
         LEFT JOIN discovered_libraries d \
           ON d.server_id = m.server_id AND d.original_library_id = m.original_library_id \
         WHERE m.group_virtual_id = ?",
    )
    .bind(group_virtual_id)
    .fetch_all(&mut **tx)
    .await?;

    if member_types.is_empty() {
        sqlx::query("UPDATE library_groups SET collection_type = NULL WHERE virtual_id = ?")
            .bind(group_virtual_id)
            .execute(&mut **tx)
            .await?;
        return Ok(());
    }

    let normalized_types: Vec<Option<String>> = member_types
        .into_iter()
        .filter_map(|(ty,)| ty)
        .map(|ty| {
            let trimmed = ty.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
        })
        .collect();

    if !normalized_types.is_empty() {
        if let Some(updated_type) =
            effective_group_collection_type(normalized_types.iter().map(|ty| ty.as_deref()))
        {
            sqlx::query("UPDATE library_groups SET collection_type = ? WHERE virtual_id = ?")
                .bind(updated_type)
                .bind(group_virtual_id)
                .execute(&mut **tx)
                .await?;
        }
    }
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
    for chunk in libraries.chunks(200) {
        let mut query = sqlx::QueryBuilder::<Sqlite>::new(
            "INSERT INTO discovered_libraries (server_id, original_library_id, name, collection_type, last_seen_at) ",
        );
        query.push_values(chunk, |mut row, library| {
            row.push_bind(library.server_id.as_i64())
                .push_bind(normalize_library_id(&library.original_library_id))
                .push_bind(&library.name)
                .push_bind(library.collection_type.trim().to_ascii_lowercase())
                .push("CURRENT_TIMESTAMP");
        });
        query.push(
            " ON CONFLICT(server_id, original_library_id) DO UPDATE SET
                 name = excluded.name,
                 collection_type = CASE WHEN TRIM(excluded.collection_type) = ''
                     THEN discovered_libraries.collection_type ELSE excluded.collection_type END,
                 last_seen_at = CURRENT_TIMESTAMP
             WHERE discovered_libraries.name IS NOT excluded.name
                OR (TRIM(excluded.collection_type) != ''
                    AND discovered_libraries.collection_type IS NOT excluded.collection_type)",
        );
        changed |= query.build().execute(&mut **tx).await?.rows_affected() > 0;
    }
    Ok(changed)
}

fn resolution(
    name: String,
    collection_type: Option<String>,
    members: Vec<MappedMember>,
    catalog_scope_key: String,
) -> VirtualLibraryResolution {
    if members.is_empty() {
        VirtualLibraryResolution::Empty { name }
    } else {
        VirtualLibraryResolution::Resolved(ResolvedVirtualLibrary {
            name,
            collection_type,
            members,
            catalog_scope_key,
        })
    }
}

#[cfg(test)]
mod tests;
