//! Collect the rows of a listing from its sources, and merge copies of the
//! same media. Item payloads go to the item store as their page arrives; what
//! stays here is only what ordering and merging need. Rows whose public form
//! differs from the backend's are loaded again, rewritten and stored anew.
use super::{
    build::finish,
    fetch::{fetch_rows, FetchMode, FetchedCatalog, FetchedServerItems},
    library_resolution::CatalogFetchTarget,
    media_reconciliation::{
        complete_playback_window, inventory_update, keep_furthest_episode_per_series,
        series_parent, show_catalog_aliases, source_key,
    },
    postprocessing::interleave_sources,
    request_policy::CatalogRequestPolicy,
    scan::FetchOutcome,
    snapshots::{SnapshotBody, SnapshotResponse},
};
use crate::{
    application::{
        blocking, details::sources::navigation_links, error::ApplicationError,
        media_services::MediaServices, request::input::OperationRequest,
    },
    media::{
        grouping::{duplicate_key, MediaDedupPlan, TaggedMediaItem},
        storage::{InventoryUpdate, MediaCatalogSnapshot},
    },
    servers::storage::Server,
};
use jellyswarrm_catalog::{
    CatalogEndpoint, CatalogItem, ItemNamePolicy, ItemStore, PageRecords, PreparedItems, SortKey,
    StoredListing,
};
use jellyswarrm_media::{
    BaseItemKind, ItemsResponseVariants, MediaAlias, MediaItem, MediaKind, MediaObservation,
    UserData, VirtualItemId,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

/// How a listing reads the pages of its sources.
pub(super) struct RowReader {
    pub(super) policy: Arc<CatalogRequestPolicy>,
    pub(super) names: ItemNamePolicy,
    /// `None` for listings that show their sources side by side.
    pub(super) merging: Option<Merging>,
}

pub(super) struct Merging {
    /// Whether copies become one item. Otherwise they are only labelled.
    pub(super) deduplicate: bool,
    /// The merged show whose seasons or episodes these are.
    pub(super) series_group: Option<String>,
}

/// One page as [`RowReader::read`] leaves it.
pub(super) struct Page {
    keys: Vec<SortKey>,
    items: PreparedItems,
    facts: Facts,
}

impl RowReader {
    /// Runs on the page's own task. `records` identifies items shared between
    /// viewers. Merged listings store their rows by content instead, which no
    /// later scan replaces.
    pub(super) fn read(
        &self,
        store: &ItemStore,
        server: &str,
        page: ItemsResponseVariants,
        records: Option<PageRecords>,
    ) -> Result<Page, ApplicationError> {
        let mut items = page.into_items();
        let sort = &self.policy.sort;
        let keys = items
            .iter()
            .map(|item| match self.policy.search {
                Some(_) => sort.indexed_key(item, None),
                None => sort.key(item),
            })
            .collect();
        let facts = self
            .merging
            .as_ref()
            .map(|merging| merging.facts(&mut items, &self.policy));
        let records = records.filter(|_| facts.is_none());
        let items = store.prepare(items, records, |item| self.names.renamed(item, server))?;
        Ok(Page {
            keys,
            items,
            facts: facts.unwrap_or_default(),
        })
    }
}

struct Row {
    id: VirtualItemId,
    kind: Option<MediaKind>,
    series: Option<VirtualItemId>,
    aliases: BTreeSet<MediaAlias>,
    fallback: String,
    /// The public form differs from the stored one.
    rewrite: bool,
    /// Passes the client's playback filters.
    shown: bool,
}

/// What merging needs to know of the rows, besides their stored payload.
#[derive(Default)]
struct Facts {
    rows: Vec<Row>,
    /// Rows by the parents they link to.
    links: HashMap<VirtualItemId, Vec<usize>>,
    resumes: Vec<(VirtualItemId, UserData)>,
}

impl Merging {
    fn facts(&self, items: &mut [MediaItem], policy: &CatalogRequestPolicy) -> Facts {
        let group = self.series_group.as_deref();
        let resume = policy.endpoint() == CatalogEndpoint::Resume;
        let follows_playback =
            resume || (policy.endpoint() == CatalogEndpoint::Items && policy.search.is_some());
        let mut facts = Facts::default();
        for (position, item) in items.iter_mut().enumerate() {
            let id = VirtualItemId::from(item.id.as_str());
            if let Some(data) = item
                .user_data
                .as_ref()
                .filter(|data| follows_playback && (resume || data.playback_position_ticks > 0))
            {
                facts.resumes.push((id.clone(), data.clone()));
            }
            let aliases = if self.deduplicate {
                show_catalog_aliases(item, group, &HashMap::new())
            } else {
                BTreeSet::new()
            };
            facts.rows.push(Row {
                id,
                kind: MediaKind::from_item_kind(&item.item_type),
                series: series_parent(item)
                    .filter(|_| self.deduplicate && group.is_none())
                    .map(|id| VirtualItemId::from(id).normalized()),
                fallback: if aliases.is_empty() {
                    duplicate_key(item)
                } else {
                    String::new()
                },
                aliases,
                rewrite: false,
                shown: policy.matches_playback(item),
            });
            if self.deduplicate || group.is_some() {
                for id in navigation_links([item]) {
                    facts
                        .links
                        .entry(VirtualItemId::from(id.as_str()).normalized())
                        .or_default()
                        .push(position);
                }
            }
        }
        facts
    }
}

/// The rows of one source, in its order.
pub(super) struct Source {
    pub(super) server: Server,
    pub(super) listing: StoredListing,
    pub(super) keys: Vec<SortKey>,
    facts: Facts,
}

impl Source {
    pub(super) fn new(server: Server, listing: StoredListing) -> Self {
        Self {
            server,
            listing,
            keys: Vec::new(),
            facts: Facts::default(),
        }
    }

    pub(super) fn extend(&mut self, page: Page) {
        let start = self.keys.len();
        self.keys.extend(page.keys);
        self.listing.extend_prepared(page.items);
        self.facts.rows.extend(page.facts.rows);
        self.facts.resumes.extend(page.facts.resumes);
        for (id, positions) in page.facts.links {
            self.facts
                .links
                .entry(id)
                .or_default()
                .extend(positions.into_iter().map(|position| start + position));
        }
    }

    /// The media a playback feed lists: its items, or for Next Up their shows.
    pub(super) fn listed(&self, shows: bool) -> impl Iterator<Item = VirtualItemId> + '_ {
        self.facts.rows.iter().filter_map(move |row| {
            if shows {
                row.series.clone()
            } else {
                Some(row.id.normalized())
            }
        })
    }
}

