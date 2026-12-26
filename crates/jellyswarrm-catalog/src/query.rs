//! Canonical catalog intent and the single owner of catalog route interpretation.
//! To support another endpoint or alias, extend [`CatalogEndpoint::from_path`];
//! everything that treats endpoints differently reads that classification.
//! The wire request remains intact for translation; client pagination is not
//! part of materialized query identity.
use crate::Pagination;
use jellyswarrm_media::normalize_media_id;

/// What a catalog path asks for. Matching only the trailing segments keeps this
/// independent of the configured URL prefix, and matching whole segments keeps
/// a prefix or item ID such as `latest-items` from selecting an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogEndpoint {
    /// `/Users/{id}/Views`, `/UserViews`
    UserViews,
    /// `/Library/MediaFolders`
    MediaFolders,
    /// `/Items`, `/Users/{id}/Items`
    Items,
    /// `/Items/Latest`, `/Users/{id}/Items/Latest`
    Latest,
    /// `/Items/Suggestions`, `/Users/{id}/Items/Suggestions`
    Suggestions,
    /// `/UserItems/Resume`, `/Users/{id}/Items/Resume`
    Resume,
    /// `/Shows/NextUp`
    NextUp,
    /// `/Shows/{id}/Seasons`
    ShowSeasons,
    /// `/Shows/{id}/Episodes`
    ShowEpisodes,
    /// `/LiveTv/Programs`
    LiveTvPrograms,
    /// `/LiveTv/Programs/Recommended`
    RecommendedPrograms,
    /// Artist and album-artist directories.
    Artists,
    /// Listings without endpoint-specific policy, such as `/Genres`.
    Other,
}

impl CatalogEndpoint {
    pub fn from_url(url: &url::Url) -> Self {
        Self::from_path(url.path())
    }

    fn from_path(path: &str) -> Self {
        let path = path.to_ascii_lowercase();
        let segments = path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();
        match segments.as_slice() {
            [.., "users", _, "views"] | [.., "userviews"] => Self::UserViews,
            [.., "library", "mediafolders"] => Self::MediaFolders,
            [.., "items", "latest"] => Self::Latest,
            [.., "items", "suggestions"] => Self::Suggestions,
            [.., "items" | "useritems", "resume"] => Self::Resume,
            [.., "shows", "nextup"] => Self::NextUp,
            [.., "shows", _, "seasons"] => Self::ShowSeasons,
            [.., "shows", _, "episodes"] => Self::ShowEpisodes,
            [.., "livetv", "programs"] => Self::LiveTvPrograms,
            [.., "livetv", "programs", "recommended"] => Self::RecommendedPrograms,
            [.., "artists"] | [.., "artists", "albumartists"] => Self::Artists,
            [.., "items"] => Self::Items,
            _ => Self::Other,
        }
    }

    pub fn is_library_root(self) -> bool {
        matches!(self, Self::UserViews | Self::MediaFolders)
    }

    /// The upstream caps these itself, so a fetch returns a bounded window
    /// rather than an inventory that can be scanned page by page.
    pub fn is_upstream_limited(self) -> bool {
        matches!(self, Self::Latest | Self::Suggestions)
    }

    /// Windowed feeds rather than listings of a stable collection.
    pub fn is_feed(self) -> bool {
        self.is_upstream_limited()
            || matches!(
                self,
                Self::Resume | Self::NextUp | Self::RecommendedPrograms
            )
    }

    /// The listing `Resume` filters, in the spelling and under the prefix of
    /// `path`. `None` once `path` no longer addresses `Resume`, so preparing an
    /// already rewritten URL again changes nothing.
    pub fn resume_listing_path(self, path: &str) -> Option<String> {
        (self == Self::Resume && Self::from_path(path) == Self::Resume).then(|| {
            let base = parent_path(path);
            if last_segment(base).eq_ignore_ascii_case("UserItems") {
                format!("{}/Items", parent_path(base))
            } else {
                base.to_string()
            }
        })
    }

    /// `/Library/MediaFolders` as the same viewer's `/Users/{id}/Views`.
    pub fn media_folders_views_path(path: &str, user_id: &str) -> String {
        format!("{}/Users/{user_id}/Views", parent_path(parent_path(path)))
    }

