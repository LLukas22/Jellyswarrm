//! Discover backend libraries and reconcile generation-fenced automatic and viewer inventories.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Inventory {
    Filtered,
    Home,
    Complete,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InventoryUpdate {
    Applied,
    Stale,
    CheckHidden,
}

impl VirtualLibraryService {
    pub(crate) async fn get_or_create_automatic_library(
        &self,
        collection_type: &str,
        name: &str,
    ) -> Result<AutomaticVirtualLibrary, sqlx::Error> {
        let library = sqlx::query_as(
            "INSERT INTO merged_libraries (virtual_id, collection_type, name) \
             VALUES (?, ?, ?) \
             ON CONFLICT(collection_type) DO UPDATE SET name = excluded.name \
             RETURNING virtual_id, collection_type, name",
        )
        .bind(Uuid::new_v4().simple().to_string())
        .bind(collection_type)
        .bind(name)
        .fetch_one(&self.pool)
        .await?;
        crate::persistence::epochs::LIBRARIES.bump();
        Ok(library)
    }

    /// Remember which stable IDs this viewer has been shown. This never
    /// grants access to a folder or replaces a server inventory.
    pub(crate) async fn publish_automatic_libraries(
        &self,
        user: &str,
        ids: &[String],
    ) -> Result<(), sqlx::Error> {
        if ids.is_empty() {
            return Ok(());
        }
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO automatic_library_snapshots (automatic_virtual_id, user_id)
             SELECT value, ? FROM json_each(?)",
        )
        .bind(user)
        .bind(serde_json::json!(ids).to_string())
        .execute(&self.pool)
        .await?;
        if inserted.rows_affected() != 0 {
            crate::persistence::epochs::LIBRARIES.bump();
        }
        Ok(())
    }

    pub(crate) async fn track_discovered_libraries(
        &self,
        libraries: &[DiscoveredLibrary],
    ) -> Result<(), sqlx::Error> {
        if libraries.is_empty() {
            return Ok(());
        }

        let mut tx = self.pool.begin().await?;
        let changed = upsert_discovered_libraries(&mut tx, libraries).await?;
        tx.commit().await?;
        if changed {
            crate::persistence::epochs::LIBRARIES.bump();
        }
        Ok(())
    }

    /// Use the shared persistent clock so in-flight inventories remain ordered
    /// across service clones and independently for each viewer/backend pair.
    pub(crate) async fn begin_viewer_inventory(
        &self,
    ) -> Result<crate::media::storage::ReconciliationGeneration, sqlx::Error> {
        self.media_storage.begin_media_reconciliation().await
    }

    /// Every fresh read can supply routes. Only an unfiltered inventory
    /// with complete metadata proves that omitted folders disappeared.
    pub(crate) async fn record_viewer_libraries(
        &self,
        user: &str,
        server: ServerId,
        generation: crate::media::storage::ReconciliationGeneration,
        inventory: Inventory,
        observed: &[DiscoveredLibrary],
    ) -> Result<InventoryUpdate, sqlx::Error> {
        let libraries: Vec<_> = observed
            .iter()
            .filter(|l| {
                l.server_id == server
                    && !l.name.trim().is_empty()
                    && !l.original_library_id.trim().is_empty()
            })
            .cloned()
            .collect();
        let complete = inventory != Inventory::Filtered && libraries.len() == observed.len();
        let data = libraries
            .iter()
            .map(|l| {
                let kind = l.collection_type.trim().to_ascii_lowercase();
                // Untyped libraries never start merging automatically, but a
                // published route survives a response without the type.
                let merge_key = (!kind.is_empty()).then(|| automatic_library_key(&kind, &l.name));
                (
                    normalize_library_id(&l.original_library_id),
                    kind,
                    merge_key,
                )
            })
            .collect::<Vec<_>>();
        let data = serde_json::json!(data).to_string();
        let mut tx = self.pool.begin().await?;
        let clock = generation.as_i64();
        // Generation zero keeps configured fallback routes available until
        // the first complete inventory. Later partial reads advance the clock
        // too, so delayed responses cannot undo newer sightings.
        let initial = sqlx::query(
            "INSERT INTO library_viewer_inventories(user_id, server_id, generation) VALUES (?, ?, ?)
             ON CONFLICT(user_id, server_id) DO UPDATE SET generation = excluded.generation
             WHERE library_viewer_inventories.generation = 0",
        )
        .bind(user).bind(server.as_i64()).bind(if complete { clock } else { 0 })
        .execute(&mut *tx).await?.rows_affected() > 0;
        if !initial {
            let advanced = sqlx::query(
                "UPDATE library_viewer_inventories SET generation = ?
                 WHERE user_id = ? AND server_id = ? AND generation < ?",
            )
            .bind(clock)
            .bind(user)
            .bind(server.as_i64())
            .bind(clock)
            .execute(&mut *tx)
            .await?;
            if advanced.rows_affected() == 0 {
                return Ok(InventoryUpdate::Stale);
            }
        }
        if complete && inventory == Inventory::Home {
            // Home can omit hidden libraries. On the first read, assignments and
            // limits are the fallback until we have a full viewer inventory.
            let missing: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT original_library_id FROM library_viewer_members
                    WHERE user_id = ?1 AND server_id = ?2
                    UNION ALL
                    SELECT original_library_id FROM library_group_members
                    WHERE ?3 AND server_id = ?2
                    UNION ALL
                    SELECT allowed.value FROM user_library_limits l, json_each(l.library_ids) allowed
                    WHERE ?3 AND l.user_id = ?1 AND l.server_id = ?2
                    EXCEPT SELECT json_extract(value, '$[0]') FROM json_each(?4)
                 )",
            )
            .bind(user)
            .bind(server.as_i64())
            .bind(initial)
            .bind(&data)
            .fetch_one(&mut *tx)
            .await?;
            if missing {
                // Release SQLite before asking the backend to confirm.
                tx.rollback().await?;
                return Ok(InventoryUpdate::CheckHidden);
            }
        }
        let mut changed = upsert_discovered_libraries(&mut tx, &libraries).await?;
        if complete && inventory == Inventory::Complete {
            let removed = sqlx::query(
                "DELETE FROM library_viewer_members WHERE user_id = ? AND server_id = ?
                 AND original_library_id NOT IN (SELECT json_extract(value, '$[0]') FROM json_each(?))",
            ).bind(user).bind(server.as_i64()).bind(&data).execute(&mut *tx).await?;
            changed |= removed.rows_affected() > 0;
        }
        let upsert = sqlx::query(
            "INSERT INTO library_viewer_members(user_id, server_id, original_library_id, collection_type, merge_key)
             SELECT ?, ?, json_extract(value, '$[0]'), json_extract(value, '$[1]'), json_extract(value, '$[2]')
             FROM json_each(?) WHERE true
             ON CONFLICT(user_id, server_id, original_library_id) DO UPDATE SET
                 collection_type = excluded.collection_type,
                 merge_key = coalesce(excluded.merge_key, merge_key)
             WHERE collection_type IS NOT excluded.collection_type
                OR merge_key IS NOT coalesce(excluded.merge_key, merge_key)",
        ).bind(user).bind(server.as_i64()).bind(&data).execute(&mut *tx).await?;
        tx.commit().await?;
        if changed || upsert.rows_affected() > 0 || (initial && complete) {
            crate::persistence::epochs::LIBRARIES.bump();
        }
        Ok(InventoryUpdate::Applied)
    }

    pub(crate) async fn replace_discovered_libraries(
        &self,
        server_id: ServerId,
        libraries: &[DiscoveredLibrary],
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let libraries = libraries
            .iter()
            .filter(|library| library.server_id == server_id)
            .cloned()
            .collect::<Vec<_>>();
        let ids = libraries
            .iter()
            .map(|library| normalize_library_id(&library.original_library_id))
            .collect::<Vec<_>>();
        let removed = sqlx::query(
            "DELETE FROM discovered_libraries WHERE server_id = ? \
             AND original_library_id NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(server_id.as_i64())
        .bind(serde_json::json!(ids).to_string())
        .execute(&mut *tx)
        .await?;
        let changed = upsert_discovered_libraries(&mut tx, &libraries).await?;
        tx.commit().await?;
        if changed || removed.rows_affected() > 0 {
            crate::persistence::epochs::LIBRARIES.bump();
        }
        Ok(())
    }

    pub(crate) async fn list_discovered_libraries(
        &self,
    ) -> Result<Vec<DiscoveredLibrary>, sqlx::Error> {
        let rows: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT server_id, original_library_id, name, collection_type \
             FROM discovered_libraries ORDER BY server_id, name, original_library_id",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(
                |(server_id, original_library_id, name, collection_type)| DiscoveredLibrary {
                    server_id: ServerId::new(server_id),
                    original_library_id,
                    name,
                    collection_type,
                },
            )
            .collect())
    }

    /// A media mapping alone may also denote a playlist, album or episode.
    pub(crate) async fn is_viewer_library(
        &self,
        user: &str,
        server: ServerId,
        original: &str,
    ) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM library_viewer_members WHERE user_id = ? AND server_id = ? AND original_library_id = ?)")
            .bind(user).bind(server.as_i64()).bind(normalize_library_id(original))
            .fetch_one(&self.pool).await
    }

    pub(crate) async fn get_discovered_library(
        &self,
        server_id: ServerId,
        original_library_id: &str,
    ) -> Result<Option<DiscoveredLibrary>, sqlx::Error> {
        let row: Option<(String, String, String)> = sqlx::query_as(
            "SELECT original_library_id, name, collection_type \
             FROM discovered_libraries \
             WHERE server_id = ? AND original_library_id = ?",
        )
        .bind(server_id.as_i64())
        .bind(normalize_library_id(original_library_id))
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(
            |(original_library_id, name, collection_type)| DiscoveredLibrary {
                server_id,
                original_library_id,
                name,
                collection_type,
            },
        ))
    }
}
