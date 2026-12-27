//! Resolve version groups, parent groups, and observed media-source routes.
use sqlx::FromRow;

use super::{
    models::{numbered, select_members, visible},
    *,
};
use crate::media::scope::MediaScopeKind;

impl MediaStorageService {
    /// Resolve episode continuity from persisted catalog identity, not the
    /// short-lived display-metadata cache. Ambiguous parents, and those of
    /// copies that `viewer` does not see, cannot establish a preference.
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
        let parents = sqlx::query_scalar::<_, String>(concat!(
            "WITH candidates AS (
                SELECT scope_id, media_mapping_id FROM movie_version_members
                WHERE media_mapping_id = (SELECT id FROM media_mappings WHERE virtual_media_id = ?1)
                UNION
                SELECT scope_id, media_mapping_id FROM movie_version_members
                WHERE group_id = (SELECT group_id FROM movie_version_group_ids WHERE virtual_media_id = ?1)
            )
            SELECT DISTINCT alias.provider_id
            FROM candidates
            JOIN movie_version_aliases alias USING (scope_id, media_mapping_id)
            WHERE alias.provider = 'series-group:episode' AND ",
            visible!("?2", "candidates")
        ))
        .bind(virtual_media_id.normalized().into_string())
        .bind(viewer)
        .fetch_all(&self.pool)
        .await?;
        let mut series = BTreeSet::new();
        for parent in parents {
            let alias = MediaAlias::parse_storage("series-group:episode", &parent);
            if let Some(parent) = alias.as_ref().and_then(MediaAlias::series_id) {
                series.insert(jellyswarrm_media::normalize_media_id(parent));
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
            "SELECT asked.group_id AS id, asked.virtual_media_id,
                    current.virtual_media_id AS canonical_id, scope.scope_key AS scope
             FROM movie_version_group_ids asked
             JOIN movie_version_group_ids current ON current.group_id = asked.group_id
                 AND current.canonical = 1
             JOIN movie_version_groups g ON g.id = asked.group_id
             JOIN movie_catalog_scopes scope ON scope.id = g.scope_id
             WHERE asked.virtual_media_id = ?",
        )
        .bind(virtual_media_id.normalized().into_string())
        .fetch_optional(&self.pool)
        .await
    }

    /// Detail-only reverse lookup. Never infer a group from memberships that
    /// have not been exposed as source routes. Multiple scopes must agree on the
    /// owner and what the viewer sees of the item; use only the oldest group.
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
        let owners = sqlx::query_as::<_, (i64, i64)>(
            "WITH routes AS (
                SELECT * FROM movie_version_sources
                WHERE source_mapping_id = (SELECT id FROM media_mappings WHERE virtual_media_id = ?1)
                UNION
                SELECT * FROM movie_version_sources
                WHERE member_mapping_id = (SELECT id FROM media_mappings WHERE virtual_media_id = ?1)
            )
            SELECT DISTINCT route.group_id, route.member_mapping_id
            FROM routes route
            JOIN movie_version_groups version_group ON version_group.id = route.group_id
            JOIN media_mappings source ON source.id = route.source_mapping_id
            JOIN media_mappings member ON member.id = route.member_mapping_id
            WHERE version_group.published = 1 AND source.server_id = member.server_id
            ORDER BY route.group_id",
        )
        .bind(virtual_media_id.normalized().into_string())
        .fetch_all(&self.pool)
        .await?;
        let groups: Vec<_> = owners.iter().map(|(group, _)| *group).collect();
        let shown = self.shown_copies(&groups, Some(viewer)).await?;
        let mut owners = owners.into_iter().filter_map(|(group, owner)| {
            let copies = shown.get(&group)?;
            copies.contains(&owner).then_some((group, owner, copies))
        });
        let Some((group, owner, copies)) = owners.next() else {
            return Ok(None);
        };
        if owners.any(|(_, other, others)| other != owner || others != copies) {
            return Ok(None);
        }
        let group = sqlx::query_as(
            "SELECT ids.group_id AS id, ids.virtual_media_id,
                    ids.virtual_media_id AS canonical_id, scope.scope_key AS scope
             FROM movie_version_group_ids ids
             JOIN movie_version_groups g ON g.id = ids.group_id
             JOIN movie_catalog_scopes scope ON scope.id = g.scope_id
             WHERE ids.group_id = ? AND ids.canonical = 1",
        )
        .bind(group)
        .fetch_one(&self.pool)
        .await?;
        let owner = sqlx::query_as(
            "SELECT id AS media_id, virtual_media_id, original_media_id, server_id
             FROM media_mappings WHERE id = ?",
        )
        .bind(owner)
        .fetch_one(&self.pool)
        .await?;
        Ok(Some((group, owner)))
    }

    /// By group, the copies that `viewer` sees, or anybody if there is none.
    /// Without the groups whose copies `viewer` sees as separate items.
    pub(super) async fn shown_copies(
        &self,
        groups: &[i64],
        viewer: Option<&str>,
    ) -> Result<HashMap<i64, HashSet<i64>>, sqlx::Error> {
        let copies = sqlx::query_as::<_, (i64, i64, i64, bool)>(concat!(
            "SELECT member.group_id, member.media_mapping_id, mapping.server_id,
                    ?2 IS NULL OR ",
            numbered!("member.group_id"),
            " FROM movie_version_members member
             JOIN media_mappings mapping ON mapping.id = member.media_mapping_id
             WHERE member.group_id IN (SELECT value FROM json_each(?1)) AND ",
            visible!("?2", "member")
        ))
        .bind(serde_json::json!(groups).to_string())
        .bind(viewer)
        .fetch_all(&self.pool)
        .await?;
        let mut shown = HashMap::<i64, HashSet<i64>>::new();
        let mut servers = HashSet::new();
        let mut separate = HashSet::new();
        for (group, copy, server, share_server) in copies {
            shown.entry(group).or_default().insert(copy);
            if !servers.insert((group, server)) && !share_server {
                separate.insert(group);
            }
        }
        shown.retain(|group, _| !separate.contains(group));
        Ok(shown)
    }

    #[cfg(test)]
    pub(crate) async fn get_media_parent_group_id(
        &self,
        virtual_media_id: &VirtualItemId,
        viewer: Option<&str>,
        scopes: &[&str],
    ) -> Result<Option<VirtualItemId>, sqlx::Error> {
        let id = virtual_media_id.normalized();
        Ok(self
            .media_parent_groups(HashSet::from([id.clone()]), viewer, scopes)
            .await?
            .remove(&id))
    }

    /// What `id` may be listed as in one of `scopes`: itself, or the merged item
    /// that it, another copy of it or the owner of this version is part of.
    pub(crate) async fn listed_ids(
        &self,
        id: &VirtualItemId,
        viewer: &str,
        scopes: &[&str],
    ) -> Result<Vec<VirtualItemId>, sqlx::Error> {
        let copies = self.copies(id, Some(viewer)).await?;
        let copies = copies.iter().map(|copy| &copy.mapping.virtual_media_id);
        let mut members: Vec<_> = copies.map(VirtualItemId::normalized).collect();
        if let Some((_, owner)) = self.get_media_version_detail_route(id, viewer).await? {
            members.push(owner.virtual_media_id.normalized());
        }
        let wanted = members.iter().cloned().collect();
        let mut groups = self
            .media_parent_groups(wanted, Some(viewer), scopes)
            .await?;
        let groups = members.iter().filter_map(|member| groups.remove(member));
        Ok(std::iter::once(id.normalized()).chain(groups).collect())
    }

    /// The merged items that `requested` series, seasons or albums are part of
    /// for `viewer`, or for anybody if there is none. The first of `scopes`
    /// that has one names it.
    pub(crate) async fn media_parent_groups(
        &self,
        requested: HashSet<VirtualItemId>,
        viewer: Option<&str>,
        scopes: &[&str],
    ) -> Result<HashMap<VirtualItemId, VirtualItemId>, sqlx::Error> {
        #[derive(FromRow)]
        struct Candidate {
            requested: String,
            mapping_id: i64,
            group_id: i64,
            canonical_id: String,
            scope: String,
        }

        let mut result = HashMap::new();
        let requested: Vec<_> = requested.iter().map(VirtualItemId::as_str).collect();
        const BATCH_ROWS: usize = 500;
        for chunk in requested.chunks(BATCH_ROWS) {
            let mut candidates = sqlx::query_as::<_, Candidate>(
                "SELECT mapping.virtual_media_id AS requested, mapping.id AS mapping_id,
                        g.id AS group_id, ids.virtual_media_id AS canonical_id,
                        scope.scope_key AS scope
                 FROM json_each(?1) AS wanted
                 CROSS JOIN media_mappings mapping ON mapping.virtual_media_id = wanted.value
                 JOIN movie_version_members member ON member.media_mapping_id = mapping.id
                 JOIN movie_version_groups g ON g.id = member.group_id AND g.published = 1
                 JOIN movie_version_group_ids ids ON ids.group_id = g.id AND ids.canonical = 1
                 JOIN movie_catalog_scopes scope ON scope.id = g.scope_id",
            )
            .bind(serde_json::json!(chunk).to_string())
            .fetch_all(&self.pool)
            .await?;
            let preferred = |scope: &str| scopes.iter().position(|preferred| *preferred == scope);
            candidates.sort_unstable_by_key(|group| {
                let preferred = preferred(&group.scope).unwrap_or(scopes.len());
                (
                    preferred,
                    MediaScopeKind::standing(&group.scope),
                    group.group_id,
                )
            });
            let groups: HashSet<_> = candidates.iter().map(|group| group.group_id).collect();
            let groups: Vec<_> = groups.into_iter().collect();
            let shown = self.shown_copies(&groups, viewer).await?;
            let mut by_item = HashMap::<_, Vec<_>>::new();
            for candidate in &candidates {
                if let Some(copies) = shown.get(&candidate.group_id) {
                    if copies.contains(&candidate.mapping_id) {
                        let groups = by_item.entry(&candidate.requested).or_default();
                        groups.push((candidate, copies));
                    }
                }
            }
            for (id, groups) in by_item {
                // Otherwise only a superset of every observation is unambiguous.
                let selected = groups.iter().find(|(group, copies)| {
                    preferred(&group.scope).is_some()
                        || groups.iter().all(|(_, other)| other.is_subset(copies))
                });
                if let Some((group, _)) = selected {
                    let merged = VirtualItemId::from(group.canonical_id.as_str());
                    result.insert(VirtualItemId::from(id.as_str()), merged);
                }
            }
        }
        Ok(result)
    }

    /// The copies of a merged item that `viewer` sees. If that is none, as after
    /// following a link of somebody else, all of them: the servers know whether
    /// the viewer may have them.
    pub(crate) async fn get_media_version_members(
        &self,
        group_id: i64,
        viewer: Option<&str>,
    ) -> Result<Copies, sqlx::Error> {
        if viewer.is_some() {
            let copies = self
                .version_members
                .get_or_load(
                    (group_id, viewer.map(str::to_owned)),
                    self.load_media_version_members(group_id, viewer),
                )
                .await?;
            if !copies.is_empty() {
                return Ok(copies);
            }
        }
        self.version_members
            .get_or_load(
                (group_id, None),
                self.load_media_version_members(group_id, None),
            )
            .await
    }

    async fn load_media_version_members(
        &self,
        group_id: i64,
        viewer: Option<&str>,
    ) -> Result<Copies, sqlx::Error> {
        let members = sqlx::query_as::<_, MappedMember>(concat!(
            select_members!(
                "FROM movie_version_members vm
                JOIN media_mappings m ON m.id = vm.media_mapping_id
                JOIN servers s ON s.id = m.server_id
                WHERE vm.group_id = ?1 AND "
            ),
            visible!("?2", "vm")
        ));
        let members = members.bind(group_id).bind(viewer);
        Ok(members.fetch_all(&self.pool).await?.into())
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
               AND EXISTS (SELECT 1 FROM movie_catalog_active active
                           WHERE active.scope_id = member.scope_id AND active.media_mapping_id = member.media_mapping_id)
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
                scope_id, group_id, member_mapping_id, source_mapping_id
            )
            SELECT member.scope_id, member.group_id, member.media_mapping_id, source_mapping.id
            FROM movie_version_members member
            JOIN media_mappings member_mapping ON member_mapping.id = member.media_mapping_id
            JOIN media_mappings source_mapping ON source_mapping.server_id = member_mapping.server_id
            WHERE source_mapping.virtual_media_id = ?
              AND member.scope_id = ? AND member.group_id = ? AND member.media_mapping_id = ?
            ON CONFLICT (scope_id, group_id, source_mapping_id) DO UPDATE SET
                member_mapping_id = excluded.member_mapping_id
            "#,
        )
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
            JOIN media_mappings source ON source.id = source_route.source_mapping_id
            JOIN media_mappings member ON member.id = source_route.member_mapping_id
            WHERE source_route.group_id = ? AND source.virtual_media_id = ?
              AND EXISTS (
                  SELECT 1 FROM movie_catalog_active active
                  WHERE active.scope_id = version_member.scope_id
                    AND active.media_mapping_id = version_member.media_mapping_id
              )
            "#,
        )
        .bind(group_id)
        .bind(source_virtual_id.normalized().into_string())
        .fetch_optional(&self.pool)
        .await
    }
}
