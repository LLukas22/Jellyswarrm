//! Create, look up, cache, and delete stable proxy-to-backend media mappings.
use super::*;

/// IDs per batched mapping statement: five bound values each, well under
/// SQLite's variable limit.
const MAPPING_BATCH: usize = 500;

/// Virtual IDs by normalized backend ID, for the IDs of one page.
pub(crate) type PageMappings = std::collections::HashMap<String, String>;

fn mapping_cache_key(normalized_original_id: &str, server_id: ServerId) -> String {
    format!("{normalized_original_id}|{server_id}")
}

impl MediaStorageService {
    /// Create or get a media mapping
    pub(crate) async fn get_or_create_media_mapping(
        &self,
        original_media_id: &BackendItemId,
        server: &Server,
    ) -> Result<MediaMapping, sqlx::Error> {
        let original_media_id = original_media_id.normalized();
        let key = mapping_cache_key(original_media_id.as_str(), server.id);
        if let Some(cached) = self.original_mapping_cache.get(&key).await {
            trace!("Cache hit for media mapping: {}", key);
            return Ok(cached);
        }
        let mapping = self
            ._get_or_create_media_mapping(&original_media_id, server)
            .await?;
        self.original_mapping_cache
            .insert(key, mapping.clone())
            .await;
        Ok(mapping)
    }

    pub(super) async fn _get_or_create_media_mapping(
        &self,
        original_media_id: &BackendItemId,
        server: &Server,
    ) -> Result<MediaMapping, sqlx::Error> {
        let original_media_id = original_media_id.normalized();

        // Try to find existing mapping
        if let Some(mapping) = self
            .get_media_mapping_by_original(&original_media_id, server.id)
            .await?
        {
            return Ok(mapping);
        }

        // Create new mapping
        let virtual_media_id = generate_token();
        let now = chrono::Utc::now();

        let inserted = sqlx::query_as::<_, MediaMapping>(
            r#"
            INSERT INTO media_mappings (virtual_media_id, original_media_id, server_id, server_url, created_at)
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(original_media_id, server_id) DO NOTHING
            RETURNING id, virtual_media_id, original_media_id, server_id, server_url, created_at
            "#,
        )
        .bind(&virtual_media_id)
        .bind(&original_media_id)
        .bind(server.id.as_i64())
        .bind(server.url.as_str())
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = inserted {
            debug!(
                "Created new media mapping: {} -> {} ({})",
                original_media_id.as_str(),
                row.virtual_media_id.as_str(),
                server.url.as_str()
            );
            return Ok(row);
        }

        // Conflict path: fetch existing row. Happens if another process created it concurrently
        if let Some(existing) = self
            .get_media_mapping_by_original(&original_media_id, server.id)
            .await?
        {
            return Ok(existing);
        }

        // If we reach here, something went very wrong
        Err(sqlx::Error::RowNotFound)
    }