impl FetchedServerItems<Source> {
    /// What this source proves about the inventory. Only a scan of this
    /// generation may change storage; reused rows still take part in ordering
    /// and merging.
    fn observations(&self, series_only: bool, complete: bool) -> Option<MediaCatalogSnapshot> {
        if self.outcome == FetchOutcome::Reused {
            return None;
        }
        let source = &self.server_items;
        Some(MediaCatalogSnapshot {
            source_key: source_key(source.server.id, self.source_parent_id.as_ref()),
            server_id: source.server.id,
            complete: complete && self.outcome == FetchOutcome::Complete,
            observations: source
                .facts
                .rows
                .iter()
                .filter_map(|row| {
                    let kind = row.kind?;
                    (!series_only || kind == MediaKind::Series).then(|| MediaObservation {
                        kind,
                        virtual_media_id: row.id.clone(),
                        aliases: row.aliases.clone(),
                    })
                })
                .collect(),
        })
    }
}

/// Merge the rows of `targets` under the identities published for `scope`.
pub(super) async fn build(
    state: &MediaServices,
    request: OperationRequest,
    scope: String,
    targets: Vec<CatalogFetchTarget>,
    failures: usize,
    series_group: Option<String>,
    mut policy: CatalogRequestPolicy,
) -> Result<SnapshotResponse, ApplicationError> {
    let storage = &state.media_storage;
    let deduplicate = state.deduplicate_media_enabled().await;
    policy.reconcile_playback = deduplicate;
    // Taken before the scan, so a scan that started later wins.
    let generation = if deduplicate {
        Some(
            storage
                .begin_media_reconciliation()
                .await
                .map_err(ApplicationError::Storage)?,
        )
    } else {
        None
    };
    let endpoint = policy.endpoint();
    let feed = matches!(endpoint, CatalogEndpoint::Resume | CatalogEndpoint::NextUp);
    let mode = if series_group.is_some() {
        FetchMode::Show
    } else {
        FetchMode::VirtualLibrary
    };
    let policy = Arc::new(policy);
    let reader = Arc::new(RowReader {
        policy: policy.clone(),
        names: ItemNamePolicy::Preserve,
        merging: Some(Merging {
            deduplicate,
            series_group: series_group.clone(),
        }),
    });
    let FetchedCatalog {
        server_items: mut sources,
        response_shape,
        mut report,
    } = fetch_rows(
        state,
        &request.original_request,
        targets,
        mode,
        failures,
        &reader,
    )
    .await?;
    if feed && deduplicate && policy.is_upstream_window() {
        complete_playback_window(state, &request, &reader, &mut sources, &mut report).await?;
    }
    observe_playback(state, &request, endpoint, &mut sources).await;

    let viewer = request.context.viewer_key().to_owned();
    let mut stable = HashMap::new();
    if let Some(generation) = generation {
        sources = match_shows(state, sources, &scope, generation, &viewer).await?;
        let authoritative = !policy.inventory_types.is_empty();
        let observations = sources
            .iter()
            .filter_map(|source| source.observations(false, authoritative))
            .collect();
        let update = inventory_update(authoritative, &report, observations, &policy)?;
        stable = storage
            .apply_inventory_update(&scope, generation, update)
            .await
            .map_err(ApplicationError::Storage)?;
    }
    // The update can publish new shows and seasons, so resolve links after it.
    let links = sources
        .iter()
        .flat_map(|source| source.server_items.facts.links.keys().cloned())
        .collect();
    let parents = storage
        .media_parent_groups(links, &viewer, Some(&scope))
        .await
        .map_err(ApplicationError::Storage)?;
    // A copy's episode ID collapses to a different public ID. Find the queue
    // anchor among the episodes this viewer just merged.
    let mut start_id = policy.episode_start_id.clone();
    if let Some(id) = &start_id {
        let merged = storage
            .get_media_parent_group_id_for_scope(&id.as_str().into(), &viewer, Some(&scope))
            .await
            .map_err(ApplicationError::Storage)?;
        start_id = merged.map(VirtualItemId::into_string).or(start_id);
    }

    let listing = StoredListing::new(state.catalog_snapshots.item_store());
    blocking(move || {
        let merge = Merge {
            policy: &policy,
            stable: &stable,
            parents: &parents,
            series_group: series_group.as_deref(),
            whole_feed: deduplicate && endpoint == CatalogEndpoint::NextUp,
        };
        let (listing, order) = merge.rows(listing, sources)?;
        Ok(SnapshotResponse {
            response: SnapshotBody::Stored(finish(
                listing,
                order,
                &policy,
                start_id.as_deref(),
                response_shape,
                None,
            )),
            report,
        })
    })
    .await?
}

