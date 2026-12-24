//! Canonical catalog intent and the single owner of catalog route interpretation.
//! To support another endpoint or alias, extend [`CatalogEndpoint::from_path`];
//! policy, planning, fetching and snapshots all read that classification.
//! The wire request remains intact for translation; client pagination is not
//! part of materialized query identity.
use super::{postprocessing::Pagination, request_policy::CatalogRequestPolicy};
use crate::application::{
    error::ApplicationError, media_services::MediaServices, request::input::OperationRequest,
};

/// What a catalog path asks for. Matching only the trailing segments keeps this
/// independent of the configured URL prefix, and matching whole segments keeps
/// a prefix or item ID such as `latest-items` from selecting an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogEndpoint {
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
    /// Answers with movies, series or episodes, which can be placed in another library.
    pub(super) fn lists_titles(self) -> bool {
        matches!(
            self,
            Self::Items | Self::Latest | Self::Resume | Self::NextUp
        )
    }

    pub(super) fn from_url(url: &url::Url) -> Self {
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

    pub(super) fn is_library_root(self) -> bool {
        matches!(self, Self::UserViews | Self::MediaFolders)
    }

    /// The upstream caps these itself, so a fetch returns a bounded window
    /// rather than an inventory that can be scanned page by page.
    pub(super) fn is_upstream_limited(self) -> bool {
        matches!(self, Self::Latest | Self::Suggestions)
    }

    /// Windowed feeds rather than listings of a stable collection.
    pub(super) fn is_feed(self) -> bool {
        self.is_upstream_limited()
            || matches!(
                self,
                Self::Resume | Self::NextUp | Self::RecommendedPrograms
            )
    }

    /// The listing `Resume` filters, in the spelling and under the prefix of
    /// `path`. `None` once `path` no longer addresses `Resume`, so preparing an
    /// already rewritten URL again changes nothing.
    pub(super) fn resume_listing_path(self, path: &str) -> Option<String> {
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
    pub(super) fn media_folders_views_path(path: &str, user_id: &str) -> String {
        format!("{}/Users/{user_id}/Views", parent_path(parent_path(path)))
    }

    /// An item listing with no parent and no filters lists the viewer's root,
    /// i.e. their libraries (jellyfin-kodi reads its library list this way and
    /// unions it with Views).
    pub(super) fn lists_viewer_root(url: &url::Url) -> bool {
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
    pub(super) fn root_items_views_path(url: &url::Url, user_id: &str) -> Option<String> {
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

/// Only display and paging parameters: no ParentId, Recursive or filters.
pub(super) fn has_only_presentation_parameters(url: &url::Url) -> bool {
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

pub(crate) struct CatalogQuery {
    endpoint: CatalogEndpoint,
    pub(super) pagination: Pagination,
    // Retain every extension and duplicate value, rather than reconstructing a
    // query from the fields understood by this proxy.
    path: String,
    parameters: Vec<(String, String)>,
}

impl CatalogQuery {
    pub(crate) fn from_url(url: &url::Url) -> Self {
        let mut pagination = Pagination::unbounded();
        let mut pairs = Vec::new();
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
                pairs.push((key.into_owned(), value.into_owned()));
            }
        }
        // Jellyfin keys are case-insensitive. Stable grouping must preserve the
        // relative order of mixed-case duplicates (notably SortBy/SortOrder),
        // because their value order determines primary and secondary criteria.
        pairs.sort_by_key(|(key, _)| key.to_ascii_lowercase());
        Self {
            endpoint: CatalogEndpoint::from_url(url),
            pagination,
            path: url.path().to_string(),
            parameters: pairs,
        }
    }

    /// Normalize only the cache lookup. Keep the client's wire route and
    /// unknown extension parameters intact for a cold fetch.
    pub(super) fn for_viewer(mut self, viewer: &str) -> Self {
        use crate::domain::ids::normalize_media_id;
        let viewer = normalize_media_id(viewer);
        let path = self.path.trim_end_matches('/');
        let parent = parent_path(path);
        let (prefix, canonical) = match self.endpoint {
            CatalogEndpoint::UserViews => (parent, "UserViews"),
            CatalogEndpoint::Items => (parent, "Items"),
            CatalogEndpoint::Latest => (parent_path(parent), "Items/Latest"),
            CatalogEndpoint::Resume => (parent_path(parent), "UserItems/Resume"),
            _ if self.is_search_directory() => (parent, last_segment(path)),
            _ => return self,
        };
        let users = parent_path(prefix);
        let base = if last_segment(users).eq_ignore_ascii_case("Users")
            && normalize_media_id(last_segment(prefix)) == viewer
        {
            parent_path(users)
        } else {
            prefix
        };
        self.path = format!("{base}/{canonical}");
        self.parameters.retain_mut(|(key, value)| {
            if key.eq_ignore_ascii_case("UserId") && normalize_media_id(value) == viewer {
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
    pub(crate) fn identity(&self) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(self.parameters.iter().filter(|(key, _)| {
                !key.eq_ignore_ascii_case("api_key") && !key.eq_ignore_ascii_case("ApiKey")
            }))
            .finish();
        format!("{}?{query}", self.path)
    }

    pub(super) fn metadata_identity(&self) -> String {
        format!("{}|{:?}", self.identity(), self.pagination)
    }

    pub(super) fn is_search_directory(&self) -> bool {
        self.endpoint == CatalogEndpoint::Artists
            || (self.endpoint == CatalogEndpoint::Other
                && matches!(
                    last_segment(self.path.trim_end_matches('/'))
                        .to_ascii_lowercase()
                        .as_str(),
                    "persons" | "studios" | "genres" | "years"
                ))
    }

    /// Whether every change to this listing comes with a library event, so a
    /// silent event stream proves it unchanged. An allow-list: only search
    /// directories and the untyped video list, with parameters known to
    /// select or shape library items. Anything else has to be fetched.
    pub(super) fn follows_library_events(&self) -> bool {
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

    pub(super) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn endpoint(&self) -> CatalogEndpoint {
        self.endpoint
    }

    /// Client parameters in canonical order, excluding pagination. Duplicate
    /// keys keep their relative order.
    pub(super) fn parameters(&self) -> &[(String, String)] {
        &self.parameters
    }

    pub(super) fn included_media_types(
        &self,
    ) -> impl Iterator<Item = crate::media::identity::MediaKind> + '_ {
        self.parameters
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("IncludeItemTypes"))
            .flat_map(|(_, value)| value.split(','))
            .filter_map(|kind| {
                crate::media::identity::MediaKind::parse(&kind.trim().to_ascii_lowercase())
            })
    }

    /// On these listing routes, a concrete SeriesId restricts the fallback
    /// to one server. Other endpoints keep their own targeting rules.
    pub(super) fn restricted_series(&self) -> Option<&str> {
        use CatalogEndpoint::*;
        if !matches!(self.endpoint, Items | Latest | Suggestions | NextUp) {
            return None;
        }
        self.parameters.iter().find_map(|(key, value)| {
            key.eq_ignore_ascii_case("SeriesId")
                .then_some(value.as_str())
        })
    }

    /// `Ids` selects individual items only on the item listing. Elsewhere it is
    /// an ordinary filter forwarded with the endpoint's own query.
    pub(super) fn is_batch_lookup(&self) -> bool {
        self.endpoint == CatalogEndpoint::Items
            && self
                .parameters
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("Ids"))
    }

    /// The client sent `EnableTotalRecordCount=false`, so the result needs no
    /// count of what lies beyond the requested window.
    pub(super) fn declines_count(&self) -> bool {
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

    /// All pages of an uncounted item listing share a reconciliation scope.
    pub(super) fn is_uncounted_item_listing(&self) -> bool {
        self.endpoint == CatalogEndpoint::Items && self.declines_count() && !self.is_batch_lookup()
    }

    pub(crate) fn policy(&self) -> CatalogRequestPolicy {
        CatalogRequestPolicy::from_query(self)
    }
}

/// Catalog view of an unselected operation. Authentication and authorization do not pick a backend.
impl OperationRequest {
    /// The preserved wire request is authoritative. Do not retain a second,
    /// independently mutable interpretation that can diverge after adaptation.
    pub(crate) fn catalog_query(&self) -> CatalogQuery {
        CatalogQuery::from_url(self.original_request.url())
    }

    pub(crate) async fn validate_catalog(
        &self,
        state: &MediaServices,
    ) -> Result<(), ApplicationError> {
        let url = self.original_request.url();
        if CatalogEndpoint::from_url(url) != CatalogEndpoint::Items
            || !super::has_query_key(url, &["Ids"])
        {
            return self.validate_access(url, &state.url_selection).await;
        }
        // RequestedItems authorizes each batch ID individually and omits forbidden entries.
        let mut access_url = url.clone();
        access_url.query_pairs_mut().clear().extend_pairs(
            url.query_pairs()
                .filter(|(key, _)| !key.eq_ignore_ascii_case("Ids")),
        );
        self.validate_access(&access_url, &state.url_selection)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut policy = query.policy();
        policy.materialize();
        assert!(policy.pagination.limit.is_none());
        assert!(first.query().unwrap().contains("Limit=2"));
    }

    #[test]
    fn canonical_policy_preserves_mixed_case_duplicate_sort_precedence() {
        use super::super::postprocessing::SortPolicy;
        let original = url::Url::parse("http://proxy/Items?sortBy=AlbumArtist&SortBy=DateCreated,SortName&sortOrder=Ascending&SortOrder=Descending,Ascending").unwrap();
        let query = CatalogQuery::from_url(&original);
        let single_keys = url::Url::parse("http://proxy/Items?SortBy=AlbumArtist,DateCreated,SortName&SortOrder=Ascending,Descending,Ascending").unwrap();
        let SortPolicy::Fields(expected) = CatalogQuery::from_url(&single_keys).policy().sort
        else {
            panic!("expected field sorting")
        };
        for materialize in [false, true] {
            let mut policy = query.policy();
            if materialize {
                policy.materialize();
            }
            let SortPolicy::Fields(actual) = policy.sort else {
                panic!("expected field sorting")
            };
            assert_eq!(actual, expected);
        }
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
}
