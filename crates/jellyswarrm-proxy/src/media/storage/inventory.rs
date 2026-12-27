//! Reconcile complete or partial catalog evidence and rebuild stable media groups atomically.
//!
//! A scope is one library view. Its members and groups are the same for every
//! viewer. What a viewer sees of it follows from the sources they read: lists of
//! the items a backend reported. Viewers with the same access read the same
//! source where the library index is its origin. What a backend told a viewer
//! directly goes to a source of their own, which nobody else reads.
//!
//! Two questions are kept apart: what a viewer may see, and how new that is. The
//! first comes first. A viewer never goes on reading a source of the index for
//! another access, nor what the backend told them before theirs changed. Of
//! what is left, the generations tell which is newer.
//!
//! A group is a title with several copies. Nobody has to see all of them:
//! whether a viewer gets the copies as one item is decided by those they see.
use super::{models::numbered, *};
use crate::media::disjoint::DisjointSets;

/// Rows per batched statement: at most five bound values each, well under
/// SQLite's variable limit.
///
/// Only cache full batches. Each tail length otherwise leaves a distinct
/// prepared statement with potentially thousands of bindings per connection.
const BATCH_ROWS: usize = 500;

#[derive(sqlx::FromRow)]
struct Scope {
    id: i64,
    inventory_revision: i64,
}

/// A source that the viewer reads.
#[derive(sqlx::FromRow)]
struct ReadSource {
    source_key: String,
    id: i64,
    audience: String,
    /// The viewer's latest build that chose it.
    generation: i64,
}

impl ReadSource {
    /// Lists from before sources were shared name a viewer or their origin.
    fn is_indexed(&self) -> bool {
        !self.audience.contains(':')
    }
}

/// One part of a scope as an audience sees it.
struct Source {
    id: i64,
    audience: String,
    /// By media kind, when all items of that kind were last listed.
    watermarks: HashMap<String, i64>,
}

impl Source {
    fn covers(&self, kinds: &BTreeSet<MediaKind>, generation: i64) -> bool {
        let mut kinds = kinds.iter();
        kinds.all(|kind| self.covered(kind.as_str()) >= generation)
    }

    /// Zero if never.
    fn covered(&self, kind: &str) -> i64 {
        self.watermarks.get(kind).copied().unwrap_or_default()
    }
}

/// What is known of the sources of a scope.
pub(super) struct Evidence<'a> {
    pub(super) snapshots: &'a [MediaCatalogSnapshot],
    /// The viewer has no other sources.
    pub(super) prune_missing_sources: bool,
    /// The kinds that complete snapshots list all of.
    pub(super) kinds: &'a BTreeSet<MediaKind>,
    /// Somebody with the same access published the items, which are not in the
    /// snapshots. Nothing happens unless they are stored.
    pub(super) is_published: bool,
}

struct InventoryPlan<'a> {
    scope: Option<Scope>,
    prune: bool,
    sources: Vec<SourceWrites<'a>>,
    /// Sources that the viewer reads no more.
    unread: Vec<i64>,
    /// `None` if every source already lists what was observed.
    changes: Option<Changes>,
}

struct SourceWrites<'a> {
    snapshot: &'a MediaCatalogSnapshot,
    /// The stored source, or a new one without an ID.
    source: Source,
    /// What the viewer read in its place until now.
    replaces: Vec<i64>,
    /// The viewer's own source next to one of the index. It only holds what
    /// the index does not know yet, and nothing from before that generation.
    supplement: Option<(i64, i64)>,
    generation: i64,
    /// Ordered so adjacent inserts land on the same B-tree pages.
    sighted: BTreeSet<i64>,
    unseen: Vec<i64>,
    /// The source lists all of it already, so nothing has to be written.
    current: bool,
}

#[derive(Default)]
struct Changes {
    /// With the generation of what was observed.
    members: Vec<(i64, MediaKind, i64)>,
    replace_aliases: Vec<i64>,
    aliases: Vec<(i64, MediaAlias)>,
    groups: GroupPlan,
}

/// An item of a scope, on one backend.
#[derive(Default)]
struct Member {
    group_id: Option<i64>,
    aliases: BTreeSet<MediaAlias>,
    kind: Option<String>,
    /// `None` if it is new.
    generation: Option<i64>,
    /// Whether anybody sees it.
    active: bool,
    /// Its stored aliases are different ones.
    outdated: bool,
}

#[derive(Default)]
struct GroupPlan {
    /// Members that leave their group.
    clear: Vec<i64>,
    /// The surviving group, and those whose IDs lead to it from now on.
    merges: Vec<(i64, Vec<i64>)>,
    /// `(member, group)`
    attach: Vec<(i64, i64)>,
    reset_aliases: Vec<i64>,
    aliases: Vec<(i64, MediaAlias)>,
    /// By their members.
    new_groups: Vec<Vec<i64>>,
    /// Items that were stored apart are one now.
    joins: bool,
}

/// The generation of seasons and episodes in rows such as Latest. These may not
/// know yet how the library matches the shows, so a list of all of it is better.
const WITHOUT_SHOWS: i64 = 0;

/// What says that an item is a certain season or episode of a merged show.
fn series_place(aliases: &BTreeSet<MediaAlias>) -> Option<&MediaAlias> {
    let mut aliases = aliases.iter();
    aliases.find(|alias| alias.provider == MediaProvider::SeriesGroup)
}

