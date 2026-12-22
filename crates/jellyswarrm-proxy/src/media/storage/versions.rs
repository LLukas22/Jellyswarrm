//! Resolve version groups, parent groups, and observed media-source routes.
use sqlx::FromRow;

use super::{models::select_members, *};

impl MediaStorageService {
    /// Resolve episode continuity from persisted catalog identity, not the
    /// short-lived display-metadata cache. Ambiguous or foreign-viewer parent
    /// identities cannot establish a preference.
    pub(crate) async fn get_episode_series_id(
        &self,
        virtual_media_id: &VirtualItemId,
        viewer: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        self.episode_series
            .get_or_load(
                (
                    virtual_media_id.normalized().into_string(),
                    viewer.to_owned(),
                ),
                self.load_episode_series_id(virtual_media_id, viewer),
            )
            .await
    }

    async fn load_episode_series_id(
        &self,
        virtual_media_id: &VirtualItemId,
        viewer: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let rows = sqlx::query(
            r#"
            WITH candidates AS (
                SELECT scope_id, media_mapping_id FROM movie_version_members
                WHERE media_mapping_id = (SELECT id FROM media_mappings WHERE virtual_media_id = ?)
                UNION
                SELECT scope_id, media_mapping_id FROM movie_version_members
                WHERE group_id = (SELECT group_id FROM movie_version_group_ids WHERE virtual_media_id = ?)
            )
            SELECT DISTINCT alias.provider_id, scope.scope_key
            FROM candidates c
            JOIN movie_version_aliases alias USING (scope_id, media_mapping_id)
            JOIN movie_catalog_scopes scope ON scope.id = c.scope_id
            WHERE alias.provider = 'series-group:episode'
            "#,
        )
        .bind(virtual_media_id.normalized().into_string())
        .bind(virtual_media_id.normalized().into_string())
        .fetch_all(&self.pool)
        .await?;
        let mut series = BTreeSet::new();
        for row in rows {
            if !MediaCatalogScope::belongs_to(&row.try_get::<String, _>("scope_key")?, viewer) {
                continue;
            }
            let alias = MediaAlias::parse_storage(
                "series-group:episode",
                &row.try_get::<String, _>("provider_id")?,
            );
            if let Some(parent) = alias.as_ref().and_then(MediaAlias::episode_series_id) {
                series.insert(Self::normalize_uuid(parent));
            }
        }
        Ok((series.len() == 1).then(|| series.into_iter().next().unwrap()))
    }

    pub(crate) async fn get_media_version_group(
        &self,
        virtual_media_id: &VirtualItemId,
    ) -> Result<Option<MediaVersionGroup>, sqlx::Error> {
        self.version_groups
            .get_or_load(
                virtual_media_id.normalized().into_string(),
                self.load_media_version_group(virtual_media_id),
            )
            .await
    }

    async fn load_media_version_group(
        &self,
        virtual_media_id: &VirtualItemId,
    ) -> Result<Option<MediaVersionGroup>, sqlx::Error> {
        sqlx::query_as(
            "SELECT group_id AS id, virtual_media_id FROM movie_version_group_ids
             WHERE virtual_media_id = ?",
        )
        .bind(virtual_media_id.normalized().into_string())
        .fetch_optional(&self.pool)
        .await
    }

    /// Detail-only reverse lookup. Never infer a group from memberships that
    /// have not been exposed as source routes. Multiple viewer scopes must agree
    /// on the owner and exact active membership; use only the oldest group.
    pub(crate) async fn get_media_version_detail_route(
        &self,
        virtual_media_id: &VirtualItemId,
        viewer: &str,
    ) -> Result<Option<(MediaVersionGroup, MediaMapping)>, sqlx::Error> {
        self.detail_routes
            .get_or_load(
                (
                    virtual_media_id.normalized().into_string(),
                    viewer.to_owned(),
                ),
                self.load_media_version_detail_route(virtual_media_id, viewer),
            )
            .await
    }