    /// Look up the mappings of `ids` on `server`: from the cache, else with
    /// one query per few hundred IDs. Returns the IDs that have no mapping.
    /// Reads only: `ids` may include strings that are not media IDs.
    #[cfg(test)]
    pub(crate) async fn prefetch_media_mappings<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
        server: &Server,
    ) -> Result<BTreeSet<String>, sqlx::Error> {
        self.lookup_media_mappings(ids, server, &mut PageMappings::new())
            .await
    }

    /// [`Self::prefetch_media_mappings`], also adding every mapping found to
    /// `known`. A large scan's IDs do not all fit the shared cache, so the
    /// page that asked keeps its own.
    pub(crate) async fn lookup_media_mappings<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
        server: &Server,
        known: &mut PageMappings,
    ) -> Result<BTreeSet<String>, sqlx::Error> {
        let mut missing = BTreeSet::new();
        for id in ids {
            let id = crate::domain::ids::normalize_media_id(id);
            if known.contains_key(&id) || missing.contains(&id) {
                continue;
            }
            let key = mapping_cache_key(&id, server.id);
            if let Some(mapping) = self.original_mapping_cache.get(&key).await {
                known.insert(id, mapping.virtual_media_id.into_string());
            } else if !self.unmapped_ids.contains_key(&key) {
                missing.insert(id);
            }
        }
        let wanted = missing.iter().cloned().collect::<Vec<_>>();
        for chunk in wanted.chunks(MAPPING_BATCH) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT id, virtual_media_id, original_media_id, server_id, server_url, created_at \
                 FROM media_mappings WHERE server_id = ",
            );
            query.push_bind(server.id.as_i64());
            query.push(" AND original_media_id IN (");
            let mut values = query.separated(", ");
            for id in chunk {
                values.push_bind(id);
            }
            query.push(")");
            let rows = query
                .build_query_as::<MediaMapping>()
                .fetch_all(&self.pool)
                .await?;
            for row in rows {
                missing.remove(row.original_media_id.as_str());
                known.insert(
                    row.original_media_id.as_str().to_owned(),
                    row.virtual_media_id.as_str().to_owned(),
                );
                self.original_mapping_cache
                    .insert(
                        mapping_cache_key(row.original_media_id.as_str(), server.id),
                        row,
                    )
                    .await;
            }
        }
        Ok(missing)
    }

    /// Remember that translation does not map `ids` on `server`, so later
    /// prefetches do not report them as missing.
    pub(crate) async fn remember_unmapped_ids(
        &self,
        ids: impl IntoIterator<Item = String>,
        server: &Server,
    ) {
        for id in ids {
            self.unmapped_ids
                .insert(mapping_cache_key(&id, server.id), ())
                .await;
        }
    }

    /// Create mappings for `ids` on `server` in one transaction and cache
    /// them. IDs mapped concurrently keep their existing mapping. Callers pass
    /// only IDs that translation maps anyway.
    #[cfg(test)]
    pub(crate) async fn create_media_mappings(
        &self,
        ids: &BTreeSet<String>,
        server: &Server,
    ) -> Result<(), sqlx::Error> {
        self.create_media_mappings_into(ids, server, &mut PageMappings::new())
            .await
            .map(drop)
    }

    /// [`Self::create_media_mappings`], also adding the mappings to `known`.
    pub(crate) async fn create_media_mappings_into(
        &self,
        ids: &BTreeSet<String>,
        server: &Server,
        known: &mut PageMappings,
    ) -> Result<BTreeSet<String>, sqlx::Error> {
        if ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let ids = ids
            .iter()
            .map(|id| crate::domain::ids::normalize_media_id(id))
            .collect::<Vec<_>>();
        let now = chrono::Utc::now();
        let mut transaction = self.pool.begin().await?;
        let mut inserted = BTreeSet::new();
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
                " ON CONFLICT(original_media_id, server_id) DO NOTHING RETURNING original_media_id",
            );
            inserted.extend(
                query
                    .build_query_scalar::<String>()
                    .fetch_all(&mut *transaction)
                    .await?,
            );
        }
        transaction.commit().await?;
        debug!(
            count = ids.len(),
            server = %server.url,
            "Created media mappings in one batch"
        );
        self.lookup_media_mappings(ids.iter().map(String::as_str), server, known)
            .await
            .map(|_| inserted)
    }

    /// Canonical form of a wire ID that has not entered a typed namespace yet.
    pub(crate) fn normalize_uuid(s: &str) -> String {
        crate::domain::ids::normalize_media_id(s)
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
        .bind(virtual_media_id)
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
        .bind(virtual_media_id)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            let mapping = MediaMapping {
                id: row.get("media_id"),
                virtual_media_id: row.get("virtual_media_id"),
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
        .bind(virtual_media_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() > 0 {
            let key = virtual_media_id.normalized().into_string();
            self.by_virtual.invalidate(&key);
            self.with_server.invalidate(&key);
            {
                let id_to_invalidate = virtual_media_id.clone();
                if let Err(e) =
                    self.original_mapping_cache
                        .invalidate_entries_if(move |_, value| {
                            value.virtual_media_id == id_to_invalidate
                        })
                {
                    tracing::error!("Failed to invalidate cache entry: {}", e);
                    self.original_mapping_cache.invalidate_all();
                }
            }
            tracing::info!("Deleted media mapping: {}", virtual_media_id.as_str());
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
