//! Answer a read from listings that are already indexed. `None` means that the
//! index does not cover the request.
use super::{
    page::{refresh_user_data, restore_token_text},
    plan::{IndexQuery, Sources},
};
use crate::{
    application::{
        catalog::{
            library_resolution::{
                resolve_plan, unavailable_source_count, CatalogFetchTarget, CatalogPlan,
            },
            snapshots::{next_id, ServedPage, Snapshot},
        },
        media_services::MediaServices,
        request::input::OperationRequest,
    },
    client_sessions::PageId,
};
use jellyswarrm_catalog::{CatalogQuery, Pagination, Projection, Selection};
use jellyswarrm_media::normalize_media_id;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};

/// Scope of reads that select entries by name or ID.
pub(in crate::application::catalog) const LOOKUP: &str = "lookup";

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
pub(in crate::application::catalog) async fn read_projection(
    state: &MediaServices,
    request: &OperationRequest,
    query: &CatalogQuery,
    projection: Projection,
) -> Option<Value> {
    use Projection::*;
    let viewer = request.context.access_scope()?.user_id();
    if !state.catalog_snapshots.caching_enabled() {
        return None;
    }
    if matches!(projection, Latest | Resume)
        && !matches!(
            state.remove_prefix(&query.viewer_path(viewer)?),
            "/Items/Latest" | "/UserItems/Resume"
        )
    {
        return None;
    }
    let show = match projection {
        Seasons | Episodes => {
            crate::protocol::url::contains_id(request.original_request.url(), "Shows")
        }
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
    let (targets, scope) = complete_sources(state, request, &listing).await?;
    let mut index = Sources::new(state, request, &targets, 0)
        .await
        .index(listing, &scope);
    if matches!(projection, Latest | Resume | NextUp) {
        index.home_window(query);
    }
    let mut result = index
        .project(
            state,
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
    state: &MediaServices,
    request: &OperationRequest,
    directories: &HashMap<String, bool>,
    parameters: &[(String, String)],
    page: Pagination,
) -> Option<Value> {
    let enabled = HINT_SOURCES
        .into_iter()
        .filter(|(flag, _)| directories.get(*flag) != Some(&false))
        .map(|(_, directory)| directory)
        .collect::<Vec<_>>();
    let Some(first) = enabled.first() else {
        return Some(serde_json::json!({"Items": [], "TotalRecordCount": 0}));
    };
    // A global search reads every directory from the same servers.
    let query = directory_query(state, first, parameters, page);
    let (targets, _) = complete_sources(state, request, &query).await?;
    let sources = Sources::new(state, request, &targets, 0).await;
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
        let mut source = sources
            .index(query, LOOKUP)
            .project(state, Projection::Hints, None, excluded)
            .await;
        if source.is_none()
            && directory == "Persons"
            && directories.get("includeartists") != Some(&false)
        {
            let mut parameters = parameters.to_vec();
            parameters.push(("ExcludePersonTypes".into(), "Artist,AlbumArtist".into()));
            let query = directory_query(state, directory, &parameters, window);
            source = sources
                .index(query, LOOKUP)
                .project(state, Projection::Hints, None, Vec::new())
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
    state: &MediaServices,
    request: &OperationRequest,
    query: &CatalogQuery,
    viewer: &str,
    directory: &str,
    name: &str,
) -> Option<Value> {
    if !is_plain_lookup(query, viewer) {
        return None;
    }
    let name = percent_encoding::percent_decode_str(name)
        .decode_utf8()
        .ok()?;
    if name.trim().is_empty() {
        return None;
    }
    let mut parameters = vec![("SearchTerm".into(), name.into_owned())];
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
    let (targets, _) = complete_sources(state, request, &listing).await?;
    Sources::new(state, request, &targets, 0)
        .await
        .index(listing, LOOKUP)
        .named_item(state)
        .await
}

/// `/UserItems/{id}/UserData`
pub(super) async fn user_data(
    state: &MediaServices,
    request: &OperationRequest,
    query: &CatalogQuery,
    viewer: &str,
    item: &str,
) -> Option<Value> {
    if !is_plain_lookup(query, viewer) {
        return None;
    }
    let listing = directory_query(state, "Items", &[], Pagination::unbounded());
    let (targets, _) = complete_sources(state, request, &listing).await?;
    let id = normalize_media_id(item);
    let mut item = Sources::new(state, request, &targets, 0)
        .await
        .index(listing, LOOKUP)
        .items(state, std::slice::from_ref(&id))
        .await
        .remove(&id)?;
    let mut data = item.get_mut("UserData")?.take();
    data.as_object_mut()?
        .insert("ItemId".into(), Value::String(id));
    Some(data)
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
    state: &MediaServices,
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

fn listing_path(state: &MediaServices, directory: &str) -> String {
    match state.url_prefix() {
        Some(prefix) => format!("/{prefix}/{directory}"),
        None => format!("/{directory}"),
    }
}

/// The sources and scope of the inventory behind `query`. A projection needs
/// a complete one. Never treat missing sources as empty.
async fn complete_sources(
    state: &MediaServices,
    request: &OperationRequest,
    query: &CatalogQuery,
) -> Option<(Vec<CatalogFetchTarget>, String)> {
    match resolve_plan(state, request, query, true).await.ok()? {
        CatalogPlan::Virtual {
            targets,
            catalog_scope_key,
            skipped_targets: 0,
        } => Some((targets, catalog_scope_key)),
        CatalogPlan::Interleaved(targets) => {
            let one_library = matches!(targets.as_slice(), [target] if target.parent.is_some());
            if !one_library && unavailable_source_count(request, &targets) > 0 {
                return None;
            }
            let scope = if targets.iter().any(|t| t.parent.is_some()) {
                "owner-library"
            } else {
                "listing"
            };
            Some((targets, scope.to_owned()))
        }
        _ => None,
    }
}

impl IndexQuery {
    async fn project(
        mut self,
        state: &MediaServices,
        projection: Projection,
        selection: Option<Selection>,
        excluded: Vec<String>,
    ) -> Option<Value> {
        let search = self.search.as_mut()?;
        search.selection = selection;
        search.excluded_kinds = excluded;
        if projection == Projection::Upcoming {
            // Jellyfin starts the window at midnight UTC yesterday.
            search.upcoming_since = Some(
                chrono::Utc::now()
                    .date_naive()
                    .pred_opt()?
                    .and_hms_opt(0, 0, 0)?
                    .and_utc()
                    .timestamp(),
            );
        }
        if matches!(
            projection,
            Projection::Counts | Projection::Filters | Projection::Filters2
        ) {
            let snapshot = self.candidates(state, false).into_iter().next()?;
            let search = self.search.take()?;
            return tokio::task::spawn_blocking(move || {
                snapshot.listing.index()?.summary(&search, projection)
            })
            .await
            .ok()?;
        }
        self.json_page(state).await
    }

    async fn named_item(mut self, state: &MediaServices) -> Option<Value> {
        self.search.as_mut()?.exact_name = true;
        let mut page = self.json_page(state).await?;
        if page["TotalRecordCount"].as_u64()? != 1 {
            return None;
        }
        page.get_mut("Items")?.as_array_mut()?.pop()
    }

    /// Exact client IDs may be present in several complete type inventories.
    /// Never use a stale user overlay for a batch or for the refresh of one.
    pub(in crate::application::catalog) async fn items(
        &self,
        state: &MediaServices,
        ids: &[String],
    ) -> HashMap<String, Value> {
        let mut found = HashMap::new();
        for snapshot in self.candidates(state, true) {
            let missing = ids
                .iter()
                .filter(|id| !found.contains_key(*id))
                .cloned()
                .collect::<Vec<_>>();
            if missing.is_empty() {
                break;
            }
            if !snapshot
                .listing
                .index()
                .is_some_and(|index| missing.iter().any(|id| index.position(id).is_some()))
            {
                continue;
            }
            let source = snapshot.clone();
            let Ok(Some(raw)) =
                tokio::task::spawn_blocking(move || source.listing.by_ids(&missing)).await
            else {
                continue;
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
                for mut item in batch.items {
                    if let Some(search) = &self.search {
                        if let Some(index) = snapshot.listing.index() {
                            search.project_item(&mut item, &index.scope);
                        }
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

    async fn json_page(mut self, state: &MediaServices) -> Option<Value> {
        let page = self.page(state).await?;
        page.deliver(state, self.token.as_deref())
            .await
            .ok()?
            .into_json()
            .ok()
    }

    /// Select the requested page from the newest listing that covers it.
    pub(super) async fn page(&mut self, state: &MediaServices) -> Option<ServedPage> {
        let snapshots = &state.catalog_snapshots;
        let revision = snapshots.store_revision();
        let snapshot = self.candidates(state, false).into_iter().next()?;
        // A new order can require decoding a large library. Keep it off
        // the HTTP worker and never hold the listing cache lock while sorting.
        let search = self.search.take()?;
        let page = search.page;
        let source = snapshot.clone();
        // Candidate selection above checks viewer, sources, playback and
        // freshness on every hit. A rebuilt snapshot gets a new ID. Coalesce
        // simultaneous loads, including known coverage misses, per window.
        let rows = snapshots.home_rows();
        let mut raw = tokio::task::spawn_blocking(move || {
            let select = || source.listing.search_positions(&search);
            let (positions, total) = match search.home_key {
                Some(key) => rows.get_with((source.id, key), select),
                None => select(),
            }?;
            source.listing.render_search_page(&search, positions, total)
        })
        .await
        .ok()??;
        if snapshot.user_data_revision < self.user_data_revision {
            refresh_user_data(
                state,
                self.refresh.take()?,
                &snapshot,
                self.user_data_revision,
                &mut raw,
            )
            .await;
        }
        tracing::debug!(snapshot = snapshot.id, "Served page from catalog index");
        let id = PageId {
            snapshot: next_id(),
            revision,
            start: page.start_index,
            limit: page.limit,
        };
        Some(ServedPage::new(id, raw, None))
    }

    /// Fresh listings whose index may answer this query, newest first.
    fn candidates(&self, state: &MediaServices, by_id: bool) -> Vec<Arc<Snapshot>> {
        let Some(search) = &self.search else {
            return Vec::new();
        };
        // A page whose user data can be refreshed may come from a listing
        // that predates the viewer's latest change.
        let user_data = (by_id || self.refresh.is_none()).then_some(self.user_data_revision);
        state.catalog_snapshots.indexed(search, by_id, user_data)
    }
}
