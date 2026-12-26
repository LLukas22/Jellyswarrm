//! Create, look up, cache, and delete stable proxy-to-backend media mappings.
use super::{models::select_members, *};
use std::collections::HashMap;

/// IDs per batched mapping statement: seven bound values each, well under
/// SQLite's variable limit.
const MAPPING_BATCH: usize = 500;

/// The media IDs in one document of a backend, normalized, with the entry that
/// the document says they are.
pub(crate) type NamedIds = BTreeMap<String, Option<NamedEntry>>;

/// What clients call one backend item.
#[derive(Debug, Clone)]
pub(super) struct VirtualId {
    /// The ID of the named entry if the item is one, else its own.
    pub(super) id: String,
    /// Whether the item is linked to a named entry.
    named: bool,
}

/// Virtual IDs of the backend media IDs in one document.
#[derive(Debug, Default)]
pub(crate) struct VirtualIds {
    by_backend_id: HashMap<String, VirtualId>,
    /// Normalized backend IDs that were mapped for the first time.
    pub(crate) created: BTreeSet<String>,
}

impl VirtualIds {
    pub(crate) fn get(&self, backend_id: &str) -> Option<&str> {
        self.by_backend_id
            .get(&jellyswarrm_media::normalize_media_id(backend_id))
            .map(|found| found.id.as_str())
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
            .virtual_media_ids(NamedIds::from([(backend_id.clone(), None)]), server)
            .await?;
        ids.by_backend_id
            .remove(&backend_id)
            .map(|found| found.id)
            .ok_or(sqlx::Error::RowNotFound)
    }

    /// The virtual IDs of `ids`: from the cache, else with one query per few
    /// hundred. IDs without a mapping get one, and those named for the first time
    /// become the ID of that entry on all servers.
    pub(crate) async fn virtual_media_ids(
        &self,
        ids: NamedIds,
        server: &Server,
    ) -> Result<VirtualIds, sqlx::Error> {
        let mut found = VirtualIds::default();
        let mut wanted = Vec::new();
        for (id, entry) in ids {
            let key = mapping_cache_key(&id, server.id);
            match self.virtual_ids.get(&key).await {
                Some(known) if known.named || entry.is_none() => {
                    found.by_backend_id.insert(id, known);
                }
                _ => wanted.push((id, entry)),
            }
        }
        let known = &mut found.by_backend_id;
        self.load_virtual_ids(&wanted, server, known).await?;
        let missing = wanted.iter().filter(|(id, entry)| {
            let known = known.get(id);
            known.is_none_or(|known| !known.named && entry.is_some())
        });
        let mut missing: Vec<_> = missing.cloned().collect();
        let mut linked = HashSet::new();
        if !missing.is_empty() {
            let written = self.write_virtual_ids(&missing, server).await?;
            // Another response wrote the rest in the meantime.
            missing.retain(|(id, _)| !written.contains_key(id));
            for id in written.keys() {
                if known.contains_key(id) {
                    linked.insert(id.clone());
                } else {
                    found.created.insert(id.clone());
                }
            }
            known.extend(written);
            self.load_virtual_ids(&missing, server, known).await?;
        }
        // A page of a scan would displace the IDs that clients ask for. Those that
        // got another one have to replace what is cached.
        let keep_all = wanted.len() <= MAPPING_BATCH;
        for (id, _) in wanted {
            if keep_all || linked.contains(&id) {
                if let Some(known) = found.by_backend_id.get(&id) {
                    self.remember_virtual_id(&id, server, known).await;
                }
            }
        }
        Ok(found)
    }

    /// A lookup from before the item was linked can end after the link is cached.
    pub(super) async fn remember_virtual_id(&self, id: &str, server: &Server, found: &VirtualId) {
        let entry = self.virtual_ids.entry(mapping_cache_key(id, server.id));
        let newest = entry.and_upsert_with(|cached| {
            let linked = cached.map(moka::Entry::into_value);
            let linked = linked.filter(|cached| cached.named);
            std::future::ready(linked.unwrap_or_else(|| found.clone()))
        });
        newest.await;
    }