/// An item as one viewer sees it, for tests.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeenItem {
    /// The merged item's ID if it is part of one.
    pub(crate) virtual_media_id: VirtualItemId,
    pub(crate) active_member_count: usize,
    pub(crate) ambiguous: bool,
    pub(crate) published: bool,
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

    /// Reconcile, and report every item with provider IDs that `viewer` sees.
    #[cfg(test)]
    pub(crate) async fn reconcile_media_catalog(
        &self,
        scope_key: &str,
        viewer: &str,
        generation: ReconciliationGeneration,
        snapshots: &[MediaCatalogSnapshot],
        prune_missing_sources: bool,
    ) -> Result<HashMap<VirtualItemId, SeenItem>, sqlx::Error> {
        let evidence = Evidence {
            snapshots,
            prune_missing_sources,
            kinds: &MediaKind::ALL.into_iter().collect(),
            is_published: false,
        };
        self.reconcile_inventory(scope_key, viewer, generation, evidence)
            .await?;
        let items = sqlx::query_as::<_, (String, Option<i64>, Option<String>, bool)>(
            "SELECT DISTINCT mapping.virtual_media_id, g.id, ids.virtual_media_id,
                    coalesce(g.published, 0)
             FROM movie_catalog_scopes scope
             JOIN movie_catalog_seen seen ON seen.scope_id = scope.id AND seen.viewer = ?
             JOIN movie_version_aliases alias ON alias.scope_id = scope.id
                 AND alias.media_mapping_id = seen.media_mapping_id
             JOIN media_mappings mapping ON mapping.id = alias.media_mapping_id
             JOIN movie_version_members member ON member.scope_id = scope.id
                 AND member.media_mapping_id = alias.media_mapping_id
             LEFT JOIN movie_version_groups g ON g.id = member.group_id
             LEFT JOIN movie_version_group_ids ids ON ids.group_id = g.id AND ids.canonical = 1
             WHERE scope.scope_key = ?",
        )
        .bind(viewer)
        .bind(scope_key)
        .fetch_all(&self.pool)
        .await?;
        let groups: Vec<_> = items.iter().filter_map(|(_, group, ..)| *group).collect();
        let shown = self.shown_copies(&groups, Some(viewer)).await?;
        let mut sizes = HashMap::<i64, usize>::new();
        for group in groups {
            *sizes.entry(group).or_default() += 1;
        }
        let items = items.into_iter().map(|(copy, group, id, published)| {
            let seen = SeenItem {
                virtual_media_id: id.as_deref().unwrap_or(&copy).into(),
                active_member_count: group.map_or(1, |group| sizes[&group]),
                ambiguous: group.is_some_and(|group| !shown.contains_key(&group)),
                published,
            };
            (copy.into(), seen)
        });
        Ok(items.collect())
    }

    pub(crate) async fn apply_inventory_update(
        &self,
        scope_key: &str,
        viewer: &str,
        generation: ReconciliationGeneration,
        update: InventoryUpdate,
    ) -> Result<(), sqlx::Error> {
        match update {
            // This proves nothing, and the update would load the whole scope.
            InventoryUpdate::Observations(snapshots)
                if snapshots.iter().all(|s| s.observations.is_empty()) =>
            {
                Ok(true)
            }
            InventoryUpdate::Observations(mut snapshots) => {
                for snapshot in &mut snapshots {
                    snapshot.complete = false;
                }
                let evidence = Evidence {
                    snapshots: &snapshots,
                    prune_missing_sources: false,
                    kinds: &BTreeSet::new(),
                    is_published: false,
                };
                self.reconcile_inventory(scope_key, viewer, generation, evidence)
                    .await
            }
            InventoryUpdate::CompleteInventory(inventory) => {
                let evidence = Evidence {
                    snapshots: &inventory.snapshots,
                    prune_missing_sources: inventory.prune_missing_sources,
                    kinds: &inventory.coverage,
                    is_published: false,
                };
                self.reconcile_inventory(scope_key, viewer, generation, evidence)
                    .await
            }
        }?;
        Ok(())
    }

    /// Let `viewer` read what was published for somebody with the same access,
    /// without listing it again. Returns false, and changes nothing, unless all
    /// of it is still stored.
    pub(crate) async fn adopt_inventory(
        &self,
        scope_key: &str,
        viewer: &str,
        generation: ReconciliationGeneration,
        published: &PublishedInventory,
    ) -> Result<bool, sqlx::Error> {
        if published.kinds.is_empty() {
            return Ok(true);
        }
        let evidence = Evidence {
            snapshots: &published.snapshots,
            prune_missing_sources: published.prune_missing_sources,
            kinds: &published.kinds,
            is_published: true,
        };
        self.reconcile_inventory(scope_key, viewer, generation, evidence)
            .await
    }

    /// The public ID of each copy that `viewer` sees as part of a merged item.
    /// Copies that share a server stay apart, unless they are encodings of one
    /// numbered episode. An item that `home` lists too, with all these
    /// copies, has its ID from there.
    pub(crate) async fn merged_ids(
        &self,
        scope_key: &str,
        home: Option<&str>,
        viewer: &str,
    ) -> Result<HashMap<VirtualItemId, VirtualItemId>, sqlx::Error> {
        let ids = sqlx::query_as::<_, (String, String)>(concat!(
            "WITH shown AS (
                SELECT member.group_id, mapping.id, mapping.virtual_media_id, mapping.server_id
                FROM movie_catalog_scopes scope
                JOIN movie_version_groups g ON g.scope_id = scope.id AND g.published
                JOIN movie_version_members member ON member.group_id = g.id
                JOIN media_mappings mapping ON mapping.id = member.media_mapping_id
                WHERE scope.scope_key = ?1 AND EXISTS (
                    SELECT 1 FROM movie_catalog_seen seen
                    WHERE seen.viewer = ?2 AND seen.scope_id = member.scope_id
                      AND seen.media_mapping_id = member.media_mapping_id)
            )
            SELECT shown.virtual_media_id, COALESCE((
                SELECT listed.virtual_media_id
                FROM shown copy
                JOIN movie_catalog_scopes home ON home.scope_key = ?3
                JOIN movie_version_members member ON member.scope_id = home.id
                    AND member.media_mapping_id = copy.id
                JOIN movie_version_groups g ON g.id = member.group_id AND g.published
                JOIN movie_version_group_ids listed ON listed.group_id = g.id AND listed.canonical = 1
                WHERE copy.group_id = merged.group_id
                GROUP BY g.id HAVING COUNT(*) = merged.copies
            ), ids.virtual_media_id)
            FROM (SELECT group_id, COUNT(*) AS copies FROM shown GROUP BY group_id
                  HAVING COUNT(*) = COUNT(DISTINCT server_id) OR ",
            numbered!("shown.group_id"),
            ") AS merged
            JOIN shown ON shown.group_id = merged.group_id
            JOIN movie_version_group_ids ids ON ids.group_id = merged.group_id AND ids.canonical = 1"
        ))
        .bind(scope_key)
        .bind(viewer)
        .bind(home)
        .fetch_all(&self.pool)
        .await?;
        let ids = ids.into_iter();
        Ok(ids.map(|(id, merged)| (id.into(), merged.into())).collect())
    }

    /// A complete source scan replaces sightings only for the types covered by
    /// the query. Per-type watermarks also fence older full or filtered scans.
    /// Returns false if nothing was done because published items are missing.
    pub(super) async fn reconcile_inventory(
        &self,
        scope_key: &str,
        viewer: &str,
        generation: ReconciliationGeneration,
        evidence: Evidence<'_>,
    ) -> Result<bool, sqlx::Error> {
        let generation = generation.0;
        let complete_types = evidence.kinds;
        let _guard = self.media_version_reconciliation.lock().await;

        // A WAL reader never needs to upgrade its snapshot to a writer.
        // Another process may publish or delete a server in the gap.
        loop {
            let mut plan = self
                .plan_inventory(scope_key, viewer, generation, &evidence)
                .await?;
            if evidence.is_published && plan.changes.is_some() {
                return Ok(false);
            }
            let mut transaction = self.pool.begin().await?;
            let Some(scope_id) =
                Self::claim_inventory(&mut transaction, scope_key, plan.scope.as_ref()).await?
            else {
                transaction.rollback().await?;
                continue;
            };
            let started = std::time::Instant::now();
            if let Some(changes) = &plan.changes {
                Self::apply_members(&mut transaction, scope_id, changes).await?;
            }
            for writes in &mut plan.sources {
                Self::apply_source(&mut transaction, scope_id, complete_types, writes).await?;
            }
            let other_sources =
                Self::apply_reads(&mut transaction, scope_id, viewer, generation, &plan).await?;
            if let Some(changes) = &plan.changes {
                Self::apply_groups(&mut transaction, scope_id, &changes.groups).await?;
            }
            let changed = plan.changes.is_some() || other_sources;
            if changed {
                Self::publish_groups(&mut transaction, scope_id, viewer).await?;
            }
            transaction.commit().await?;
            if changed {
                Self::versions_changed();
            }
            if plan
                .changes
                .as_ref()
                .is_some_and(|changes| changes.groups.joins)
            {
                self.matches.fetch_add(1, Ordering::AcqRel);
            }
            debug!(
                scope_id,
                generation,
                changed,
                changed_members = plan.changes.map_or(0, |changes| changes.members.len()),
                write_ms = started.elapsed().as_millis(),
                "Published media inventory"
            );
            return Ok(true);
        }
    }

    async fn plan_inventory<'a>(
        &self,
        scope_key: &str,
        viewer: &str,
        generation: i64,
        evidence: &Evidence<'a>,
    ) -> Result<InventoryPlan<'a>, sqlx::Error> {
        let Evidence {
            snapshots,
            prune_missing_sources,
            kinds: complete_types,
            is_published,
        } = *evidence;
        let mut reader = self.pool.begin().await?;
        let scope = sqlx::query_as::<_, Scope>(
            "SELECT id, inventory_revision FROM movie_catalog_scopes WHERE scope_key = ?",
        )
        .bind(scope_key)
        .fetch_optional(&mut *reader)
        .await?;
        let scope_id = scope.as_ref().map(|row| row.id);
        let pruned_at: i64 = sqlx::query_scalar(
            "SELECT sources_generation FROM movie_catalog_viewers WHERE viewer = ? AND scope_id = ?",
        )
        .bind(viewer)
        .bind(scope_id)
        .fetch_optional(&mut *reader)
        .await?
        .unwrap_or_default();
        let reads = sqlx::query_as::<_, ReadSource>(
            "SELECT source.source_key, source.id, source.audience, reads.generation
             FROM movie_catalog_viewers viewer
             JOIN movie_catalog_viewer_sources reads ON reads.viewer_id = viewer.id
             JOIN movie_catalog_sources source ON source.id = reads.source_id
             WHERE viewer.viewer = ? AND viewer.scope_id = ?",
        )
        .bind(viewer)
        .bind(scope_id)
        .fetch_all(&mut *reader)
        .await?;

        let own = format!("viewer:{viewer}");
        let mut sources = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots.iter().filter(|_| generation > pruned_at) {
            let seen_at = snapshot.indexed.map_or(generation, |index| index.as_of.0);
            let audience = match snapshot.indexed {
                Some(index) => format!("{:016x}", index.access.audience),
                None => own.clone(),
            };
            let mut kinds: BTreeSet<_> = snapshot.observations.iter().map(|o| o.kind).collect();
            if snapshot.complete || is_published {
                kinds.extend(complete_types);
            }
            let mut read: Vec<_> = reads.iter().collect();
            read.retain(|read| read.source_key == snapshot.source_key);
            let mut stored = Self::load_sources(
                &mut reader,
                scope_id,
                &snapshot.source_key,
                &read,
                &audience,
            )
            .await?;
            read.retain(|read| read.audience != audience);
            let (own, others): (Vec<_>, Vec<_>) =
                read.into_iter().partition(|read| read.audience == own);
            let later = |read: &&ReadSource| read.generation > generation;
            let covers = |read: &ReadSource, generation| {
                let mut stored = stored.iter();
                stored.any(|source| source.id == read.id && source.covers(&kinds, generation))
            };
            let since = snapshot.indexed.and_then(|index| index.access.since);
            let since = since.map_or(0, |since| since.0);
            let outdated = if snapshot.complete || snapshot.indexed.is_some() {
                let newer = |read: &&ReadSource| covers(read, seen_at.max(since));
                others.iter().any(later) || own.iter().any(newer)
            } else {
                others.iter().any(|read| covers(read, generation))
            };
            if outdated || kinds.is_empty() {
                continue;
            }
            let mut replaces = others;
            if !snapshot.complete {
                let indexed = snapshot.indexed.is_some();
                replaces.retain(|read| indexed && read.is_indexed());
            }
            let supplement = own.first().map(|read| (read.id, since));
            let source = stored.iter().position(|source| source.audience == audience);
            let source = source.map(|index| stored.swap_remove(index));
            let source = source.unwrap_or_else(|| Source {
                id: 0,
                audience,
                watermarks: HashMap::new(),
            });
            // An incomplete list leaves no trace of when it was stored.
            let trusted = is_published && !snapshot.complete;
            let mut current = source.id != 0 && (trusted || source.covers(&kinds, seen_at));
            if current && !is_published {
                current = !Self::matches_later(&mut reader, scope_id, snapshot, seen_at).await?;
            }
            sources.push(SourceWrites {
                snapshot,
                current,
                source,
                replaces: replaces.into_iter().map(|read| read.id).collect(),
                supplement,
                generation: seen_at,
                sighted: BTreeSet::new(),
                unseen: Vec::new(),
            });
        }

        // Only a complete, authoritative scope can replace per-member freshness
        // with a single watermark. Partial scans may overlap across sources.
        let full_scope = prune_missing_sources
            && complete_types.len() == MediaKind::ALL.len()
            && snapshots.iter().all(|snapshot| snapshot.complete);
        let prune = full_scope && generation > pruned_at;
        let missing = |key: &str| !snapshots.iter().any(|s| s.source_key == key);
        let unread = reads
            .iter()
            .filter(|read| prune && read.generation <= generation && missing(&read.source_key));
        let unread = unread.map(|read| read.id).collect();
        let changes = if sources.iter().all(|writes| writes.current) {
            None
        } else if is_published {
            Some(Changes::default())
        } else {
            let sources = &mut sources;
            let changes = Self::plan_changes(reader, scope_id, sources, full_scope, complete_types);
            Some(changes.await?)
        };
        Ok(InventoryPlan {
            scope,
            prune,
            sources,
            unread,
            changes,
        })
    }

    /// Whether `snapshot` identifies a season or episode by a show that was not
    /// matched yet when it was stored at `seen_at`.
    async fn matches_later(
        reader: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: Option<i64>,
        snapshot: &MediaCatalogSnapshot,
        seen_at: i64,
    ) -> Result<bool, sqlx::Error> {
        let places = snapshot.observations.iter().filter_map(|item| {
            let place = series_place(&item.aliases)?;
            let id = item.virtual_media_id.normalized().into_string();
            Some((id, place.provider_id.as_str().into()))
        });
        let places: serde_json::Map<_, serde_json::Value> = places.collect();
        if places.is_empty() {
            return Ok(false);
        }
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM json_each(?2) AS item
                -- Else SQLite reads all items for each member.
                CROSS JOIN media_mappings mapping ON mapping.virtual_media_id = item.key
                JOIN movie_version_members member
                    ON member.scope_id = ?1 AND member.media_mapping_id = mapping.id
                WHERE member.aliases_generation = ?3 AND NOT EXISTS (
                    SELECT 1 FROM movie_version_aliases alias
                    WHERE alias.scope_id = ?1 AND alias.media_mapping_id = mapping.id
                      AND alias.provider_id = item.value))",
        )
        .bind(scope_id)
        .bind(serde_json::Value::Object(places).to_string())
        .bind(seen_at)
        .fetch_one(&mut **reader)
        .await
    }

    /// The sources `read` and the one for `audience`, as far as they exist.
    async fn load_sources(
        reader: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: Option<i64>,
        source_key: &str,
        read: &[&ReadSource],
        audience: &str,
    ) -> Result<Vec<Source>, sqlx::Error> {
        let read: Vec<_> = read.iter().map(|read| read.id).collect();
        let rows = sqlx::query_as::<_, (i64, String, Option<String>, Option<i64>)>(
            "SELECT source.id, source.audience, listed.media_kind, listed.committed_generation
             FROM movie_catalog_sources source
             LEFT JOIN movie_catalog_type_generations listed ON listed.source_id = source.id
             WHERE source.scope_id = ? AND source.source_key = ?
               AND (source.audience = ? OR source.id IN (SELECT value FROM json_each(?)))
             ORDER BY source.id",
        )
        .bind(scope_id)
        .bind(source_key)
        .bind(audience)
        .bind(serde_json::json!(read).to_string())
        .fetch_all(&mut **reader)
        .await?;
        let mut sources: Vec<Source> = Vec::new();
        for (id, audience, kind, generation) in rows {
            if sources.last().is_none_or(|source| source.id != id) {
                sources.push(Source {
                    id,
                    audience,
                    watermarks: HashMap::new(),
                });
            }
            if let (Some(source), Some(kind), Some(generation)) =
                (sources.last_mut(), kind, generation)
            {
                source.watermarks.insert(kind, generation);
            }
        }
        Ok(sources)
    }

    /// Work out what the observations change for the scope as a whole.
    async fn plan_changes(
        mut reader: sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: Option<i64>,
        sources: &mut [SourceWrites<'_>],
        full_scope: bool,
        complete_types: &BTreeSet<MediaKind>,
    ) -> Result<Changes, sqlx::Error> {
        let written: Vec<i64> = sources
            .iter()
            .filter(|writes| !writes.current)
            .map(|writes| writes.source.id)
            .collect();
        let mut stored = Self::load_inventory(&mut reader, scope_id, &written).await?;
        let mut observed = HashMap::<i64, (MediaKind, i64, BTreeSet<MediaAlias>)>::new();
        for writes in sources.iter_mut().filter(|writes| !writes.current) {
            let seen_at = writes.generation;
            let observations = writes.snapshot.observations.iter();
            let news = observations
                .filter(|item| {
                    let covered = writes.source.covered(item.kind.as_str());
                    covered < seen_at
                        || (covered == seen_at && series_place(&item.aliases).is_some())
                })
                .collect::<Vec<_>>();
            let mapping_ids = Self::mapping_ids_on_server(
                &mut reader,
                writes.snapshot.server_id,
                news.iter()
                    .map(|item| item.virtual_media_id.normalized().into_string()),
            )
            .await?;
            for observation in news {
                let id = observation.virtual_media_id.normalized();
                let Some(&mapping_id) = mapping_ids.get(id.as_str()) else {
                    continue;
                };
                writes.sighted.insert(mapping_id);
                stored.entry(mapping_id).or_default().active = true;
                let kind = observation.kind;
                let is_child = matches!(kind, MediaKind::Season | MediaKind::Episode);
                let seen_at = if is_child && !writes.snapshot.complete {
                    WITHOUT_SHOWS
                } else {
                    seen_at
                };
                let (_, seen, aliases) = observed
                    .entry(mapping_id)
                    .or_insert_with(|| (kind, seen_at, BTreeSet::new()));
                *seen = seen_at.max(*seen);
                aliases.extend(observation.aliases.iter().cloned());
            }
        }

        let mut changes = Changes::default();
        for (id, (kind, seen_at, incoming)) in observed {
            let old = stored.get_mut(&id).expect("resolved mapping");
            // Its show can be matched after the index listed the item.
            let matched = old.generation == Some(seen_at) && {
                let place = series_place(&incoming);
                let known = series_place(&old.aliases);
                match place {
                    Some(_) => place != known,
                    None => seen_at == WITHOUT_SHOWS && known.is_none(),
                }
            };
            if old.generation >= Some(seen_at) && !matched {
                continue;
            }
            if old.kind.as_deref() == Some(kind.as_str()) && old.aliases == incoming {
                if full_scope {
                    continue;
                }
            } else {
                old.kind = Some(kind.as_str().to_owned());
                old.aliases = incoming;
                old.outdated = true;
            }
            changes.members.push((id, kind, seen_at));
        }
        changes.members.sort_unstable_by_key(|(id, ..)| *id);
        for (id, member) in stored.iter().filter(|(_, member)| member.outdated) {
            if member.generation.is_some() {
                changes.replace_aliases.push(*id);
            }
            let aliases = member.aliases.iter();
            changes.aliases.extend(aliases.map(|a| (*id, a.clone())));
        }
        changes.aliases.sort_unstable_by_key(|(id, _)| *id);
        changes.replace_aliases.sort_unstable();

        // Project the post-commit active set, including sightings from sources
        // missing from a partial response. Never erase a newer observation.
        let all_types = complete_types.len() == MediaKind::ALL.len();
        for writes in sources.iter_mut().filter(|writes| !writes.current) {
            let sightings = sqlx::query_as::<_, (i64, i64)>(
                "SELECT media_mapping_id, generation FROM movie_catalog_sightings WHERE source_id = ?",
            )
            .bind(writes.source.id)
            .fetch_all(&mut *reader)
            .await?;
            let complete = writes.snapshot.complete;
            for (id, seen) in sightings {
                let Some(member) = stored.get_mut(&id) else {
                    continue;
                };
                if writes.sighted.contains(&id) {
                    if complete && all_types || seen >= writes.generation {
                        writes.sighted.remove(&id);
                    }
                } else if complete
                    && seen <= writes.generation
                    && member.kind.as_deref().map_or(all_types, |kind| {
                        MediaKind::parse(kind).is_some_and(|k| complete_types.contains(&k))
                            && writes.source.covered(kind) < writes.generation
                    })
                {
                    writes.unseen.push(id);
                    continue;
                }
                member.active = true;
            }
        }
        let historical_groups = Self::group_history(&mut reader, scope_id).await?;
        reader.commit().await?;
        // Release the WAL snapshot and the connection before CPU-heavy grouping.
        changes.groups =
            tokio::task::spawn_blocking(move || Self::plan_groups(historical_groups, stored))
                .await
                .map_err(|_| sqlx::Error::WorkerCrashed)?;
        Ok(changes)
    }

    async fn apply_members(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        changes: &Changes,
    ) -> Result<(), sqlx::Error> {
        Self::insert_batches(
            transaction,
            "INSERT INTO movie_version_members \
             (scope_id, media_mapping_id, aliases_generation, media_kind) ",
            &changes.members,
            |mut row, (mapping_id, kind, generation)| {
                row.push_bind(scope_id)
                    .push_bind(*mapping_id)
                    .push_bind(*generation)
                    .push_bind(kind.as_str());
            },
            " ON CONFLICT (scope_id, media_mapping_id) DO UPDATE SET \
                aliases_generation = excluded.aliases_generation, \
                media_kind = excluded.media_kind \
             WHERE movie_version_members.aliases_generation < excluded.aliases_generation",
        )
        .await?;
        Self::execute_batches(
            transaction,
            "DELETE FROM movie_version_aliases
             WHERE scope_id = ?1 AND media_mapping_id IN (SELECT value FROM json_each(?2))",
            scope_id,
            &changes.replace_aliases,
        )
        .await?;
        Self::insert_batches(
            transaction,
            "INSERT INTO movie_version_aliases (scope_id, media_mapping_id, provider, provider_id) ",
            &changes.aliases,
            |mut row, (mapping_id, alias)| {
                row.push_bind(scope_id)
                    .push_bind(*mapping_id)
                    .push_bind(alias.storage_provider())
                    .push_bind(&alias.provider_id);
            },
            "",
        )
        .await
    }

    async fn apply_source(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        complete_types: &BTreeSet<MediaKind>,
        writes: &mut SourceWrites<'_>,
    ) -> Result<(), sqlx::Error> {
        if writes.current {
            return Ok(());
        }
        let SourceWrites {
            snapshot,
            source,
            generation,
            ..
        } = writes;
        source.id = sqlx::query_scalar(
            "INSERT INTO movie_catalog_sources (scope_id, source_key, audience, server_id)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (scope_id, source_key, audience) DO UPDATE SET server_id = excluded.server_id
             RETURNING id",
        )
        .bind(scope_id)
        .bind(&snapshot.source_key)
        .bind(&source.audience)
        .bind(snapshot.server_id.as_i64())
        .fetch_one(&mut **transaction)
        .await?;
        let source_id = source.id;
        let all_types = complete_types.len() == MediaKind::ALL.len();
        // A complete source advances its own watermarks below. Only
        // partial sightings need an individual fence against late deletes.
        let on_conflict = if snapshot.complete && all_types {
            " ON CONFLICT (source_id, media_mapping_id) DO NOTHING"
        } else {
            " ON CONFLICT (source_id, media_mapping_id) DO UPDATE SET
              generation = excluded.generation WHERE generation < excluded.generation"
        };
        Self::insert_batches(
            transaction,
            "INSERT INTO movie_catalog_sightings (source_id, media_mapping_id, generation) ",
            &writes.sighted.iter().copied().collect::<Vec<_>>(),
            |mut row, mapping_id| {
                row.push_bind(source_id)
                    .push_bind(*mapping_id)
                    .push_bind(*generation);
            },
            on_conflict,
        )
        .await?;
        if !snapshot.complete {
            return Ok(());
        }
        for chunk in writes.unseen.chunks(BATCH_ROWS) {
            sqlx::query(
                "DELETE FROM movie_catalog_sightings WHERE source_id = ? AND generation <= ?
                 AND media_mapping_id IN (SELECT value FROM json_each(?))",
            )
            .bind(source_id)
            .bind(*generation)
            .bind(serde_json::json!(chunk).to_string())
            .execute(&mut **transaction)
            .await?;
        }
        for kind in complete_types {
            sqlx::query("INSERT INTO movie_catalog_type_generations (source_id, media_kind, committed_generation) VALUES (?, ?, ?) ON CONFLICT(source_id, media_kind) DO UPDATE SET committed_generation = MAX(committed_generation, excluded.committed_generation)")
                .bind(source_id)
                .bind(kind.as_str())
                .bind(*generation)
                .execute(&mut **transaction)
                .await?;
        }
        Ok(())
    }

    /// Point the viewer at the sources of `plan`. Returns whether they are other
    /// ones than before. A source that nobody reads any more deletes itself.
    async fn apply_reads(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        viewer: &str,
        generation: i64,
        plan: &InventoryPlan<'_>,
    ) -> Result<bool, sqlx::Error> {
        let viewer_id: i64 = sqlx::query_scalar(
            "INSERT INTO movie_catalog_viewers (viewer, scope_id, sources_generation)
             VALUES (?, ?, ?)
             ON CONFLICT (viewer, scope_id) DO UPDATE SET
                 sources_generation = MAX(sources_generation, excluded.sources_generation)
             RETURNING id",
        )
        .bind(viewer)
        .bind(scope_id)
        .bind(if plan.prune { generation } else { 0 })
        .fetch_one(&mut **transaction)
        .await?;
        let mut unread = plan.unread.clone();
        let mut changed = false;
        for writes in &plan.sources {
            let source_id = writes.source.id;
            let read_before: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM movie_catalog_viewer_sources
                                WHERE viewer_id = ? AND source_id = ?)",
            )
            .bind(viewer_id)
            .bind(source_id)
            .fetch_one(&mut **transaction)
            .await?;
            changed |= !read_before;
            sqlx::query(
                "INSERT INTO movie_catalog_viewer_sources (viewer_id, source_id, generation)
                 VALUES (?, ?, ?)
                 ON CONFLICT (viewer_id, source_id) DO UPDATE SET
                     generation = MAX(generation, excluded.generation)",
            )
            .bind(viewer_id)
            .bind(source_id)
            .bind(generation)
            .execute(&mut **transaction)
            .await?;
            if let Some((own, since)) = writes.supplement {
                let (known, empty) =
                    Self::drop_known(transaction, scope_id, own, source_id, since).await?;
                changed |= known;
                unread.extend(empty.then_some(own));
            }
            for replaced in &writes.replaces {
                // The backend was only asked for some kinds of items. Keep the
                // others in the viewer's own source. One of the index is
                // complete, and what is not in there can be hidden.
                if writes.snapshot.indexed.is_none() {
                    Self::keep_unlisted(transaction, scope_id, *replaced, source_id).await?;
                }
                unread.push(*replaced);
            }
        }
        Self::execute_batches(
            transaction,
            "DELETE FROM movie_catalog_viewer_sources
             WHERE viewer_id = ?1 AND source_id IN (SELECT value FROM json_each(?2))",
            viewer_id,
            &unread,
        )
        .await?;
        Ok(changed || !unread.is_empty())
    }

    /// Copy what `source` lists of kinds that `into` never listed, or saw later.
    async fn keep_unlisted(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        source: i64,
        into: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO movie_catalog_sightings
             SELECT ?1, seen.media_mapping_id, seen.generation
             FROM movie_catalog_sightings seen
             JOIN movie_version_members member ON member.scope_id = ?3
                 AND member.media_mapping_id = seen.media_mapping_id
             WHERE seen.source_id = ?2 AND NOT EXISTS (
                 SELECT 1 FROM movie_catalog_type_generations listed
                 WHERE listed.source_id = ?1 AND listed.media_kind = member.media_kind
                   AND listed.committed_generation >= seen.generation)
             ON CONFLICT (source_id, media_mapping_id) DO UPDATE SET
                 generation = MAX(generation, excluded.generation)",
        )
        .bind(into)
        .bind(source)
        .bind(scope_id)
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    /// Remove from a viewer's `own` source what is from before `since` and what
    /// `index` knows better. Returns whether that was anything, and whether
    /// nothing is left.
    async fn drop_known(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        own: i64,
        index: i64,
        since: i64,
    ) -> Result<(bool, bool), sqlx::Error> {
        let known = sqlx::query(
            "DELETE FROM movie_catalog_sightings AS seen
             WHERE seen.source_id = ?1 AND (seen.generation < ?4 OR EXISTS (
                 SELECT 1 FROM movie_version_members member
                 JOIN movie_catalog_type_generations listed
                     ON listed.source_id = ?2 AND listed.media_kind = member.media_kind
                 WHERE member.scope_id = ?3 AND member.media_mapping_id = seen.media_mapping_id
                   AND listed.committed_generation >= seen.generation))",
        );
        let known = known.bind(own).bind(index).bind(scope_id).bind(since);
        let known = known.execute(&mut **transaction).await?.rows_affected() > 0;
        sqlx::query(
            "DELETE FROM movie_catalog_type_generations AS mine
             WHERE mine.source_id = ?1 AND (mine.committed_generation < ?3 OR EXISTS (
                 SELECT 1 FROM movie_catalog_type_generations listed
                 WHERE listed.source_id = ?2 AND listed.media_kind = mine.media_kind
                   AND listed.committed_generation >= mine.committed_generation))",
        )
        .bind(own)
        .bind(index)
        .bind(since)
        .execute(&mut **transaction)
        .await?;
        let left = "SELECT EXISTS (SELECT 1 FROM movie_catalog_sightings WHERE source_id = ?)";
        let left: bool = sqlx::query_scalar(left)
            .bind(own)
            .fetch_one(&mut **transaction)
            .await?;
        Ok((known, !left))
    }

    /// From now on, the IDs of the groups that `viewer` sees as one item are in use.
    async fn publish_groups(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        viewer: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(concat!(
            "UPDATE movie_version_groups AS g SET published = 1
             WHERE g.scope_id = ?1 AND NOT g.published AND (
                 SELECT COUNT(*) > 1 AND (COUNT(*) = COUNT(DISTINCT mapping.server_id) OR ",
            numbered!("g.id"),
            ")
                 FROM movie_version_members member
                 JOIN media_mappings mapping ON mapping.id = member.media_mapping_id
                 WHERE member.group_id = g.id AND EXISTS (
                     SELECT 1 FROM movie_catalog_seen seen
                     WHERE seen.viewer = ?2 AND seen.scope_id = ?1
                       AND seen.media_mapping_id = member.media_mapping_id))"
        ))
        .bind(scope_id)
        .bind(viewer)
        .execute(&mut **transaction)
        .await?;
        Ok(())
    }

    /// Runs `sql` per batch of `rows`, with `scope_id` as `?1` and the batch as
    /// a JSON array in `?2`. One prepared statement serves every batch size.
    async fn execute_batches<T: serde::Serialize>(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        sql: &'static str,
        scope_id: i64,
        rows: &[T],
    ) -> Result<(), sqlx::Error> {
        for chunk in rows.chunks(BATCH_ROWS) {
            sqlx::query(sql)
                .bind(scope_id)
                .bind(serde_json::json!(chunk).to_string())
                .execute(&mut **transaction)
                .await?;
        }
        Ok(())
    }

    /// Runs `insert` per batch of `rows`. `bind` adds the values of one row.
    async fn insert_batches<T>(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        insert: &str,
        rows: &[T],
        bind: impl Fn(sqlx::query_builder::Separated<'_, sqlx::Sqlite, &'static str>, &T),
        on_conflict: &str,
    ) -> Result<(), sqlx::Error> {
        for chunk in rows.chunks(BATCH_ROWS) {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(insert);
            query.push_values(chunk, &bind).push(on_conflict);
            query
                .build()
                .persistent(chunk.len() == BATCH_ROWS)
                .execute(&mut **transaction)
                .await?;
        }
        Ok(())
    }

    async fn claim_inventory(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        key: &str,
        scope: Option<&Scope>,
    ) -> Result<Option<i64>, sqlx::Error> {
        let claim = match scope {
            Some(scope) => sqlx::query_scalar(
                "UPDATE movie_catalog_scopes SET inventory_revision = inventory_revision + 1
                 WHERE id = ? AND inventory_revision = ? RETURNING id",
            )
            .bind(scope.id)
            .bind(scope.inventory_revision),
            None => sqlx::query_scalar(
                "INSERT INTO movie_catalog_scopes (scope_key, inventory_revision)
                 VALUES (?, 1) ON CONFLICT(scope_key) DO NOTHING RETURNING id",
            )
            .bind(key),
        };
        claim.fetch_optional(&mut **tx).await
    }

    /// The members of a scope. Those that a source other than `written` lists
    /// are active.
    async fn load_inventory(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: Option<i64>,
        written: &[i64],
    ) -> Result<HashMap<i64, Member>, sqlx::Error> {
        let rows = sqlx::query_as::<_, (i64, Option<i64>, i64, Option<String>, bool)>(
            "SELECT member.media_mapping_id, member.group_id, member.aliases_generation,
                    member.media_kind, EXISTS (
                        SELECT 1 FROM movie_catalog_sightings sighting
                        JOIN movie_catalog_sources source ON source.id = sighting.source_id
                        WHERE sighting.media_mapping_id = member.media_mapping_id
                          AND source.scope_id = member.scope_id
                          AND source.id NOT IN (SELECT value FROM json_each(?2)))
             FROM movie_version_members member WHERE member.scope_id = ?1",
        )
        .bind(scope_id)
        .bind(serde_json::json!(written).to_string())
        .fetch_all(&mut **tx)
        .await?;
        let mut stored = HashMap::with_capacity(rows.len());
        for (id, group_id, generation, kind, active) in rows {
            stored.insert(
                id,
                Member {
                    group_id,
                    kind,
                    generation: Some(generation),
                    active,
                    ..Member::default()
                },
            );
        }
        let rows = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT media_mapping_id, provider, provider_id
             FROM movie_version_aliases WHERE scope_id = ?",
        )
        .bind(scope_id)
        .fetch_all(&mut **tx)
        .await?;
        let mut aliases = Vec::with_capacity(rows.len());
        for (id, provider, value) in rows {
            aliases.extend(MediaAlias::parse_storage(&provider, &value).map(|alias| (id, alias)));
        }
        let renamed = Self::renamed_series(tx, &aliases).await?;
        for (id, mut alias) in aliases {
            let Some(member) = stored.get_mut(&id) else {
                continue;
            };
            if let Some(series) = alias.series_id().and_then(|series| renamed.get(series)) {
                alias = alias.in_series(series);
                member.outdated = true;
            }
            member.aliases.insert(alias);
        }
        Ok(stored)
    }

    /// Seasons and episodes are identified by their merged show. Shows that were
    /// merged since have another ID now: these, by the one in `aliases`.
    async fn renamed_series(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        aliases: &[(i64, MediaAlias)],
    ) -> Result<HashMap<String, String>, sqlx::Error> {
        let series: HashSet<_> = aliases
            .iter()
            .filter_map(|(_, alias)| alias.series_id())
            .collect();
        let renamed = sqlx::query_as(
            "SELECT old.virtual_media_id, current.virtual_media_id
             FROM json_each(?) AS series
             CROSS JOIN movie_version_group_ids old ON old.virtual_media_id = series.value
             JOIN movie_version_group_ids current ON current.group_id = old.group_id
             WHERE old.canonical = 0 AND current.canonical = 1",
        );
        let renamed = renamed.bind(serde_json::json!(series).to_string());
        Ok(renamed.fetch_all(&mut **tx).await?.into_iter().collect())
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
            // With the plus, SQLite looks up the IDs instead of reading all there is
            // of the server.
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT virtual_media_id, id FROM media_mappings WHERE +server_id = ",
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

    /// The groups by the aliases of their copies, including former ones.
    async fn group_history(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: Option<i64>,
    ) -> Result<HashMap<MediaAlias, i64>, sqlx::Error> {
        let rows = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT group_id, provider, provider_id FROM movie_version_group_aliases WHERE scope_id = ?",
        )
        .bind(scope_id)
        .fetch_all(&mut **transaction)
        .await?;
        let groups = rows.into_iter().filter_map(|(id, provider, value)| {
            Some((MediaAlias::parse_storage(&provider, &value)?, id))
        });
        Ok(groups.collect())
    }

    fn plan_groups(
        historical_groups: HashMap<MediaAlias, i64>,
        stored: HashMap<i64, Member>,
    ) -> GroupPlan {
        let mut plan = GroupPlan::default();
        let mut members = Vec::new();
        for (id, member) in stored.into_iter().filter(|(_, member)| member.active) {
            if !member.aliases.is_empty() {
                members.push((id, member));
            } else if member.group_id.is_some() {
                plan.clear.push(id);
            }
        }
        let mut sets = DisjointSets::new(members.len());
        let mut alias_owners = HashMap::new();
        for (index, (_, member)) in members.iter().enumerate() {
            for alias in &member.aliases {
                if let Some(owner) = alias_owners.insert(alias, index) {
                    sets.union(owner, index);
                }
            }
        }
        drop(alias_owners);
        let mut components = HashMap::<usize, Vec<&(i64, Member)>>::new();
        for (index, member) in members.iter().enumerate() {
            components.entry(sets.find(index)).or_default().push(member);
        }
        let mut components = components.into_values().collect::<Vec<_>>();
        components.sort_by_cached_key(|component| component.iter().map(|(id, _)| *id).min());

        let component_groups = components
            .iter()
            .map(|component| {
                let current = component.iter().filter_map(|(_, member)| member.group_id);
                let aliases = component.iter().flat_map(|(_, member)| &member.aliases);
                let former = aliases.filter_map(|alias| historical_groups.get(alias).copied());
                current.chain(former).collect::<BTreeSet<_>>()
            })
            .collect::<Vec<_>>();

        let mut alias_counts = HashMap::<i64, usize>::new();
        for id in historical_groups.values() {
            *alias_counts.entry(*id).or_default() += 1;
        }
        let mut group_components = HashMap::<i64, usize>::new();
        for id in component_groups.iter().flatten() {
            *group_components.entry(*id).or_default() += 1;
        }

        for (component, groups) in components.into_iter().zip(component_groups) {
            // Copies that turned out to be different titles leave their group:
            // its ID could mean any of them. Of the others, the first survives.
            let mut unsplit = groups
                .iter()
                .copied()
                .filter(|id| group_components[id] == 1);
            let Some(group_id) = unsplit.next() else {
                plan.reset_aliases.extend(&groups);
                let attached = component.iter().filter(|(_, m)| m.group_id.is_some());
                plan.clear.extend(attached.map(|(id, _)| *id));
                // A title with a single copy keeps the ID of that.
                if component.len() > 1 {
                    let known = component.iter().filter(|(_, m)| m.generation.is_some());
                    plan.joins |= known.count() > 1;
                    let ids = component.iter().map(|(id, _)| *id);
                    plan.new_groups.push(ids.collect());
                }
                continue;
            };
            let merged = unsplit.collect::<Vec<_>>();
            let aliases = component
                .iter()
                .flat_map(|(_, member)| &member.aliases)
                .collect::<BTreeSet<_>>();
            if groups.len() > 1
                || alias_counts.get(&group_id) != Some(&aliases.len())
                || aliases
                    .iter()
                    .any(|alias| historical_groups.get(*alias) != Some(&group_id))
            {
                // Replace every alias of these groups, so the inserts cannot conflict.
                plan.reset_aliases.extend(&groups);
                let aliases = aliases.into_iter().cloned();
                plan.aliases.extend(aliases.map(|alias| (group_id, alias)));
            }
            for (id, member) in component {
                if member.group_id != Some(group_id) {
                    if member.group_id.is_some() {
                        plan.clear.push(*id);
                    }
                    plan.joins |= member.generation.is_some();
                    plan.attach.push((*id, group_id));
                }
            }
            if !merged.is_empty() {
                plan.joins = true;
                plan.merges.push((group_id, merged));
            }
        }
        plan
    }

    async fn apply_groups(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        plan: &GroupPlan,
    ) -> Result<(), sqlx::Error> {
        // Routes reference the member's current group, so drop them first.
        for sql in [
            "DELETE FROM movie_version_sources
             WHERE scope_id = ?1 AND member_mapping_id IN (SELECT value FROM json_each(?2))",
            "UPDATE movie_version_members SET group_id = NULL
             WHERE scope_id = ?1 AND media_mapping_id IN (SELECT value FROM json_each(?2))",
        ] {
            Self::execute_batches(transaction, sql, scope_id, &plan.clear).await?;
        }
        for (group_id, merged) in &plan.merges {
            for sql in [
                "UPDATE movie_version_group_ids SET canonical = 0, group_id = ?1
                 WHERE group_id IN (SELECT value FROM json_each(?2))",
                "DELETE FROM movie_version_sources
                 WHERE group_id != ?1 AND group_id IN (SELECT value FROM json_each(?2))",
                "UPDATE movie_version_members SET group_id = ?1
                 WHERE group_id IN (SELECT value FROM json_each(?2))",
                "DELETE FROM movie_version_groups
                 WHERE id != ?1 AND id IN (SELECT value FROM json_each(?2))",
            ] {
                Self::execute_batches(transaction, sql, *group_id, merged).await?;
            }
        }
        Self::execute_batches(transaction, ATTACH_MEMBERS, scope_id, &plan.attach).await?;
        Self::execute_batches(
            transaction,
            "DELETE FROM movie_version_group_aliases INDEXED BY idx_movie_version_group_aliases_group
             WHERE group_id IN (SELECT value FROM json_each(?2)) AND scope_id = ?1",
            scope_id,
            &plan.reset_aliases,
        )
        .await?;
        Self::insert_batches(
            transaction,
            "INSERT INTO movie_version_group_aliases (scope_id, group_id, provider, provider_id) ",
            &plan.aliases,
            |mut row, (group_id, alias)| {
                row.push_bind(scope_id)
                    .push_bind(*group_id)
                    .push_bind(alias.storage_provider())
                    .push_bind(&alias.provider_id);
            },
            "",
        )
        .await?;
        for groups in plan.new_groups.chunks(BATCH_ROWS) {
            Self::insert_groups(transaction, scope_id, groups).await?;
        }
        Ok(())
    }

    async fn insert_groups(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        scope_id: i64,
        batch: &[Vec<i64>],
    ) -> Result<(), sqlx::Error> {
        // The new groups are interchangeable until paired with members here.
        // No assumption about RETURNING order or consecutive row IDs.
        let mut insert =
            sqlx::QueryBuilder::<sqlx::Sqlite>::new("INSERT INTO movie_version_groups (scope_id) ");
        insert.push_values(batch, |mut row, _| {
            row.push_bind(scope_id);
        });
        let groups = insert
            .push(" RETURNING id")
            .build_query_scalar::<i64>()
            .persistent(batch.len() == BATCH_ROWS)
            .fetch_all(&mut **transaction)
            .await?;
        let mut ids = Vec::with_capacity(batch.len());
        let mut rows = Vec::with_capacity(batch.len());
        for (members, id) in batch.iter().zip(groups) {
            ids.push((generate_token(), id));
            rows.extend(members.iter().map(|mapping| (*mapping, id)));
        }
        sqlx::query(
            "INSERT INTO movie_version_group_ids (virtual_media_id, group_id)
             SELECT value->>0, value->>1 FROM json_each(?)",
        )
        .bind(serde_json::json!(ids).to_string())
        .execute(&mut **transaction)
        .await?;
        let rows = serde_json::json!(rows).to_string();
        sqlx::query(ATTACH_MEMBERS)
            .bind(scope_id)
            .bind(&rows)
            .execute(&mut **transaction)
            .await?;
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
}