    /// An item listing with no parent and no filters lists the viewer's root,
    /// i.e. their libraries (jellyfin-kodi reads its library list this way and
    /// unions it with Views).
    pub fn lists_viewer_root(url: &url::Url) -> bool {
        Self::from_path(url.path()) == Self::Items
            && has_only_presentation_parameters(url)
            && (is_user_scoped(url.path())
                || url
                    .query_pairs()
                    .any(|(key, _)| key.eq_ignore_ascii_case("UserId")))
    }

    /// The viewer's root listing as the same viewer's Views under the prefix
    /// of `url`, so assigned originals never appear beside their virtual
    /// library. `None` for any other request.
    pub fn root_items_views_path(url: &url::Url, user_id: &str) -> Option<String> {
        Self::lists_viewer_root(url).then(|| {
            let mut base = parent_path(url.path());
            if is_user_scoped(url.path()) {
                base = parent_path(parent_path(base));
            }
            format!("{base}/Users/{user_id}/Views")
        })
    }
}

fn is_user_scoped(path: &str) -> bool {
    last_segment(parent_path(parent_path(path))).eq_ignore_ascii_case("Users")
}

/// Whether only collections or playlists are asked for. If the named library
/// has none, Jellyfin lists those of all libraries instead.
pub fn asks_only_for_lists(kinds: &[impl AsRef<str>]) -> bool {
    let is_list = |kind: &_| {
        let mut lists = ["BoxSet", "Playlist"].iter();
        lists.any(|list| AsRef::<str>::as_ref(kind).eq_ignore_ascii_case(list))
    };
    !kinds.is_empty() && kinds.iter().all(is_list)
}

/// Only display and paging parameters: no ParentId, Recursive or filters.
pub fn has_only_presentation_parameters(url: &url::Url) -> bool {
    url.query_pairs().all(|(key, _)| presentation_key(&key))
}

fn presentation_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "userid"
            | "fields"
            | "startindex"
            | "limit"
            | "enableimages"
            | "enableuserdata"
            | "enableimagetypes"
            | "imagetypelimit"
            | "api_key"
            | "apikey"
    )
}

fn parent_path(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent)
}

