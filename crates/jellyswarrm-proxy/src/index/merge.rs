//! Collect the rows of a listing from its sources, and merge copies of the
//! same media. Item payloads go to the item store as their page arrives; what
//! stays here is only what ordering and merging need. Rows whose public form
//! differs from the backend's are loaded again, rewritten and stored anew.
use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    sync::Arc,
};

use jellyswarrm_catalog::{
    CatalogEndpoint, CatalogItem, ItemList, ItemNamePolicy, ItemStore, PreparedItems, SortKey,
};
use jellyswarrm_index::{Contents, Copies, Counts};
use jellyswarrm_media::{
    normalize_media_id, BaseItemKind, ItemId, MediaAlias, MediaItem, MediaKind, MediaObservation,
    NamedKind, PersonalData, SeriesPosition, UserData, VirtualItemId,
};

use crate::{
    details::{shows::count_shows, sources::navigation_links},
    error::ApplicationError,
    index::{
        build::{finish, Built},
        fetch::{Fetched, FetchedSource},
        media_reconciliation::{
            complete_playback_window, inventory_update, is_narrowed,
            keep_furthest_episode_per_series, series_parent, source_key,
        },
        postprocessing::interleave_sources,
        request_policy::CatalogRequestPolicy,
        shared::Published,
    },
    indexer::blocking,
    media::{
        grouping::{duplicate_key, MediaDedupPlan, TaggedMediaItem},
        storage::{InventoryUpdate, MediaCatalogSnapshot, ReconciliationGeneration},
    },
    request::ClientRequest,
    servers::compare_routes,
    services::Services,
};

/// How a listing reads the pages of its sources.
#[derive(Clone)]
pub(super) struct RowReader {
    pub(super) policy: Arc<CatalogRequestPolicy>,
    pub(super) names: ItemNamePolicy,
    /// `None` for listings that show their sources side by side.
    pub(super) merging: Option<Merging>,
    /// Items are listed once, although several libraries of a server can have them.
    pub(super) split: bool,
    /// The items are as nobody touched them, and stay complete. Otherwise the
    /// viewer's watched state is kept apart from them.
    pub(super) for_everybody: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Merging {
    /// Names the identities that copies are merged under.
    pub(super) scope: String,
    /// Where the merged item is listed whose contents these are. They are listed
    /// there too, and keep that identity.
    pub(super) home: Option<String>,
    /// Whether copies become one item. Otherwise they are only labelled.
    pub(super) deduplicate: bool,
    /// The merged show whose seasons or episodes these are.
    pub(super) series_group: Option<String>,
}

/// One page as [`RowReader::read`] leaves it.
pub(super) struct Page {
    keys: Vec<SortKey>,
    items: PreparedItems,
    entries: Vec<(usize, ItemId)>,
    facts: Facts,
}

impl RowReader {
    /// Runs on the page's own task.
    pub(super) fn read(
        &self,
        store: &ItemStore,
        server: &str,
        mut items: Vec<MediaItem>,
    ) -> Result<Page, ApplicationError> {
        let sort = &self.policy.sort;
        let keys = items
            .iter()
            .map(|item| match self.policy.search {
                Some(_) => sort.indexed_key(item, None),
                None => sort.key(item),
            })
            .collect();
        let entries = items.iter().enumerate();
        let entries = entries.filter(|(_, item)| self.split || is_named_entry(item));
        let entries = entries.map(|(position, item)| (position, ItemId::new(&item.id)));
        let entries = entries.collect();
        let facts = self
            .merging
            .as_ref()
            .map(|merging| merging.facts(&mut items, &self.policy));
        let items = items.into_iter().map(|mut item| {
            let watched = self.take_watched(&mut item);
            (item, watched)
        });
        let items = store.prepare(items, |item| self.names.renamed(item, server))?;
        Ok(Page {
            keys,
            items,
            entries,
            facts: facts.unwrap_or_default(),
        })
    }