    async fn load_media_version_detail_route(
        &self,
        virtual_media_id: &VirtualItemId,
        viewer: &str,
    ) -> Result<Option<(MediaVersionGroup, MediaMapping)>, sqlx::Error> {
        let rows = sqlx::query(
            r#"
            WITH routes AS (
                SELECT * FROM movie_version_sources
                WHERE source_mapping_id = (SELECT id FROM media_mappings WHERE virtual_media_id = ?)
                UNION ALL
                SELECT * FROM movie_version_sources
                WHERE member_mapping_id = (SELECT id FROM media_mappings WHERE virtual_media_id = ?)
            )
            SELECT DISTINCT group_row.id, group_id.virtual_media_id,
                scope.scope_key, route.member_mapping_id
            FROM routes route
            JOIN movie_version_groups group_row ON group_row.id = route.group_id
                AND group_row.scope_id = route.scope_id
            JOIN movie_version_group_ids group_id ON group_id.group_id = group_row.id
                AND group_id.canonical = 1
            JOIN movie_catalog_scopes scope ON scope.id = route.scope_id
            JOIN media_mappings source ON source.id = route.source_mapping_id
            JOIN media_mappings member ON member.id = route.member_mapping_id
            WHERE group_row.published = 1 AND group_row.ambiguous = 0
                AND source.server_id = member.server_id
            ORDER BY group_row.id
            "#,
        )
        .bind(virtual_media_id.normalized().into_string())
        .bind(virtual_media_id.normalized().into_string())
        .fetch_all(&self.pool)
        .await?;
        let mut result: Option<(MediaVersionGroup, MediaMapping)> = None;
        let mut active_member_ids = HashSet::new();
        for row in rows {
            let key: String = row.try_get("scope_key")?;
            if !MediaCatalogScope::belongs_to(&key, viewer) {
                continue;
            }
            let group = MediaVersionGroup::from_row(&row)?;
            let member_id: i64 = row.try_get("member_mapping_id")?;
            let members = self.get_media_version_members(group.id).await?;
            let Some(member) = members.iter().find(|member| member.mapping.id == member_id) else {
                continue;
            };
            let member_ids = members.iter().map(|member| member.mapping.id).collect();
            if let Some((_, owner)) = &result {
                if owner.id != member_id || active_member_ids != member_ids {
                    return Ok(None);
                }
            } else {
                active_member_ids = member_ids;
                result = Some((group, member.mapping.clone()));
            }
        }
        Ok(result)
    }

    pub(crate) async fn get_media_parent_group_id(
        &self,
        virtual_media_id: &VirtualItemId,
        viewer: &str,
        preferred_scope: Option<&str>,
    ) -> Result<Option<VirtualItemId>, sqlx::Error> {
        let id = virtual_media_id.normalized();
        Ok(self
            .media_parent_groups(HashSet::from([id.clone()]), viewer, preferred_scope)
            .await?
            .remove(&id))
    }