/// Points each `(mapping_id, group_id)` row of `?2` at its group. An upsert looks
/// every member up by its key, where an update may scan the scope for each row.
const ATTACH_MEMBERS: &str =
    "INSERT INTO movie_version_members (scope_id, media_mapping_id, group_id)
     SELECT ?1, value->>0, value->>1 FROM json_each(?2) WHERE true
     ON CONFLICT (scope_id, media_mapping_id) DO UPDATE SET group_id = excluded.group_id";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stored_items_that_become_one_are_joined() {
        let member = |group_id, generation| Member {
            group_id,
            generation,
            active: true,
            aliases: [MediaAlias {
                provider: jellyswarrm_media::MediaProvider::Tmdb,
                kind: MediaKind::Movie,
                provider_id: "42".into(),
            }]
            .into(),
            ..Member::default()
        };
        let stored = |group| member(group, Some(1));
        let new = || member(None, None);
        for (members, joins) in [
            // First listed together, or a copy of something that is listed.
            (vec![new(), new()], false),
            (vec![stored(None), new()], false),
            (vec![stored(Some(1)), stored(Some(1)), new()], false),
            // Listed apart before.
            (vec![stored(None), stored(None)], true),
            (vec![stored(Some(1)), stored(None)], true),
            (vec![stored(Some(1)), stored(Some(2))], true),
        ] {
            let members = (0..).zip(members).collect();
            let plan = MediaStorageService::plan_groups(HashMap::new(), members);
            assert_eq!(plan.joins, joins);
        }
    }
}