    /// Leave the item as everybody gets it.
    fn take_watched(&self, item: &mut MediaItem) -> Option<PersonalData> {
        let data = item.user_data.as_mut().filter(|_| !self.for_everybody);
        data.and_then(UserData::take_personal)
    }
}

struct Row {
    id: VirtualItemId,
    kind: Option<MediaKind>,
    aliases: Box<[MediaAlias]>,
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
    /// Numbered children waiting for their series to be matched. Next Up
    /// also needs the series of episodes with missing numbers.
    series: HashMap<VirtualItemId, Vec<(usize, SeriesPosition)>>,
    /// Rows by the parents they link to.
    links: HashMap<VirtualItemId, Vec<usize>>,
    resumes: Vec<(VirtualItemId, UserData)>,
}

impl Merging {
    /// Where to look for merged items, the best first.
    pub(super) fn scopes(&self) -> Vec<&str> {
        let home = self.home.as_deref().into_iter();
        home.chain([self.scope.as_str()]).collect()
    }

    fn aliases(&self, facts: &mut Facts, position: usize, item: &MediaItem) -> Box<[MediaAlias]> {
        if !self.deduplicate {
            return Box::default();
        }
        if let Some(group) = &self.series_group {
            if let Some(place) = SeriesPosition::of(item) {
                return Box::new([place.alias(group)]);
            }
        } else if let Some(series) = series_parent(item) {
            let children = facts
                .series
                .entry(normalize_media_id(series).into())
                .or_default();
            if let Some(place) = SeriesPosition::of(item) {
                children.push((position, place));
            }
        }
        MediaAlias::from_item(item).into_iter().collect()
    }

    fn facts(&self, items: &mut [MediaItem], policy: &CatalogRequestPolicy) -> Facts {
        let group = self.series_group.as_deref();
        let resume = policy.endpoint() == CatalogEndpoint::Resume;
        let follows_playback =
            resume || (policy.endpoint() == CatalogEndpoint::Items && policy.search.is_some());
        let mut facts = Facts {
            rows: Vec::with_capacity(items.len()),
            ..Facts::default()
        };
        for (position, item) in items.iter_mut().enumerate() {
            let id = VirtualItemId::from(item.id.as_str());
            if let Some(data) = item
                .user_data
                .as_ref()
                .filter(|data| follows_playback && (resume || data.playback_position_ticks > 0))
            {
                facts.resumes.push((id.clone(), data.clone()));
            }
            let aliases = self.aliases(&mut facts, position, item);
            facts.rows.push(Row {
                id,
                kind: MediaKind::from_item_kind(&item.item_type),
                // The ID already says whether two of these are the same.
                fallback: if is_named_entry(item) {
                    item.id.clone()
                } else if aliases.is_empty() {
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
                        .entry(normalize_media_id(id).into())
                        .or_default()
                        .push(position);
                }
            }
        }
        facts
    }
}

/// The rows of one source, in its order.
pub(super) struct Rows {
    pub(super) list: ItemList,
    pub(super) keys: Vec<SortKey>,
    /// The genres, studios, people and years among them.
    entries: Vec<(usize, ItemId)>,
    /// What is in the shows and seasons among them, if the index knows.
    pub(super) contents: HashMap<usize, Contents>,
    facts: Facts,
}

impl Rows {
    pub(super) fn new(list: ItemList) -> Self {
        Self {
            list,
            keys: Vec::new(),
            entries: Vec::new(),
            contents: HashMap::new(),
            facts: Facts::default(),
        }
    }

    pub(super) fn extend(&mut self, page: Page) {
        let start = self.keys.len();
        self.keys.extend(page.keys);
        self.list.extend_prepared(page.items);
        let entries = page.entries.into_iter();
        self.entries
            .extend(entries.map(|(position, id)| (start + position, id)));
        self.facts.rows.extend(page.facts.rows);
        self.facts.resumes.extend(page.facts.resumes);
        for (id, children) in page.facts.series {
            self.facts.series.entry(id).or_default().extend(
                children
                    .into_iter()
                    .map(|(position, place)| (start + position, place)),
            );
        }
        for (id, positions) in page.facts.links {
            self.facts
                .links
                .entry(id)
                .or_default()
                .extend(positions.into_iter().map(|position| start + position));
        }
    }

