//! Endpoints that show items in another form than a listing, such as search
//! hints, counts or the Next Up feed. Each reads the same inventory as
//! `/Items`: [`Projection::criteria`] turns the client's query into the listing
//! that answers it, and the result is presented as the endpoint expects.
use crate::{CatalogQuery, Pagination, Selection};
use jellyswarrm_media::normalize_media_id;
use serde_json::{json, Value};
use std::collections::HashMap;

/// What a client endpoint shows of the inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Projection {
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
}

/// The item listing that answers a [`Projection`], to be run as a query of its
/// own. The client's query stays as it is for a coverage miss.
pub struct Criteria {
    /// Every parameter except paging, for [`CatalogQuery::new`].
    pub parameters: Vec<(String, String)>,
    pub page: Pagination,
    pub selection: Option<Selection>,
    pub excluded_kinds: Vec<String>,
    /// Set for [`Projection::Hints`].
    pub hints: Option<SearchHints>,
}

/// What a hint search looks through.
pub struct SearchHints {
    /// The search term as the client wrote it.
    pub term: String,
    /// `None` when the search is limited to a folder or to item types, which
    /// one item listing answers. Otherwise the search covers every directory
    /// and the media itself, except those the client switched off here, by
    /// lowercase parameter such as `includepeople`.
    pub directories: Option<HashMap<String, bool>>,
}