    async fn load_virtual_ids(
        &self,
        ids: &[(String, Option<NamedEntry>)],
        server: &Server,
        found: &mut HashMap<String, VirtualId>,
    ) -> Result<(), sqlx::Error> {
        for chunk in ids.chunks(MAPPING_BATCH) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT m.original_media_id, m.virtual_media_id, n.virtual_media_id \
                 FROM media_mappings m LEFT JOIN named_entries n ON n.id = m.named_entry_id \
                 WHERE m.server_id = ",
            );
            query.push_bind(server.id.as_i64());
            query.push(" AND m.original_media_id IN (");
            let mut values = query.separated(", ");
            for (id, _) in chunk {
                values.push_bind(id);
            }
            query.push(")");
            let rows = query
                .build_query_as()
                .persistent(chunk.len() == MAPPING_BATCH)
                .fetch_all(&self.pool)
                .await?;
            found.extend(rows.into_iter().map(virtual_id));
        }
        Ok(())
    }

    /// Map `ids` that have no mapping, and link those that have one to their
    /// entry, in one transaction. Leaves out what was written concurrently, which
    /// stays as it is.
    async fn write_virtual_ids(
        &self,
        ids: &[(String, Option<NamedEntry>)],
        server: &Server,
    ) -> Result<HashMap<String, VirtualId>, sqlx::Error> {
        let now = chrono::Utc::now();
        let entries: HashSet<_> = ids.iter().filter_map(|(_, entry)| entry.as_ref()).collect();
        let entries: Vec<_> = entries.into_iter().collect();
        // Each statement writes, so the transaction never has to upgrade a read lock.
        let mut transaction = self.pool.begin().await?;
        for chunk in entries.chunks(MAPPING_BATCH) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT INTO named_entries (kind, name_key, virtual_media_id) ",
            );
            query.push_values(chunk, |mut row, entry| {
                row.push_bind(entry.kind.as_str())
                    .push_bind(&entry.key)
                    .push_bind(generate_token());
            });
            query.push(" ON CONFLICT(kind, name_key) DO NOTHING");
            query
                .build()
                .persistent(chunk.len() == MAPPING_BATCH)
                .execute(&mut *transaction)
                .await?;
        }
        let mut written = HashMap::new();
        for chunk in ids.chunks(MAPPING_BATCH) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT INTO media_mappings (virtual_media_id, original_media_id, server_id, \
                 server_url, created_at, named_entry_id) ",
            );
            query.push_values(chunk, |mut row, (id, entry)| {
                row.push_bind(generate_token())
                    .push_bind(id)
                    .push_bind(server.id.as_i64())
                    .push_bind(server.url.as_str())
                    .push_bind(now)
                    .push("(SELECT id FROM named_entries WHERE kind = ")
                    .push_bind_unseparated(entry.as_ref().map(|entry| entry.kind.as_str()))
                    .push_unseparated(" AND name_key = ")
                    .push_bind_unseparated(entry.as_ref().map(|entry| entry.key.as_str()))
                    .push_unseparated(")");
            });
            query.push(
                " ON CONFLICT(original_media_id, server_id) DO UPDATE \
                 SET named_entry_id = excluded.named_entry_id \
                 WHERE media_mappings.named_entry_id IS NULL \
                     AND excluded.named_entry_id IS NOT NULL \
                 RETURNING original_media_id, virtual_media_id, \
                     (SELECT n.virtual_media_id FROM named_entries n WHERE n.id = named_entry_id)",
            );
            let rows = query
                .build_query_as()
                .persistent(chunk.len() == MAPPING_BATCH)
                .fetch_all(&mut *transaction)
                .await?;
            written.extend(rows.into_iter().map(virtual_id));
        }
        transaction.commit().await?;
        if !entries.is_empty() {
            crate::persistence::epochs::NAMED_ENTRIES.bump();
        }
        debug!(count = ids.len(), server = %server.url, "Created media mappings");
        Ok(written)
    }

    /// Every backend item behind a virtual ID: the item itself, or each copy of a
    /// named entry or of a merged item as in [`Self::get_media_version_members`].
    /// Empty for an unknown ID.
    pub(crate) async fn copies(
        &self,
        id: &VirtualItemId,
        viewer: Option<&str>,
    ) -> Result<Copies, sqlx::Error> {
        let item = self.load_item(id).await?;
        if !item.is_empty() {
            return Ok(item);
        }
        if let Some(group) = self.get_media_version_group(id).await? {
            return self.get_media_version_members(group.id, viewer).await;
        }
        self.named_entry(id).await
    }

    /// Every backend's copy of a genre, studio, person or year by the ID that all
    /// servers share. Empty for any other ID.
    pub(crate) async fn named_entry(&self, id: &VirtualItemId) -> Result<Copies, sqlx::Error> {
        let id = id.normalized().into_string();
        let load = async {
            let copies = sqlx::query_as::<_, MappedMember>(select_members!(
                "FROM named_entries n JOIN media_mappings m ON m.named_entry_id = n.id
                 JOIN servers s ON s.id = m.server_id
                 WHERE n.virtual_media_id = ? ORDER BY m.id"
            ));
            let copies = copies.bind(&id).fetch_all(&self.pool).await?;
            Ok(copies.into())
        };
        self.named_entries.get_or_load(id.clone(), load).await
    }

    /// One backend's item by its own virtual ID, not a merged one.
    pub(crate) async fn item(
        &self,
        id: &VirtualItemId,
    ) -> Result<Option<MappedMember>, sqlx::Error> {
        Ok(self.load_item(id).await?.first().cloned())
    }

    /// The backend items behind the IDs of several copies, in any order.
    pub(crate) async fn items(
        &self,
        ids: impl Iterator<Item = &VirtualItemId>,
    ) -> Result<Vec<MappedMember>, sqlx::Error> {
        let ids: Vec<_> = ids.map(VirtualItemId::as_str).collect();
        let items = sqlx::query_as::<_, MappedMember>(select_members!(
            "FROM media_mappings m JOIN servers s ON s.id = m.server_id
             WHERE m.virtual_media_id IN (SELECT value FROM json_each(?))"
        ));
        let items = items.bind(serde_json::json!(ids).to_string());
        items.fetch_all(&self.pool).await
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

fn virtual_id((backend, own, entry): (String, String, Option<String>)) -> (String, VirtualId) {
    let named = entry.is_some();
    let id = entry.unwrap_or(own);
    (backend, VirtualId { id, named })
}
