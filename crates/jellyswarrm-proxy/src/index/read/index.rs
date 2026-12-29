//! Answer a read from listings that are already indexed. `None` means that the
//! index does not cover the request.
use std::{collections::HashMap, sync::Arc};

use jellyswarrm_catalog::{CatalogQuery, Pagination, Projection, Reason, Selection, CREDITS};
use jellyswarrm_media::normalize_media_id;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{
    error::diagnostic,
    index::{
        inventory::inventory,
        read::{
            page::{refresh_user_data, restore_token_text, ServedPage},
            plan::{IndexQuery, Planner, ReadMode},
        },
        shared::View,
        snapshots::Snapshot,
        sources::{resolve_plan, CatalogPlan, Sources},
    },
    request::ClientRequest,
    services::Services,
};

/// Scope of reads that select entries by name or ID.
pub(in crate::index) const LOOKUP: &str = "lookup";

/// Search hint sources in the order their rows are combined, with the flag
/// that leaves each out.
const HINT_SOURCES: [(&str, &str); 5] = [
    ("includemedia", "Items"),
    ("includepeople", "Persons"),
    ("includegenres", "Genres"),
    ("includestudios", "Studios"),
    ("includeartists", "Artists"),
];

/// Read a projection such as Next Up or counts. The listing that answers it is a
/// query of its own, so on a coverage miss the original request remains intact.
pub(in crate::index) async fn read_projection(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
    projection: Projection,
) -> Option<Value> {
    use Projection::*;
    let viewer = request.context.access_scope()?.user_id();
    if matches!(projection, Latest | Resume)
        && !matches!(
            state.remove_prefix(&query.viewer_path(viewer)?),
            "/Items/Latest" | "/UserItems/Resume"
        )
    {
        return None;
    }
    let show = match projection {
        Seasons | Episodes => crate::protocol::url::contains_id(request.http.url(), "Shows"),
        _ => None,
    };
    let mut criteria = projection.criteria(query, show.as_deref())?;
    if let Some(hints) = &mut criteria.hints {
        if let Some(directories) = hints.directories.take() {
            let result = search_hints(
                state,
                request,
                &directories,
                &criteria.parameters,
                criteria.page,
            )
            .await?;
            return criteria.hints?.render(result);
        }
    }
    let listing = CatalogQuery::new(
        listing_path(state, "Items"),
        criteria.parameters,
        criteria.page,
    );
    let sources = match resolve_plan(state, request, &listing, true).await.ok()? {
        // Counts are those of the listings, which leave out offline servers.
        CatalogPlan::Listing(sources) if sources.skipped == 0 || projection == Counts => sources,
        _ => return None,
    };
    let planner = Planner::new(state, request, &sources, query).await;
    let mut index = planner.index(listing, sources.scope());
    if projection == Latest {
        let hides_played = planner.hides_played()?;
        index.search.as_mut()?.restrict_to_latest(hides_played);
    }
    if matches!(projection, Latest | Resume | NextUp) {
        index.is_home_row();
    }
    if projection == NextUp && sources.targets.len() > 1 {
        // Wait for the history if it is not in memory. No server can tell what is
        // next in a show that others have more of.
        index.mode = ReadMode::Browse;
    }
    let mut result = index
        .project(
            state,
            request,
            projection,
            criteria.selection,
            criteria.excluded_kinds,
        )
        .await?;
    match criteria.hints {
        Some(hints) => hints.render(result),
        None if projection == Latest => Some(result.get_mut("Items")?.take()),
        None => Some(result),
    }
}