impl Projection {
    /// `None` when the query has an option the index does not implement.
    /// `show` is the series named by the path of [`Self::Seasons`] and
    /// [`Self::Episodes`].
    pub fn criteria(self, query: &CatalogQuery, show: Option<&str>) -> Option<Criteria> {
        use Projection::*;
        let projection = self;
        let mut page = query.pagination;
        if matches!(projection, Counts | Filters | Filters2) && page != Pagination::unbounded() {
            return None;
        }
        let mut parameters = Vec::with_capacity(query.parameters().len() + 4);
        let mut term = None;
        let mut directories = HashMap::new();
        let mut grouped = true;
        let mut selection = None;
        let mut series = None;
        let mut season = None;
        let mut number = None;
        let mut anchor = None;
        let mut cutoff = None;
        let mut resumable = true;
        let mut excluded = Vec::new();
        let mut has_sort = false;
        for (key, value) in query.parameters() {
            match key.to_ascii_lowercase().as_str() {
                "recursive" if value.eq_ignore_ascii_case("true") => continue,
                "api_key" | "apikey" => continue,
                "userid" => {}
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
                _ if projection == Counts => return None,
                "parentid" if projection == Tracks && series.is_none() => {
                    series = Some(normalize_media_id(value));
                    continue;
                }
                "includeitemtypes"
                    if projection == Tracks && value.eq_ignore_ascii_case("Audio") =>
                {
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
                "includeitemtypes"
                    if !matches!(projection, Seasons | Episodes | NextUp | Tracks) => {}
                "seasonid" if projection == Episodes && season.is_none() => {
                    season = Some(normalize_media_id(value));
                    continue;
                }
                "season" if projection == Episodes && number.is_none() => {
                    number = Some(value.parse().ok()?);
                    continue;
                }
                "startitemid" if projection == Episodes && anchor.is_none() => {
                    anchor = Some(normalize_media_id(value));
                    continue;
                }
                "ismissing"
                    if matches!(projection, Seasons | Episodes)
                        && value.eq_ignore_ascii_case("false") => {}
                "seriesid" if projection == NextUp && series.is_none() => {
                    series = Some(normalize_media_id(value));
                    continue;
                }
                "nextupdatecutoff" if projection == NextUp && cutoff.is_none() => {
                    cutoff = Some(
                        chrono::DateTime::parse_from_rfc3339(value)
                            .map(|d| d.timestamp_millis())
                            .ok()
                            .or_else(|| {
                                chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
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
                // Off is the default of both.
                "enablerewatching" | "disablefirstepisode"
                    if projection == NextUp && value.eq_ignore_ascii_case("false") =>
                {
                    continue
                }
                "isplayed" | "mediatypes" if matches!(projection, NextUp | Seasons | Episodes) => {
                    return None
                }
                _ if matches!(projection, Filters | Filters2) => return None,
                "searchterm"
                    if projection == Hints && term.is_none() && !value.trim().is_empty() =>
                {
                    term = Some(value.to_string())
                }
                "includepeople" | "includeartists" | "includegenres" | "includestudios"
                | "includemedia"
                    if projection == Hints =>
                {
                    let enabled = value.to_ascii_lowercase().parse().ok()?;
                    if directories
                        .insert(key.to_ascii_lowercase(), enabled)
                        .is_some()
                    {
                        return None;
                    }
                    continue;
                }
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
            parameters.push((key.clone(), value.clone()));
        }
        let mut hints = None;
        if projection == Hints {
            let term = term?;
            let scoped = parameters.iter().any(|(key, _)| {
                key.eq_ignore_ascii_case("ParentId") || key.eq_ignore_ascii_case("IncludeItemTypes")
            });
            if !scoped {
                return Some(Criteria {
                    parameters,
                    page,
                    selection: None,
                    excluded_kinds: Vec::new(),
                    hints: Some(SearchHints {
                        term,
                        directories: Some(directories),
                    }),
                });
            }
            if !directories.is_empty() {
                return None;
            }
            hints = Some(SearchHints {
                term,
                directories: None,
            });
        }
        let mut select = |key: &str, value: &str| parameters.push((key.into(), value.into()));
        select("Recursive", "true");
        match projection {
            Counts | Hints => {}
            Filters2 => select("Fields", "Genres,Tags,MediaStreams"),
            Filters => select("Fields", "Genres,Tags"),
            Latest => {
                // Latest can group episodes by series and tracks by album.
                if grouped {
                    selection = Some(Selection::GroupedLatest);
                }
                page.limit = page.limit.or(Some(20));
                select("SortBy", "DateCreated");
                select("SortOrder", "Descending");
            }
            Tracks => {
                select("IncludeItemTypes", "Audio");
                selection = Some(Selection::Children {
                    parent: series?,
                    album: true,
                    season: None,
                    number: None,
                    anchor: None,
                });
            }
            Seasons | Episodes => {
                let kind = if projection == Seasons {
                    "Season"
                } else {
                    "Episode"
                };
                select("IncludeItemTypes", kind);
                selection = Some(Selection::Children {
                    parent: normalize_media_id(show?),
                    album: false,
                    season,
                    number,
                    anchor,
                });
            }
            Trailers => select("IncludeItemTypes", "Trailer"),
            Upcoming => {
                select("IncludeItemTypes", "Episode");
                select("SortBy", "PremiereDate,SortName");
            }
            NextUp => {
                select("IncludeItemTypes", "Episode");
                selection = Some(Selection::NextUp {
                    series,
                    cutoff,
                    resumable,
                });
            }
            Resume => {
                select("Filters", "IsResumable");
                if !has_sort {
                    select("SortBy", "DatePlayed");
                    select("SortOrder", "Descending");
                }
            }
        }
        Some(Criteria {
            parameters,
            page,
            selection,
            excluded_kinds: excluded,
            hints,
        })
    }
}

impl SearchHints {
    /// Present a page of items as `/Search/Hints` does.
    pub fn render(self, mut result: Value) -> Option<Value> {
        let mut items = result.get_mut("Items")?.take();
        for hint in items.as_array_mut()? {
            let item = hint.take();
            *hint = json!({"Id":item["Id"],"ItemId":item["Id"],"MatchedTerm":self.term});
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn criteria(projection: Projection, query: &str) -> Option<Criteria> {
        let url = format!("http://proxy/Projection?{query}");
        projection.criteria(&CatalogQuery::from_url(&url.parse().unwrap()), Some("show"))
    }

    #[test]
    fn a_projection_becomes_the_listing_that_answers_it() {
        let episodes = criteria(
            Projection::Episodes,
            "SeasonId=s1&Fields=Overview&StartIndex=2&Limit=5",
        )
        .unwrap();
        assert_eq!(
            episodes.parameters,
            [
                ("Fields", "Overview"),
                ("Recursive", "true"),
                ("IncludeItemTypes", "Episode")
            ]
            .map(|(key, value)| (key.to_string(), value.to_string()))
        );
        assert_eq!(
            (episodes.page.start_index, episodes.page.limit),
            (2, Some(5))
        );
        assert!(matches!(
            episodes.selection,
            Some(Selection::Children { parent, season: Some(season), album: false, .. })
                if parent == "show" && season == "s1"
        ));
        let latest = criteria(Projection::Latest, "GroupItems=false").unwrap();
        assert!(latest.selection.is_none());
        assert_eq!(latest.page.limit, Some(20));
    }

    #[test]
    fn unsupported_options_are_left_to_the_backend() {
        for (projection, query) in [
            (Projection::Episodes, "FutureOption=1"),
            (Projection::NextUp, "EnableRewatching=true"),
            (Projection::Counts, "Limit=1"),
            (Projection::Hints, "Limit=5"),
            (
                Projection::Hints,
                "SearchTerm=a&ParentId=p&IncludePeople=false",
            ),
        ] {
            assert!(criteria(projection, query).is_none(), "{query}");
        }
    }

    #[test]
    fn unscoped_hints_search_every_directory_the_client_left_on() {
        let hints = |query| criteria(Projection::Hints, query).unwrap().hints.unwrap();
        let everywhere = hints("SearchTerm=Al&IncludePeople=False");
        assert_eq!(
            everywhere.directories,
            Some(HashMap::from([("includepeople".into(), false)]))
        );
        let scoped = hints("SearchTerm=Al&IncludeItemTypes=Movie");
        assert!(scoped.directories.is_none());
        let rendered = scoped
            .render(json!({
                "Items": [{"Id": "a", "Name": "Alpha", "Type": "Movie", "SeriesName": "Show",
                           "Overview": "hidden", "ImageTags": {"Primary": "tag"}}],
                "TotalRecordCount": 1
            }))
            .unwrap();
        assert_eq!(
            rendered,
            json!({
                "SearchHints": [{"Id": "a", "ItemId": "a", "MatchedTerm": "Al", "Name": "Alpha",
                                 "Type": "Movie", "Series": "Show", "PrimaryImageTag": "tag"}],
                "TotalRecordCount": 1
            })
        );
    }
}
