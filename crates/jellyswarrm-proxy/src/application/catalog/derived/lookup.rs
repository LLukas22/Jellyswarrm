//! Check catalog access before selecting any upstream. A miss leaves the
//! original operation intact for the caller's normal fallback.
use super::{MediaServices, OperationRequest, Projection, SnapshotRequest};
use crate::{application::error::ApplicationError, domain::ids::normalize_media_id};
use serde_json::Value;

pub(super) async fn prepare(
    state: &MediaServices,
    request: &OperationRequest,
    mut original_request: reqwest::Request,
    directory: &str,
) -> Option<SnapshotRequest> {
    let prefix = state
        .url_prefix()
        .map_or_else(String::new, |p| format!("/{p}"));
    let url = original_request.url_mut();
    url.set_path(&format!("{prefix}/{directory}"));
    if directory == "Items" {
        url.query_pairs_mut().append_pair("Recursive", "true");
    }
    super::inventory_snapshot(state, request, original_request, Some("lookup")).await
}

enum Lookup {
    Listing(Projection),
    Named(&'static str),
    UserData,
}

/// Item details and ancestors stay with the owner: Jellyfin returns its full
/// DTO for `/Items/{id}` regardless of `Fields`, and translates physical
/// folders to library roots that a recursive listing never contains.
pub(crate) async fn try_read(
    state: &MediaServices,
    request: &OperationRequest,
) -> Result<Option<Value>, ApplicationError> {
    use Lookup::*;
    let Some(scope) = request.context.access_scope() else {
        return Ok(None);
    };
    if !request.can_reuse_read()
        || !state.catalog_snapshots.caching_enabled()
        || request
            .context
            .backends()
            .sessions
            .as_ref()
            .is_none_or(Vec::is_empty)
    {
        return Ok(None);
    }
    let url = request.original_request.url();
    let mut parts = state.remove_prefix(url.path()).trim_matches('/').split('/');
    let base = parts.next().unwrap_or_default();
    let tail = parts.next().unwrap_or_default();
    let action = parts.next();
    if parts.next().is_some() {
        return Ok(None);
    }
    let route = match (base.to_ascii_lowercase().as_str(), action) {
        ("search", None) if tail.eq_ignore_ascii_case("Hints") => Listing(Projection::Hints),
        ("shows", None) if tail.eq_ignore_ascii_case("Upcoming") => Listing(Projection::Upcoming),
        ("trailers", None) if tail.is_empty() => Listing(Projection::Trailers),
        ("items", None) if tail.eq_ignore_ascii_case("Counts") => Listing(Projection::Counts),
        ("useritems", Some(a)) if a.eq_ignore_ascii_case("UserData") => UserData,
        ("genres", None) => Named("Genres"),
        ("musicgenres", None) => Named("MusicGenres"),
        ("artists", None) => Named("Artists"),
        ("persons", None) => Named("Persons"),
        ("studios", None) => Named("Studios"),
        ("years", None) => Named("Years"),
        _ => return Ok(None),
    };
    request.validate_access(url, &state.url_selection).await?;
    Ok(match route {
        Listing(projection) => super::read(state, request, projection).await,
        _ => lookup(state, request, scope.user_id(), route, tail).await,
    })
}

async fn lookup(
    state: &MediaServices,
    request: &OperationRequest,
    viewer: &str,
    route: Lookup,
    tail: &str,
) -> Option<Value> {
    let mut original = request.original_request.try_clone()?;
    for (key, value) in original.url().query_pairs() {
        match key.to_ascii_lowercase().as_str() {
            "userid" if normalize_media_id(&value) == normalize_media_id(viewer) => {}
            "api_key" | "apikey" => {}
            _ => return None,
        }
    }
    if let Lookup::Named(directory) = route {
        let name = percent_encoding::percent_decode_str(tail)
            .decode_utf8()
            .ok()?;
        if name.trim().is_empty() {
            return None;
        }
        original
            .url_mut()
            .query_pairs_mut()
            .append_pair("SearchTerm", &name)
            .append_pair("Limit", "2");
        // Match before server labels are applied. Never pick an arbitrary
        // server when more than one visible row has the same name.
        let directory = if directory == "MusicGenres" {
            // Jellyfin has no MusicGenres listing. Only accept a real
            // MusicGenre row from /Items, never a similarly named Genre.
            original
                .url_mut()
                .query_pairs_mut()
                .append_pair("IncludeItemTypes", "MusicGenre");
            "Items"
        } else {
            directory
        };
        return prepare(state, request, original, directory)
            .await?
            .named_item(state)
            .await;
    }
    let snapshot = prepare(state, request, original, "Items").await?;
    let id = normalize_media_id(tail);
    let mut item = snapshot
        .indexed_items(state, std::slice::from_ref(&id))
        .await
        .remove(&id)?;
    let mut data = item.get_mut("UserData")?.take();
    data.as_object_mut()?
        .insert("ItemId".into(), Value::String(id));
    Some(data)
}

// Directory rows have independent identities. Combine only complete sources
// in a stable category order, consuming the requested offset and limit once.
#[derive(Default)]
pub(super) struct HintSources(std::collections::HashMap<String, bool>);

impl HintSources {
    pub(super) fn set(&mut self, key: &str, value: &str) -> Option<()> {
        self.0
            .insert(
                key.to_ascii_lowercase(),
                value.to_ascii_lowercase().parse().ok()?,
            )
            .is_none()
            .then_some(())
    }
    pub(super) fn explicit(&self) -> bool {
        !self.0.is_empty()
    }

    pub(super) async fn search(
        &self,
        state: &MediaServices,
        request: &OperationRequest,
        pairs: &[(String, String)],
    ) -> Option<Value> {
        let page = request.catalog_query().pagination;
        let mut start = page.start_index;
        let mut remaining = page.limit.unwrap_or(usize::MAX);
        let mut total = 0usize;
        let mut items = Vec::new();
        for (flag, directory) in [
            ("includemedia", "Items"),
            ("includepeople", "Persons"),
            ("includegenres", "Genres"),
            ("includestudios", "Studios"),
            ("includeartists", "Artists"),
        ] {
            if self.0.get(flag) == Some(&false) {
                continue;
            }
            let mut original = request.original_request.try_clone()?;
            {
                let mut query = original.url_mut().query_pairs_mut();
                query.clear().extend_pairs(pairs.iter().filter(|(k, _)| {
                    !k.eq_ignore_ascii_case("StartIndex") && !k.eq_ignore_ascii_case("Limit")
                }));
                query.append_pair("StartIndex", &start.to_string());
                if page.limit.is_some() {
                    query.append_pair("Limit", &remaining.to_string());
                }
            }
            let excluded = if directory == "Items" {
                ["Person", "Genre", "Studio", "MusicArtist"]
                    .map(String::from)
                    .to_vec()
            } else {
                Vec::new()
            };
            let mut source = prepare(state, request, original.try_clone()?, directory)
                .await?
                .project(state, Projection::Hints, None, excluded)
                .await;
            if source.is_none()
                && directory == "Persons"
                && self.0.get("includeartists") != Some(&false)
            {
                original
                    .url_mut()
                    .query_pairs_mut()
                    .append_pair("ExcludePersonTypes", "Artist,AlbumArtist");
                source = prepare(state, request, original, directory)
                    .await?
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
}