/// Combine the media and directories a search hint covers. Directory rows have
/// independent identities. Combine only complete sources in a stable category
/// order, consuming the requested offset and limit once.
async fn search_hints(
    state: &Services,
    request: &ClientRequest,
    directories: &HashMap<String, bool>,
    parameters: &[(String, String)],
    page: Pagination,
) -> Option<Value> {
    // The index knows the people and genres of a whole server only.
    let limited = request.context.access_scope()?.is_limited();
    let enabled = HINT_SOURCES
        .into_iter()
        .filter(|(_, directory)| *directory == "Items" || !limited)
        .filter(|(flag, _)| directories.get(*flag) != Some(&false))
        .map(|(_, directory)| directory)
        .collect::<Vec<_>>();
    let Some(first) = enabled.first() else {
        return Some(json!({"Items": [], "TotalRecordCount": 0}));
    };
    // A global search reads every directory from the same servers.
    let query = directory_query(state, first, parameters, page);
    let sources = complete_sources(state, request, &query).await?;
    let planner = Planner::new(state, request, &sources, &query).await;
    let mut start = page.start_index;
    let mut remaining = page.limit.unwrap_or(usize::MAX);
    let mut total = 0usize;
    let mut items = Vec::new();
    for directory in enabled {
        let window = Pagination {
            start_index: start,
            limit: page.limit.map(|_| remaining),
        };
        let query = directory_query(state, directory, parameters, window);
        let excluded = if directory == "Items" {
            ["Person", "Genre", "Studio", "MusicArtist"]
                .map(String::from)
                .to_vec()
        } else {
            Vec::new()
        };
        let mut source = planner
            .index(query, LOOKUP)
            .project(state, request, Projection::Hints, None, excluded)
            .await;
        if source.is_none()
            && directory == "Persons"
            && directories.get("includeartists") != Some(&false)
        {
            let mut parameters = parameters.to_vec();
            parameters.push(("ExcludePersonTypes".into(), "Artist,AlbumArtist".into()));
            let query = directory_query(state, directory, &parameters, window);
            source = planner
                .index(query, LOOKUP)
                .project(state, request, Projection::Hints, None, Vec::new())
                .await;
        }
        let mut result = source?;
        let count = usize::try_from(result["TotalRecordCount"].as_u64()?).ok()?;
        total = total.checked_add(count)?;
        start = start.saturating_sub(count);
        let rows = result["Items"].as_array_mut()?;
        remaining = remaining.saturating_sub(rows.len());
        items.append(rows);
    }
    Some(serde_json::json!({"Items":items,"TotalRecordCount":total}))
}

/// `/Genres/{name}` and the like: the one entry with exactly this name.
pub(super) async fn named_entry(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
    viewer: &str,
    directory: &str,
    name: &str,
) -> Option<Value> {
    if !is_plain_lookup(query, viewer) {
        return None;
    }
    if name.trim().is_empty() {
        return None;
    }
    let mut parameters = vec![("SearchTerm".into(), name.to_owned())];
    // Match before server labels are applied. Never pick an arbitrary
    // server when more than one visible row has the same name.
    let directory = if directory == "MusicGenres" {
        // Jellyfin has no MusicGenres listing. Only accept a real
        // MusicGenre row from /Items, never a similarly named Genre.
        parameters.push(("IncludeItemTypes".into(), "MusicGenre".into()));
        "Items"
    } else {
        directory
    };
    let page = Pagination {
        start_index: 0,
        limit: Some(2),
    };
    let listing = directory_query(state, directory, &parameters, page);
    let sources = complete_sources(state, request, &listing).await?;
    Planner::new(state, request, &sources, query)
        .await
        .index(listing, LOOKUP)
        .named_item(state, request)
        .await
}

/// `/UserItems/{id}/UserData`
pub(super) async fn user_data(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
    viewer: &str,
    item: &str,
) -> Option<Value> {
    if !is_plain_lookup(query, viewer) {
        return None;
    }
    let listing = directory_query(state, "Items", &[], Pagination::unbounded());
    let sources = complete_sources(state, request, &listing).await?;
    let id = normalize_media_id(item);
    let mut item = Planner::new(state, request, &sources, query)
        .await
        .index(listing, LOOKUP)
        .items(state, request, std::slice::from_ref(&id))
        .await
        .remove(&id)?;
    let mut data = item.get_mut("UserData")?.take();
    data.as_object_mut()?
        .insert("ItemId".into(), Value::String(id));
    Some(data)
}

