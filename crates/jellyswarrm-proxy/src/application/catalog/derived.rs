//! Read Jellyfin projections from the same authorized inventory as /Items.
//! Only rewrite a clone. On a coverage miss the original route remains intact.
mod lookup;
use super::search::Selection;
use super::{
    library_resolution::resolve_plan, snapshots::SnapshotRequest, CatalogPlan, MediaServices,
    OperationRequest,
};
use crate::domain::ids::normalize_media_id;
pub(crate) use lookup::try_read;
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Projection {
    Counts,
    Filters,
    Filters2,
    Hints,
    Latest,
    Resume,
    Tracks,
    Seasons,
    Episodes,
    NextUp,
    Upcoming,
    Trailers,
    Root,
}

pub(crate) async fn read(
    state: &MediaServices,
    request: &OperationRequest,
    projection: Projection,
) -> Option<Value> {
    use Projection::*;
    let viewer = request.context.access_scope()?.user_id();
    if !state.catalog_snapshots.caching_enabled() {
        return None;
    }
    if matches!(projection, Latest | Resume) {
        let canonical = request.catalog_query().for_viewer(viewer);
        if !matches!(
            state.remove_prefix(canonical.path()),
            "/Items/Latest" | "/UserItems/Resume"
        ) {
            return None;
        }
    }
    let mut original_request = request.original_request.try_clone()?;
    let url = original_request.url_mut();
    let mut pairs = Vec::new();
    let mut term = None;
    let mut hints = lookup::HintSources::default();
    let mut grouped = true;
    let mut selection = None;
    let mut series = None;
    let mut season = None;
    let mut number = None;
    let mut anchor = None;
    let mut cutoff = None;
    let mut resumable = true;
    let mut excluded = Vec::new();
    let mut has_limit = false;
    let mut has_sort = false;
    for (key, value) in url.query_pairs() {
        match key.to_ascii_lowercase().as_str() {
            "recursive" if value.eq_ignore_ascii_case("true") => continue,
            "userid" | "api_key" | "apikey" => {}
            "isfavorite" if projection == Counts => {}
            "excludeactivesessions"
                if projection == Resume && value.eq_ignore_ascii_case("false") =>
            {
                continue
            }
            "excludeitemtypes" if projection == Resume => {
                for kind in value.split(',').map(str::trim) {
                    if kind.is_empty() {
                        return None;
                    }
                    excluded.push(kind.to_owned());
                }
                continue;
            }
            "includeitemtypes" if matches!(projection, Trailers | Upcoming) => return None,
            _ if projection == Trailers => {}
            "mediatypes" | "isplayed" if projection == Upcoming => return None,
            _ if matches!(projection, Counts | Root) => return None,
            "parentid" if projection == Tracks && series.is_none() => {
                series = Some(normalize_media_id(&value));
                continue;
            }
            "includeitemtypes" if projection == Tracks && value.eq_ignore_ascii_case("Audio") => {
                continue
            }
            "sortby"
                if projection == Tracks
                    && value.eq_ignore_ascii_case("ParentIndexNumber,IndexNumber,SortName") =>
            {
                continue
            }
            "sortorder" if projection == Tracks && value.eq_ignore_ascii_case("Ascending") => {
                continue
            }
            "parentid" if !matches!(projection, Seasons | Episodes | Tracks) => {}
            "includeitemtypes" if !matches!(projection, Seasons | Episodes | NextUp | Tracks) => {}
            "seasonid" if projection == Episodes && season.is_none() => {
                season = Some(normalize_media_id(&value));
                continue;
            }
            "season" if projection == Episodes && number.is_none() => {
                number = Some(value.parse().ok()?);
                continue;
            }
            "startitemid" if projection == Episodes && anchor.is_none() => {
                anchor = Some(normalize_media_id(&value));
                continue;
            }
            "ismissing"
                if matches!(projection, Seasons | Episodes)
                    && value.eq_ignore_ascii_case("false") => {}
            "seriesid" if projection == NextUp && series.is_none() => {
                series = Some(normalize_media_id(&value));
                continue;
            }
            "nextupdatecutoff" if projection == NextUp && cutoff.is_none() => {
                cutoff = Some(
                    chrono::DateTime::parse_from_rfc3339(&value)
                        .map(|d| d.timestamp_millis())
                        .ok()
                        .or_else(|| {
                            chrono::NaiveDate::parse_from_str(&value, "%Y-%m-%d")
                                .ok()?
                                .and_hms_opt(0, 0, 0)
                                .map(|d| d.and_utc().timestamp_millis())
                        })?,
                );
                continue;
            }
            "enableresumable" if projection == NextUp => {
                resumable = value.to_ascii_lowercase().parse().ok()?;
                continue;
            }
            "enablerewatching" if projection == NextUp && value.eq_ignore_ascii_case("false") => {
                continue
            }
            "isplayed" | "mediatypes" if matches!(projection, NextUp | Seasons | Episodes) => {
                return None
            }
            _ if matches!(projection, Filters | Filters2) => return None,
            "searchterm" if projection == Hints && term.is_none() && !value.trim().is_empty() => {
                term = Some(value.to_string())
            }
            "includepeople" | "includeartists" | "includegenres" | "includestudios"
            | "includemedia"
                if projection == Hints =>
            {
                hints.set(&key, &value)?;
                continue;
            }
            "limit" => has_limit = true,
            "startindex" => {}
            "groupitems" if projection == Latest => {
                grouped = value.to_ascii_lowercase().parse().ok()?;
                continue;
            }
            "sortby" if projection == Resume => has_sort = true,
            "sortorder" if projection == Resume => {}
            "fields"
            | "mediatypes"
            | "isplayed"
            | "enabletotalrecordcount"
            | "enableimagetypes"
            | "imagetypelimit"
            | "enableimages"
            | "enableuserdata"
                if projection != Hints => {}
            _ => return None,
        }
        pairs.push((key.into_owned(), value.into_owned()));
    }
    if projection == Hints {
        let scoped = pairs.iter().any(|(key, _)| {
            key.eq_ignore_ascii_case("ParentId") || key.eq_ignore_ascii_case("IncludeItemTypes")
        });
        if !scoped {
            term.as_ref()?;
            let result = hints.search(state, request, &pairs).await?;
            return render_hints(result, term?);
        }
        if hints.explicit() {
            return None;
        }
    }
    let base = state
        .url_prefix()
        .map_or_else(String::new, |p| format!("/{p}"));
    url.set_path(&format!("{base}/Items"));
    {
        let mut query = url.query_pairs_mut();
        query
            .clear()
            .extend_pairs(pairs)
            .append_pair("Recursive", "true");
        match projection {
            Counts => {}
            Root => {
                query
                    .append_pair("IncludeItemTypes", "UserRootFolder")
                    .append_pair("Limit", "2");
            }
            Filters2 => {
                query.append_pair("Fields", "Genres,Tags,MediaStreams");
            }
            Filters => {
                query.append_pair("Fields", "Genres,Tags");
            }
            Hints => {
                term.as_ref()?;
            }
            Latest => {
                // Latest can group episodes by series and tracks by album.
                if grouped {
                    selection = Some(Selection::GroupedLatest);
                }
                if !has_limit {
                    query.append_pair("Limit", "20");
                }
                query
                    .append_pair("SortBy", "DateCreated")
                    .append_pair("SortOrder", "Descending");
            }
            Tracks => {
                query.append_pair("IncludeItemTypes", "Audio");
                selection = Some(Selection::Children {
                    parent: series?,
                    album: true,
                    season: None,
                    number: None,
                    anchor: None,
                });
            }
            Seasons | Episodes => {
                let series = normalize_media_id(&crate::protocol::url::contains_id(
                    request.original_request.url(),
                    "Shows",
                )?);
                query.append_pair(
                    "IncludeItemTypes",
                    if projection == Seasons {
                        "Season"
                    } else {
                        "Episode"
                    },
                );
                selection = Some(Selection::Children {
                    parent: series,
                    album: false,
                    season,
                    number,
                    anchor,
                });
            }
            Trailers => {
                query.append_pair("IncludeItemTypes", "Trailer");
            }
            Upcoming => {
                query
                    .append_pair("IncludeItemTypes", "Episode")
                    .append_pair("SortBy", "PremiereDate,SortName");
            }
            NextUp => {
                query.append_pair("IncludeItemTypes", "Episode");
                selection = Some(Selection::NextUp {
                    series,
                    cutoff,
                    resumable,
                });
            }
            Resume => {
                query.append_pair("Filters", "IsResumable");
                if !has_sort {
                    query
                        .append_pair("SortBy", "DatePlayed")
                        .append_pair("SortOrder", "Descending");
                }
            }
        }
    }
    let snapshot = inventory_snapshot(state, request, original_request, None).await?;
    let mut result = snapshot
        .project(state, projection, selection, excluded)
        .await?;
    match projection {
        Counts | Filters | Filters2 | Resume | Seasons | Episodes | NextUp | Tracks | Trailers
        | Upcoming => Some(result),
        Latest => Some(result.get_mut("Items")?.take()),
        Root => {
            if result["TotalRecordCount"].as_u64()? != 1 {
                return None;
            }
            result.get_mut("Items")?.as_array_mut()?.pop()
        }
        Hints => render_hints(result, term?),
    }
}

