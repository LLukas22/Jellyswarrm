//! Index virtual library definitions and manage configured assignments.
use super::*;

/// One immutable local view for the admin board and every viewer's root.
/// It holds group definitions only. Viewer access is checked separately.
#[derive(Debug, Default)]
pub(crate) struct LibraryIndex {
    pub(crate) groups: Vec<(LibraryGroup, Vec<LibraryGroupMemberRecord>)>,
    by_id: HashMap<String, usize>,
    automatic_by_key: HashMap<String, String>,
    pub(super) automatic: HashMap<String, AutomaticVirtualLibrary>,
    by_member: HashMap<(ServerId, String), usize>,
    placements: Vec<TitlePlacement>,
}

impl LibraryIndex {
    pub(crate) fn group(&self, id: &str) -> Option<&LibraryGroup> {
        Some(&self.groups[*self.by_id.get(id)?].0)
    }

    pub(crate) fn automatic_group(&self, key: &str) -> Option<&AutomaticVirtualLibrary> {
        self.automatic.get(self.automatic_by_key.get(key)?)
    }

    pub(crate) fn position(&self, server: ServerId, id: &str) -> Option<usize> {
        self.by_member
            .get(&(server, normalize_library_id(id)))
            .copied()
    }

    pub(crate) fn assignment(&self, server: ServerId, id: &str) -> Option<&LibraryGroup> {
        Some(&self.groups[self.position(server, id)?].0)
    }

    /// The library an administrator placed a server's copy of a title in.
    pub(crate) fn placement(&self, server: ServerId, item: &str) -> Option<&LibraryGroup> {
        let placement = self
            .placements
            .iter()
            .find(|title| title.server_id == server && title.original_item_id == item)?;
        self.group(&placement.group_virtual_id)
    }

    pub(super) fn placed_in<'a>(
        &'a self,
        group: &'a str,
    ) -> impl Iterator<Item = &'a TitlePlacement> {
        let titles = self.placements.iter();
        titles.filter(move |title| title.group_virtual_id == group)
    }

    pub(super) fn placed_from(
        &self,
        server: ServerId,
        library: &str,
    ) -> impl Iterator<Item = &TitlePlacement> {
        let library = normalize_library_id(library);
        self.placements
            .iter()
            .filter(move |title| title.server_id == server && title.original_library_id == library)
    }
}

impl VirtualLibraryService {
    pub(crate) async fn index(&self) -> Result<Arc<LibraryIndex>, sqlx::Error> {
        self.index.get_or_load((), self.load_index()).await
    }

    async fn load_index(&self) -> Result<Arc<LibraryIndex>, sqlx::Error> {
        // Keep empty groups and read names, types and membership at the same revision.
        #[derive(sqlx::FromRow)]
        struct Row {
            #[sqlx(flatten)]
            group: LibraryGroup,
            server_id: Option<i64>,
            original_library_id: Option<String>,
            library_name: Option<String>,
        }
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query_as::<_, Row>(
                "SELECT g.virtual_id, g.name,
                        (SELECT CASE COUNT(DISTINCT COALESCE(o.collection_type, d.collection_type))
                                WHEN 0 THEN NULL
                                WHEN 1 THEN COALESCE(
                                    NULLIF(MIN(COALESCE(o.collection_type, d.collection_type)), ''),
                                    'mixed')
                                ELSE 'mixed' END
                         FROM library_group_members gm
                         JOIN discovered_libraries d USING (server_id, original_library_id)
                         LEFT JOIN library_type_overrides o
                           ON o.server_id = d.server_id
                          AND o.original_library_id = d.original_library_id
                         WHERE gm.group_virtual_id = g.virtual_id) AS collection_type,
                        m.server_id, m.original_library_id, m.library_name
                 FROM library_groups g LEFT JOIN library_group_members m ON m.group_virtual_id = g.virtual_id
                 ORDER BY g.sort_order, g.name, m.library_name, m.server_id, m.original_library_id",
            )
            .fetch_all(&mut *tx)
            .await?;
        let automatic = sqlx::query_as::<_, AutomaticVirtualLibrary>(
            "SELECT virtual_id, collection_type, name FROM merged_libraries",
        )
        .fetch_all(&mut *tx)
        .await?;
        let placements: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT server_id, original_item_id, original_library_id, group_virtual_id
             FROM title_placements ORDER BY server_id, original_item_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let placements = placements.into_iter().map(
            |(server, original_item_id, original_library_id, group_virtual_id)| TitlePlacement {
                server_id: ServerId::new(server),
                original_item_id,
                original_library_id,
                group_virtual_id,
            },
        );
        let mut index = LibraryIndex {
            placements: placements.collect(),
            ..LibraryIndex::default()
        };
        for library in automatic {
            index
                .automatic_by_key
                .insert(library.collection_type.clone(), library.virtual_id.clone());
            index.automatic.insert(library.virtual_id.clone(), library);
        }
        for row in rows {
            if index
                .groups
                .last()
                .is_none_or(|(g, _)| g.virtual_id != row.group.virtual_id)
            {
                index
                    .by_id
                    .insert(row.group.virtual_id.clone(), index.groups.len());
                index.groups.push((row.group, Vec::new()));
            }
            if let (Some(server), Some(original_library_id), Some(library_name)) =
                (row.server_id, row.original_library_id, row.library_name)
            {
                let server_id = ServerId::new(server);
                let position = index.groups.len() - 1;
                index.by_member.insert(
                    (server_id, normalize_library_id(&original_library_id)),
                    position,
                );
                index.groups[position].1.push(LibraryGroupMemberRecord {
                    server_id,
                    original_library_id,
                    library_name,
                });
            }
        }
        Ok(Arc::new(index))
    }