/// Jellyfin owns progress. Rebuild routing after a restart or playback outside
/// this proxy, before the merge replaces member IDs.
async fn observe_playback(
    state: &MediaServices,
    request: &OperationRequest,
    endpoint: CatalogEndpoint,
    sources: &mut [FetchedServerItems<Source>],
) {
    if endpoint == CatalogEndpoint::Resume {
        if let Some(scope) = request.context.access_scope() {
            state.catalog_snapshots.resume_scanned(scope.user_id());
        }
    }
    for source in sources {
        let source = &mut source.server_items;
        let resumes = std::mem::take(&mut source.facts.resumes);
        let Ok(target) = request.context.target(source.server.id) else {
            continue;
        };
        let Some(session) = target.session() else {
            continue;
        };
        for (id, data) in resumes {
            state
                .playback_registry
                .observe_resume(session, &id, &data)
                .await;
        }
    }
}

/// A cold recursive listing can hold both a show and its episodes. Publish
/// provider-matched shows first, then identify seasons and episodes by the
/// merged show, rather than needing another request to establish it. The
/// extra pass never prunes an inventory.
async fn match_shows(
    state: &MediaServices,
    mut sources: Vec<FetchedServerItems<Source>>,
    scope: &str,
    generation: crate::media::storage::ReconciliationGeneration,
    viewer: &str,
) -> Result<Vec<FetchedServerItems<Source>>, ApplicationError> {
    let series = sources
        .iter()
        .flat_map(|source| &source.server_items.facts.rows)
        .filter_map(|row| row.series.clone())
        .collect::<HashSet<_>>();
    if series.is_empty() {
        return Ok(sources);
    }
    let shows = sources
        .iter()
        .filter_map(|source| source.observations(true, false))
        .collect::<Vec<_>>();
    if shows.iter().any(|source| !source.observations.is_empty()) {
        state
            .media_storage
            .apply_inventory_update(scope, generation, InventoryUpdate::Observations(shows))
            .await
            .map_err(ApplicationError::Storage)?;
    }
    let parents = state
        .media_storage
        .media_parent_groups(series, viewer, Some(scope))
        .await
        .map_err(ApplicationError::Storage)?;
    if parents.is_empty() {
        return Ok(sources);
    }
    blocking(move || {
        for source in &mut sources {
            let source = &mut source.server_items;
            for (position, row) in source.facts.rows.iter_mut().enumerate() {
                if row
                    .series
                    .as_ref()
                    .is_some_and(|id| parents.contains_key(id))
                {
                    let item = source.listing.media_item(position)?;
                    row.aliases = show_catalog_aliases(&item, None, &parents);
                }
            }
        }
        Ok(sources)
    })
    .await?
}