/// A projection needs a complete inventory. Never treat missing sources as empty.
async fn inventory_snapshot(
    state: &MediaServices,
    request: &OperationRequest,
    original_request: reqwest::Request,
    lookup_scope: Option<&str>,
) -> Option<SnapshotRequest> {
    let probe = OperationRequest {
        original_request,
        context: request.context.clone(),
        body_analysis: None,
    };
    let query = probe.catalog_query();
    let (targets, scope) = match resolve_plan(state, &probe, &query, true).await.ok()? {
        CatalogPlan::Virtual {
            targets,
            catalog_scope_key,
            skipped_targets: 0,
        } => (targets, catalog_scope_key),
        CatalogPlan::Interleaved(targets) => {
            let scope = if targets.iter().any(|t| t.parent.is_some()) {
                "owner-library"
            } else {
                "listing"
            };
            (targets, scope.to_owned())
        }
        _ => return None,
    };
    let scope = lookup_scope.unwrap_or(&scope);
    let (snapshot, _) = SnapshotRequest::prepare(state, &probe, query, &targets, scope).await;
    Some(snapshot)
}

fn render_hints(mut result: Value, term: String) -> Option<Value> {
    let mut items = result.get_mut("Items")?.take();
    for hint in items.as_array_mut()? {
        let item = hint.take();
        *hint = json!({"Id":item["Id"],"ItemId":item["Id"],"MatchedTerm":term});
        for key in [
            "Name",
            "Type",
            "MediaType",
            "ProductionYear",
            "IndexNumber",
            "ParentIndexNumber",
            "IsFolder",
            "RunTimeTicks",
            "StartDate",
            "EndDate",
            "Status",
            "Album",
            "AlbumId",
            "AlbumArtist",
            "Artists",
            "ChannelId",
            "ChannelName",
            "PrimaryImageAspectRatio",
        ] {
            if let Some(value) = item.get(key) {
                hint[key] = value.clone();
            }
        }
        if let Some(series) = item.get("SeriesName") {
            hint["Series"] = series.clone();
        }
        if let Some(tag) = item["ImageTags"].get("Primary") {
            hint["PrimaryImageTag"] = tag.clone();
        }
    }
    Some(json!({"SearchHints":items,"TotalRecordCount":result["TotalRecordCount"]}))
}