fn last_segment(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Item types that change with the guide or a channel's own source, without a
/// library event.
const LIVE_TV_TYPES: &[&str] = &[
    "TvChannel",
    "LiveTvChannel",
    "TvProgram",
    "LiveTvProgram",
    "Program",
    "Recording",
    "Channel",
    "ChannelFolderItem",
];

/// One listing request: the endpoint, the requested page, and every other
/// parameter as the client sent it.
pub struct CatalogQuery {
    endpoint: CatalogEndpoint,
    pub pagination: Pagination,
    // Retain every extension and duplicate value, rather than reconstructing a
    // query from the fields understood by this proxy.
    path: String,
    parameters: Vec<(String, String)>,
    /// The client's first `SeriesId` or `SeasonId`. Sorting the parameters by
    /// key loses which of the two came first.
    series_parent: Option<String>,
}

/// How many items Jellyfin's Latest has if the client does not say.
const DEFAULT_LATEST: usize = 20;

impl CatalogQuery {
    pub fn from_url(url: &url::Url) -> Self {
        let mut pagination = Pagination::unbounded();
        let mut pairs = Vec::new();
        let mut series_parent = None;
        for (key, value) in url.query_pairs() {
            if key.eq_ignore_ascii_case("StartIndex") {
                if let Ok(start) = value.parse() {
                    pagination.start_index = start;
                }
            } else if key.eq_ignore_ascii_case("Limit") {
                if let Ok(limit) = value.parse() {
                    pagination.limit = Some(limit);
                }
            } else {
                if series_parent.is_none()
                    && (key.eq_ignore_ascii_case("SeriesId")
                        || key.eq_ignore_ascii_case("SeasonId"))
                {
                    series_parent = Some(value.clone().into_owned());
                }
                pairs.push((key.into_owned(), value.into_owned()));
            }
        }
        let mut query = Self {
            series_parent,
            ..Self::new(url.path().to_string(), pairs, pagination)
        };
        if query.endpoint == CatalogEndpoint::Latest {
            query.pagination.limit.get_or_insert(DEFAULT_LATEST);
        }
        query
    }

    /// Criteria the proxy selects itself, such as the listing that answers a
    /// projection. They describe an index read, never an upstream request.
    pub fn new(
        path: String,
        mut parameters: Vec<(String, String)>,
        pagination: Pagination,
    ) -> Self {
        // Jellyfin keys are case-insensitive. Stable grouping must preserve the
        // relative order of mixed-case duplicates (notably SortBy/SortOrder),
        // because their value order determines primary and secondary criteria.
        parameters.sort_by_key(|(key, _)| key.to_ascii_lowercase());
        Self {
            endpoint: CatalogEndpoint::from_path(&path),
            pagination,
            path,
            parameters,
            series_parent: None,
        }
    }

    /// The path every alias of this listing shares for `viewer`. `None` when
    /// the route has no aliases.
    pub fn viewer_path(&self, viewer: &str) -> Option<String> {
        let path = self.path.trim_end_matches('/');
        let parent = parent_path(path);
        let (prefix, canonical) = match self.endpoint {
            CatalogEndpoint::UserViews => (parent, "UserViews"),
            CatalogEndpoint::Items => (parent, "Items"),
            CatalogEndpoint::Latest => (parent_path(parent), "Items/Latest"),
            CatalogEndpoint::Resume => (parent_path(parent), "UserItems/Resume"),
            _ if self.is_search_directory() => (parent, last_segment(path)),
            _ => return None,
        };
        let users = parent_path(prefix);
        let base = if last_segment(users).eq_ignore_ascii_case("Users")
            && normalize_media_id(last_segment(prefix)) == normalize_media_id(viewer)
        {
            parent_path(users)
        } else {
            prefix
        };
        Some(format!("{base}/{canonical}"))
    }

    /// Normalize only the cache lookup. Keep the client's wire route and
    /// unknown extension parameters intact for a cold fetch.
    pub fn for_viewer(mut self, viewer: &str) -> Self {
        let Some(path) = self.viewer_path(viewer) else {
            return self;
        };
        self.path = path;
        let viewer = normalize_media_id(viewer);
        self.parameters.retain_mut(|(key, value)| {
            if key.eq_ignore_ascii_case("UserId") && normalize_media_id(value) == viewer {
                return false;
            }
            // Clients differ in whether they spell out these defaults.
            if value.eq_ignore_ascii_case("true")
                && ["EnableImages", "EnableUserData"]
                    .iter()
                    .any(|default| key.eq_ignore_ascii_case(default))
            {
                return false;
            }
            if key.eq_ignore_ascii_case("ParentId") {
                *value = normalize_media_id(value);
            }
            if matches!(
                key.to_ascii_lowercase().as_str(),
                "parentid"
                    | "userid"
                    | "fields"
                    | "sortby"
                    | "sortorder"
                    | "recursive"
                    | "includeitemtypes"
                    | "enableimagetypes"
                    | "imagetypelimit"
                    | "enableimages"
                    | "enableuserdata"
                    | "enabletotalrecordcount"
                    | "searchterm"
            ) {
                key.make_ascii_lowercase();
            }
            true
        });
        self
    }

    /// The query's identity for caching. Credentials passed in the query string
    /// are left out, so the same listing requested with different tokens has
    /// one identity.
    pub fn identity(&self) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(self.parameters.iter().filter(|(key, _)| {
                !key.eq_ignore_ascii_case("api_key") && !key.eq_ignore_ascii_case("ApiKey")
            }))
            .finish();
        format!("{}?{query}", self.path)
    }

    pub fn metadata_identity(&self) -> String {
        format!("{}|{:?}", self.identity(), self.pagination)
    }

    pub fn is_search_directory(&self) -> bool {
        self.endpoint == CatalogEndpoint::Artists
            || (self.endpoint == CatalogEndpoint::Other
                && matches!(
                    last_segment(self.path.trim_end_matches('/'))
                        .to_ascii_lowercase()
                        .as_str(),
                    "persons" | "studios" | "genres" | "musicgenres" | "years"
                ))
    }

    /// Whether every change to this listing comes with a library event, so a
    /// silent event stream proves it unchanged. An allow-list: only search
    /// directories and the untyped video list, with parameters known to
    /// select or shape library items. Anything else has to be fetched.
    pub fn follows_library_events(&self) -> bool {
        let directory = self.is_search_directory();
        if !directory && self.endpoint != CatalogEndpoint::Items {
            return false;
        }
        let (mut recursive, mut video, mut without_channels) = (false, false, false);
        for (key, value) in &self.parameters {
            let mut values = value.split(',').map(str::trim);
            let known = match key.to_ascii_lowercase().as_str() {
                "parentid" | "sortorder" | "enabletotalrecordcount" => true,
                "sortby" => values.all(|sort| {
                    [
                        "SortName",
                        "Name",
                        "DateCreated",
                        "ProductionYear",
                        "PremiereDate",
                    ]
                    .iter()
                    .any(|name| sort.eq_ignore_ascii_case(name))
                }),
                "excludepersontypes" => directory,
                "includeitemtypes" => {
                    directory
                        && !values.any(|kind| {
                            LIVE_TV_TYPES
                                .iter()
                                .any(|name| kind.eq_ignore_ascii_case(name))
                        })
                }
                "excludeitemtypes" => {
                    without_channels |= values.any(|kind| kind.eq_ignore_ascii_case("TvChannel"));
                    true
                }
                "recursive" => {
                    recursive = value.eq_ignore_ascii_case("true");
                    true
                }
                "mediatypes" => {
                    video = value.eq_ignore_ascii_case("Video");
                    !directory && video
                }
                _ => presentation_key(key),
            };
            if !known {
                return false;
            }
        }
        directory || (recursive && video && without_channels)
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn endpoint(&self) -> CatalogEndpoint {
        self.endpoint
    }

    /// Client parameters in canonical order, excluding pagination. Duplicate
    /// keys keep their relative order.
    pub fn parameters(&self) -> &[(String, String)] {
        &self.parameters
    }

    fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters
            .iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.as_str()))
    }

    pub fn has(&self, name: &str) -> bool {
        self.parameter(name).is_some()
    }

    /// Whether a possibly comma-separated parameter contains `expected`.
    pub fn has_value(&self, name: &str, expected: &str) -> bool {
        self.parameters.iter().any(|(key, value)| {
            key.eq_ignore_ascii_case(name)
                && value
                    .split(',')
                    .any(|value| value.trim().eq_ignore_ascii_case(expected))
        })
    }

    /// The folder, library or merged item whose children are listed.
    pub fn parent_id(&self) -> Option<&str> {
        self.parameter("ParentId")
    }

    /// The series or season that scopes a listing without a `ParentId`.
    pub fn series_parent_id(&self) -> Option<&str> {
        self.series_parent.as_deref()
    }

    /// The episode an episode listing starts at. Elsewhere `StartItemId` is an
    /// ordinary parameter.
    pub fn episode_start_id(&self) -> Option<String> {
        (self.endpoint == CatalogEndpoint::ShowEpisodes)
            .then(|| self.parameter("StartItemId").map(normalize_media_id))
            .flatten()
    }

    pub fn included_media_types(&self) -> impl Iterator<Item = jellyswarrm_media::MediaKind> + '_ {
        self.parameters
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("IncludeItemTypes"))
            .flat_map(|(_, value)| value.split(','))
            .filter_map(|kind| {
                jellyswarrm_media::MediaKind::parse(&kind.trim().to_ascii_lowercase())
            })
    }

    /// On these listing routes, a concrete SeriesId restricts the fallback
    /// to one server. Other endpoints keep their own targeting rules.
    pub fn restricted_series(&self) -> Option<&str> {
        use CatalogEndpoint::*;
        if !matches!(self.endpoint, Items | Latest | Suggestions | NextUp) {
            return None;
        }
        self.parameter("SeriesId")
    }

    /// `Ids` selects individual items only on the item listing. Elsewhere it is
    /// an ordinary filter forwarded with the endpoint's own query.
    pub fn is_batch_lookup(&self) -> bool {
        self.endpoint == CatalogEndpoint::Items && self.parameter("Ids").is_some()
    }

    /// The client sent `EnableTotalRecordCount=false`, so the result needs no
    /// count of what lies beyond the requested window.
    pub fn declines_count(&self) -> bool {
        let mut count_declined = false;
        for (key, value) in &self.parameters {
            if key.eq_ignore_ascii_case("EnableTotalRecordCount") {
                if !value.eq_ignore_ascii_case("false") {
                    return false;
                }
                count_declined = true;
            }
        }
        count_declined
    }

    /// A short, uncounted first page, such as a favorites row on the home screen.
    pub fn is_bounded_row(&self) -> bool {
        self.is_uncounted_item_listing()
            && self.pagination.start_index == 0
            && self
                .pagination
                .limit
                .is_some_and(|n| (1..=crate::MAX_BOUNDED_ROW_LIMIT).contains(&n))
    }

    /// All pages of an uncounted item listing share a reconciliation scope.
    pub fn is_uncounted_item_listing(&self) -> bool {
        self.endpoint == CatalogEndpoint::Items && self.declines_count() && !self.is_batch_lookup()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SortPolicy;

    #[test]
    fn last_valid_page_values_win_without_changing_listing_identity() {
        let url = url::Url::parse("http://proxy/Items?Limit=1&limit=3&Limit=bad&STARTINDEX=4&StartIndex=-1&Recursive=true").unwrap();
        let query = CatalogQuery::from_url(&url);
        assert_eq!(
            query.pagination,
            Pagination {
                start_index: 4,
                limit: Some(3)
            }
        );
        assert_eq!(query.identity(), "/Items?Recursive=true");
    }

    #[test]
    fn only_equivalent_viewer_routes_share_identity() {
        let identity = |path: &str| {
            CatalogQuery::from_url(&format!("http://proxy{path}").parse().unwrap())
                .for_viewer("viewer")
                .identity()
        };
        for (legacy, modern) in [
            ("Items/Latest", "Items/Latest"),
            ("Items/Resume", "UserItems/Resume"),
        ] {
            assert_eq!(
                identity(&format!("/prefix/Users/viewer/{legacy}")),
                identity(&format!("/prefix/{modern}?userId=viewer"))
            );
        }
        let root = identity("/prefix/UserViews?userId=viewer");
        assert_eq!(root, identity("/prefix/Users/viewer/Views?Limit=1"));
        for other in [
            "/prefix/Users/other/Views",
            "/prefix/UserViews?userId=other",
            "/UserViews",
            "/prefix/UserViews?Future=1",
        ] {
            assert_ne!(root, identity(other));
        }
        let items = identity("/prefix/Items?userId=viewer&parentId=folder");
        assert_eq!(
            items,
            identity("/prefix/Users/viewer/Items?ParentId=folder")
        );
        assert_ne!(items, identity("/prefix/Items?parentId=other"));
        assert_ne!(items, identity("/prefix/Users/other/Items?ParentId=folder"));
    }

    #[test]
    fn selected_criteria_match_the_client_query_they_stand_for() {
        let client = CatalogQuery::from_url(
            &"http://proxy/prefix/Items?sortBy=Name&SortBy=DateCreated&Recursive=true&Limit=2"
                .parse()
                .unwrap(),
        );
        let selected = CatalogQuery::new(
            "/prefix/Items".into(),
            [
                ("Recursive", "true"),
                ("sortBy", "Name"),
                ("SortBy", "DateCreated"),
            ]
            .map(|(key, value)| (key.into(), value.into()))
            .into(),
            client.pagination,
        );
        assert_eq!(selected.endpoint(), client.endpoint());
        assert_eq!(selected.metadata_identity(), client.metadata_identity());
        assert_eq!(
            SortPolicy::from_query(&selected),
            SortPolicy::from_query(&client)
        );
    }

    #[test]
    fn the_first_series_or_season_scopes_a_listing() {
        for (query, expected) in [
            ("SeriesId=show&SeasonId=season", Some("show")),
            ("seasonId=season&SeriesId=show", Some("season")),
            ("SeriesId=a&seriesid=b", Some("a")),
            ("Other=SeriesId", None),
        ] {
            let url = format!("http://proxy/Items?{query}").parse().unwrap();
            assert_eq!(
                CatalogQuery::from_url(&url).series_parent_id(),
                expected,
                "{query}"
            );
        }
    }

    #[test]
    fn pages_share_identity_without_losing_extensions_or_mutating_input() {
        let first =
            url::Url::parse("http://proxy/Items?X-Future=a&Limit=2&ParentId=library&X-Future=b")
                .unwrap();
        let second = url::Url::parse(
            "http://proxy/Items?ParentId=library&StartIndex=2&X-Future=a&X-Future=b&Limit=7",
        )
        .unwrap();
        let query = CatalogQuery::from_url(&first);
        assert_eq!(query.identity(), CatalogQuery::from_url(&second).identity());
        assert_eq!(
            query
                .parameters
                .iter()
                .filter(|(key, _)| key == "X-Future")
                .count(),
            2
        );
        assert_eq!(query.pagination.limit, Some(2));
        assert!(first.query().unwrap().contains("Limit=2"));
    }

    #[test]
    fn canonical_policy_preserves_mixed_case_duplicate_sort_precedence() {
        let original = url::Url::parse("http://proxy/Items?sortBy=AlbumArtist&SortBy=DateCreated,SortName&sortOrder=Ascending&SortOrder=Descending,Ascending").unwrap();
        let query = CatalogQuery::from_url(&original);
        let single_keys = url::Url::parse("http://proxy/Items?SortBy=AlbumArtist,DateCreated,SortName&SortOrder=Ascending,Descending,Ascending").unwrap();
        assert_eq!(
            SortPolicy::from_query(&query),
            SortPolicy::from_query(&CatalogQuery::from_url(&single_keys))
        );
        let reversed = url::Url::parse("http://proxy/Items?SortBy=DateCreated,SortName&sortBy=AlbumArtist&SortOrder=Descending,Ascending&sortOrder=Ascending").unwrap();
        assert_ne!(
            query.identity(),
            CatalogQuery::from_url(&reversed).identity()
        );
    }

    fn endpoint(path: &str) -> CatalogEndpoint {
        CatalogEndpoint::from_path(path)
    }

    #[test]
    fn every_catalog_route_has_one_classification() {
        use CatalogEndpoint::*;
        for (path, expected) in [
            ("/Users/u/Views", UserViews),
            ("/UserViews", UserViews),
            ("/Library/MediaFolders", MediaFolders),
            ("/Items", Items),
            ("/Users/u/Items", Items),
            ("/Items/Latest", Latest),
            ("/Users/u/Items/Latest", Latest),
            ("/Items/Suggestions", Suggestions),
            ("/Users/u/Items/Suggestions", Suggestions),
            ("/UserItems/Resume", Resume),
            ("/Users/u/Items/Resume", Resume),
            ("/Shows/NextUp", NextUp),
            ("/Shows/s/Seasons", ShowSeasons),
            ("/Shows/s/Episodes", ShowEpisodes),
            ("/LiveTv/Programs", LiveTvPrograms),
            ("/LiveTv/Programs/Recommended", RecommendedPrograms),
            ("/LiveTv/Channels", Other),
            ("/Items/Filters", Other),
            ("/Genres", Other),
            ("/Artists", Artists),
            ("/Artists/AlbumArtists", Artists),
        ] {
            assert_eq!(endpoint(path), expected, "{path}");
            for spelling in [
                format!("/jellyfin{path}"),
                format!("/a/b{path}/"),
                path.to_ascii_lowercase(),
            ] {
                assert_eq!(endpoint(&spelling), expected, "{spelling}");
            }
        }
    }

    #[test]
    fn prefixes_and_item_ids_cannot_select_an_endpoint() {
        use CatalogEndpoint::*;
        for (path, expected) in [
            ("/latest-proxy/Items", Items),
            ("/suggestions/Items", Items),
            ("/livetv/Items", Items),
            ("/shows/Items", Items),
            ("/resume/Users/u/Views", UserViews),
            ("/Shows/latest/Episodes", ShowEpisodes),
            ("/Shows/nextup/Seasons", ShowSeasons),
            ("/Shows/items/Episodes", ShowEpisodes),
        ] {
            assert_eq!(endpoint(path), expected, "{path}");
        }
    }

    #[test]
    fn routes_declare_their_inventory_and_window_behavior() {
        for (path, library_root, upstream_limited, feed) in [
            ("/Users/u/Views", true, false, false),
            ("/UserViews", true, false, false),
            ("/Library/MediaFolders", true, false, false),
            ("/Items/Latest", false, true, true),
            ("/Users/u/Items/Suggestions", false, true, true),
            ("/UserItems/Resume", false, false, true),
            ("/Shows/NextUp", false, false, true),
            ("/Users/u/Items", false, false, false),
            ("/Shows/s/Episodes", false, false, false),
            ("/LiveTv/Programs", false, false, false),
            ("/LiveTv/Programs/Recommended", false, false, true),
            ("/Genres", false, false, false),
        ] {
            let route = endpoint(path);
            assert_eq!(route.is_library_root(), library_root, "{path}");
            assert_eq!(route.is_upstream_limited(), upstream_limited, "{path}");
            assert_eq!(route.is_feed(), feed, "{path}");
        }
    }

    #[test]
    fn ids_select_a_batch_lookup_only_on_the_item_listing() {
        for (path, expected) in [
            ("/Items?ids=a,b", true),
            ("/Users/u/Items?Ids=a", true),
            ("/Items", false),
            ("/Items?Filter=Ids", false),
            ("/Items/Latest?Ids=a", false),
            ("/Users/u/Views?Ids=a", false),
            ("/Shows/s/Episodes?Ids=a", false),
            ("/LiveTv/Programs?Ids=a", false),
        ] {
            let url = url::Url::parse(&format!("http://proxy{path}")).unwrap();
            assert_eq!(
                CatalogQuery::from_url(&url).is_batch_lookup(),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn only_known_directory_and_video_lists_follow_library_events() {
        let follows = |path: &str| {
            let url = format!("http://proxy{path}").parse().unwrap();
            CatalogQuery::from_url(&url).follows_library_events()
        };
        const VIDEO: &str =
            "/Items?Recursive=true&MediaTypes=Video&ExcludeItemTypes=Movie,Episode,TvChannel";
        for path in [
            "/Persons?ExcludePersonTypes=Artist,AlbumArtist&userId=u&Fields=CanDelete&Limit=1",
            "/Artists?userId=u",
            "/jellyfin/Artists/AlbumArtists?SortBy=SortName&SortOrder=Ascending",
            "/Genres?SortBy=sortname,ProductionYear",
            "/Genres",
            "/Years?api_key=secret",
            "/Studios?userId=u&parentId=p&includeItemTypes=Series&fields=DateCreated&enableImageTypes=Thumb&enableTotalRecordCount=false",
            VIDEO,
        ] {
            assert!(follows(path), "{path}");
        }
        for suffix in [
            "SortBy=FutureSort",
            "SortBy=SortName,FutureSort",
            "SortBy=Name&sortby=Unknown",
            "SortBy=",
            "SortBy=Random",
            "SortBy=SortName,Random",
            "SortBy=DatePlayed",
            "SortBy=SortName,playcount",
            "Filters=IsFavorite",
            "IsFavorite=true",
            "IsAiring=true",
            "IncludeItemTypes=LiveTvProgram",
            "IncludeItemTypes=Movie,TvChannel",
            "X-Future=1",
        ] {
            for path in [format!("/Artists?{suffix}"), format!("{VIDEO}&{suffix}")] {
                assert!(!follows(&path), "{path}");
            }
        }
        for path in [
            "/Items?Recursive=true",
            "/Items?Recursive=true&MediaTypes=Video",
            "/Items?Recursive=true&MediaTypes=Video&ExcludeItemTypes=Movie",
            "/Items?Recursive=true&MediaTypes=Audio&ExcludeItemTypes=TvChannel",
            "/Items?MediaTypes=Video&ExcludeItemTypes=TvChannel",
            "/Items?Recursive=true&IncludeItemTypes=LiveTvProgram",
            "/Items/Latest",
            "/UserViews",
            "/LiveTv/Programs",
            "/LiveTv/Channels",
        ] {
            assert!(!follows(path), "{path}");
        }
    }

    #[test]
    fn query_identity_preserves_unknown_parameters_and_duplicate_order() {
        let url = url::Url::parse(
            "http://proxy/jellyfin/Items?X-Future=a&Limit=2&x-future=b&Other=%20c&StartIndex=1",
        )
        .unwrap();
        assert_eq!(
            CatalogQuery::from_url(&url).identity(),
            "/jellyfin/Items?Other=+c&X-Future=a&x-future=b"
        );
    }

    #[test]
    fn resume_listing_keeps_the_client_prefix_and_spelling() {
        use CatalogEndpoint::Resume;
        for (path, expected) in [
            ("/Users/u/Items/Resume", "/Users/u/Items"),
            ("/jellyfin/users/u/items/resume/", "/jellyfin/users/u/items"),
            ("/UserItems/Resume", "/Items"),
            ("/jellyfin/useritems/resume", "/jellyfin/Items"),
        ] {
            assert_eq!(
                Resume.resume_listing_path(path).as_deref(),
                Some(expected),
                "{path}"
            );
            assert_eq!(Resume.resume_listing_path(expected), None, "{expected}");
        }
        assert_eq!(
            CatalogEndpoint::Latest.resume_listing_path("/UserItems/Resume"),
            None
        );
    }

    #[test]
    fn media_folders_become_the_same_viewers_views_under_the_prefix() {
        for (path, expected) in [
            ("/Library/MediaFolders", "/Users/u/Views"),
            ("/jellyfin/Library/MediaFolders", "/jellyfin/Users/u/Views"),
            ("/library/mediafolders/", "/Users/u/Views"),
        ] {
            let rewritten = CatalogEndpoint::media_folders_views_path(path, "u");
            assert_eq!(rewritten, expected, "{path}");
            assert_eq!(endpoint(&rewritten), CatalogEndpoint::UserViews);
        }
    }

    #[test]
    fn unfiltered_item_listings_become_the_same_viewers_views() {
        for (path, expected) in [
            ("/Users/x/Items", Some("/Users/u/Views")),
            (
                "/jellyfin/users/x/items/?Fields=Path&Limit=50",
                Some("/jellyfin/Users/u/Views"),
            ),
            ("/Items?userId=u", Some("/Users/u/Views")),
            ("/Items", None),
            (
                "/jellyfin/Items?UserId=u&EnableImages=true",
                Some("/jellyfin/Users/u/Views"),
            ),
            ("/Users/x/Items?ParentId=p", None),
            ("/Users/x/Items?Recursive=true", None),
            ("/Items?IncludeItemTypes=Movie", None),
            ("/Items?Ids=a,b", None),
            ("/Users/x/Items/Latest", None),
            ("/Users/x/Views", None),
        ] {
            let url = url::Url::parse(&format!("http://proxy{path}")).unwrap();
            let rewritten = CatalogEndpoint::root_items_views_path(&url, "u");
            assert_eq!(rewritten.as_deref(), expected, "{path}");
        }
    }

    #[test]
    fn pagination_from_url_defaults_when_absent() {
        let url = url::Url::parse("http://localhost/Items?Recursive=true").unwrap();

        assert_eq!(
            CatalogQuery::from_url(&url).pagination,
            Pagination {
                start_index: 0,
                limit: None,
            }
        );
        let url = url::Url::parse("http://localhost/Items/Latest?ParentId=p").unwrap();
        assert_eq!(CatalogQuery::from_url(&url).pagination.limit, Some(20));
    }

    #[test]
    fn pagination_from_url_is_case_insensitive() {
        let url = url::Url::parse("http://localhost/Items?startindex=12&limit=24").unwrap();

        assert_eq!(
            CatalogQuery::from_url(&url).pagination,
            Pagination {
                start_index: 12,
                limit: Some(24),
            }
        );
    }

    #[test]
    fn pagination_from_url_ignores_invalid_numbers() {
        let url = url::Url::parse("http://localhost/Items?StartIndex=nope&Limit=nope").unwrap();

        assert_eq!(
            CatalogQuery::from_url(&url).pagination,
            Pagination {
                start_index: 0,
                limit: None,
            }
        );
    }
}
