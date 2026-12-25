//! Indexed inventories keep page payloads in the item store. Group positions
//! first, expanding only rows that need a different public representation.
use super::{
    fetch::{fetch_indexed, FetchedCatalog, FetchedServerItems, TitleListing},
    item_store::{PreparedItems, StoredListing},
    library_resolution::CatalogFetchTarget,
    media_reconciliation::{inventory_update, series_parent, show_catalog_aliases},
    postprocessing::{interleave_sources, SortKey, SortPolicy},
    request_policy::CatalogRequestPolicy,
    scan::FetchOutcome,
    search::{Index, PendingTitle},
    snapshots::{SnapshotBody, SnapshotResponse},
};
use crate::{
    application::{
        details::sources::navigation_links, error::ApplicationError, media_services::MediaServices,
        request::input::OperationRequest,
    },
    domain::ids::VirtualItemId,
    libraries::service::TitleFilter,
    media::{
        grouping::{duplicate_key, MediaDedupPlan, TaggedMediaItem},
        identity::{MediaAlias, MediaKind, MediaObservation},
        presentation::ItemPresentation,
        storage::{InventoryUpdate, MediaCatalogSnapshot, ReconciliationGeneration},
    },
    protocol::models::{MediaItem, UserData},
    servers::storage::Server,
};
use std::collections::{BTreeSet, HashMap, HashSet};

struct Row {
    id: VirtualItemId,
    kind: Option<MediaKind>,
    series: Option<VirtualItemId>,
    aliases: BTreeSet<MediaAlias>,
    fallback: String,
    remap: bool,
}

#[derive(Default)]
pub(super) struct Metadata {
    rows: Vec<Row>,
    keys: Vec<Option<SortKey>>,
    links: HashMap<VirtualItemId, Vec<usize>>,
    resumes: Vec<(VirtualItemId, UserData)>,
}

impl Metadata {
    pub(super) fn from_page(items: &mut [MediaItem], sort: &SortPolicy, title_year: bool) -> Self {
        let mut page = Self::default();
        for (position, item) in items.iter_mut().enumerate() {
            let id = VirtualItemId::from(item.id.as_str());
            if let Some(data) = item
                .user_data
                .as_ref()
                .filter(|d| d.playback_position_ticks > 0)
            {
                page.resumes.push((id.clone(), data.clone()));
            }
            let aliases = MediaAlias::from_item_with(item, title_year);
            let fallback = if aliases.is_empty() {
                duplicate_key(item)
            } else {
                String::new()
            };
            page.rows.push(Row {
                id,
                kind: MediaKind::from_item_kind(&item.item_type),
                series: series_parent(item).map(|id| VirtualItemId::from(id).normalized()),
                aliases,
                fallback,
                remap: false,
            });
            let mut key = sort.key(item);
            key.title = Some(PendingTitle::new(item, None));
            page.keys.push(Some(key));
            for id in navigation_links([item]) {
                page.links
                    .entry(VirtualItemId::from(id.as_str()).normalized())
                    .or_default()
                    .push(position);
            }
        }
        page
    }
}

pub(super) struct Source {
    pub(super) server: Server,
    pub(super) listing: StoredListing,
    meta: Metadata,
}

impl Source {
    pub(super) fn new(server: Server, listing: StoredListing) -> Self {
        Self {
            server,
            listing,
            meta: Metadata::default(),
        }
    }
    pub(super) fn extend(&mut self, (page, items): (Metadata, PreparedItems)) {
        self.listing.extend_prepared(items);
        let start = self.meta.rows.len();
        self.meta.rows.extend(page.rows);
        self.meta.keys.extend(page.keys);
        for (id, positions) in page.links {
            self.meta
                .links
                .entry(id)
                .or_default()
                .extend(positions.into_iter().map(|pos| start + pos));
        }
        self.meta.resumes.extend(page.resumes);
    }
}