/// `/Movies/Recommendations`
pub(super) async fn recommendations(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
) -> Option<Value> {
    if query.pagination != Pagination::unbounded() {
        return None;
    }
    let (mut categories, mut limit) = (5, 8);
    let mut parameters = vec![
        ("IncludeItemTypes".into(), "Movie".into()),
        // What makes movies similar.
        ("Fields".into(), format!("Genres,Tags,{CREDITS}")),
    ];
    for (key, value) in query.parameters() {
        match key.to_ascii_lowercase().as_str() {
            "categorylimit" => categories = value.parse().ok()?,
            "itemlimit" => limit = value.parse().ok()?,
            "api_key" | "apikey" => {}
            "userid" | "parentid" | "fields" => parameters.push((key.clone(), value.clone())),
            _ => return None,
        }
    }
    let listing = directory_query(state, "Items", &parameters, Pagination::unbounded());
    let sources = complete_sources(state, request, &listing).await?;
    let planner = Planner::new(state, request, &sources, query).await;
    let mut index = planner.index(listing, sources.scope());
    let snapshot = index.listing(state, request).await?;
    let View { listing, .. } = index.view(state, &snapshot, true).await?;
    let search = index.search.take()?;
    let selected = tokio::task::spawn_blocking(move || {
        let found = listing
            .index()?
            .recommendations(&search, categories, limit)?;
        let rows = found.iter().flat_map(|found| {
            let source = match found.reason {
                Reason::Played(source) | Reason::Liked(source) => Some(source),
                Reason::Director(_) | Reason::Actor(_) => None,
            };
            source.into_iter().chain(found.movies.iter().copied())
        });
        let rows: Vec<_> = rows.collect();
        let count = rows.len();
        Some((found, listing.render_search_page(&search, rows, count)?))
    });
    let (found, raw) = selected.await.ok()??;
    if snapshot.may_lack_user_data() && !raw.missing_user_data().is_empty() {
        return None;
    }
    let page = ServedPage::new(raw).deliver(state, index.token.as_deref());
    let mut page = page.await.ok()?.into_json().ok()?;
    let mut items = std::mem::take(page["Items"].as_array_mut()?).into_iter();
    let found = found.into_iter().map(|found| {
        let mut movie = || {
            let mut movie = items.next()?;
            Some((movie["Name"].take(), movie["Id"].take()))
        };
        let person = |name: String| {
            let id = hex::encode(&Sha256::digest(&name)[..16]);
            Some((name.into(), id.into()))
        };
        let (kind, (name, id)) = match found.reason {
            Reason::Played(_) => ("SimilarToRecentlyPlayed", movie()?),
            Reason::Liked(_) => ("SimilarToLikedItem", movie()?),
            Reason::Director(name) => ("HasDirectorFromRecentlyPlayed", person(name)?),
            Reason::Actor(name) => ("HasActorFromRecentlyPlayed", person(name)?),
        };
        let movies: Vec<_> = items.by_ref().take(found.movies.len()).collect();
        Some(json!({
            "RecommendationType": kind,
            "BaselineItemName": name,
            "CategoryId": id,
            "Items": movies,
        }))
    });
    found.collect::<Option<Vec<_>>>().map(Value::Array)
}

/// An entry lookup takes no options, only who is asking.
fn is_plain_lookup(query: &CatalogQuery, viewer: &str) -> bool {
    query.pagination == Pagination::unbounded()
        && query
            .parameters()
            .iter()
            .all(|(key, value)| match key.to_ascii_lowercase().as_str() {
                "userid" => normalize_media_id(value) == normalize_media_id(viewer),
                "api_key" | "apikey" => true,
                _ => false,
            })
}

/// Select from one complete listing, `/Items` or a directory such as `/Genres`.
fn directory_query(
    state: &Services,
    directory: &str,
    parameters: &[(String, String)],
    page: Pagination,
) -> CatalogQuery {
    let mut parameters = parameters.to_vec();
    if directory == "Items" {
        parameters.push(("Recursive".into(), "true".into()));
    }
    CatalogQuery::new(listing_path(state, directory), parameters, page)
}

pub(in crate::index) fn listing_path(state: &Services, directory: &str) -> String {
    match state.url_prefix() {
        Some(prefix) => format!("/{prefix}/{directory}"),
        None => format!("/{directory}"),
    }
}

/// The sources of the inventory behind `query`. A projection needs a complete
/// one. Never treat missing sources as empty.
async fn complete_sources(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
) -> Option<Sources> {
    match resolve_plan(state, request, query, true).await.ok()? {
        CatalogPlan::Listing(sources) if sources.skipped == 0 => Some(sources),
        _ => None,
    }
}

