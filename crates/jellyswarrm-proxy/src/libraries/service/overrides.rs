//! Administrator-chosen library types that replace what a backend reports.
use std::collections::HashMap;

use super::{normalize_library_id, VirtualLibraryService};
use crate::domain::ids::ServerId;

/// Library types an administrator may choose. `mixed` is a mixed-content
/// library, which combines with movie and series libraries.
pub(crate) const LIBRARY_TYPE_OVERRIDES: &[(&str, &str)] = &[
    ("tvshows", "TV Shows"),
    ("movies", "Movies"),
    ("mixed", "Mixed Content"),
    ("music", "Music"),
    ("musicvideos", "Music Videos"),
    ("homevideos", "Home Videos & Photos"),
    ("books", "Books"),
];

#[derive(Debug, thiserror::Error)]
pub(crate) enum LibraryTypeOverrideError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("unsupported library type")]
    UnsupportedType,
    #[error("library is assigned to virtual library {0}")]
    Assigned(String),
}

impl VirtualLibraryService {
    /// Overrides for one backend, keyed by normalized library ID.
    pub(crate) async fn library_type_overrides(
        &self,
        server_id: ServerId,
    ) -> Result<HashMap<String, String>, sqlx::Error> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT original_library_id, collection_type FROM library_type_overrides WHERE server_id = ?",
        )
        .bind(server_id.as_i64())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    pub(crate) async fn all_library_type_overrides(
        &self,
    ) -> Result<HashMap<(ServerId, String), String>, sqlx::Error> {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT server_id, original_library_id, collection_type FROM library_type_overrides",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(server_id, library_id, kind)| ((ServerId::new(server_id), library_id), kind))
            .collect())
    }

    /// Set (`Some`) or clear (`None`) a library's type. A library assigned to
    /// a virtual library keeps its type until it is removed from it, unless the
    /// new type is compatible with the virtual library's.
    pub(crate) async fn set_library_type_override(
        &self,
        server_id: ServerId,
        library_id: &str,
        collection_type: Option<&str>,
    ) -> Result<(), LibraryTypeOverrideError> {
        let library_id = normalize_library_id(library_id);
        let collection_type = collection_type
            .map(|kind| kind.trim().to_ascii_lowercase())
            .filter(|kind| !kind.is_empty());
        if collection_type.as_deref().is_some_and(|kind| {
            !LIBRARY_TYPE_OVERRIDES
                .iter()
                .any(|(known, _)| *known == kind)
        }) {
            return Err(LibraryTypeOverrideError::UnsupportedType);
        }
        let mut tx = self.pool.begin().await?;
        let assigned: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT g.name, g.collection_type FROM library_group_members m \
             JOIN library_groups g ON g.virtual_id = m.group_virtual_id \
             WHERE m.server_id = ? AND m.original_library_id = ?",
        )
        .bind(server_id.as_i64())
        .bind(&library_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((group_name, group_type)) = assigned {
            let compatible = collection_type.as_deref().is_some_and(|kind| {
                crate::libraries::models::collection_types_compatible(group_type.as_deref(), kind)
            });
            if !compatible {
                return Err(LibraryTypeOverrideError::Assigned(group_name));
            }
        }
        let previous: Option<(String,)> = sqlx::query_as(
            "SELECT collection_type FROM library_type_overrides WHERE server_id = ? AND original_library_id = ?",
        )
        .bind(server_id.as_i64())
        .bind(&library_id)
        .fetch_optional(&mut *tx)
        .await?;
        match &collection_type {
            Some(kind) => {
                sqlx::query(
                    "INSERT INTO library_type_overrides (server_id, original_library_id, collection_type) \
                     VALUES (?, ?, ?) ON CONFLICT(server_id, original_library_id) \
                     DO UPDATE SET collection_type = excluded.collection_type",
                )
                .bind(server_id.as_i64())
                .bind(&library_id)
                .bind(kind)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query(
                    "DELETE FROM library_type_overrides WHERE server_id = ? AND original_library_id = ?",
                )
                .bind(server_id.as_i64())
                .bind(&library_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        // Library inventories record the type clients were shown, which was
        // the override. Forget it so the next discovery stores the backend's
        // own type again instead of keeping the override as "known".
        if let Some((previous,)) = previous {
            sqlx::query(
                "UPDATE discovered_libraries SET collection_type = '' \
                 WHERE server_id = ? AND original_library_id = ? AND collection_type = ?",
            )
            .bind(server_id.as_i64())
            .bind(&library_id)
            .bind(previous)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