impl TitleListing for Source {
    fn retain_titles(&mut self, titles: &TitleFilter) -> Result<(), ApplicationError> {
        let shown = |row: &Row| {
            let series = row.series.as_ref().map(VirtualItemId::as_str);
            titles.shows(row.id.as_str(), series)
        };
        let kept = (0..self.meta.rows.len())
            .filter(|position| shown(&self.meta.rows[*position]))
            .collect::<Vec<_>>();
        if kept.len() == self.meta.rows.len() {
            return Ok(());
        }
        let moved: HashMap<_, _> = kept
            .iter()
            .enumerate()
            .map(|(new, old)| (*old, new))
            .collect();
        let mut position = 0..;
        self.meta
            .rows
            .retain(|_| position.next().is_some_and(|old| moved.contains_key(&old)));
        let mut position = 0..;
        self.meta
            .keys
            .retain(|_| position.next().is_some_and(|old| moved.contains_key(&old)));
        self.meta.links.retain(|_, positions| {
            *positions = positions
                .iter()
                .filter_map(|old| moved.get(old).copied())
                .collect();
            !positions.is_empty()
        });
        self.listing.select(kept);
        Ok(())
    }
}

fn snapshot(
    fetch: &FetchedServerItems<Source>,
    parents_only: bool,
    authoritative: bool,
) -> Option<MediaCatalogSnapshot> {
    if fetch.outcome == FetchOutcome::Reused {
        return None;
    }
    let source = &fetch.server_items;
    Some(MediaCatalogSnapshot {
        source_key: format!(
            "{}:{}",
            source.server.id,
            fetch
                .source_parent_id
                .as_ref()
                .map(|id| id.as_str())
                .unwrap_or_default()
        ),
        server_id: source.server.id,
        complete: authoritative && fetch.outcome == FetchOutcome::Complete,
        observations: source
            .meta
            .rows
            .iter()
            .filter_map(|row| {
                let kind = row.kind?;
                if parents_only && kind != MediaKind::Series {
                    return None;
                }
                Some(MediaObservation {
                    kind,
                    virtual_media_id: row.id.clone(),
                    aliases: row.aliases.clone(),
                })
            })
            .collect(),
    })
}

