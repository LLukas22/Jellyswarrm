//! Reconcile complete or partial catalog evidence and rebuild stable media groups atomically.
use super::*;

/// Rows per batched statement: at most five bound values each, well under
/// SQLite's variable limit.
/// Only cache full batches. Each tail length otherwise leaves a distinct
/// prepared statement with potentially thousands of bindings per connection.
const BATCH_ROWS: usize = 500;

type Assignments = HashMap<VirtualItemId, StableMediaGroup>;

#[derive(sqlx::FromRow)]
struct Scope {
    id: i64,
    sources_generation: i64,
    inventory_revision: i64,
}

struct InventoryPlan<'a> {
    scope: Option<Scope>,
    prune: bool,
    pruned: HashSet<i64>,
    members: Vec<(i64, MediaKind)>,
    replace_aliases: Vec<i64>,
    aliases: Vec<(i64, MediaAlias)>,
    sources: Vec<SourceWrites<'a>>,
    groups: GroupPlan,
}

struct SourceWrites<'a> {
    snapshot: &'a MediaCatalogSnapshot,
    sighted: Vec<i64>,
    unseen: Vec<i64>,
}

struct SourceDelta<'a> {
    snapshot: &'a MediaCatalogSnapshot,
    observed: HashSet<i64>,
    removed: Vec<i64>,
    watermarks: HashMap<String, i64>,
}

struct StoredMember {
    member: ActiveMediaMember,
    kind: Option<String>,
    generation: i64,
    active: bool,
}

struct NewGroup {
    token: String,
    mapping_ids: Vec<i64>,
}

struct GroupHistory {
    historical_groups: HashMap<MediaAlias, i64>,
    stored_groups: HashMap<i64, StableMediaGroup>,
}

struct GroupChange {
    component: Vec<usize>,
    existing_groups: Vec<i64>,
    aliases: BTreeSet<MediaAlias>,
    ambiguous: bool,
    publish: bool,
}

#[derive(Default)]
struct GroupPlan {
    assignments: Assignments,
    split_groups: HashSet<i64>,
    clear: Vec<i64>,
    changes: Vec<GroupChange>,
    attach: Vec<(i64, i64)>,
    flags: HashMap<(bool, bool), Vec<i64>>,
    reset_aliases: Vec<i64>,
    aliases: Vec<(i64, MediaAlias)>,
    new_groups: HashMap<(bool, bool), Vec<NewGroup>>,
    members: Vec<ActiveMediaMember>,
}

impl MediaStorageService {
    /// The next generation of the persistent clock. Generations come from a
    /// block reserved with one write, and a restart reserves a new block above
    /// every generation the previous process could have handed out.
    pub(crate) async fn begin_media_reconciliation(
        &self,
    ) -> Result<ReconciliationGeneration, sqlx::Error> {
        let mut block = self.generations.lock().await;
        if block.next >= block.limit {
            let (limit,): (i64,) = sqlx::query_as(
                "UPDATE movie_version_clock SET generation = generation + ? WHERE singleton = 1 RETURNING generation",
            )
            .bind(super::GENERATION_BLOCK)
            .fetch_one(&self.pool)
            .await?;
            *block = super::GenerationBlock {
                next: limit - super::GENERATION_BLOCK,
                limit,
            };
        }
        block.next += 1;
        Ok(ReconciliationGeneration(block.next))
    }

    #[cfg(test)]
    pub(crate) async fn reconcile_media_catalog(
        &self,
        scope_key: &str,
        generation: ReconciliationGeneration,
        snapshots: &[MediaCatalogSnapshot],
        prune_missing_sources: bool,
    ) -> Result<HashMap<VirtualItemId, StableMediaGroup>, sqlx::Error> {
        self.reconcile_media_catalog_with_coverage(
            scope_key,
            generation,
            snapshots,
            prune_missing_sources,
            &MediaKind::ALL.into_iter().collect(),
        )
        .await
    }

    /// A complete source scan replaces sightings only for the types covered by
    /// the query. Per-type watermarks also fence older full or filtered scans.
    #[cfg(test)]
    pub(crate) async fn reconcile_media_catalog_with_coverage(
        &self,
        scope_key: &str,
        generation: ReconciliationGeneration,
        snapshots: &[MediaCatalogSnapshot],
        prune_missing_sources: bool,
        complete_types: &BTreeSet<MediaKind>,
    ) -> Result<HashMap<VirtualItemId, StableMediaGroup>, sqlx::Error> {
        self.reconcile_inventory(
            scope_key,
            generation,
            snapshots,
            prune_missing_sources,
            complete_types,
        )
        .await
    }

    pub(crate) async fn apply_inventory_update(
        &self,
        scope_key: &str,
        generation: ReconciliationGeneration,
        update: InventoryUpdate,
    ) -> Result<HashMap<VirtualItemId, StableMediaGroup>, sqlx::Error> {
        match update {
            InventoryUpdate::Observations(mut snapshots) => {
                for snapshot in &mut snapshots {
                    snapshot.complete = false;
                }
                self.reconcile_inventory(scope_key, generation, &snapshots, false, &BTreeSet::new())
                    .await
            }
            InventoryUpdate::CompleteInventory(inventory) => {
                self.reconcile_inventory(
                    scope_key,
                    generation,
                    &inventory.snapshots,
                    inventory.prune_missing_sources,
                    &inventory.coverage,
                )
                .await
            }
        }
    }