impl IndexQuery {
    async fn project(
        mut self,
        state: &Services,
        request: &ClientRequest,
        projection: Projection,
        selection: Option<Selection>,
        excluded: Vec<String>,
    ) -> Option<Value> {
        let search = self.search.as_mut()?;
        search.selection = selection;
        search.excluded_kinds = excluded;
        if matches!(
            projection,
            Projection::Counts | Projection::Filters | Projection::Filters2
        ) {
            // Summaries return no personal fields. A filter such as
            // IsFavorite can still need progress to decide what to count.
            self.wants_user_data = false;
            let snapshot = self.listing(state, request).await?;
            let View { listing, .. } = self.view(state, &snapshot, true).await?;
            let search = self.search.take()?;
            return tokio::task::spawn_blocking(move || {
                listing.index()?.summary(&search, projection)
            })
            .await
            .ok()?;
        }
        self.json_page(state, request).await
    }

    async fn named_item(mut self, state: &Services, request: &ClientRequest) -> Option<Value> {
        self.search.as_mut()?.exact_name = true;
        let mut page = self.json_page(state, request).await?;
        if page["TotalRecordCount"].as_u64()? != 1 {
            return None;
        }
        page.get_mut("Items")?.as_array_mut()?.pop()
    }

    /// Exact client IDs may be present in several complete type inventories.
    /// Never use a stale user overlay for a batch or for the refresh of one.
    pub(in crate::index) async fn items(
        &self,
        state: &Services,
        request: &ClientRequest,
        ids: &[String],
    ) -> HashMap<String, Value> {
        let mut found = HashMap::new();
        let mut listings = self.candidates(state, true);
        if listings.is_empty() {
            listings.extend(self.inventory(state, request, true).await);
        }
        for snapshot in listings {
            let Some(index) = snapshot.listing.index() else {
                continue;
            };
            let missing = ids.iter().filter(|id| !found.contains_key(*id));
            let positions: Vec<_> = missing.filter_map(|id| index.position(id)).collect();
            if positions.is_empty() {
                continue;
            }
            let view =
                if self.mode == ReadMode::Browse && self.wants_user_data && snapshot.is_shared() {
                    let revision = self.user_data_revision;
                    let view = snapshot.view(state, revision, true, Some(&positions)).await;
                    (view.reflects >= Some(revision)).then_some(view)
                } else {
                    self.view(state, &snapshot, true).await
                };
            let Some(View { listing, .. }) = view else {
                continue;
            };
            let raw = tokio::task::spawn_blocking(move || listing.raw_items(positions));
            let Ok(raw) = raw.await else {
                continue;
            };
            let lacking = match self.wants_user_data && snapshot.may_lack_user_data() {
                true => raw.missing_user_data(),
                false => Vec::new(),
            };
            let bytes = raw.into_bytes();
            let bytes = match self.token.as_deref() {
                Some(token) => restore_token_text(&bytes, token),
                None => bytes.into(),
            };
            #[derive(serde::Deserialize)]
            struct Batch {
                #[serde(rename = "Items")]
                items: Vec<Value>,
            }
            if let Ok(batch) = serde_json::from_slice::<Batch>(&bytes) {
                for (position, mut item) in batch.items.into_iter().enumerate() {
                    if lacking.contains(&position) {
                        continue;
                    }
                    if let Some(search) = &self.search {
                        search.project_item(&mut item, index.scope);
                    }
                    if let Some(id) = item["Id"].as_str() {
                        found.insert(id.to_owned(), item);
                    }
                }
            }
        }
        tracing::debug!(
            hits = found.len(),
            requested = ids.len(),
            "Indexed item lookup"
        );
        found
    }

    async fn json_page(mut self, state: &Services, request: &ClientRequest) -> Option<Value> {
        let page = self.page(state, request).await?;
        page.deliver(state, self.token.as_deref())
            .await
            .ok()?
            .into_json()
            .ok()
    }

