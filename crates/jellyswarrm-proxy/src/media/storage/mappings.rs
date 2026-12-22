//! Create, look up, cache, and delete stable proxy-to-backend media mappings.
use super::*;
use std::collections::HashMap;

/// IDs per batched mapping statement: five bound values each, well under
/// SQLite's variable limit.
const MAPPING_BATCH: usize = 500;

/// Virtual IDs of the backend media IDs in one document.
#[derive(Debug, Default)]
pub(crate) struct VirtualIds {
    by_backend_id: HashMap<String, String>,
    /// Normalized backend IDs that were mapped for the first time.
    pub(crate) created: BTreeSet<String>,
}

impl VirtualIds {
    pub(crate) fn get(&self, backend_id: &str) -> Option<&str> {
        self.by_backend_id
            .get(&jellyswarrm_media::normalize_media_id(backend_id))
            .map(String::as_str)
    }
}

fn mapping_cache_key(normalized_original_id: &str, server_id: ServerId) -> String {
    format!("{normalized_original_id}|{server_id}")
}

impl MediaStorageService {
    /// The mapping of one backend item, created if needed.
    pub(crate) async fn get_or_create_media_mapping(
        &self,
        original_media_id: &BackendItemId,
        server: &Server,
    ) -> Result<MediaMapping, sqlx::Error> {
        self.virtual_media_id(original_media_id.as_str(), server)
            .await?;
        self.get_media_mapping_by_original(original_media_id, server.id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    pub(crate) async fn virtual_media_id(
        &self,
        backend_id: &str,
        server: &Server,
    ) -> Result<String, sqlx::Error> {
        let backend_id = jellyswarrm_media::normalize_media_id(backend_id);
        let mut ids = self
            .virtual_media_ids(BTreeSet::from([backend_id.clone()]), server)
            .await?;
        ids.by_backend_id
            .remove(&backend_id)
            .ok_or(sqlx::Error::RowNotFound)
    }

    /// The virtual IDs of `ids`, given in normalized form: from the cache, else
    /// with one query per few hundred. IDs without a mapping get one.
    pub(crate) async fn virtual_media_ids(
        &self,
        ids: BTreeSet<String>,
        server: &Server,
    ) -> Result<VirtualIds, sqlx::Error> {
        let mut found = VirtualIds::default();
        let mut wanted = Vec::new();
        for id in ids {
            let key = mapping_cache_key(&id, server.id);
            match self.virtual_ids.get(&key).await {
                Some(virtual_id) => {
                    found.by_backend_id.insert(id, virtual_id);
                }
                None => wanted.push(id),
            }
        }
        self.load_virtual_ids(&wanted, server, &mut found).await?;
        let missing = wanted
            .iter()
            .filter(|id| !found.by_backend_id.contains_key(*id))
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            let created = self.create_virtual_ids(&missing, server).await?;
            found.created = created.keys().cloned().collect();
            found.by_backend_id.extend(created);
            if found.created.len() < missing.len() {
                // Mapped by a concurrent response in the meantime.
                let mut mapped = missing;
                mapped.retain(|id| !found.created.contains(id));
                self.load_virtual_ids(&mapped, server, &mut found).await?;
            }
        }
        // A page of a scan would displace the IDs that clients ask for.
        if wanted.len() <= MAPPING_BATCH {
            for id in wanted {
                if let Some(virtual_id) = found.by_backend_id.get(&id) {
                    self.virtual_ids
                        .insert(mapping_cache_key(&id, server.id), virtual_id.clone())
                        .await;
                }
            }
        }
        Ok(found)
    }

    async fn load_virtual_ids(
        &self,
        ids: &[String],
        server: &Server,
        found: &mut VirtualIds,
    ) -> Result<(), sqlx::Error> {
        for chunk in ids.chunks(MAPPING_BATCH) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT original_media_id, virtual_media_id FROM media_mappings WHERE server_id = ",
            );
            query.push_bind(server.id.as_i64());
            query.push(" AND original_media_id IN (");
            let mut values = query.separated(", ");
            for id in chunk {
                values.push_bind(id);
            }
            query.push(")");
            found.by_backend_id.extend(
                query
                    .build_query_as::<(String, String)>()
                    .persistent(chunk.len() == MAPPING_BATCH)
                    .fetch_all(&self.pool)
                    .await?,
            );
        }
        Ok(())
    }

    /// Map `ids` in one transaction. Leaves out those mapped concurrently,
    /// which keep their existing mapping.
    async fn create_virtual_ids(
        &self,
        ids: &[String],
        server: &Server,
    ) -> Result<HashMap<String, String>, sqlx::Error> {
        let now = chrono::Utc::now();
        let mut transaction = self.pool.begin().await?;
        let mut created = HashMap::new();
        for chunk in ids.chunks(MAPPING_BATCH) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT INTO media_mappings \
                 (virtual_media_id, original_media_id, server_id, server_url, created_at) ",
            );
            query.push_values(chunk, |mut row, id| {
                row.push_bind(generate_token())
                    .push_bind(id)
                    .push_bind(server.id.as_i64())
                    .push_bind(server.url.as_str())
                    .push_bind(now);
            });
            query.push(
                " ON CONFLICT(original_media_id, server_id) DO NOTHING RETURNING original_media_id, virtual_media_id",
            );
            created.extend(
                query
                    .build_query_as::<(String, String)>()
                    .persistent(chunk.len() == MAPPING_BATCH)
                    .fetch_all(&mut *transaction)
                    .await?,
            );
        }
        transaction.commit().await?;
        debug!(count = ids.len(), server = %server.url, "Created media mappings");
        Ok(created)
    }

    /// Canonical form of a wire ID that has not entered a typed namespace yet.
    pub(crate) fn normalize_uuid(s: &str) -> String {
        jellyswarrm_media::normalize_media_id(s)
    }

    /// Get media mapping by virtual media ID. Misses are cached too: a
    /// virtual ID is a fresh random token, never one a client sent before.
    pub(crate) async fn get_media_mapping_by_virtual(
        &self,
        virtual_media_id: &VirtualItemId,
    ) -> Result<Option<MediaMapping>, sqlx::Error> {
        let virtual_media_id = virtual_media_id.normalized();
        self.by_virtual
            .get_or_load(
                virtual_media_id.as_str().to_owned(),
                self.load_mapping_by_virtual(&virtual_media_id),
            )
            .await
    }

    async fn load_mapping_by_virtual(
        &self,
        virtual_media_id: &VirtualItemId,
    ) -> Result<Option<MediaMapping>, sqlx::Error> {
        let mapping = sqlx::query_as::<_, MediaMapping>(
            r#"
            SELECT id, virtual_media_id, original_media_id, server_id, server_url, created_at
            FROM media_mappings 
            WHERE virtual_media_id = ?
            "#,
        )
        .bind(virtual_media_id.as_str())
        .fetch_optional(&self.pool)
        .await?;

        Ok(mapping)
    }

    /// Get media mapping by original media ID and server
    pub(crate) async fn get_media_mapping_by_original(
        &self,
        original_media_id: &BackendItemId,
        server_id: ServerId,
    ) -> Result<Option<MediaMapping>, sqlx::Error> {
        let original_media_id = original_media_id.normalized();

        let mapping = sqlx::query_as::<_, MediaMapping>(
            r#"
            SELECT id, virtual_media_id, original_media_id, server_id, server_url, created_at
            FROM media_mappings 
            WHERE original_media_id = ? AND server_id = ?
            "#,
        )
        .bind(original_media_id)
        .bind(server_id.as_i64())
        .fetch_optional(&self.pool)
        .await?;

        Ok(mapping)
    }

    /// Resolve against the current registry in one SQL snapshot. A read that
    /// began before a registry commit may finish with its earlier snapshot;
    /// the commit then discards it, so later reads see the committed
    /// settings or deletion.
    pub(crate) async fn get_media_mapping_with_server(
        &self,
        virtual_media_id: &VirtualItemId,
    ) -> Result<Option<(MediaMapping, Server)>, sqlx::Error> {
        let virtual_media_id = virtual_media_id.normalized();
        self.with_server
            .get_or_load(
                virtual_media_id.as_str().to_owned(),
                self.load_mapping_with_server(&virtual_media_id),
            )
            .await
    }

    async fn load_mapping_with_server(
        &self,
        virtual_media_id: &VirtualItemId,
    ) -> Result<Option<(MediaMapping, Server)>, sqlx::Error> {
        let row = sqlx::query(
            r#"
            SELECT 
                m.id as media_id,
                m.virtual_media_id,
                m.original_media_id,
                m.server_id as media_server_id,
                m.server_url as media_server_url,
                m.created_at as media_created_at,
                
                s.id as server_id,
                s.name as server_name,
                s.url as server_url_full,
                s.priority,
                s.media_streaming_mode,
                s.created_at as server_created_at,
                s.updated_at as server_updated_at
            FROM media_mappings m
            JOIN servers s ON m.server_id = s.id
            WHERE m.virtual_media_id = ?
            "#,
        )
        .bind(virtual_media_id.as_str())
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            let mapping = MediaMapping {
                id: row.get("media_id"),
                virtual_media_id: VirtualItemId::from(row.get::<String, _>("virtual_media_id")),
                original_media_id: row.get("original_media_id"),
                server_id: ServerId::new(row.get("media_server_id")),
                server_url: row.get("media_server_url"),
                created_at: row.get("media_created_at"),
            };

            let server = Server::from_session_join_row(&row)?;

            Ok(Some((mapping, server)))
        } else {
            Ok(None)
        }
    }

    /// Delete a media mapping
    #[cfg(test)]
    pub(crate) async fn delete_media_mapping(
        &self,
        virtual_media_id: &VirtualItemId,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            DELETE FROM media_mappings WHERE virtual_media_id = ?
            "#,
        )
        .bind(virtual_media_id.as_str())
        .execute(&self.pool)
        .await?;

        if result.rows_affected() > 0 {
            let key = virtual_media_id.normalized().into_string();
            self.by_virtual.invalidate(&key);
            self.with_server.invalidate(&key);
            self.virtual_ids.invalidate_all();
            tracing::info!("Deleted media mapping: {}", virtual_media_id.as_str());
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