    /// Resolve a catalog's distinct series and season IDs in bounded batches.
    /// Read active membership with each candidate so checking a filtered scope
    /// does not require loading its full server and mapping records.
    pub(crate) async fn media_parent_groups(
        &self,
        requested: HashSet<VirtualItemId>,
        viewer: &str,
        preferred_scope: Option<&str>,
    ) -> Result<HashMap<VirtualItemId, VirtualItemId>, sqlx::Error> {
        struct Candidate {
            group_id: i64,
            id: VirtualItemId,
            preferred: bool,
            requested_mapping: i64,
            members: HashSet<i64>,
        }

        let mut result = HashMap::new();
        let requested: Vec<_> = requested.into_iter().collect();
        const BATCH_ROWS: usize = 500;
        for chunk in requested.chunks(BATCH_ROWS) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                r#"SELECT mapping.virtual_media_id AS requested, mapping.id AS requested_mapping,
                          g.id, ids.virtual_media_id, scope.scope_key, vm.media_mapping_id
                   FROM media_mappings mapping
                   JOIN movie_version_members member ON member.media_mapping_id = mapping.id
                   JOIN movie_version_groups g ON g.id = member.group_id
                   JOIN movie_version_group_ids ids ON ids.group_id = g.id AND ids.canonical = 1
                   JOIN movie_catalog_scopes scope ON scope.id = g.scope_id
                   JOIN movie_version_members vm ON vm.group_id = g.id
                   WHERE g.published = 1 AND g.ambiguous = 0 AND mapping.virtual_media_id IN ("#,
            );
            let mut ids = query.separated(", ");
            for id in chunk {
                ids.push_bind(id.as_str());
            }
            // Same active membership as load_media_version_members.
            query.push(
                r#")
                AND EXISTS (SELECT 1 FROM movie_catalog_sightings sighting
                            WHERE sighting.scope_id = vm.scope_id
                              AND sighting.media_mapping_id = vm.media_mapping_id)
                AND EXISTS (SELECT 1 FROM movie_version_aliases alias
                            WHERE alias.scope_id = vm.scope_id
                              AND alias.media_mapping_id = vm.media_mapping_id)
                ORDER BY g.id"#,
            );
            let mut groups = HashMap::<VirtualItemId, Vec<Candidate>>::new();
            for row in query
                .build()
                .persistent(chunk.len() == BATCH_ROWS)
                .fetch_all(&self.pool)
                .await?
            {
                let key: &str = row.try_get("scope_key")?;
                if !MediaCatalogScope::belongs_to(key, viewer) {
                    continue;
                }
                let candidates = groups
                    .entry(VirtualItemId::from(row.try_get::<String, _>("requested")?))
                    .or_default();
                let group_id: i64 = row.try_get("id")?;
                if candidates
                    .last()
                    .is_none_or(|group| group.group_id != group_id)
                {
                    candidates.push(Candidate {
                        group_id,
                        id: VirtualItemId::from(row.try_get::<String, _>("virtual_media_id")?),
                        preferred: Some(key) == preferred_scope,
                        requested_mapping: row.try_get("requested_mapping")?,
                        members: HashSet::new(),
                    });
                }
                candidates
                    .last_mut()
                    .unwrap()
                    .members
                    .insert(row.try_get("media_mapping_id")?);
            }
            for (id, mut candidates) in groups {
                candidates.retain(|group| group.members.contains(&group.requested_mapping));
                // Prefer this catalog. Otherwise only a superset of every
                // observation is unambiguous. Preserve group ID order for ties.
                let selected = candidates.iter().find(|group| group.preferred).or_else(|| {
                    candidates.iter().find(|group| {
                        candidates
                            .iter()
                            .all(|other| other.members.is_subset(&group.members))
                    })
                });
                if let Some(group) = selected {
                    result.insert(id, group.id.clone());
                }
            }
        }
        Ok(result)
    }

    pub(crate) async fn get_media_version_members(
        &self,
        group_id: i64,
    ) -> Result<Copies, sqlx::Error> {
        self.version_members
            .get_or_load(group_id, self.load_media_version_members(group_id))
            .await
    }

    async fn load_media_version_members(&self, group_id: i64) -> Result<Copies, sqlx::Error> {
        let members = sqlx::query_as::<_, MappedMember>(select_members!(
            "FROM movie_version_members vm
            JOIN media_mappings m ON m.id = vm.media_mapping_id
            JOIN servers s ON s.id = m.server_id
            JOIN movie_version_groups version_group ON version_group.id = vm.group_id
            WHERE vm.group_id = ? AND version_group.ambiguous = 0
              AND EXISTS (
                  SELECT 1 FROM movie_catalog_sightings sighting
                  WHERE sighting.scope_id = vm.scope_id
                    AND sighting.media_mapping_id = vm.media_mapping_id
              )
              AND EXISTS (
                  SELECT 1 FROM movie_version_aliases alias
                  WHERE alias.scope_id = vm.scope_id
                    AND alias.media_mapping_id = vm.media_mapping_id
              )"
        ));
        let members = members.bind(group_id).fetch_all(&self.pool).await?;
        Ok(members.into())
    }

    /// Remember which copy has which version. Copies that are not in
    /// `refreshed_member_mapping_ids`, which may be inaccessible or offline,
    /// are left untouched.
    pub(crate) async fn store_media_version_sources(
        &self,
        coverage: VersionCoverage,
        group_id: i64,
        generation: ReconciliationGeneration,
        refreshed_member_mapping_ids: &[i64],
        observations: &[MediaVersionSourceObservation],
    ) -> Result<bool, sqlx::Error> {
        let refreshed_members = refreshed_member_mapping_ids
            .iter()
            .copied()
            .collect::<HashSet<_>>();
        if refreshed_members.len() != refreshed_member_mapping_ids.len()
            || observations
                .iter()
                .any(|o| !refreshed_members.contains(&o.member_mapping_id))
        {
            return Ok(false);
        }
        if refreshed_members.is_empty() {
            return Ok(true);
        }
        let ids = serde_json::json!(refreshed_member_mapping_ids).to_string();
        let mut transaction = self.pool.begin().await?;
        // Claim the whole refresh with the first write. A prior SELECT would
        // leave a deferred transaction vulnerable to a stale WAL snapshot.
        let scopes = sqlx::query_scalar::<_, i64>(
            "UPDATE movie_version_members AS member SET sources_generation = ?
             WHERE group_id = ? AND media_mapping_id IN (SELECT value FROM json_each(?))
               AND sources_generation < ?
               AND EXISTS (SELECT 1 FROM movie_version_groups g
                           WHERE g.id = member.group_id AND g.ambiguous = 0)
               AND EXISTS (SELECT 1 FROM movie_catalog_sightings s
                           WHERE s.scope_id = member.scope_id AND s.media_mapping_id = member.media_mapping_id)
             RETURNING scope_id",
        ).bind(generation.0).bind(group_id).bind(&ids).bind(generation.0)
            .fetch_all(&mut *transaction).await?;
        if scopes.len() != refreshed_members.len() || scopes.iter().any(|scope| *scope != scopes[0])
        {
            transaction.rollback().await?;
            return Ok(false);
        }
        let scope_id = scopes[0];
        if coverage == VersionCoverage::Complete {
            sqlx::query(
                "DELETE FROM movie_version_sources WHERE scope_id = ? AND group_id = ?
                 AND member_mapping_id IN (SELECT value FROM json_each(?))",
            )
            .bind(scope_id)
            .bind(group_id)
            .bind(&ids)
            .execute(&mut *transaction)
            .await?;
        }
        for observation in observations {
            Self::upsert_movie_version_source_route(
                &mut transaction,
                scope_id,
                group_id,
                observation.member_mapping_id,
                &observation.source_virtual_id,
            )
            .await?;
        }

        transaction.commit().await?;
        Self::versions_changed();
        Ok(true)
    }

    async fn upsert_movie_version_source_route(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        group_id: i64,
        member_mapping_id: i64,
        source_virtual_id: &VirtualItemId,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            INSERT INTO movie_version_sources (
                scope_id, group_id, member_mapping_id, source_mapping_id, observed_at
            )
            SELECT member.scope_id, member.group_id, member.media_mapping_id, source_mapping.id, ?
            FROM movie_version_members member
            JOIN media_mappings member_mapping ON member_mapping.id = member.media_mapping_id
            JOIN media_mappings source_mapping ON source_mapping.server_id = member_mapping.server_id
            WHERE source_mapping.virtual_media_id = ?
              AND member.scope_id = ? AND member.group_id = ? AND member.media_mapping_id = ?
              AND EXISTS (
                  SELECT 1 FROM movie_catalog_sightings sighting
                  WHERE sighting.scope_id = member.scope_id
                    AND sighting.media_mapping_id = member.media_mapping_id
              )
            ON CONFLICT (scope_id, group_id, source_mapping_id) DO UPDATE SET
                member_mapping_id = excluded.member_mapping_id,
                observed_at = excluded.observed_at
            "#,
        )
        .bind(chrono::Utc::now())
        .bind(source_virtual_id.normalized().into_string())
        .bind(scope_id)
        .bind(group_id)
        .bind(member_mapping_id)
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    /// The copy of a merged item that has this version of it.
    pub(crate) async fn get_media_version_source_route(
        &self,
        group_id: i64,
        source_virtual_id: &VirtualItemId,
    ) -> Result<Option<MediaMapping>, sqlx::Error> {
        self.source_routes
            .get_or_load(
                (group_id, source_virtual_id.normalized().into_string()),
                self.load_media_version_source_route(group_id, source_virtual_id),
            )
            .await
    }

    async fn load_media_version_source_route(
        &self,
        group_id: i64,
        source_virtual_id: &VirtualItemId,
    ) -> Result<Option<MediaMapping>, sqlx::Error> {
        sqlx::query_as(
            r#"
            SELECT member.id AS media_id, member.virtual_media_id, member.original_media_id,
                member.server_id
            FROM movie_version_sources source_route
            JOIN movie_version_members version_member ON
                version_member.scope_id = source_route.scope_id
                AND version_member.group_id = source_route.group_id
                AND version_member.media_mapping_id = source_route.member_mapping_id
            JOIN movie_version_groups version_group ON
                version_group.id = version_member.group_id
                AND version_group.scope_id = version_member.scope_id
            JOIN media_mappings source ON source.id = source_route.source_mapping_id
            JOIN media_mappings member ON member.id = source_route.member_mapping_id
            WHERE source_route.group_id = ? AND source.virtual_media_id = ?
              AND version_group.ambiguous = 0
              AND EXISTS (
                  SELECT 1 FROM movie_catalog_sightings sighting
                  WHERE sighting.scope_id = version_member.scope_id
                    AND sighting.media_mapping_id = version_member.media_mapping_id
              )
            "#,
        )
        .bind(group_id)
        .bind(source_virtual_id.normalized().into_string())
        .fetch_optional(&self.pool)
        .await
    }
}