    pub(super) async fn reconcile_inventory(
        &self,
        scope_key: &str,
        generation: ReconciliationGeneration,
        snapshots: &[MediaCatalogSnapshot],
        prune_missing_sources: bool,
        complete_types: &BTreeSet<MediaKind>,
    ) -> Result<HashMap<VirtualItemId, StableMediaGroup>, sqlx::Error> {
        let generation = generation.0;
        let _guard = self.media_version_reconciliation.lock().await;

        // A WAL reader never needs to upgrade its snapshot to a writer.
        // Another process may publish or delete a server in the gap.
        loop {
            let mut plan = self
                .plan_inventory(
                    scope_key,
                    generation,
                    snapshots,
                    prune_missing_sources,
                    complete_types,
                )
                .await?;
            let mut transaction = self.pool.begin().await?;
            let Some(scope_id) = Self::claim_inventory(
                &mut transaction,
                scope_key,
                plan.scope.as_ref(),
                generation,
                plan.prune,
            )
            .await?
            else {
                transaction.rollback().await?;
                continue;
            };
            let started = std::time::Instant::now();
            Self::apply_members(&mut transaction, scope_id, generation, &plan).await?;
            Self::apply_sources(
                &mut transaction,
                scope_id,
                generation,
                complete_types,
                &plan,
            )
            .await?;
            Self::apply_groups(&mut transaction, scope_id, &mut plan.groups).await?;
            transaction.commit().await?;
            Self::versions_changed();
            debug!(
                scope_id,
                generation,
                changed_members = plan.members.len(),
                write_ms = started.elapsed().as_millis(),
                "Published media inventory"
            );
            return Ok(plan.groups.assignments);
        }
    }

