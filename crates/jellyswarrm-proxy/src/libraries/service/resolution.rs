//! Resolve authorized virtual libraries and select deterministic backend routes.
use jellyswarrm_media::VirtualItemId;

use super::*;
use crate::media::{scope::MediaScopeKind, storage::MediaMapping};

impl VirtualLibraryService {
    pub(crate) async fn resolve(
        &self,
        virtual_id: &str,
        access_scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<VirtualLibraryResolution, sqlx::Error> {
        let id = normalize_library_id(virtual_id);
        let cache_key = (id.clone(), access_scope.cloned());
        if let Some(resolved) = self.resolutions.get(&cache_key) {
            return Ok(resolved);
        }
        // Fence the index read as well as the membership query. An assignment
        // edited between them must not be cached under the newer revision.
        let stamp = self.resolutions.stamp();
        let index = self.index().await?;
        let (kind, name) = if let Some(group) = index.group(&id) {
            (MediaScopeKind::Configured, &group.name)
        } else if let Some(library) = index.automatic.get(&id) {
            (MediaScopeKind::Automatic, &library.name)
        } else {
            // Ordinary media IDs don't need a membership query or cache entry.
            return Ok(VirtualLibraryResolution::Unknown);
        };
        let viewer = access_scope.map(VirtualLibraryAccessScope::user_id);
        let automatic = kind == MediaScopeKind::Automatic;
        if automatic && viewer.is_none() {
            return Ok(VirtualLibraryResolution::Empty);
        }

        // Both kinds use the latest complete viewer inventory, including an
        // empty one. Until that exists configured groups trust the
        // assignment. Automatic membership is already viewer-specific.
        let records: Vec<(i64, String, Option<String>)> = sqlx::query_as(
            "SELECT m.server_id, m.original_library_id, d.collection_type, m.library_name AS ordering
             FROM library_group_members m
             LEFT JOIN library_viewer_inventories i ON i.user_id = ?3 AND i.server_id = m.server_id
             LEFT JOIN library_viewer_members v ON v.user_id = i.user_id AND v.server_id = i.server_id
                AND v.original_library_id = m.original_library_id
             LEFT JOIN discovered_libraries d ON d.server_id = m.server_id AND d.original_library_id = m.original_library_id
             WHERE NOT ?1 AND m.group_virtual_id = ?2
               AND (coalesce(i.generation, 0) = 0 OR v.user_id IS NOT NULL)
             UNION ALL
             SELECT v.server_id, v.original_library_id, NULL, ''
             FROM library_viewer_members v
             JOIN automatic_library_snapshots s ON s.user_id = v.user_id AND s.automatic_virtual_id = ?2
             JOIN merged_libraries g ON g.virtual_id = s.automatic_virtual_id AND g.collection_type = v.merge_key
             WHERE ?1 AND v.user_id = ?3
             ORDER BY ordering, 1, 2",
        )
        .bind(automatic)
        .bind(&id)
        .bind(viewer)
        .fetch_all(&self.pool)
        .await?;
        let mut members = Vec::with_capacity(records.len());
        let mut types = std::collections::HashSet::new();
        let viewer_policies = if let Some(user_id) = viewer {
            self.list_user_library_policies(user_id).await?
        } else {
            HashMap::new()
        };
        for (server_id, original, collection_type) in records {
            let server_id = ServerId::new(server_id);
            if let Some(policy) = viewer_policies.get(&server_id) {
                if !policy.allow_all_libraries
                    && !policy
                        .allowed_library_ids
                        .contains(&normalize_library_id(&original))
                {
                    continue;
                }
            }
            if !VirtualLibraryAccessScope::permits(server_id, access_scope, None)
                || (automatic && index.position(server_id, &original).is_some())
            {
                continue;
            }
            let Some(server) = self.server_storage.get_server_by_id(server_id).await? else {
                continue;
            };
            let mapping = self
                .media_storage
                .get_or_create_media_mapping(&original.as_str().into(), &server)
                .await?;
            types.extend(collection_type);
            members.push(MappedMember { mapping, server });
        }
        let result = resolution(name.clone(), types.len() > 1, members, kind.key(&id));
        self.resolutions.insert(cache_key, stamp, result.clone());
        Ok(result)
    }

    /// Every backend item behind a virtual ID: the item itself, each copy of a
    /// merged one, or the library on each server. Empty for an unknown ID. All
    /// routing goes through this list. Only libraries are limited to `scope`, so
    /// callers can tell a forbidden item from an unknown one.
    pub(crate) async fn copies(
        &self,
        id: &VirtualItemId,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<Copies, sqlx::Error> {
        let viewer = scope.map(VirtualLibraryAccessScope::user_id);
        let copies = self.media_storage.copies(id, viewer).await?;
        if !copies.is_empty() {
            return Ok(copies);
        }
        Ok(match self.resolve(id.as_str(), scope).await? {
            VirtualLibraryResolution::Resolved(library) => library.members,
            _ => copies,
        })
    }

    /// The copy to use on an already chosen server, online or not.
    pub(crate) async fn copy_on(
        &self,
        server: ServerId,
        id: &VirtualItemId,
        scope: Option<&VirtualLibraryAccessScope>,
    ) -> Result<Option<MediaMapping>, sqlx::Error> {
        if scope.is_some_and(|scope| !scope.allows(server)) {
            return Ok(None);
        }
        let copies = self.copies(id, scope).await?;
        let on_server = copies.iter().filter(|copy| copy.server.id == server);
        let best = on_server.max_by(|a, b| a.compare_route(b));
        Ok(best.map(|copy| copy.mapping.clone()))
    }
}