struct Merge<'a> {
    policy: &'a CatalogRequestPolicy,
    /// The published identity of each copy.
    stable: &'a HashMap<VirtualItemId, jellyswarrm_media::StableMediaGroup>,
    parents: &'a HashMap<VirtualItemId, VirtualItemId>,
    series_group: Option<&'a str>,
    /// Rows are compared with each other after merging.
    whole_feed: bool,
}

impl Merge<'_> {
    /// Group the rows of all sources and append the merged ones to `listing`.
    fn rows(
        &self,
        mut listing: StoredListing,
        fetched: Vec<FetchedServerItems<Source>>,
    ) -> Result<(StoredListing, Vec<(usize, SortKey)>), ApplicationError> {
        let mut servers = Vec::new();
        let mut keys = Vec::new();
        let mut rows = Vec::new();
        let mut sources = Vec::new();
        for source in fetched {
            let Source {
                server,
                listing: source,
                keys: source_keys,
                mut facts,
            } = source.server_items;
            let start = listing.len();
            listing.append(source);
            sources.push(
                (start..listing.len())
                    .map(|position| (position, servers.len()))
                    .collect(),
            );
            // Only rows that link to a published parent need rewriting.
            for (id, positions) in facts.links {
                if self.parents.contains_key(&id) {
                    for position in positions {
                        facts.rows[position].rewrite = true;
                    }
                }
            }
            servers.push(server);
            keys.extend(source_keys.into_iter().map(Some));
            rows.extend(facts.rows);
        }
        // Alternate between backends, as unmerged listings do. A sort the
        // proxy cannot apply keeps this order, and a row cut to `Limit` must
        // not be filled from the first backend alone.
        let identities =
            interleave_sources(sources, |_| false)
                .into_iter()
                .map(|entry: (usize, usize)| {
                    let row = &mut rows[entry.0];
                    (
                        entry,
                        std::mem::take(&mut row.aliases),
                        std::mem::take(&mut row.fallback),
                    )
                });
        let groups = MediaDedupPlan::group(identities)
            .joined(self.stable, |(position, _)| rows[*position].id.clone());
        let mut order = Vec::with_capacity(groups.len());
        let mut feed = Vec::new();
        let rewrite_all = self.whole_feed || self.series_group.is_some();
        for group in groups {
            if let [(position, _)] = group.members.as_slice() {
                let row = &rows[*position];
                let merged_before = self
                    .stable
                    .get(&row.id)
                    .is_some_and(|group| group.published && !group.ambiguous);
                if !rewrite_all && !row.rewrite && !merged_before {
                    if row.shown {
                        order.push((*position, keys[*position].take().expect("unique position")));
                    }
                    continue;
                }
            }
            let group = group.try_load(|(position, server)| {
                Ok::<_, ApplicationError>(TaggedMediaItem {
                    item: listing.media_item(position)?,
                    server: servers[server].clone(),
                })
            })?;
            for mut item in group.collapse(self.stable, self.policy.search.is_some()) {
                self.relink(&mut item);
                if self.whole_feed {
                    feed.push(item);
                } else {
                    self.append(item, &mut listing, &mut order)?;
                }
            }
        }
        for item in keep_furthest_episode_per_series(feed) {
            self.append(item, &mut listing, &mut order)?;
        }
        Ok((listing, order))
    }

    /// Point an item at the merged show and season it belongs to.
    fn relink(&self, item: &mut CatalogItem) {
        for id in navigation_links([&mut item.item]) {
            if let Some(parent) = self
                .parents
                .get(&VirtualItemId::from(id.as_str()).normalized())
            {
                *id = parent.as_str().to_owned();
            }
        }
        if let Some(group) = self.series_group {
            if matches!(item.item_type, BaseItemKind::Season | BaseItemKind::Episode) {
                if item.series_id.is_some() && item.parent_id == item.series_id {
                    item.parent_id = Some(group.to_owned());
                }
                item.series_id = Some(group.to_owned());
            }
        }
    }

    fn append(
        &self,
        item: CatalogItem,
        listing: &mut StoredListing,
        order: &mut Vec<(usize, SortKey)>,
    ) -> Result<(), ApplicationError> {
        if !self.policy.matches_playback(&item) {
            return Ok(());
        }
        let sort = &self.policy.sort;
        let key = match self.policy.search {
            Some(_) => sort.indexed_key(&item, item.merged_names()),
            None => sort.key(&item),
        };
        order.push((listing.len(), key));
        listing.extend_values(std::iter::once(serde_json::to_value(item.present())))?;
        Ok(())
    }
}
