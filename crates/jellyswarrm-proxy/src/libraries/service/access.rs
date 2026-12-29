//! Limit users to some of the libraries of a server.
use std::collections::{BTreeSet, HashSet};

use super::*;
use crate::{domain::user_id::UserId, libraries::models::LibraryLimits};

/// The libraries a user may see on each server, `None` for all of them.
pub(crate) type LimitsByServer = HashMap<ServerId, Option<BTreeSet<String>>>;

impl VirtualLibraryService {
    /// What `user_id` is limited to, as far as their servers have these libraries
    /// now: asked for one that is gone, Jellyfin lists everything instead.
    pub(crate) async fn library_limits(
        &self,
        user_id: &str,
    ) -> Result<Arc<LibraryLimits>, sqlx::Error> {
        let load = async {
            let rows: Vec<(i64, Option<String>, String)> = sqlx::query_as(
                "SELECT l.server_id,
                        CASE WHEN v.user_id IS NOT NULL
                               OR (coalesce(i.generation, 0) = 0 AND d.server_id IS NOT NULL)
                             THEN allowed.value END,
                        coalesce(v.collection_type, d.collection_type, '')
                 FROM user_library_limits l
                 LEFT JOIN json_each(l.library_ids) allowed
                 LEFT JOIN library_viewer_inventories i ON i.user_id = l.user_id AND i.server_id = l.server_id
                 LEFT JOIN library_viewer_members v ON v.user_id = l.user_id AND v.server_id = l.server_id
                    AND v.original_library_id = allowed.value
                 LEFT JOIN discovered_libraries d ON d.server_id = l.server_id
                    AND d.original_library_id = allowed.value
                 WHERE l.user_id = ?",
            )
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;
            let mut limits = LibraryLimits::new();
            for (server, library, kind) in rows {
                let libraries = limits.entry(ServerId::new(server)).or_default();
                libraries.extend(library.map(|library| (library, kind)));
            }
            Ok(Arc::new(limits))
        };
        self.limits.get_or_load(user_id.to_owned(), load).await
    }

    /// Every limit of `user_id` as it was set, also of libraries that are gone.
    pub(crate) async fn configured_limits(
        &self,
        user_id: &str,
    ) -> Result<LimitsByServer, sqlx::Error> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT server_id, library_ids FROM user_library_limits WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        let limits = rows.into_iter().map(|(server, libraries)| {
            let libraries = serde_json::from_str(&libraries);
            let libraries = libraries.map_err(|error| sqlx::Error::Decode(error.into()))?;
            Ok((ServerId::new(server), Some(libraries)))
        });
        limits.collect()
    }

    /// The mapped servers on which users do not see every library.
    pub(crate) async fn list_restricted_servers(
        &self,
    ) -> Result<HashMap<UserId, HashSet<ServerId>>, sqlx::Error> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT user_id, server_id FROM user_library_limits \
             JOIN server_mappings USING (user_id, server_id)",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut restricted: HashMap<UserId, HashSet<ServerId>> = HashMap::new();
        for (user_id, server_id) in rows {
            let servers = restricted.entry(UserId::new(user_id)).or_default();
            servers.insert(ServerId::new(server_id));
        }
        Ok(restricted)
    }

    /// Replaces the limits on the given servers together; other servers keep theirs.
    pub(crate) async fn set_library_limits(
        &self,
        user_id: &str,
        limits: &LimitsByServer,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for (server_id, libraries) in limits {
            sqlx::query("DELETE FROM user_library_limits WHERE user_id = ? AND server_id = ?")
                .bind(user_id)
                .bind(server_id.as_i64())
                .execute(&mut *tx)
                .await?;
            let Some(libraries) = libraries else { continue };
            let libraries = libraries.iter().map(|id| normalize_library_id(id));
            sqlx::query(
                "INSERT INTO user_library_limits (user_id, server_id, library_ids) VALUES (?, ?, ?)",
            )
            .bind(user_id)
            .bind(server_id.as_i64())
            .bind(serde_json::json!(libraries.collect::<BTreeSet<_>>()).to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        crate::persistence::epochs::LIBRARIES.bump();
        Ok(())
    }

    /// Whether the backend's item `id` is a library that `scope` leaves out.
    pub(crate) async fn hides_library(
        &self,
        scope: &VirtualLibraryAccessScope,
        server_id: ServerId,
        id: &str,
    ) -> Result<bool, sqlx::Error> {
        if scope.allows_library(server_id, id) {
            return Ok(false);
        }
        sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM discovered_libraries WHERE server_id = ?1 AND original_library_id = ?2
                 UNION ALL
                 SELECT 1 FROM library_viewer_members WHERE server_id = ?1 AND original_library_id = ?2
             )",
        )
        .bind(server_id.as_i64())
        .bind(normalize_library_id(id))
        .fetch_one(&self.pool)
        .await
    }
}
