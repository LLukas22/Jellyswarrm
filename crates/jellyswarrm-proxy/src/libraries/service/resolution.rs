//! Resolve authorized virtual libraries and select deterministic backend routes.
use super::*;
use crate::media::scope::{MediaCatalogScope, MediaScopeKind};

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
        let (kind, name, collection) = if let Some(group) = index.group(&id) {
            (
                MediaScopeKind::Configured,
                &group.name,
                group.collection_type.as_deref(),
            )
        } else if let Some(library) = index.automatic.get(&id) {
            let collection = library.collection_type.split(':').next();
            (MediaScopeKind::Automatic, &library.name, collection)
        } else {
            // Ordinary media IDs don't need a membership query or cache entry.
            return Ok(VirtualLibraryResolution::Unknown);
        };
        let viewer = access_scope.map(VirtualLibraryAccessScope::user_id);
        let Some(collection) = collection else {
            return Ok(VirtualLibraryResolution::Empty { name: name.clone() });
        };
        let automatic = kind == MediaScopeKind::Automatic;
        if automatic && viewer.is_none() {
            return Ok(VirtualLibraryResolution::Empty { name: name.clone() });
        }

        // Both kinds use the latest complete viewer inventory, including an
        // empty one. Until that exists only configured groups use global
        // type sightings. Automatic membership is already viewer-specific.
        type ResolutionRow = (i64, String, Option<i64>, Option<String>, Option<String>);
        let records: Vec<ResolutionRow> = sqlx::query_as(
                "SELECT m.server_id, m.original_library_id, i.generation, v.collection_type, d.collection_type
                 FROM library_group_members m
                 LEFT JOIN library_viewer_inventories i ON i.user_id = ?3 AND i.server_id = m.server_id
                 LEFT JOIN library_viewer_members v ON v.user_id = i.user_id AND v.server_id = i.server_id
                    AND v.original_library_id = m.original_library_id
                 LEFT JOIN discovered_libraries d ON d.server_id = m.server_id AND d.original_library_id = m.original_library_id
                 WHERE NOT ?1 AND m.group_virtual_id = ?2
                 UNION ALL
                 SELECT v.server_id, v.original_library_id, NULL, v.collection_type, NULL
                 FROM library_viewer_members v
                 JOIN automatic_library_snapshots s ON s.user_id = v.user_id AND s.automatic_virtual_id = ?2
                 JOIN merged_libraries g ON g.virtual_id = s.automatic_virtual_id AND g.collection_type = v.merge_key
                 WHERE ?1 AND v.user_id = ?3 AND v.collection_type = ?4 COLLATE NOCASE
                 ORDER BY 1, 2",
            )
            .bind(automatic)
            .bind(&id)
            .bind(viewer)
            .bind(collection)
            .fetch_all(&self.pool)
            .await?;
        let mut members = Vec::with_capacity(records.len());
        for (server_id, original, generation, viewer_type, discovered_type) in records {
            let compatible = if automatic {
                true
            } else if generation.is_some_and(|gen| gen > 0) {
                viewer_type.as_deref().is_some_and(|ty| {
                    collection_types_compatible(
                        Some(collection),
                        &normalize_discovered_collection_type(Some(ty)),
                    )
                }) || (collection.eq_ignore_ascii_case(MIXED_COLLECTION_TYPE)
                    && discovered_type.as_deref().is_some_and(|ty| {
                        let norm = normalize_discovered_collection_type(Some(ty));
                        norm == MIXED_COLLECTION_TYPE
                    }))
            } else {
                discovered_type.as_deref().is_none_or(|ty| {
                    collection_types_compatible(
                        Some(collection),
                        &normalize_discovered_collection_type(Some(ty)),
                    )
                })
            };
            if !compatible {
                continue;
            }
            let server_id = ServerId::new(server_id);
            if !VirtualLibraryAccessScope::permits(server_id, access_scope, None)
                || (automatic
                    && index
                        .compatible_position(server_id, &original, collection)
                        .is_some())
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
            members.push(MappedMember { mapping, server });
        }
        let key = MediaCatalogScope {
            kind,
            viewer: viewer.unwrap_or("anonymous"),
            resource_id: &id,
        };
        let result = resolution(name.clone(), members, key.to_string());
        self.resolutions.insert(cache_key, stamp, result.clone());
        Ok(result)
    }

    pub(crate) async fn routing_target(
        &self,
        virtual_id: &str,
        access_scope: Option<&VirtualLibraryAccessScope>,
        required_server_id: Option<ServerId>,
    ) -> Result<Option<MappedMember>, sqlx::Error> {
        let VirtualLibraryResolution::Resolved(resolved) =
            self.resolve(virtual_id, access_scope).await?
        else {
            return Ok(None);
        };
        Ok(resolved
            .members
            .into_iter()
            .filter(|member| {
                VirtualLibraryAccessScope::permits(
                    member.server.id,
                    access_scope,
                    required_server_id,
                )
            })
            .max_by(MappedMember::compare_route))
    }
}