    /// The media a playback feed lists: its items, or for Next Up their shows.
    pub(super) fn listed(&self, shows: bool, listed: &mut HashSet<VirtualItemId>) {
        if shows {
            listed.extend(self.facts.series.keys().cloned());
        } else {
            listed.extend(self.facts.rows.iter().map(|row| row.id.normalized()));
        }
    }
}

fn is_named_entry(item: &MediaItem) -> bool {
    NamedKind::from_item_kind(&item.item_type).is_some()
}

/// The rows of each source to leave out, because a preferred server shows the same
/// genre, studio, person or year, or the same server showed the item before.
pub(super) fn repeated_entries(sources: &[FetchedSource<Rows>]) -> Vec<HashSet<usize>> {
    let mut repeated = vec![HashSet::new(); sources.len()];
    let mut shown = HashMap::<ItemId, (usize, usize)>::new();
    for (index, source) in sources.iter().enumerate() {
        for &(position, id) in &source.items.entries {
            match shown.entry(id) {
                Entry::Vacant(entry) => {
                    entry.insert((index, position));
                }
                Entry::Occupied(mut entry) => {
                    let (other, other_position) = *entry.get();
                    let preferred = compare_routes(&source.server, "", &sources[other].server, "");
                    if preferred.is_gt() {
                        entry.insert((index, position));
                        repeated[other].insert(other_position);
                    } else {
                        repeated[index].insert(position);
                    }
                }
            }
        }
    }
    repeated
}

impl FetchedSource<Rows> {
    /// What this source proves about the inventory.
    fn observations(&self, series_only: bool, complete: bool) -> MediaCatalogSnapshot {
        MediaCatalogSnapshot {
            source_key: source_key(self.server.id, self.parent.as_ref()),
            server_id: self.server.id,
            complete: complete && self.outcome.is_complete(),
            indexed: self.outcome.indexed(),
            observations: self
                .items
                .facts
                .rows
                .iter()
                .filter_map(|row| {
                    let kind = row.kind?;
                    (!series_only || kind == MediaKind::Series).then(|| MediaObservation {
                        kind,
                        virtual_media_id: row.id.clone(),
                        aliases: row.aliases.iter().cloned().collect(),
                    })
                })
                .collect(),
        }
    }
}

/// Merge the rows of the sources under the identities published for the scope.
pub(super) async fn build(
    state: &Services,
    request: &ClientRequest,
    fetched: Fetched<Rows>,
    reader: RowReader,
    merging: Merging,
    generation: ReconciliationGeneration,
) -> Result<Built, ApplicationError> {
    let storage = &state.media_storage;
    let scopes = merging.scopes();
    let Merging {
        scope,
        home,
        deduplicate,
        series_group,
    } = merging.clone();
    let policy = Arc::clone(&reader.policy);
    let endpoint = policy.endpoint();
    let Fetched {
        mut sources,
        shape,
        mut report,
    } = fetched;
    if deduplicate && policy.checks_playback_copies() {
        complete_playback_window(state, request, &reader, &mut sources, &mut report).await?;
    }
    observe_playback(state, request, endpoint, &mut sources).await;

    let viewer = request.context.viewer_key().to_owned();
    let mut stable = HashMap::new();
    let mut counts = HashMap::new();
    let mut published = None;
    let mut shows = HashMap::new();
    let mut matches = None;
    if deduplicate {
        matches = Some(storage.matches());
        (sources, shows) =
            match_shows(state, sources, &scope, &scopes, generation, &viewer).await?;
        let authoritative = !policy.inventory_types.is_empty();
        let observations = sources
            .iter()
            .map(|source| source.observations(false, authoritative))
            .collect();
        let update = inventory_update(authoritative, &report, observations, &policy)?;
        published = reader.for_everybody.then(|| update.published());
        storage
            .apply_inventory_update(&scope, &viewer, generation, update)
            .await?;
        stable = storage.merged_ids(&scope, home.as_deref(), &viewer).await?;
        if !reader.for_everybody {
            if policy.is_upstream_window() && !is_narrowed(request.http.url()) {
                merge_like_elsewhere(state, &viewer, &sources, &mut stable).await?;
            }
            counts = merged_counts(state, request, &sources, &stable).await?;
        }
    }
    let published = published.map(|inventory| {
        let rows = sources.iter().flat_map(|source| &source.items.facts.rows);
        let merged = rows.filter_map(|row| {
            let item = stable.get(&row.id)?;
            Some((ItemId::new(row.id.as_str()), ItemId::new(item.as_str())))
        });
        Published {
            inventory,
            merged: merged.collect(),
            shows,
        }
    });
    // The update can publish new shows and seasons, so resolve links after it.
    let links = sources
        .iter()
        .flat_map(|source| source.items.facts.links.keys().cloned())
        .collect();
    let parents = storage
        .media_parent_groups(links, Some(&viewer), &scopes)
        .await?;
    // The client may know the queue anchor by the ID of a copy or by one from
    // another listing. Find it among the episodes this viewer just merged.
    let mut start_id = policy.episode_start_id.clone();
    if let Some(id) = &start_id {
        let id = VirtualItemId::from(id.as_str());
        let ids = storage.listed_ids(&id, &viewer, &scopes).await?;
        let mut merged = ids
            .into_iter()
            .filter(|id| stable.values().any(|listed| listed == id));
        start_id = merged.next().map(VirtualItemId::into_string).or(start_id);
    }

    let items = ItemList::new(state.catalog_snapshots.store.clone());
    blocking(move || {
        let merge = Merge {
            reader: &reader,
            policy: &policy,
            stable: &stable,
            counts: &counts,
            parents: &parents,
            series_group: series_group.as_deref(),
            whole_feed: deduplicate && endpoint == CatalogEndpoint::NextUp,
        };
        let mut merged = Merged::new(items);
        merge.rows(&mut merged, sources)?;
        let Merged {
            items,
            order,
            rewrites,
        } = merged;
        let (listing, rows) = finish(items, order, &reader, start_id.as_deref(), shape, rewrites);
        Ok(Built {
            listing,
            report,
            rows,
            published,
            matches,
        })
    })
    .await?
}

/// A short row can list the copy of one server alone. Add what the other
/// listings of the viewer merge it with to `stable`.
async fn merge_like_elsewhere(
    state: &Services,
    viewer: &str,
    sources: &[FetchedSource<Rows>],
    stable: &mut HashMap<VirtualItemId, VirtualItemId>,
) -> Result<(), ApplicationError> {
    let storage = &state.media_storage;
    let rows = sources.iter().flat_map(|source| &source.items.facts.rows);
    let alone = rows.filter(|row| row.kind.is_some() && !stable.contains_key(&row.id));
    let alone = alone.map(|row| row.id.clone()).collect();
    let merged = storage
        .media_parent_groups(alone, Some(viewer), &[])
        .await?;
    for item in merged.into_values().collect::<HashSet<_>>() {
        for copy in storage.copies(&item, Some(viewer)).await?.iter() {
            let copy = copy.mapping.virtual_media_id.clone();
            stable.entry(copy).or_insert_with(|| item.clone());
        }
    }
    Ok(())
}

/// What there is of the merged shows and seasons that `sources` list, on all
/// servers: a backend only counts what it has itself, and a feed or filter can
/// list the copy of one server alone.
async fn merged_counts(
    state: &Services,
    request: &ClientRequest,
    sources: &[FetchedSource<Rows>],
    stable: &HashMap<VirtualItemId, VirtualItemId>,
) -> Result<HashMap<VirtualItemId, Counts>, ApplicationError> {
    let rows = sources.iter().flat_map(|source| &source.items.facts.rows);
    let shows = rows.filter(|row| matches!(row.kind, Some(MediaKind::Series | MediaKind::Season)));
    let listed: HashSet<_> = shows.filter_map(|row| stable.get(&row.id)).collect();
    if listed.is_empty() {
        return Ok(HashMap::new());
    }
    let copies = stable.iter().filter(|(_, show)| listed.contains(show));
    let copies = state
        .media_storage
        .items(copies.map(|(copy, _)| copy))
        .await?;
    let copies = copies.into_iter();
    let copies = copies.filter_map(|copy| {
        let show = stable.get(&copy.mapping.virtual_media_id)?;
        Some((show.clone(), copy))
    });
    Ok(count_shows(state, &request.context, &copies.collect::<Vec<_>>()).await)
}

/// Jellyfin owns progress. Rebuild routing after a restart or playback outside
/// this proxy, before the merge replaces member IDs.
async fn observe_playback(
    state: &Services,
    request: &ClientRequest,
    endpoint: CatalogEndpoint,
    sources: &mut [FetchedSource<Rows>],
) {
    if endpoint == CatalogEndpoint::Resume {
        if let Some(scope) = request.context.access_scope() {
            state.catalog_snapshots.resume_scanned(scope.user_id());
        }
    }
    for source in sources {
        let resumes = std::mem::take(&mut source.items.facts.resumes);
        let Ok(target) = request.context.target(source.server.id) else {
            continue;
        };
        let Some(session) = target.session() else {
            continue;
        };
        for (id, data) in resumes {
            state
                .playback_registry
                .observe_resume(
                    session,
                    &id,
                    data.playback_position_ticks,
                    data.last_played_date.as_deref(),
                )
                .await;
        }
    }
}

/// A cold recursive listing can hold both a show and its episodes. Publish
/// provider-matched shows first, then identify seasons and episodes by the
/// merged show, rather than needing another request to establish it. The
/// extra pass never prunes an inventory. Also returns the merged show of
/// each one that has seasons or episodes in the listing.
async fn match_shows(
    state: &Services,
    mut sources: Vec<FetchedSource<Rows>>,
    scope: &str,
    scopes: &[&str],
    generation: ReconciliationGeneration,
    viewer: &str,
) -> Result<(Vec<FetchedSource<Rows>>, MatchedShows), ApplicationError> {
    let series = sources
        .iter()
        .flat_map(|source| source.items.facts.series.keys().cloned())
        .collect::<HashSet<_>>();
    if series.is_empty() {
        return Ok((sources, MatchedShows::new()));
    }
    let shows = sources
        .iter()
        .map(|source| source.observations(true, false))
        .collect::<Vec<_>>();
    if shows.iter().any(|source| !source.observations.is_empty()) {
        state
            .media_storage
            .apply_inventory_update(
                scope,
                viewer,
                generation,
                InventoryUpdate::Observations(shows),
            )
            .await?;
    }
    // Everybody has to identify an episode by the same show, also one who sees a
    // single copy of it.
    let parents = state
        .media_storage
        .media_parent_groups(series.clone(), None, scopes)
        .await?;
    let shows = shows_as_matched(&series, &parents);
    let sources = blocking(move || {
        for source in &mut sources {
            let facts = &mut source.items.facts;
            for (id, children) in std::mem::take(&mut facts.series) {
                let Some(group) = parents.get(&id) else {
                    continue;
                };
                // Some servers reuse the show's provider IDs on its children.
                for (position, place) in children {
                    let row = &mut facts.rows[position];
                    row.aliases = Box::new([place.alias(group.as_str())]);
                    row.fallback = String::new();
                }
            }
        }
        sources
    })
    .await?;
    Ok((sources, shows))
}

/// The merged show of each of `series`, or [`ItemId::NONE`].
pub(super) type MatchedShows = HashMap<ItemId, ItemId>;

pub(super) fn shows_as_matched(
    series: &HashSet<VirtualItemId>,
    merged: &HashMap<VirtualItemId, VirtualItemId>,
) -> MatchedShows {
    let shows = series.iter().map(|show| {
        let merged = merged.get(show).map(VirtualItemId::as_str);
        (ItemId::new(show.as_str()), ItemId::of(merged))
    });
    shows.collect()
}

/// Rows that were collected so far.
struct Merged {
    items: ItemList,
    order: Vec<(usize, SortKey)>,
    rewrites: Vec<Copies>,
}

impl Merged {
    fn new(items: ItemList) -> Self {
        Self {
            items,
            order: Vec::new(),
            rewrites: Vec::new(),
        }
    }
}

struct Merge<'a> {
    reader: &'a RowReader,
    policy: &'a CatalogRequestPolicy,
    /// The merged item of each copy that is part of one.
    stable: &'a HashMap<VirtualItemId, VirtualItemId>,
    /// What there is of merged shows and seasons, if this is not for everybody.
    counts: &'a HashMap<VirtualItemId, Counts>,
    parents: &'a HashMap<VirtualItemId, VirtualItemId>,
    series_group: Option<&'a str>,
    /// Rows are compared with each other after merging.
    whole_feed: bool,
}

/// Labelled duplicates keep their own progress. A merged title uses that of every
/// copy, preferred first. Without the `counts` of a merged show, its preferred
/// copy has to tell.
fn playback_copies(
    members: &[(usize, usize)],
    best: Option<usize>,
    index: usize,
    item: &MediaItem,
    counts: Option<Counts>,
) -> Copies {
    let only = |member: usize| Copies {
        items: vec![members[member].0],
        counts: None,
    };
    let Some(best) = best else {
        return only(index);
    };
    let is_show = matches!(item.item_type, BaseItemKind::Series | BaseItemKind::Season);
    if is_show && counts.is_none() {
        return only(best);
    }
    let mut items: Vec<_> = members.iter().map(|(at, _)| *at).collect();
    items[..=best].rotate_right(1);
    let counts = counts.map(Box::new);
    Copies { items, counts }
}

impl Merge<'_> {
    /// Group the rows of all sources and append the merged ones.
    fn rows(
        &self,
        merged: &mut Merged,
        fetched: Vec<FetchedSource<Rows>>,
    ) -> Result<(), ApplicationError> {
        let mut servers = Vec::new();
        let mut keys = Vec::new();
        let mut rows = Vec::new();
        let mut sources = Vec::new();
        let mut contents = HashMap::new();
        let repeated = repeated_entries(&fetched);
        for (source, repeated) in fetched.into_iter().zip(repeated) {
            let Rows {
                list,
                keys: source_keys,
                contents: source_contents,
                mut facts,
                ..
            } = source.items;
            let start = merged.items.len();
            merged.items.append(list);
            let source_contents = source_contents.into_iter();
            contents.extend(source_contents.map(|(position, held)| (start + position, held)));
            sources.push(
                (start..merged.items.len())
                    .filter(|position| !repeated.contains(&(position - start)))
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
            servers.push(source.server);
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
        merged.order.reserve(groups.len());
        let mut feed = Vec::new();
        let rewrite_all = self.whole_feed || self.series_group.is_some();
        for group in groups {
            if let [(position, _)] = group.members.as_slice() {
                let row = &rows[*position];
                let merged_before = self.stable.contains_key(&row.id);
                if !rewrite_all && !row.rewrite && !merged_before {
                    if row.shown {
                        let key = keys[*position].take().expect("unique position");
                        merged.order.push((*position, key));
                    }
                    continue;
                }
            }
            let loaded = group.try_load(|&(position, server)| {
                Ok::<_, ApplicationError>(TaggedMediaItem {
                    item: merged.items.media_item(position)?,
                    server: servers[server].clone(),
                })
            })?;
            let (shown, best) = loaded.collapse(self.stable, self.policy.search.is_some());
            let counts = best.and_then(|_| {
                if let Some(counts) = self.counts.get(&shown[0].id.as_str().into()) {
                    return Some(counts.clone());
                }
                let copies = group.members.iter().map(|(at, _)| contents.get(at));
                Some(Counts::of(&copies.collect::<Option<Vec<_>>>()?))
            });
            for (index, mut item) in shown.into_iter().enumerate() {
                self.relink(&mut item);
                if let Some(counts) = &counts {
                    counts.apply(&mut item);
                }
                if self.whole_feed {
                    feed.push(item);
                    continue;
                }
                let copies = if self.reader.for_everybody {
                    playback_copies(&group.members, best, index, &item, counts.clone())
                } else {
                    Copies::default()
                };
                self.append(item, copies, merged)?;
            }
        }
        for item in keep_furthest_episode_per_series(feed) {
            self.append(item, Copies::default(), merged)?;
        }
        Ok(())
    }

    /// Point an item at the merged show and season it belongs to.
    fn relink(&self, item: &mut CatalogItem) {
        for id in navigation_links([&mut item.item]) {
            if let Some(parent) = self
                .parents
                .get(&VirtualItemId::from(normalize_media_id(id)))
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

    /// `copies` are those that decide its watched state, the best one first.
    fn append(
        &self,
        mut item: CatalogItem,
        copies: Copies,
        merged: &mut Merged,
    ) -> Result<(), ApplicationError> {
        if !self.policy.matches_playback(&item) {
            return Ok(());
        }
        let sort = &self.policy.sort;
        let key = match self.policy.search {
            Some(_) => sort.indexed_key(&item, item.merged_names()),
            None => sort.key(&item),
        };
        let position = merged.items.len();
        merged.order.push((position, key));
        if self.reader.for_everybody {
            merged.rewrites.push(copies);
        }
        let watched = self.reader.take_watched(&mut item);
        merged.items.push(item.present(), watched)?;
        Ok(())
    }
}
