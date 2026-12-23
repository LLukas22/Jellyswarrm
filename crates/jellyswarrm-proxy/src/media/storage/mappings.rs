//! Create, look up, cache, and delete stable proxy-to-backend media mappings.
use super::{models::select_members, *};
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

    /// Every backend item behind a virtual ID: the item itself, or each copy of a
    /// merged one as in [`Self::get_media_version_members`]. Empty for an unknown
    /// ID.
    pub(crate) async fn copies(
        &self,
        id: &VirtualItemId,
        viewer: Option<&str>,
    ) -> Result<Copies, sqlx::Error> {
        let item = self.load_item(id).await?;
        if !item.is_empty() {
            return Ok(item);
        }
        match self.get_media_version_group(id).await? {
            Some(group) => self.get_media_version_members(group.id, viewer).await,
            None => Ok(item),
        }
    }

    /// One backend's item by its own virtual ID, not a merged one.
    pub(crate) async fn item(
        &self,
        id: &VirtualItemId,
    ) -> Result<Option<MappedMember>, sqlx::Error> {
        Ok(self.load_item(id).await?.first().cloned())
    }

    /// Misses are cached too: a virtual ID is a fresh random token, never one a
    /// client sent before. A read that began before a registry commit may finish
    /// with its earlier snapshot; the commit then discards it.
    async fn load_item(&self, id: &VirtualItemId) -> Result<Copies, sqlx::Error> {
        let id = id.normalized().into_string();
        let load = async {
            let item = sqlx::query_as::<_, MappedMember>(select_members!(
                "FROM media_mappings m JOIN servers s ON s.id = m.server_id
                 WHERE m.virtual_media_id = ?"
            ));
            let item = item.bind(&id).fetch_all(&self.pool).await?;
            Ok(item.into())
        };
        self.items.get_or_load(id.clone(), load).await
    }

    /// The number of the newest item. It only grows, also when items of a
    /// removed server go.
    pub(crate) async fn newest_item(&self) -> Result<i64, sqlx::Error> {
        let newest = "SELECT seq FROM sqlite_sequence WHERE name = 'media_mappings'";
        let newest = sqlx::query_scalar(newest).fetch_optional(&self.pool);
        Ok(newest.await?.unwrap_or_default())
    }

    /// Get media mapping by original media ID and server
    pub(crate) async fn get_media_mapping_by_original(
        &self,
        original_media_id: &BackendItemId,
        server_id: ServerId,
    ) -> Result<Option<MediaMapping>, sqlx::Error> {
        let original_media_id = original_media_id.normalized();
        sqlx::query_as(
            "SELECT id AS media_id, virtual_media_id, original_media_id, server_id
             FROM media_mappings WHERE original_media_id = ? AND server_id = ?",
        )
        .bind(original_media_id)
        .bind(server_id.as_i64())
        .fetch_optional(&self.pool)
        .await
    }
}