    pub(crate) async fn create_group(&self, name: &str) -> Result<LibraryGroup, sqlx::Error> {
        let virtual_id = Uuid::new_v4().simple().to_string();
        let group = sqlx::query_as(
            "INSERT INTO library_groups (virtual_id, name, sort_order) \
             SELECT ?, ?, COALESCE(MAX(sort_order), -1) + 1 FROM library_groups RETURNING virtual_id, name, collection_type",
        )
        .bind(&virtual_id)
        .bind(name.trim())
        .fetch_one(&self.pool)
        .await?;
        self.assignments_changed();
        Ok(group)
    }

    pub(crate) async fn rename_group(
        &self,
        virtual_id: &str,
        name: &str,
    ) -> Result<bool, sqlx::Error> {
        let virtual_id = normalize_library_id(virtual_id);
        let result = sqlx::query("UPDATE library_groups SET name = ? WHERE virtual_id = ?")
            .bind(name.trim())
            .bind(virtual_id)
            .execute(&self.pool)
            .await?;
        self.assignments_changed();
        Ok(result.rows_affected() > 0)
    }

    pub(crate) async fn delete_group(&self, virtual_id: &str) -> Result<bool, sqlx::Error> {
        let virtual_id = normalize_library_id(virtual_id);
        let result = sqlx::query("DELETE FROM library_groups WHERE virtual_id = ?")
            .bind(virtual_id)
            .execute(&self.pool)
            .await?;
        self.assignments_changed();
        Ok(result.rows_affected() > 0)
    }

    pub(crate) async fn add_member(
        &self,
        group_virtual_id: &str,
        server_id: ServerId,
        original_library_id: &str,
        library_name: &str,
        collection_type: &str,
    ) -> Result<(), AssignLibraryError> {
        let group_virtual_id = normalize_library_id(group_virtual_id);
        let original_library_id = normalize_library_id(original_library_id);
        let collection_type = collection_type.trim().to_ascii_lowercase();
        let index = self.index().await?;
        let group = index
            .group(&group_virtual_id)
            .ok_or(AssignLibraryError::GroupNotFound)?;
        if !collection_types_compatible(group.collection_type.as_deref(), &collection_type) {
            return Err(AssignLibraryError::CollectionTypeMismatch {
                group_type: group.collection_type.clone().unwrap_or_default(),
                library_type: collection_type,
            });
        }

        sqlx::query(
            "INSERT INTO library_group_members \
              (group_virtual_id, server_id, original_library_id, library_name) \
              VALUES (?, ?, ?, ?) \
              ON CONFLICT(server_id, original_library_id) DO UPDATE SET \
                  group_virtual_id = excluded.group_virtual_id, \
                  library_name = excluded.library_name",
        )
        .bind(&group_virtual_id)
        .bind(server_id.as_i64())
        .bind(&original_library_id)
        .bind(library_name.trim())
        .execute(&self.pool)
        .await?;
        self.assignments_changed();

        debug!(
            "Assigned library {} on server {} to group {}",
            original_library_id, server_id, group_virtual_id
        );
        Ok(())
    }

    pub(crate) async fn remove_member(
        &self,
        group_virtual_id: &str,
        server_id: ServerId,
        original_library_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let group_virtual_id = normalize_library_id(group_virtual_id);
        let original_library_id = normalize_library_id(original_library_id);
        let result = sqlx::query(
            "DELETE FROM library_group_members \
             WHERE group_virtual_id = ? AND server_id = ? AND original_library_id = ?",
        )
        .bind(&group_virtual_id)
        .bind(server_id.as_i64())
        .bind(&original_library_id)
        .execute(&self.pool)
        .await?;
        self.assignments_changed();
        Ok(result.rows_affected() > 0)
    }

    #[cfg(test)]
    pub(crate) async fn get_group(
        &self,
        virtual_id: &str,
    ) -> Result<Option<LibraryGroup>, sqlx::Error> {
        Ok(self
            .index()
            .await?
            .group(&normalize_library_id(virtual_id))
            .cloned())
    }
}