pub(super) async fn build(
    state: &MediaServices,
    request: OperationRequest,
    scope: String,
    targets: Vec<CatalogFetchTarget>,
    failures: usize,
    policy: CatalogRequestPolicy,
    generation: ReconciliationGeneration,
) -> Result<SnapshotResponse, ApplicationError> {
    let viewer = request
        .context
        .access_scope()
        .map(|s| s.user_id().to_string())
        .unwrap_or_else(|| "anonymous".to_string());
    let FetchedCatalog {
        mut server_items,
        response_shape,
        report,
    } = fetch_indexed(state, &request.original_request, &policy, targets, failures).await?;
    for fetch in &mut server_items {
        let source = &mut fetch.server_items;
        if let Ok(target) = request.context.target(source.server.id) {
            if let Some(session) = target.session() {
                for (id, data) in source.meta.resumes.drain(..) {
                    state
                        .playback_registry
                        .observe_resume(session, &id, &data)
                        .await;
                }
            }
        }
    }
    let storage = &state.media_storage;
    let title_year = state.merge_by_title_year_enabled().await;
    let series = server_items
        .iter()
        .flat_map(|f| &f.server_items.meta.rows)
        .filter_map(|row| row.series.clone())
        .collect::<HashSet<_>>();
    if !series.is_empty() {
        let parents = server_items
            .iter()
            .filter_map(|f| snapshot(f, true, false))
            .collect::<Vec<_>>();
        if parents.iter().any(|p| !p.observations.is_empty()) {
            storage
                .apply_inventory_update(&scope, generation, InventoryUpdate::Observations(parents))
                .await
                .map_err(ApplicationError::Storage)?;
        }
        let parents = storage
            .media_parent_groups(series, &viewer, Some(&scope))
            .await
            .map_err(ApplicationError::Storage)?;
        if !parents.is_empty() {
            server_items = tokio::task::spawn_blocking(move || {
                for fetch in &mut server_items {
                    let source = &mut fetch.server_items;
                    for (i, row) in source.meta.rows.iter_mut().enumerate() {
                        if row
                            .series
                            .as_ref()
                            .is_some_and(|id| parents.contains_key(id))
                        {
                            row.aliases = show_catalog_aliases(
                                &source.listing.media_item(i)?,
                                None,
                                &parents,
                                title_year,
                            );
                        }
                    }
                }
                Ok::<_, ApplicationError>(server_items)
            })
            .await
            .map_err(|e| ApplicationError::Internal(e.into()))??;
        }
    }
    let authoritative = !policy.inventory_types.is_empty();
    let snapshots = server_items
        .iter()
        .filter_map(|f| snapshot(f, false, authoritative))
        .collect();
    let update = inventory_update(authoritative, &report, snapshots, &policy)?;
    let stable = storage
        .apply_inventory_update(&scope, generation, update)
        .await
        .map_err(ApplicationError::Storage)?;
    let links = server_items
        .iter()
        .flat_map(|f| f.server_items.meta.links.keys().cloned())
        .collect();
    let parents = storage
        .media_parent_groups(links, &viewer, Some(&scope))
        .await
        .map_err(ApplicationError::Storage)?;
    let mut listing = StoredListing::new(state.catalog_snapshots.item_store());
    tokio::task::spawn_blocking(move || {
        let mut servers = Vec::new();
        let count = server_items
            .iter()
            .map(|f| f.server_items.listing.len())
            .sum::<usize>();
        let mut keys = Vec::with_capacity(count);
        let mut rows = Vec::with_capacity(count);
        let mut sources = Vec::new();
        for fetch in server_items {
            let Source {
                server,
                listing: source,
                mut meta,
            } = fetch.server_items;
            let start = listing.len();
            listing.append(source);
            sources.push(
                (start..listing.len())
                    .map(|pos| (pos, servers.len()))
                    .collect(),
            );
            // Only rows that actually reference a published parent need rewriting.
            for (id, positions) in meta.links {
                if parents.contains_key(&id) {
                    for pos in positions {
                        meta.rows[pos].remap = true;
                    }
                }
            }
            servers.push(server);
            keys.extend(meta.keys);
            rows.extend(meta.rows);
        }
        let positions = interleave_sources(sources, |_| false);
        let identities = positions.into_iter().map(|pos| {
            let row = &mut rows[pos.0];
            (
                pos,
                std::mem::take(&mut row.aliases),
                std::mem::take(&mut row.fallback),
            )
        });
        let plan = MediaDedupPlan::group(identities, true);
        let groups = plan.joined(&stable, |entry| rows[entry.0].id.clone());
        let mut order = Vec::with_capacity(groups.len());
        for group in groups {
            if let [(pos, _)] = group.members.as_slice() {
                let row = &rows[*pos];
                if !row.remap
                    && !stable
                        .get(&row.id)
                        .is_some_and(|g| g.published && !g.ambiguous)
                {
                    order.push((*pos, keys[*pos].take().expect("unique position")));
                    continue;
                }
            }
            let loaded = group.try_load(|(pos, server)| {
                Ok::<_, ApplicationError>(TaggedMediaItem {
                    item: listing.media_item(pos)?,
                    server: servers[server].clone(),
                })
            })?;
            for mut item in loaded.collapse(&stable, true) {
                for id in navigation_links([&mut item.item]) {
                    if let Some(parent) =
                        parents.get(&VirtualItemId::from(id.as_str()).normalized())
                    {
                        *id = parent.as_str().to_owned();
                    }
                }
                let aliases = match &item.presentation {
                    ItemPresentation::Merged(names) => Some(names.as_slice()),
                    _ => None,
                };
                let mut key = policy.sort.key(&item);
                key.title = Some(PendingTitle::new(&item, aliases));
                order.push((listing.len(), key));
                listing.extend_values(std::iter::once(serde_json::to_value(item.present())))?;
            }
        }
        drop((keys, rows, stable, parents));
        policy.sort.sort_compact(&mut order);
        let positions = order.iter().map(|(pos, _)| *pos).collect();
        listing.search = Some(Box::new(Index::new(
            policy.search.expect("indexed inventory"),
            order
                .into_iter()
                .map(|(_, key)| key.title.expect("indexed title")),
            None,
        )));
        listing.finish(positions, response_shape);
        Ok(SnapshotResponse {
            response: SnapshotBody::Stored(listing),
            report,
        })
    })
    .await
    .map_err(|e| ApplicationError::Internal(e.into()))?
}