    async fn plan_inventory<'a>(
        &self,
        scope_key: &str,
        generation: i64,
        snapshots: &'a [MediaCatalogSnapshot],
        prune_missing_sources: bool,
        complete_types: &BTreeSet<MediaKind>,
    ) -> Result<InventoryPlan<'a>, sqlx::Error> {
        let mut reader = self.pool.begin().await?;
        let scope = sqlx::query_as::<_, Scope>(
            "SELECT id, sources_generation, inventory_revision
             FROM movie_catalog_scopes WHERE scope_key = ?",
        )
        .bind(scope_key)
        .fetch_optional(&mut *reader)
        .await?;
        let scope_id = scope.as_ref().map(|row| row.id);
        let scope_sources_generation = scope.as_ref().map_or(0, |row| row.sources_generation);
        // Only a complete, authoritative scope can replace per-member freshness
        // with a single watermark. Partial scans may overlap across sources.
        let full_scope = prune_missing_sources
            && complete_types.len() == MediaKind::ALL.len()
            && snapshots.iter().all(|snapshot| snapshot.complete);
        let mut sources = Vec::with_capacity(snapshots.len());
        let mut by_source = HashMap::new();
        let mut stored = Self::load_inventory(&mut reader, scope_id).await?;
        let mut aliases_by_mapping = HashMap::<i64, (MediaKind, BTreeSet<MediaAlias>)>::new();
        for snapshot in snapshots {
            let previous = sqlx::query_as::<_, (i64, i64)>(
                "SELECT id, committed_generation FROM movie_catalog_sources
                 WHERE scope_id = ? AND source_key = ?",
            )
            .bind(scope_id)
            .bind(&snapshot.source_key)
            .fetch_optional(&mut *reader)
            .await?;
            if generation <= scope_sources_generation
                || previous.is_some_and(|(_, g)| generation <= g)
            {
                continue;
            }
            let source_id = previous.map(|(id, _)| id);
            if let Some(id) = source_id {
                by_source.insert(id, sources.len());
            }
            let type_generations = sqlx::query_as::<_, (String, i64)>(
                "SELECT media_kind, committed_generation FROM movie_catalog_type_generations
                 WHERE source_id = ?",
            )
            .bind(source_id)
            .fetch_all(&mut *reader)
            .await?
            .into_iter()
            .collect::<HashMap<_, _>>();
            let current = snapshot
                .observations
                .iter()
                .filter(|observation| {
                    !type_generations
                        .get(observation.kind.as_str())
                        .is_some_and(|committed| generation <= *committed)
                })
                .collect::<Vec<_>>();
            let mapping_ids = Self::mapping_ids_on_server(
                &mut reader,
                snapshot.server_id,
                current
                    .iter()
                    .map(|observation| observation.virtual_media_id.normalized().into_string()),
            )
            .await?;
            let mut observed_mapping_ids = HashSet::new();
            for observation in current {
                let Some(&mapping_id) =
                    mapping_ids.get(observation.virtual_media_id.normalized().as_str())
                else {
                    continue;
                };
                observed_mapping_ids.insert(mapping_id);

                stored
                    .entry(mapping_id)
                    .or_insert_with(|| StoredMember {
                        member: ActiveMediaMember {
                            mapping_id,
                            server_id: snapshot.server_id,
                            virtual_media_id: observation.virtual_media_id.normalized(),
                            group_id: None,
                            aliases: BTreeSet::new(),
                        },
                        kind: None,
                        generation: 0,
                        active: false,
                    })
                    .active = true;
                aliases_by_mapping
                    .entry(mapping_id)
                    .or_insert_with(|| (observation.kind, BTreeSet::new()))
                    .1
                    .extend(observation.aliases.iter().cloned());
            }

            sources.push(SourceDelta {
                snapshot,
                observed: observed_mapping_ids,
                removed: Vec::new(),
                watermarks: type_generations,
            });
        }

        let mut members = Vec::new();
        let mut replace_aliases = Vec::new();
        let mut aliases = Vec::new();
        for (id, (kind, incoming)) in aliases_by_mapping {
            let old = stored.get_mut(&id).expect("resolved mapping");
            if old.generation >= generation {
                continue;
            }
            if old.kind.as_deref() == Some(kind.as_str()) && old.member.aliases == incoming {
                if full_scope {
                    continue;
                }
            } else {
                if !old.member.aliases.is_empty() {
                    replace_aliases.push(id);
                }
                old.kind = Some(kind.as_str().to_owned());
                old.member.aliases.clone_from(&incoming);
                aliases.extend(incoming.into_iter().map(|alias| (id, alias)));
            }
            members.push((id, kind));
        }
        members.sort_unstable_by_key(|(id, _)| *id);
        aliases.sort_unstable_by_key(|(id, _)| *id);
        replace_aliases.sort_unstable();

        let prune = full_scope && generation > scope_sources_generation;
        let mut pruned = HashSet::new();
        if prune {
            let keys = snapshots
                .iter()
                .map(|s| s.source_key.as_str())
                .collect::<HashSet<_>>();
            let candidates = sqlx::query_as::<_, (i64, String)>(
                "SELECT id, source_key FROM movie_catalog_sources AS src
                 WHERE scope_id = ? AND committed_generation <= ?
                   AND NOT EXISTS (SELECT 1 FROM movie_catalog_sightings
                                   WHERE source_id = src.id AND generation > ?)
                   AND NOT EXISTS (SELECT 1 FROM movie_catalog_type_generations
                                   WHERE source_id = src.id AND committed_generation > ?)",
            )
            .bind(scope_id)
            .bind(generation)
            .bind(generation)
            .bind(generation)
            .fetch_all(&mut *reader)
            .await?;
            for (id, key) in candidates {
                if !keys.contains(key.as_str()) {
                    pruned.insert(id);
                }
            }
        }

        // Project the post-commit active set, including sightings from sources
        // missing from a partial response. Never erase a newer observation.
        let sightings = sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT source_id, media_mapping_id, generation
             FROM movie_catalog_sightings WHERE scope_id = ?",
        )
        .bind(scope_id)
        .fetch_all(&mut *reader)
        .await?;
        for (source, id, seen) in sightings {
            if pruned.contains(&source) {
                continue;
            }
            let Some(old) = stored.get_mut(&id) else {
                continue;
            };
            if let Some(&index) = by_source.get(&source) {
                let delta = &mut sources[index];
                let complete =
                    delta.snapshot.complete && complete_types.len() == MediaKind::ALL.len();
                if delta.observed.contains(&id) {
                    if complete || seen >= generation {
                        delta.observed.remove(&id);
                    }
                } else if delta.snapshot.complete
                    && seen <= generation
                    && old.kind.as_deref().map_or(complete, |kind| {
                        MediaKind::parse(kind).is_some_and(|k| complete_types.contains(&k))
                            && delta.watermarks.get(kind).is_none_or(|g| generation > *g)
                    })
                {
                    delta.removed.push(id);
                    continue;
                }
            }
            old.active = true;
        }
        let history = Self::group_history(&mut reader, scope_id).await?;
        reader.commit().await?;
        // Release the WAL snapshot and the connection before CPU-heavy grouping.
        let group_plan = if stored.len() >= BATCH_ROWS {
            tokio::task::spawn_blocking(move || Self::plan_groups(history, stored))
                .await
                .map_err(|_| sqlx::Error::WorkerCrashed)?
        } else {
            Self::plan_groups(history, stored)
        };
        let mut resolved_snapshots = Vec::new();
        for delta in sources {
            let mut sighted = delta.observed.into_iter().collect::<Vec<_>>();
            sighted.sort_unstable();
            resolved_snapshots.push(SourceWrites {
                snapshot: delta.snapshot,
                sighted,
                unseen: delta.removed,
            });
        }

        Ok(InventoryPlan {
            scope,
            prune,
            pruned,
            members,
            replace_aliases,
            aliases,
            sources: resolved_snapshots,
            groups: group_plan,
        })
    }

    async fn apply_members(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        generation: i64,
        plan: &InventoryPlan<'_>,
    ) -> Result<(), sqlx::Error> {
        let observed_at = chrono::Utc::now();
        for chunk in plan.members.chunks(BATCH_ROWS) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT INTO movie_version_members \
                 (scope_id, media_mapping_id, aliases_generation, observed_at, media_kind) ",
            );
            query.push_values(chunk, |mut row, (mapping_id, kind)| {
                row.push_bind(scope_id)
                    .push_bind(*mapping_id)
                    .push_bind(generation)
                    .push_bind(observed_at)
                    .push_bind(kind.as_str());
            });
            query.push(
                " ON CONFLICT (scope_id, media_mapping_id) DO UPDATE SET \
                    aliases_generation = excluded.aliases_generation, \
                    media_kind = excluded.media_kind, \
                    observed_at = excluded.observed_at \
                 WHERE movie_version_members.aliases_generation < excluded.aliases_generation",
            );
            query
                .build()
                .persistent(chunk.len() == BATCH_ROWS)
                .execute(&mut **transaction)
                .await?;
        }
        for chunk in plan.replace_aliases.chunks(BATCH_ROWS) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "DELETE FROM movie_version_aliases WHERE scope_id = ",
            );
            query.push_bind(scope_id).push(" AND media_mapping_id IN (");
            let mut ids = query.separated(", ");
            for mapping_id in chunk {
                ids.push_bind(*mapping_id);
            }
            query
                .push(")")
                .build()
                .persistent(chunk.len() == BATCH_ROWS)
                .execute(&mut **transaction)
                .await?;
        }
        for chunk in plan.aliases.chunks(BATCH_ROWS) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT INTO movie_version_aliases (scope_id, media_mapping_id, provider, provider_id) ",
            );
            query.push_values(chunk, |mut row, (mapping_id, alias)| {
                row.push_bind(scope_id)
                    .push_bind(*mapping_id)
                    .push_bind(alias.storage_provider())
                    .push_bind(alias.provider_id.clone());
            });
            query
                .build()
                .persistent(chunk.len() == BATCH_ROWS)
                .execute(&mut **transaction)
                .await?;
        }

        Ok(())
    }

    async fn apply_sources(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        generation: i64,
        complete_types: &BTreeSet<MediaKind>,
        plan: &InventoryPlan<'_>,
    ) -> Result<(), sqlx::Error> {
        for SourceWrites {
            snapshot,
            sighted,
            unseen,
        } in &plan.sources
        {
            let source_id = Self::media_source_id(
                transaction,
                scope_id,
                &snapshot.source_key,
                snapshot.server_id,
            )
            .await?;
            for chunk in sighted.chunks(BATCH_ROWS) {
                let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "INSERT INTO movie_catalog_sightings \
                     (source_id, scope_id, media_mapping_id, generation) ",
                );
                query.push_values(chunk, |mut row, mapping_id| {
                    row.push_bind(source_id)
                        .push_bind(scope_id)
                        .push_bind(*mapping_id)
                        .push_bind(generation);
                });
                // A complete source advances its own watermark below. Only
                // partial sightings need an individual fence against late deletes.
                if snapshot.complete && complete_types.len() == MediaKind::ALL.len() {
                    query.push(" ON CONFLICT (source_id, media_mapping_id) DO NOTHING");
                } else {
                    query.push(
                        " ON CONFLICT (source_id, media_mapping_id) DO UPDATE SET
                        generation = excluded.generation WHERE generation < excluded.generation",
                    );
                }
                query
                    .build()
                    .persistent(chunk.len() == BATCH_ROWS)
                    .execute(&mut **transaction)
                    .await?;
            }

            if snapshot.complete {
                for chunk in unseen.chunks(BATCH_ROWS) {
                    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "DELETE FROM movie_catalog_sightings WHERE source_id = ",
                    );
                    query
                        .push_bind(source_id)
                        .push(" AND generation <= ")
                        .push_bind(generation)
                        .push(" AND media_mapping_id IN (");
                    let mut ids = query.separated(", ");
                    for mapping_id in chunk {
                        ids.push_bind(*mapping_id);
                    }
                    query
                        .push(")")
                        .build()
                        .persistent(chunk.len() == BATCH_ROWS)
                        .execute(&mut **transaction)
                        .await?;
                }
                for kind in complete_types {
                    sqlx::query("INSERT INTO movie_catalog_type_generations (source_id, media_kind, committed_generation) VALUES (?, ?, ?) ON CONFLICT(source_id, media_kind) DO UPDATE SET committed_generation = MAX(committed_generation, excluded.committed_generation)")
                        .bind(source_id)
                        .bind(kind.as_str())
                        .bind(generation)
                        .execute(&mut **transaction)
                        .await?;
                }
                if complete_types.len() == MediaKind::ALL.len() {
                    sqlx::query(
                        "UPDATE movie_catalog_sources SET committed_generation = ? WHERE id = ?",
                    )
                    .bind(generation)
                    .bind(source_id)
                    .execute(&mut **transaction)
                    .await?;
                }
            }
        }

        for id in &plan.pruned {
            sqlx::query("DELETE FROM movie_catalog_sources WHERE id = ? AND scope_id = ?")
                .bind(id)
                .bind(scope_id)
                .execute(&mut **transaction)
                .await?;
        }

        Ok(())
    }

    async fn claim_inventory(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        key: &str,
        scope: Option<&Scope>,
        generation: i64,
        prune: bool,
    ) -> Result<Option<i64>, sqlx::Error> {
        if let Some(scope) = scope {
            sqlx::query_scalar(
                "UPDATE movie_catalog_scopes SET inventory_revision = inventory_revision + 1,
                    committed_generation = MAX(committed_generation, ?),
                    sources_generation = CASE WHEN ? THEN ? ELSE sources_generation END
                 WHERE id = ? AND inventory_revision = ? RETURNING id",
            )
            .bind(generation)
            .bind(prune)
            .bind(generation)
            .bind(scope.id)
            .bind(scope.inventory_revision)
            .fetch_optional(&mut **tx)
            .await
        } else {
            sqlx::query_scalar(
                "INSERT INTO movie_catalog_scopes
                 (scope_key, committed_generation, sources_generation, inventory_revision)
                 VALUES (?, ?, ?, 1) ON CONFLICT(scope_key) DO NOTHING RETURNING id",
            )
            .bind(key)
            .bind(generation)
            .bind(if prune { generation } else { 0 })
            .fetch_optional(&mut **tx)
            .await
        }
    }

    async fn load_inventory(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: Option<i64>,
    ) -> Result<HashMap<i64, StoredMember>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT m.media_mapping_id, m.group_id, m.aliases_generation, m.media_kind,
                    mapping.virtual_media_id, mapping.server_id
             FROM movie_version_members m
             JOIN media_mappings mapping ON mapping.id = m.media_mapping_id
             WHERE m.scope_id = ?",
        )
        .bind(scope_id)
        .fetch_all(&mut **tx)
        .await?;
        let mut stored = HashMap::with_capacity(rows.len());
        for row in rows {
            let mapping_id = row.try_get("media_mapping_id")?;
            stored.insert(
                mapping_id,
                StoredMember {
                    member: ActiveMediaMember {
                        mapping_id,
                        group_id: row.try_get("group_id")?,
                        virtual_media_id: row.try_get("virtual_media_id")?,
                        server_id: ServerId::new(row.try_get("server_id")?),
                        aliases: BTreeSet::new(),
                    },
                    generation: row.try_get("aliases_generation")?,
                    kind: row.try_get("media_kind")?,
                    active: false,
                },
            );
        }
        let aliases = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT media_mapping_id, provider, provider_id
             FROM movie_version_aliases WHERE scope_id = ?",
        )
        .bind(scope_id)
        .fetch_all(&mut **tx)
        .await?;
        for (id, provider, value) in aliases {
            if let (Some(stored), Some(alias)) = (
                stored.get_mut(&id),
                MediaAlias::parse_storage(&provider, &value),
            ) {
                stored.member.aliases.insert(alias);
            }
        }
        Ok(stored)
    }

    /// Mapping row IDs by virtual ID, for those of `virtual_ids` on `server`.
    async fn mapping_ids_on_server(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        server: ServerId,
        virtual_ids: impl Iterator<Item = String>,
    ) -> Result<HashMap<String, i64>, sqlx::Error> {
        let virtual_ids = virtual_ids
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut found = HashMap::with_capacity(virtual_ids.len());
        for chunk in virtual_ids.chunks(BATCH_ROWS) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT virtual_media_id, id FROM media_mappings WHERE server_id = ",
            );
            query
                .push_bind(server.as_i64())
                .push(" AND virtual_media_id IN (");
            let mut ids = query.separated(", ");
            for id in chunk {
                ids.push_bind(id);
            }
            query.push(")");
            found.extend(
                query
                    .build_query_as::<(String, i64)>()
                    .persistent(chunk.len() == BATCH_ROWS)
                    .fetch_all(&mut **transaction)
                    .await?,
            );
        }
        Ok(found)
    }

    pub(super) async fn media_source_id(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        source_key: &str,
        server_id: ServerId,
    ) -> Result<i64, sqlx::Error> {
        sqlx::query(
            "INSERT INTO movie_catalog_sources (scope_id, source_key, server_id) VALUES (?, ?, ?) ON CONFLICT (scope_id, source_key) DO UPDATE SET server_id = excluded.server_id WHERE server_id != excluded.server_id",
        )
        .bind(scope_id)
        .bind(source_key)
        .bind(server_id.as_i64())
        .execute(&mut **transaction)
        .await?;
        let (id,): (i64,) = sqlx::query_as(
            "SELECT id FROM movie_catalog_sources WHERE scope_id = ? AND source_key = ?",
        )
        .bind(scope_id)
        .bind(source_key)
        .fetch_one(&mut **transaction)
        .await?;
        Ok(id)
    }

    async fn group_history(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: Option<i64>,
    ) -> Result<GroupHistory, sqlx::Error> {
        let group_alias_rows = sqlx::query(
            "SELECT group_id, provider, provider_id FROM movie_version_group_aliases WHERE scope_id = ?",
        )
        .bind(scope_id)
        .fetch_all(&mut **transaction)
        .await?;
        let mut historical_groups = HashMap::new();
        for row in group_alias_rows {
            let provider: String = row.get("provider");
            let provider_id: String = row.get("provider_id");
            let Some(alias) = MediaAlias::parse_storage(&provider, &provider_id) else {
                continue;
            };
            historical_groups.insert(alias, row.get::<i64, _>("group_id"));
        }
        // Load canonical IDs and flags once instead of a round trip per group.
        let existing = sqlx::query(
            "SELECT g.id, i.virtual_media_id, g.ambiguous, g.published
             FROM movie_version_groups g JOIN movie_version_group_ids i ON i.group_id = g.id
             WHERE g.scope_id = ? AND i.canonical = 1",
        )
        .bind(scope_id)
        .fetch_all(&mut **transaction)
        .await?;
        let mut stored_groups = HashMap::new();
        for row in existing {
            stored_groups.insert(
                row.get::<i64, _>(0),
                StableMediaGroup {
                    virtual_media_id: row.get(1),
                    active_member_count: 0,
                    ambiguous: row.get(2),
                    published: row.get(3),
                },
            );
        }
        Ok(GroupHistory {
            historical_groups,
            stored_groups,
        })
    }

    fn plan_groups(history: GroupHistory, stored: HashMap<i64, StoredMember>) -> GroupPlan {
        let GroupHistory {
            historical_groups,
            stored_groups,
        } = history;
        let mut plan = GroupPlan::default();
        let mut members = Vec::new();
        for entry in stored.into_values().filter(|e| e.active) {
            if !entry.member.aliases.is_empty() {
                members.push(entry.member);
            } else if entry.member.group_id.is_some() {
                plan.clear.push(entry.member.mapping_id);
            }
        }
        let mut parents = (0..members.len()).collect::<Vec<_>>();
        let mut alias_owners = HashMap::new();
        for (index, member) in members.iter().enumerate() {
            for alias in &member.aliases {
                if let Some(owner) = alias_owners.insert(alias, index) {
                    union_indexes(&mut parents, owner, index);
                }
            }
        }
        drop(alias_owners);
        let mut components = HashMap::<usize, Vec<usize>>::new();
        for index in 0..members.len() {
            let root = find_index(&mut parents, index);
            components.entry(root).or_default().push(index);
        }
        let mut components = components.into_values().collect::<Vec<_>>();
        components.sort_by_cached_key(|component| {
            component
                .iter()
                .map(|index| members[*index].mapping_id)
                .min()
                .unwrap_or_default()
        });

        let component_groups = components
            .iter()
            .map(|component| {
                let mut group_ids = component
                    .iter()
                    .filter_map(|index| members[*index].group_id)
                    .collect::<HashSet<_>>();
                for alias in component
                    .iter()
                    .flat_map(|index| members[*index].aliases.iter())
                {
                    if let Some(group_id) = historical_groups.get(alias) {
                        group_ids.insert(*group_id);
                    }
                }
                let mut group_ids = group_ids.into_iter().collect::<Vec<_>>();
                group_ids.sort_unstable();
                group_ids
            })
            .collect::<Vec<_>>();

        let mut alias_counts = HashMap::<i64, usize>::new();
        for id in historical_groups.values() {
            *alias_counts.entry(*id).or_default() += 1;
        }
        let mut group_components = HashMap::<i64, usize>::new();
        for group_ids in &component_groups {
            for group_id in group_ids {
                *group_components.entry(*group_id).or_default() += 1;
            }
        }
        let split_groups = group_components
            .iter()
            .filter_map(|(group_id, count)| (*count > 1).then_some(*group_id))
            .collect::<HashSet<_>>();

        let mut assignments = HashMap::with_capacity(members.len());
        for (component, existing_groups) in components.into_iter().zip(component_groups) {
            let component_aliases = component
                .iter()
                .flat_map(|index| members[*index].aliases.iter())
                .collect::<BTreeSet<_>>();
            // Multiple encodings on one backend are versions only when every
            // member has the exact same numbered, provider-matched series identity.
            let numbered_episode = component_aliases.len() == 1
                && component_aliases.iter().next().is_some_and(|alias| {
                    alias.kind == crate::media::identity::MediaKind::Episode
                        && alias.provider == crate::media::identity::MediaProvider::SeriesGroup
                });
            let server_count = component
                .iter()
                .map(|index| members[*index].server_id)
                .collect::<HashSet<_>>()
                .len();
            let ambiguous = server_count != component.len() && !numbered_episode;
            let publish = !ambiguous && component.len() > 1;

            // New groups have no redirects. Prepare their IDs now and batch
            // the inserts by flags so even a fully duplicated library avoids
            // per-group SQL while holding the writer.
            if existing_groups.is_empty() {
                let token = generate_token();
                let stable = StableMediaGroup {
                    virtual_media_id: token.clone().into(),
                    active_member_count: component.len(),
                    ambiguous,
                    published: publish,
                };
                let mut mapping_ids = Vec::with_capacity(component.len());
                for index in component {
                    let member = &members[index];
                    assignments.insert(member.virtual_media_id.clone(), stable.clone());
                    mapping_ids.push(member.mapping_id);
                }
                plan.new_groups
                    .entry((ambiguous, publish))
                    .or_default()
                    .push(NewGroup { token, mapping_ids });
                continue;
            }

            // With a single unsplit identity, members either already belong
            // to it or have no group (and hence no playback routes). Accumulate
            // just the differences, even when an entire backend comes online.
            if let [id] = existing_groups.as_slice() {
                if let Some(group) = stored_groups.get(id).filter(|_| !split_groups.contains(id)) {
                    let mut stable = group.clone();
                    stable.active_member_count = component.len();
                    stable.ambiguous = ambiguous;
                    stable.published |= publish;
                    if group.ambiguous != ambiguous || group.published != stable.published {
                        plan.flags
                            .entry((ambiguous, stable.published))
                            .or_default()
                            .push(*id);
                    }
                    if alias_counts.get(id) != Some(&component_aliases.len())
                        || component_aliases
                            .iter()
                            .any(|alias| historical_groups.get(*alias) != Some(id))
                    {
                        plan.reset_aliases.push(*id);
                        plan.aliases
                            .extend(component_aliases.into_iter().map(|a| (*id, a.clone())));
                    }
                    for i in component {
                        if members[i].group_id.is_none() {
                            plan.attach.push((members[i].mapping_id, *id));
                        }
                        assignments.insert(members[i].virtual_media_id.clone(), stable.clone());
                    }
                    continue;
                }
            }

            // Only splits and merges need to redirect historical group IDs.
            plan.changes.push(GroupChange {
                aliases: component_aliases.into_iter().cloned().collect(),
                component,
                existing_groups,
                ambiguous,
                publish,
            });
        }
        plan.split_groups = split_groups;
        plan.assignments = assignments;
        plan.members = members;
        plan
    }

    async fn apply_groups(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        plan: &mut GroupPlan,
    ) -> Result<(), sqlx::Error> {
        let members = &plan.members;
        let assignments = &mut plan.assignments;
        let split_groups = &plan.split_groups;
        for chunk in plan.clear.chunks(BATCH_ROWS) {
            let ids = serde_json::json!(chunk).to_string();
            sqlx::query(
                "DELETE FROM movie_version_sources WHERE scope_id = ?
                 AND member_mapping_id IN (SELECT value FROM json_each(?))",
            )
            .bind(scope_id)
            .bind(&ids)
            .execute(&mut **transaction)
            .await?;
            sqlx::query(
                "UPDATE movie_version_members SET group_id = NULL WHERE scope_id = ?
                 AND media_mapping_id IN (SELECT value FROM json_each(?))",
            )
            .bind(scope_id)
            .bind(&ids)
            .execute(&mut **transaction)
            .await?;
        }
        for chunk in plan.attach.chunks(BATCH_ROWS) {
            let rows = serde_json::json!(chunk).to_string();
            Self::attach_members(transaction, scope_id, &rows).await?;
        }
        for (&(ambiguous, published), ids) in &plan.flags {
            for chunk in ids.chunks(BATCH_ROWS) {
                sqlx::query(
                    "UPDATE movie_version_groups SET ambiguous = ?, published = ?
                     WHERE scope_id = ? AND id IN (SELECT value FROM json_each(?))",
                )
                .bind(ambiguous)
                .bind(published)
                .bind(scope_id)
                .bind(serde_json::json!(chunk).to_string())
                .execute(&mut **transaction)
                .await?;
            }
        }
        for chunk in plan.reset_aliases.chunks(BATCH_ROWS) {
            sqlx::query(
                "DELETE FROM movie_version_group_aliases INDEXED BY idx_movie_version_group_aliases_group
                 WHERE group_id IN (SELECT value FROM json_each(?)) AND scope_id = ?",
            )
            .bind(serde_json::json!(chunk).to_string())
            .bind(scope_id)
            .execute(&mut **transaction)
            .await?;
        }
        for chunk in plan.aliases.chunks(BATCH_ROWS) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT INTO movie_version_group_aliases
                 (scope_id, group_id, provider, provider_id) ",
            );
            query.push_values(chunk, |mut row, (group_id, alias)| {
                row.push_bind(scope_id)
                    .push_bind(*group_id)
                    .push_bind(alias.storage_provider())
                    .push_bind(&alias.provider_id);
            });
            query
                .build()
                .persistent(chunk.len() == BATCH_ROWS)
                .execute(&mut **transaction)
                .await?;
        }
        for group_id in split_groups {
            sqlx::query(
                "UPDATE movie_version_groups SET ambiguous = 1 WHERE id = ? AND scope_id = ?",
            )
            .bind(group_id)
            .bind(scope_id)
            .execute(&mut **transaction)
            .await?;
        }

        for GroupChange {
            component,
            existing_groups,
            aliases: component_aliases,
            ambiguous,
            publish,
        } in plan.changes.drain(..)
        {
            let group_id = if let Some(group_id) = existing_groups
                .iter()
                .copied()
                .find(|group_id| !split_groups.contains(group_id))
            {
                group_id
            } else {
                Self::create_media_group(transaction, scope_id).await?
            };

            for losing_group_id in existing_groups.iter().copied() {
                if losing_group_id == group_id || split_groups.contains(&losing_group_id) {
                    continue;
                }
                sqlx::query("UPDATE movie_version_group_ids SET canonical = 0 WHERE group_id = ?")
                    .bind(losing_group_id)
                    .execute(&mut **transaction)
                    .await?;
                sqlx::query("UPDATE movie_version_group_ids SET group_id = ? WHERE group_id = ?")
                    .bind(group_id)
                    .bind(losing_group_id)
                    .execute(&mut **transaction)
                    .await?;
            }

            for index in &component {
                if members[*index].group_id == Some(group_id) {
                    continue;
                }
                sqlx::query(
                        "DELETE FROM movie_version_sources WHERE scope_id = ? AND member_mapping_id = ?",
                    )
                    .bind(scope_id)
                    .bind(members[*index].mapping_id)
                    .execute(&mut **transaction)
                    .await?;
                sqlx::query(
                    "UPDATE movie_version_members SET group_id = ? WHERE scope_id = ? AND media_mapping_id = ?",
                )
                .bind(group_id)
                .bind(scope_id)
                .bind(members[*index].mapping_id)
                .execute(&mut **transaction)
                .await?;
            }
            for losing_group_id in existing_groups.iter().copied() {
                if losing_group_id == group_id || split_groups.contains(&losing_group_id) {
                    continue;
                }
                sqlx::query(
                    "DELETE FROM movie_version_sources WHERE scope_id = ? AND group_id = ?",
                )
                .bind(scope_id)
                .bind(losing_group_id)
                .execute(&mut **transaction)
                .await?;
                sqlx::query(
                    "UPDATE movie_version_members SET group_id = ? WHERE scope_id = ? AND group_id = ?",
                )
                .bind(group_id)
                .bind(scope_id)
                .bind(losing_group_id)
                .execute(&mut **transaction)
                .await?;
                sqlx::query("DELETE FROM movie_version_groups WHERE id = ? AND scope_id = ?")
                    .bind(losing_group_id)
                    .bind(scope_id)
                    .execute(&mut **transaction)
                    .await?;
            }

            for old_group_id in existing_groups
                .iter()
                .copied()
                .chain(std::iter::once(group_id))
            {
                sqlx::query(
                    "DELETE FROM movie_version_group_aliases WHERE scope_id = ? AND group_id = ?",
                )
                .bind(scope_id)
                .bind(old_group_id)
                .execute(&mut **transaction)
                .await?;
            }
            for alias in component_aliases {
                sqlx::query(
                    r#"
                    INSERT INTO movie_version_group_aliases (
                        scope_id, group_id, provider, provider_id
                    ) VALUES (?, ?, ?, ?)
                    ON CONFLICT (scope_id, provider, provider_id) DO UPDATE SET
                        group_id = excluded.group_id
                    "#,
                )
                .bind(scope_id)
                .bind(group_id)
                .bind(alias.storage_provider())
                .bind(&alias.provider_id)
                .execute(&mut **transaction)
                .await?;
            }

            sqlx::query(
                "UPDATE movie_version_groups SET ambiguous = ?, published = CASE WHEN published = 1 OR ? THEN 1 ELSE 0 END WHERE id = ?",
            )
            .bind(ambiguous)
            .bind(publish)
            .bind(group_id)
            .execute(&mut **transaction)
            .await?;
            let (virtual_media_id, published): (VirtualItemId, bool) = sqlx::query_as(
                r#"
                SELECT id.virtual_media_id, group_row.published
                FROM movie_version_group_ids id
                JOIN movie_version_groups group_row ON group_row.id = id.group_id
                WHERE id.group_id = ? AND id.canonical = 1
                "#,
            )
            .bind(group_id)
            .fetch_one(&mut **transaction)
            .await?;
            let stable_group = StableMediaGroup {
                virtual_media_id,
                active_member_count: component.len(),
                ambiguous,
                published,
            };
            for index in component {
                assignments.insert(
                    members[index].virtual_media_id.clone(),
                    stable_group.clone(),
                );
            }
        }

        for (&(ambiguous, published), groups) in &plan.new_groups {
            for chunk in groups.chunks(BATCH_ROWS) {
                Self::insert_groups(transaction, scope_id, chunk, ambiguous, published).await?;
            }
        }
        Ok(())
    }

    async fn insert_groups(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        batch: &[NewGroup],
        ambiguous: bool,
        published: bool,
    ) -> Result<(), sqlx::Error> {
        let mut insert = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO movie_version_groups (scope_id, ambiguous, published) ",
        );
        insert.push_values(batch, |mut row, _| {
            row.push_bind(scope_id)
                .push_bind(ambiguous)
                .push_bind(published);
        });
        // The new groups are interchangeable until paired with members here.
        // No assumption about RETURNING order or consecutive row IDs.
        let groups = insert
            .push(" RETURNING id")
            .build_query_scalar::<i64>()
            .persistent(batch.len() == BATCH_ROWS)
            .fetch_all(&mut **transaction)
            .await?;
        let mut ids = Vec::with_capacity(batch.len());
        let mut rows = Vec::with_capacity(batch.len());
        for (group, id) in batch.iter().zip(groups) {
            ids.push((&group.token, id));
            rows.extend(group.mapping_ids.iter().map(|mapping| (*mapping, id)));
        }
        sqlx::query(
            "INSERT INTO movie_version_group_ids (virtual_media_id, group_id)
             SELECT value->>0, value->>1 FROM json_each(?)",
        )
        .bind(serde_json::json!(ids).to_string())
        .execute(&mut **transaction)
        .await?;
        let rows = serde_json::json!(rows).to_string();
        Self::attach_members(transaction, scope_id, &rows).await?;
        sqlx::query(
            "INSERT INTO movie_version_group_aliases (scope_id, group_id, provider, provider_id)
             SELECT DISTINCT a.scope_id, batch.value->>1, a.provider, a.provider_id
             FROM json_each(?) AS batch CROSS JOIN movie_version_aliases a
               ON a.scope_id = ? AND a.media_mapping_id = (batch.value->>0)",
        )
        .bind(&rows)
        .bind(scope_id)
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    async fn attach_members(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        rows: &str,
    ) -> Result<(), sqlx::Error> {
        // Drive both joins from the bounded batch. Otherwise SQLite may
        // iterate the entire scope for every json_each element.
        sqlx::query(
            "UPDATE movie_version_members AS m SET group_id = batch.value->>1
             FROM json_each(?) AS batch
             WHERE m.rowid = (SELECT rowid FROM movie_version_members
                 WHERE scope_id = ? AND media_mapping_id = (batch.value->>0))",
        )
        .bind(rows)
        .bind(scope_id)
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    pub(super) async fn create_media_group(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
    ) -> Result<i64, sqlx::Error> {
        let result =
            sqlx::query("INSERT INTO movie_version_groups (scope_id, created_at) VALUES (?, ?)")
                .bind(scope_id)
                .bind(chrono::Utc::now())
                .execute(&mut **transaction)
                .await?;
        let group_id = result.last_insert_rowid();
        sqlx::query(
            "INSERT INTO movie_version_group_ids (virtual_media_id, group_id, canonical, created_at) VALUES (?, ?, 1, ?)",
        )
        .bind(generate_token())
        .bind(group_id)
        .bind(chrono::Utc::now())
        .execute(&mut **transaction)
        .await?;
        Ok(group_id)
    }
}