/// Only explicit projections can be satisfied by a listing. A plain detail
/// request expects the backend's full DTO, including fields absent on grids.
async fn detail(
    state: &MediaServices,
    request: &OperationRequest,
    id: &str,
    viewer: &str,
) -> Option<Value> {
    let mut original_request = request.original_request.try_clone()?;
    let url = original_request.url_mut();
    let mut fields = Vec::new();
    for (key, value) in url.query_pairs() {
        match key.to_ascii_lowercase().as_str() {
            "fields" => fields.extend(value.split(',').map(|s| s.trim().to_ascii_lowercase())),
            "userid" | "api_key" | "apikey" | "imagetypelimit" | "enableimagetypes"
            | "enableuserdata" | "enableimages" => {}
            _ => return None,
        }
    }
    if fields.is_empty() || fields.iter().any(String::is_empty) {
        return None;
    }
    let snapshot = lookup::prepare(state, request, original_request, "Items").await?;
    let id = normalize_media_id(id);
    let mut indexed = snapshot
        .indexed_items(state, std::slice::from_ref(&id))
        .await;
    let item = indexed.remove(&id)?;
    match item["Type"].as_str()? {
        "Series" | "Season" | "MusicAlbum" | "MusicArtist" => {}
        // A playable aggregate must reconcile all reachable sources and
        // preserve any dynamic sources already negotiated by this viewer.
        "Movie" | "Audio" | "Episode" | "Video" | "MusicVideo"
            if fields.iter().any(|f| f == "mediasources")
                && state
                    .media_storage
                    .get_media_version_detail_route(&id.as_str().into(), viewer)
                    .await
                    .ok()?
                    .is_none()
                && state
                    .media_storage
                    .get_media_version_group(&id.as_str().into())
                    .await
                    .ok()?
                    .is_none()
                && item["MediaSources"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
                && item["UserData"].is_object() => {}
        _ => return None,
    }
    if let Some(token) = request.context.authorization().and_then(|a| a.token_ref()) {
        state
            .client_sessions
            .cache_media_response(token, &item)
            .await;
    }
    Some(item)
}
