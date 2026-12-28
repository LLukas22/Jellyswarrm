//! Manage per-user, per-server library allowlists and runtime access checks.
use std::collections::{HashMap, HashSet};

use super::*;
use crate::domain::user_id::UserId;

impl VirtualLibraryService {
    pub(crate) async fn get_user_server_library_policy(
        &self,
        user_id: &str,
        server_id: ServerId,
    ) -> Result<UserServerLibraryPolicy, sqlx::Error> {
        let user_id = UserId::new(user_id);
        let allow_all: Option<bool> = sqlx::query_scalar(
            "SELECT allow_all_libraries FROM user_server_library_policies \
             WHERE user_id = ? AND server_id = ?",
        )
        .bind(&user_id)
        .bind(server_id.as_i64())
        .fetch_optional(&self.pool)
        .await?;

        let Some(allow_all_libraries) = allow_all else {
            return Ok(UserServerLibraryPolicy::default());
        };

        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT original_library_id FROM user_server_allowed_libraries \
             WHERE user_id = ? AND server_id = ?",
        )
        .bind(&user_id)
        .bind(server_id.as_i64())
        .fetch_all(&self.pool)
        .await?;

        let allowed_library_ids = rows
            .into_iter()
            .map(|(id,)| normalize_library_id(&id))
            .collect();

        Ok(UserServerLibraryPolicy {
            allow_all_libraries,
            allowed_library_ids,
        })
    }

    pub(crate) async fn list_user_library_policies(
        &self,
        user_id: &str,
    ) -> Result<HashMap<ServerId, UserServerLibraryPolicy>, sqlx::Error> {
        let user_id = UserId::new(user_id);
        let policy_rows: Vec<(i64, bool)> = sqlx::query_as(
            "SELECT server_id, allow_all_libraries FROM user_server_library_policies WHERE user_id = ?",
        )
        .bind(&user_id)
        .fetch_all(&self.pool)
        .await?;

        let mut policies: HashMap<ServerId, UserServerLibraryPolicy> = policy_rows
            .into_iter()
            .map(|(server_id, allow_all_libraries)| {
                (
                    ServerId::new(server_id),
                    UserServerLibraryPolicy {
                        allow_all_libraries,
                        allowed_library_ids: HashSet::new(),
                    },
                )
            })
            .collect();

        let allowed_rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT server_id, original_library_id FROM user_server_allowed_libraries WHERE user_id = ?",
        )
        .bind(&user_id)
        .fetch_all(&self.pool)
        .await?;

        for (server_id, original_library_id) in allowed_rows {
            let entry = policies.entry(ServerId::new(server_id)).or_default();
            entry
                .allowed_library_ids
                .insert(normalize_library_id(&original_library_id));
        }

        Ok(policies)
    }

    /// The mapped servers on which users do not see every library.
    pub(crate) async fn list_restricted_servers(
        &self,
    ) -> Result<HashMap<UserId, HashSet<ServerId>>, sqlx::Error> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT user_id, server_id FROM user_server_library_policies \
             JOIN server_mappings USING (user_id, server_id) \
             WHERE allow_all_libraries = FALSE",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut restricted: HashMap<UserId, HashSet<ServerId>> = HashMap::new();
        for (user_id, server_id) in rows {
            restricted
                .entry(UserId::new(user_id))
                .or_default()
                .insert(ServerId::new(server_id));
        }
        Ok(restricted)
    }

    /// Replaces the policies of the given servers together; other servers keep theirs.
    pub(crate) async fn set_user_library_policies(
        &self,
        user_id: &str,
        policies: &HashMap<ServerId, UserServerLibraryPolicy>,
    ) -> Result<(), sqlx::Error> {
        let user_id = UserId::new(user_id);
        let mut tx = self.pool.begin().await?;

        for (server_id, policy) in policies {
            // Also removes the libraries allowed so far.
            sqlx::query(
                "DELETE FROM user_server_library_policies WHERE user_id = ? AND server_id = ?",
            )
            .bind(&user_id)
            .bind(server_id.as_i64())
            .execute(&mut *tx)
            .await?;
            if policy.allow_all_libraries {
                continue;
            }

            sqlx::query(
                "INSERT INTO user_server_library_policies (user_id, server_id, allow_all_libraries) \
                 VALUES (?, ?, FALSE)",
            )
            .bind(&user_id)
            .bind(server_id.as_i64())
            .execute(&mut *tx)
            .await?;
            for library_id in &policy.allowed_library_ids {
                sqlx::query(
                    "INSERT OR IGNORE INTO user_server_allowed_libraries (user_id, server_id, original_library_id) \
                     VALUES (?, ?, ?)",
                )
                .bind(&user_id)
                .bind(server_id.as_i64())
                .bind(normalize_library_id(library_id))
                .execute(&mut *tx)
                .await?;
            }
        }

        tx.commit().await?;
        self.assignments_changed();
        Ok(())
    }

    pub(crate) async fn is_library_allowed_for_user(
        &self,
        user_id: &str,
        server_id: ServerId,
        original_library_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let policy = self
            .get_user_server_library_policy(user_id, server_id)
            .await?;
        if policy.allow_all_libraries {
            return Ok(true);
        }
        let normalized = normalize_library_id(original_library_id);
        Ok(policy.allowed_library_ids.contains(&normalized))
    }

    /// Returns `None` when all libraries on `server_id` are allowed, or `Some(ids)`
    /// when an explicit allowlist is active.
    #[cfg(test)]
    pub(crate) async fn allowed_library_ids_for_user_server(
        &self,
        user_id: &str,
        server_id: ServerId,
    ) -> Result<Option<Vec<String>>, sqlx::Error> {
        let policy = self
            .get_user_server_library_policy(user_id, server_id)
            .await?;
        if policy.allow_all_libraries {
            return Ok(None);
        }
        let mut ids: Vec<String> = policy.allowed_library_ids.into_iter().collect();
        ids.sort();
        Ok(Some(ids))
    }

    pub(crate) async fn is_known_library(
        &self,
        server_id: ServerId,
        original_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let normalized = normalize_library_id(original_id);
        sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM discovered_libraries WHERE server_id = ? AND original_library_id = ? \
                 UNION ALL \
                 SELECT 1 FROM library_viewer_members WHERE server_id = ? AND original_library_id = ? \
             )",
        )
        .bind(server_id.as_i64())
        .bind(&normalized)
        .bind(server_id.as_i64())
        .bind(&normalized)
        .fetch_one(&self.pool)
        .await
    }
}