    /// Select the requested page from a listing that covers it.
    pub(super) async fn page(
        &mut self,
        state: &Services,
        request: &ClientRequest,
    ) -> Option<ServedPage> {
        let snapshot = self.listing(state, request).await?;
        // A new order can require decoding a large library. Keep it off
        // the HTTP worker and never hold the listing cache lock while sorting.
        let hydrate = self.refresh
            && self.wants_user_data
            && snapshot.is_shared()
            && !self.search.as_ref()?.uses_user_data();
        let (view, search, selected) = if hydrate {
            // Membership and order are independent of playback. Select once,
            // including for random sorts, then ask only for the visible copies.
            let search = self.search.take()?;
            let listing = snapshot.listing.clone();
            let (search, selected) = tokio::task::spawn_blocking(move || {
                let selected = listing.search_positions(&search)?;
                Some((search, selected))
            })
            .await
            .ok()??;
            let view = snapshot
                .view(state, self.user_data_revision, true, Some(&selected.0))
                .await;
            (view, search, Some(selected))
        } else {
            (
                self.view(state, &snapshot, !self.refresh).await?,
                self.search.take()?,
                None,
            )
        };
        let View { listing, reflects } = view;
        let mut raw = tokio::task::spawn_blocking(move || {
            let (positions, total) = selected.or_else(|| listing.search_positions(&search))?;
            listing.render_search_page(&search, positions, total)
        })
        .await
        .ok()??;
        let outdated = reflects < Some(self.user_data_revision);
        match self.lookup.take() {
            Some(lookup) => {
                let revision = self.user_data_revision;
                refresh_user_data(state, lookup, &snapshot, revision, outdated, &mut raw).await;
            }
            None => {
                let wanted = self.wants_user_data && snapshot.may_lack_user_data();
                if wanted && !raw.missing_user_data().is_empty() {
                    return None;
                }
            }
        }
        tracing::debug!("Served page from catalog index");
        Some(ServedPage::new(raw))
    }

    /// The listing of `snapshot` with what the viewer did. `None` if it has to
    /// be `current` and is not. Then the backend can still tell.
    async fn view(&self, state: &Services, snapshot: &Snapshot, current: bool) -> Option<View> {
        if !self.wants_user_data && !self.search.as_ref()?.uses_user_data() {
            return Some(snapshot.built());
        }
        let revision = self.user_data_revision;
        let wait = self.mode == ReadMode::Browse;
        let view = snapshot.view(state, revision, wait, None).await;
        (!current || view.reflects >= Some(revision)).then_some(view)
    }

    /// The newest listing that covers the query.
    async fn listing(&self, state: &Services, request: &ClientRequest) -> Option<Arc<Snapshot>> {
        match self.candidates(state, false).into_iter().next() {
            None => self.inventory(state, request, false).await,
            found => found,
        }
    }

    /// The listing that has everything the query can select, from the library
    /// index. It is built if there is none.
    async fn inventory(
        &self,
        state: &Services,
        request: &ClientRequest,
        by_id: bool,
    ) -> Option<Arc<Snapshot>> {
        let search = self.search.as_ref()?;
        let accounts = self.accounts.as_ref()?;
        let personal = self.wants_user_data || search.uses_user_data();
        // A home row does not wait for the history. The backends answer it until
        // that is loaded.
        if self.mode == ReadMode::Home && personal {
            let known: Vec<_> = accounts
                .iter()
                .map(|on| on.watched_or_load(state))
                .collect();
            if known.iter().any(Option::is_none) {
                return None;
            }
        }
        let separate = search.scope.separate_copies;
        let path = self.inventory.as_deref()?;
        let listing = inventory(state, request, path, separate, false).await;
        let listing = listing.inspect_err(|error| {
            let error = diagnostic(error);
            tracing::debug!(path, error, "The library index does not hold a listing");
        });
        listing
            .ok()
            .filter(|listing| listing.answers(search, by_id))
    }

    /// Fresh listings whose index may answer this query, newest first.
    fn candidates(&self, state: &Services, by_id: bool) -> Vec<Arc<Snapshot>> {
        let Some(search) = &self.search else {
            return Vec::new();
        };
        // A page whose user data can be refreshed may come from a listing
        // that predates the viewer's latest change.
        let user_data = (by_id || !self.refresh).then_some(self.user_data_revision);
        let snapshots = &state.catalog_snapshots;
        snapshots.indexed(search, self.matches, by_id, user_data)
    }
}
