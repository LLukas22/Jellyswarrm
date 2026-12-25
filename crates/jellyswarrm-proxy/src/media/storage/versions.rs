//! Resolve version groups, parent groups, and observed media-source routes.
use super::*;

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
        .bind(virtual_media_id.normalized())
        .bind(virtual_media_id.normalized())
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
        let row = sqlx::query(
            r#"
            SELECT
                group_row.id,
                group_id.virtual_media_id,
                group_row.scope_id,
                group_row.published,
                group_row.ambiguous
            FROM movie_version_group_ids group_id
            JOIN movie_version_groups group_row ON group_row.id = group_id.group_id
            WHERE group_id.virtual_media_id = ?
            "#,
        )
        .bind(virtual_media_id.normalized())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref()
            .map(Self::media_version_group_from_row)
            .transpose()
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
                group_row.scope_id, group_row.published, group_row.ambiguous,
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
        .bind(virtual_media_id.normalized())
        .bind(virtual_media_id.normalized())
        .fetch_all(&self.pool)
        .await?;
        let mut result: Option<(MediaVersionGroup, MediaMapping)> = None;
        let mut active_member_ids = HashSet::new();
        for row in rows {
            let key: String = row.try_get("scope_key")?;
            if !MediaCatalogScope::belongs_to(&key, viewer) {
                continue;
            }
            let group = Self::media_version_group_from_row(&row)?;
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

    #[cfg(test)]
    pub(crate) async fn get_media_parent_group_id(
        &self,
        virtual_media_id: &VirtualItemId,
        viewer: &str,
    ) -> Result<Option<VirtualItemId>, sqlx::Error> {
        self.get_media_parent_group_id_for_scope(virtual_media_id, viewer, None)
            .await
    }

    pub(crate) async fn get_media_parent_group_id_for_scope(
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
                let candidates = groups.entry(row.try_get("requested")?).or_default();
                let group_id: i64 = row.try_get("id")?;
                if candidates
                    .last()
                    .is_none_or(|group| group.group_id != group_id)
                {
                    candidates.push(Candidate {
                        group_id,
                        id: row.try_get("virtual_media_id")?,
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
    ) -> Result<Vec<MappedMember>, sqlx::Error> {
        Ok(self
            .version_members
            .get_or_load(group_id, async {
                self.load_media_version_members(group_id)
                    .await
                    .map(Arc::from)
            })
            .await?
            .to_vec())
    }

    async fn load_media_version_members(
        &self,
        group_id: i64,
    ) -> Result<Vec<MappedMember>, sqlx::Error> {
        let rows = sqlx::query(
            r#"
            SELECT
                m.id AS media_id,
                m.virtual_media_id,
                m.original_media_id,
                m.server_id AS media_server_id,
                m.server_url AS media_server_url,
                m.created_at AS media_created_at,
                s.id AS server_id,
                s.name AS server_name,
                s.url AS server_url_full,
                s.priority,
                s.media_streaming_mode,
                s.created_at AS server_created_at,
                s.updated_at AS server_updated_at
            FROM movie_version_members vm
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
              )
              -- A backend that recreates an item gives it a new ID. Scopes
              -- filled only from bounded pages never prune the old copy, so
              -- drop a copy when another copy on the same server exists and a
              -- complete scan of that server, committed after the copy was
              -- last seen anywhere, no longer contains it.
              AND NOT (
                  EXISTS (
                      SELECT 1 FROM movie_version_members sibling
                      JOIN media_mappings sibling_mapping
                        ON sibling_mapping.id = sibling.media_mapping_id
                      WHERE sibling.group_id = vm.group_id
                        AND sibling.media_mapping_id <> vm.media_mapping_id
                        AND sibling_mapping.server_id = m.server_id
                  )
                  AND EXISTS (
                      SELECT 1 FROM movie_catalog_type_generations coverage
                      JOIN movie_catalog_sources source ON source.id = coverage.source_id
                      WHERE coverage.media_kind = vm.media_kind
                        AND source.server_id = m.server_id
                        AND coverage.committed_generation > (
                            SELECT MAX(seen.generation)
                            FROM movie_version_members copy
                            JOIN movie_catalog_sightings seen
                              ON seen.scope_id = copy.scope_id
                             AND seen.media_mapping_id = copy.media_mapping_id
                            WHERE copy.media_mapping_id = vm.media_mapping_id
                        )
                        AND NOT EXISTS (
                            SELECT 1 FROM movie_catalog_sightings seen
                            WHERE seen.source_id = source.id
                              AND seen.media_mapping_id = vm.media_mapping_id
                        )
                  )
              )
            "#,
        )
        .bind(group_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let mapping = MediaMapping {
                    id: row.try_get("media_id")?,
                    virtual_media_id: row.try_get("virtual_media_id")?,
                    original_media_id: row.try_get("original_media_id")?,
                    server_id: ServerId::new(row.try_get("media_server_id")?),
                    server_url: row.try_get("media_server_url")?,
                    created_at: row.try_get("media_created_at")?,
                };
                Ok(MappedMember {
                    mapping,
                    server: Server::from_session_join_row(&row)?,
                })
            })
            .collect()
    }

    /// Every copy matched with `media_mapping_id` in one of `viewer`'s catalog
    /// scopes, the copy itself included. Ambiguous groups match nothing.
    pub(crate) async fn get_media_version_copies(
        &self,
        media_mapping_id: i64,
        viewer: &str,
    ) -> Result<Vec<MappedMember>, sqlx::Error> {
        let rows = sqlx::query(
            r#"
            SELECT DISTINCT member.group_id, scope.scope_key
            FROM movie_version_members member
            JOIN movie_catalog_scopes scope ON scope.id = member.scope_id
            JOIN movie_version_groups version_group ON version_group.id = member.group_id
            WHERE member.media_mapping_id = ? AND version_group.ambiguous = 0
            "#,
        )
        .bind(media_mapping_id)
        .fetch_all(&self.pool)
        .await?;
        let mut groups = BTreeSet::new();
        for row in rows {
            if MediaCatalogScope::belongs_to(&row.try_get::<String, _>("scope_key")?, viewer) {
                groups.insert(row.try_get::<i64, _>("group_id")?);
            }
        }
        let mut copies = Vec::new();
        let mut seen = BTreeSet::new();
        for group in groups {
            for member in self.get_media_version_members(group).await? {
                if seen.insert(member.mapping.id) {
                    copies.push(member);
                }
            }
        }
        Ok(copies)
    }

    pub(crate) async fn get_media_version_members_by_virtual_id(
        &self,
        group_virtual_id: &VirtualItemId,
    ) -> Result<Vec<MappedMember>, sqlx::Error> {
        let Some(group) = self.get_media_version_group(group_virtual_id).await? else {
            return Ok(Vec::new());
        };
        self.get_media_version_members(group.id).await
    }

    /// Replaces source routing observations only for members included in this
    /// detail response, leaving inaccessible or temporarily offline members
    /// untouched.
    pub(crate) async fn replace_media_version_sources(
        &self,
        group_id: i64,
        generation: ReconciliationGeneration,
        refreshed_member_mapping_ids: &[i64],
        observations: &[MediaVersionSourceObservation],
    ) -> Result<bool, sqlx::Error> {
        self.store_media_version_sources(
            group_id,
            generation.0,
            refreshed_member_mapping_ids,
            observations,
            true,
        )
        .await
    }

    /// PlaybackInfo can be filtered by source, live stream, or client capabilities.
    /// Record its positive observations without removing other advertised versions.
    pub(crate) async fn observe_media_version_sources(
        &self,
        group_id: i64,
        generation: ReconciliationGeneration,
        member_mapping_ids: &[i64],
        observations: &[MediaVersionSourceObservation],
    ) -> Result<bool, sqlx::Error> {
        self.store_media_version_sources(
            group_id,
            generation.0,
            member_mapping_ids,
            observations,
            false,
        )
        .await
    }

    pub(super) async fn store_media_version_sources(
        &self,
        group_id: i64,
        generation: i64,
        refreshed_member_mapping_ids: &[i64],
        observations: &[MediaVersionSourceObservation],
        replace: bool,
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
        ).bind(generation).bind(group_id).bind(&ids).bind(generation)
            .fetch_all(&mut *transaction).await?;
        if scopes.len() != refreshed_members.len() || scopes.iter().any(|scope| *scope != scopes[0])
        {
            transaction.rollback().await?;
            return Ok(false);
        }
        let scope_id = scopes[0];
        if replace {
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

    pub(super) async fn upsert_movie_version_source_route(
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
        .bind(source_virtual_id.normalized())
        .bind(scope_id)
        .bind(group_id)
        .bind(member_mapping_id)
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    pub(crate) async fn get_media_version_source_route(
        &self,
        group_id: i64,
        source_virtual_id: &VirtualItemId,
    ) -> Result<Option<MediaVersionSourceRoute>, sqlx::Error> {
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
    ) -> Result<Option<MediaVersionSourceRoute>, sqlx::Error> {
        let row = sqlx::query(
            r#"
            SELECT
                source.id AS source_id,
                source.virtual_media_id AS source_virtual_media_id,
                source.original_media_id AS source_original_media_id,
                source.server_id AS source_server_id,
                source.server_url AS source_server_url,
                source.created_at AS source_created_at,
                member.id AS member_id,
                member.virtual_media_id AS member_virtual_media_id,
                member.original_media_id AS member_original_media_id,
                member.server_id AS member_server_id,
                member.server_url AS member_server_url,
                member.created_at AS member_created_at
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
        .bind(source_virtual_id.normalized())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|row| MediaVersionSourceRoute {
            source_mapping: MediaMapping {
                id: row.get("source_id"),
                virtual_media_id: row.get("source_virtual_media_id"),
                original_media_id: row.get("source_original_media_id"),
                server_id: ServerId::new(row.get("source_server_id")),
                server_url: row.get("source_server_url"),
                created_at: row.get("source_created_at"),
            },
            member_mapping: MediaMapping {
                id: row.get("member_id"),
                virtual_media_id: row.get("member_virtual_media_id"),
                original_media_id: row.get("member_original_media_id"),
                server_id: ServerId::new(row.get("member_server_id")),
                server_url: row.get("member_server_url"),
                created_at: row.get("member_created_at"),
            },
        }))
    }

    pub(super) fn media_version_group_from_row(
        row: &SqliteRow,
    ) -> Result<MediaVersionGroup, sqlx::Error> {
        Ok(MediaVersionGroup {
            id: row.try_get("id")?,
            virtual_media_id: row.try_get("virtual_media_id")?,
            scope_id: row.try_get("scope_id")?,
            published: row.try_get("published")?,
            ambiguous: row.try_get::<i64, _>("ambiguous")? != 0,
        })
    }
}
