//! Catalog policy, derived from the interpretation owned by [`CatalogQuery`].
use std::collections::BTreeSet;

use jellyswarrm_catalog::{
    CatalogEndpoint, CatalogQuery, Pagination, SearchScope, SortPolicy, MAX_BOUNDED_ROW_LIMIT,
};
use jellyswarrm_media::MediaKind;

use crate::{
    error::ApplicationError,
    protocol::url::{
        ensure_query_list_values, has_query_key, matches_case_insensitive, query_list,
        remove_query, rewrite_query,
    },
    translation::update_posted_guide,
};

/// One interpretation of the client query, shared by fetching and finalization.
pub(crate) struct CatalogRequestPolicy {
    pub(super) search: Option<SearchScope>,
    pub(super) changes: Option<std::sync::Arc<crate::index::changes::Plan>>,
    endpoint: CatalogEndpoint,
    pub(super) pagination: Pagination,
    pub(super) sort: SortPolicy,
    pub(super) episode_start_id: Option<String>,
    pub(crate) inventory_types: BTreeSet<MediaKind>,
    pub(crate) reconcile_playback: bool,
    playback_filters: Vec<PlaybackFilter>,
    /// A small first page fetched with one request
    /// per backend and never treated as inventory evidence.
    bounded_row: bool,
    /// Each backend's first `StartIndex + Limit` items, in one request.
    window: bool,
    /// Identifies a home feed that has no earlier result to fall back on.
    pub(super) cold_feed: Option<String>,
}

enum PlaybackFilter {
    Played(bool),
    Resumable,
}

impl PlaybackFilter {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "isplayed" => Some(Self::Played(true)),
            "isunplayed" => Some(Self::Played(false)),
            "isresumable" => Some(Self::Resumable),
            _ => None,
        }
    }
}

impl CatalogRequestPolicy {
    pub(super) fn from_query(query: &CatalogQuery) -> Self {
        let endpoint = query.endpoint();
        let mut playback_filters = Vec::new();
        for (key, value) in query.parameters() {
            if key.eq_ignore_ascii_case("Filters") {
                playback_filters.extend(value.split(',').filter_map(PlaybackFilter::parse));
            } else if key.eq_ignore_ascii_case("IsPlayed") {
                if let Ok(played) = value.to_ascii_lowercase().parse() {
                    playback_filters.push(PlaybackFilter::Played(played));
                }
            }
        }
        if endpoint == CatalogEndpoint::Resume {
            playback_filters.push(PlaybackFilter::Resumable);
        }
        // Playback predicates over merged copies need every copy, which the
        // first items of each backend cannot provide.
        let bounded_row = query.is_uncounted_item_listing()
            && query.pagination.start_index == 0
            && query
                .pagination
                .limit
                .is_some_and(|limit| (1..=MAX_BOUNDED_ROW_LIMIT).contains(&limit))
            && playback_filters.is_empty();
        // Each backend ranks its own feed, so its first items are enough.
        // Counted pages share one full scan instead.
        let window = endpoint.is_upstream_limited()
            || bounded_row
            || (endpoint.is_feed() && query.pagination.limit.is_some() && query.declines_count());
        Self {
            search: None,
            changes: None,
            endpoint,
            pagination: query.pagination,
            sort: SortPolicy::from_query(query),
            episode_start_id: query.episode_start_id(),
            // A row is a sample of a listing, never proof of what is missing.
            inventory_types: if bounded_row {
                BTreeSet::new()
            } else {
                authoritative_inventory_types(query)
            },
            reconcile_playback: false,
            playback_filters,
            bounded_row,
            window,
            cold_feed: None,
        }
    }

    /// Build the complete listing once. The snapshot retains the requested page.
    pub(super) fn materialize(&mut self) {
        self.pagination = Pagination::unbounded();
    }

    pub(super) fn is_bounded_row(&self) -> bool {
        self.bounded_row
    }

    pub(super) fn is_upstream_window(&self) -> bool {
        self.window
    }

    #[cfg(test)]
    pub(crate) fn from_url(url: &url::Url) -> Self {
        Self::from_query(&CatalogQuery::from_url(url))
    }

    pub(crate) fn endpoint(&self) -> CatalogEndpoint {
        self.endpoint
    }

    pub(crate) fn prepare_upstream(&self, url: &mut url::Url, include_identity: bool) {
        if self.episode_start_id.is_some() {
            // The anchor can live on only one member server. Fetch every
            // member's episodes and apply the inclusive window after merging.
            remove_query(url, &["StartItemId"]);
        }
        if self.reconcile_playback && !self.playback_filters.is_empty() {
            // Fetch all copies before applying playback predicates. Otherwise a
            // newer completion can be hidden by an older resumable copy.
            rewrite_query(url, |key, value| {
                if matches_case_insensitive(key, &["IsPlayed", "EnableUserData"]) {
                    return None;
                }
                if !key.eq_ignore_ascii_case("Filters") {
                    return Some(value);
                }
                let remaining = value
                    .split(',')
                    .filter(|value| PlaybackFilter::parse(value).is_none())
                    .collect::<Vec<_>>();
                (!remaining.is_empty()).then(|| remaining.join(","))
            });
            url.query_pairs_mut().append_pair("EnableUserData", "true");
            // A window asks each backend for its own resumable items. Only a
            // full scan lists every copy.
            if let Some(path) = self
                .endpoint
                .resume_listing_path(url.path())
                .filter(|_| !self.window)
            {
                url.set_path(&path);
                if !has_query_key(url, &["Recursive"]) {
                    url.query_pairs_mut().append_pair("Recursive", "true");
                }
            }
        }
        // A bounded row is a single request, so each backend can return its
        // own random sample. Everything else may be scanned page by page.
        if !self.bounded_row {
            stabilize_random_sort(url);
        }
        let mut fields = self.sort.required_fields();
        if include_identity {
            fields.push(IDENTITY_FIELD);
        }
        ensure_query_list_values(url, "Fields", &fields);
    }

    pub(crate) fn matches_playback(&self, item: &jellyswarrm_media::MediaItem) -> bool {
        !self.reconcile_playback
            || self.playback_filters.iter().all(|filter| match filter {
                PlaybackFilter::Played(played) => {
                    item.user_data.as_ref().is_some_and(|data| data.played) == *played
                }
                PlaybackFilter::Resumable => item
                    .user_data
                    .as_ref()
                    .is_some_and(|data| data.playback_position_ticks > 0),
            })
    }
}

/// Items per upstream page of a full scan. Large pages keep the number of
/// round trips low: 22,000 episodes take 44 pages instead of 220.
pub(super) const UPSTREAM_PAGE_SIZE: usize = 500;
/// Pages of one scan that may be in flight against one backend at a time.
pub(super) const UPSTREAM_SCAN_CONCURRENCY: usize = 4;

/// Leave other parent references for the per-server request processor.
pub(super) fn replace_aggregate_parent_id(
    url: &url::Url,
    resolved_id: &jellyswarrm_media::VirtualItemId,
    new_id: &jellyswarrm_media::VirtualItemId,
) -> url::Url {
    let mut new_url = url.clone();
    rewrite_query(&mut new_url, |key, value| {
        let names_parent = value == resolved_id.as_str()
            && matches_case_insensitive(key, &["ParentId", "SeriesId", "SeasonId"]);
        Some(if names_parent {
            new_id.as_str().to_owned()
        } else {
            value
        })
    });
    new_url
}

#[cfg(test)]
pub(super) fn is_authoritative_media_inventory_request(url: &url::Url) -> bool {
    authoritative_inventory_types(&CatalogQuery::from_url(url)).len() == MediaKind::ALL.len()
}

fn authoritative_inventory_types(query: &CatalogQuery) -> BTreeSet<MediaKind> {
    if query.endpoint() != CatalogEndpoint::Items {
        return BTreeSet::new();
    }
    const SAFE_KEYS: &[&str] = &[
        "parentid",
        "userid",
        "recursive",
        "fields",
        "sortby",
        "sortorder",
        "includeitemtypes",
        "imagetypeLimit",
        "enableimagetypes",
        "enabletotalrecordcount",
        "enableimages",
        "enableuserdata",
        "api_key",
        "apikey",
    ];
    let mut recursive = false;
    let mut typed = false;
    let safe = query.parameters().iter().all(|(key, value)| {
        if key.eq_ignore_ascii_case("recursive") {
            recursive = value.eq_ignore_ascii_case("true");
        } else if key.eq_ignore_ascii_case("includeitemtypes") {
            typed = true;
        }
        SAFE_KEYS.iter().any(|safe| key.eq_ignore_ascii_case(safe))
    });
    if safe && recursive {
        if typed {
            query.included_media_types().collect()
        } else {
            MediaKind::ALL.into_iter().collect()
        }
    } else {
        BTreeSet::new()
    }
}

/// Offset pages of a randomized upstream order are independent shuffles, so a
/// paged scan would see duplicates and miss items. This applies wherever
/// `Random` appears, for example `SortBy=IsFavoriteOrLiked,Random`. Keep the
/// keys before `Random` and finish with `SortName`, so that every page shares
/// one order. A leading `Random` is reapplied by the proxy after merging.
fn stabilize_random_sort(url: &mut url::Url) {
    let mut fields = query_list(url, "SortBy");
    let Some(random) = fields
        .iter()
        .position(|field| field.eq_ignore_ascii_case("Random"))
    else {
        return;
    };
    let mut orders = query_list(url, "SortOrder");
    fields.truncate(random);
    if !fields
        .iter()
        .any(|field| field.eq_ignore_ascii_case("SortName"))
    {
        fields.push("SortName".into());
    }
    // Jellyfin reuses the first order for keys without one. Spell out every
    // order once any is given, so the appended SortName stays ascending.
    orders.truncate(random);
    if orders.is_empty() {
        orders.push("Ascending".into());
    } else {
        let inherited = orders[0].clone();
        orders.resize(random, inherited);
        orders.resize(fields.len(), "Ascending".into());
    }
    remove_query(url, &["SortBy", "SortOrder"]);
    url.query_pairs_mut()
        .append_pair("SortBy", &fields.join(","))
        .append_pair("SortOrder", &orders.join(","));
}

pub(super) fn set_upstream_page(
    request: &mut reqwest::Request,
    start_index: usize,
    limit: usize,
) -> Result<(), ApplicationError> {
    let url = request.url_mut();
    remove_query(url, &["StartIndex", "Limit", "EnableTotalRecordCount"]);
    url.query_pairs_mut()
        .append_pair("EnableTotalRecordCount", "true")
        .append_pair("StartIndex", &start_index.to_string())
        .append_pair("Limit", &limit.to_string());
    update_posted_guide(request)
}

/// The field that identifies copies of one title across servers.
const IDENTITY_FIELD: &str = "ProviderIds";

/// Whether a query key narrows an item listing to a part of the library.
pub(super) fn narrows_library(key: &str) -> bool {
    key.eq_ignore_ascii_case("ParentId") || key.eq_ignore_ascii_case("IncludeItemTypes")
}

/// Adapt a listing of an account's whole library. Servers that group movies
/// into collections list a collection in place of each of its movies, even
/// repeatedly, unless told otherwise. Statistics match titles across hosts by
/// provider ID, also when versions are not merged.
pub(super) fn complete_library_listing(url: &mut url::Url) {
    ensure_query_list_values(url, "Fields", &[IDENTITY_FIELD]);
    url.query_pairs_mut().append_pair(UNGROUPED.0, UNGROUPED.1);
}

pub(super) const UNGROUPED: (&str, &str) = ("CollapseBoxSetItems", "false");

#[cfg(test)]
fn ensure_global_sort_fields(url: &mut url::Url) {
    CatalogRequestPolicy::from_url(url).prepare_upstream(url, false);
}

pub(super) fn normalize_upstream_pagination(url: &mut url::Url, pagination: Pagination) {
    remove_query(url, &["StartIndex", "Limit"]);
    if let Some(limit) = pagination.limit {
        let upstream_limit = pagination.start_index.saturating_add(limit);
        url.query_pairs_mut()
            .append_pair("Limit", &upstream_limit.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_materialized_listing_drops_the_page_and_keeps_the_sort_order() {
        let url = "http://proxy/Items?Limit=2&sortBy=AlbumArtist&SortBy=DateCreated,SortName&sortOrder=Ascending&SortOrder=Descending,Ascending".parse().unwrap();
        let mut policy = CatalogRequestPolicy::from_url(&url);
        assert_eq!(policy.pagination.limit, Some(2));
        let requested = policy.sort.clone();
        assert!(matches!(&requested, SortPolicy::Fields(fields) if fields.len() == 3));
        policy.materialize();
        assert!(policy.pagination.limit.is_none());
        assert!(policy.sort == requested);
    }

    #[test]
    fn episode_start_is_a_global_window_only_for_show_episode_lists() {
        for path in ["/Shows/show/Episodes", "/jellyfin/shows/show/episodes/"] {
            let original = url::Url::parse(&format!(
                "http://localhost{path}?startItemId=episode&SeasonId=season&IsMissing=false&Fields=MediaSources"
            )).unwrap();
            let policy = CatalogRequestPolicy::from_url(&original);
            assert_eq!(policy.episode_start_id.as_deref(), Some("episode"));
            let mut upstream = original.clone();
            policy.prepare_upstream(&mut upstream, true);
            assert!(!has_query_key(&upstream, &["StartItemId"]));
            for (key, value) in original.query_pairs().filter(|(key, _)| {
                !key.eq_ignore_ascii_case("StartItemId") && !key.eq_ignore_ascii_case("Fields")
            }) {
                assert!(upstream
                    .query_pairs()
                    .any(|pair| pair == (key.clone(), value.clone())));
            }
            assert!(has_query_key(&original, &["StartItemId"]));
        }
        for path in ["/Items", "/Shows/show/Seasons", "/Shows/NextUp"] {
            let mut url =
                url::Url::parse(&format!("http://localhost{path}?StartItemId=episode")).unwrap();
            let policy = CatalogRequestPolicy::from_url(&url);
            assert!(policy.episode_start_id.is_none());
            policy.prepare_upstream(&mut url, false);
            assert!(has_query_key(&url, &["StartItemId"]));
        }
    }

    #[test]
    fn query_key_matching_uses_keys_not_values_and_decodes_keys() {
        let value = url::Url::parse("http://localhost/Items?foo=ParentId").unwrap();
        let key = url::Url::parse("http://localhost/Items?parentid=abc").unwrap();
        let encoded = url::Url::parse("http://localhost/Items?Parent%49d=abc").unwrap();

        assert!(!has_query_key(&value, &["ParentId"]));
        assert!(has_query_key(&key, &["ParentId"]));
        assert!(has_query_key(&encoded, &["ParentId"]));
    }

    #[test]
    fn a_prefix_naming_a_feed_does_not_turn_a_listing_into_that_feed() {
        let url = url::Url::parse(
            "http://localhost/latest/Items?Recursive=true&IncludeItemTypes=Movie&Limit=5",
        )
        .unwrap();
        let policy = CatalogRequestPolicy::from_url(&url);
        assert!(!policy.endpoint().is_upstream_limited());
        assert_eq!(policy.inventory_types, BTreeSet::from([MediaKind::Movie]));
        assert_eq!(policy.pagination.limit, Some(5));
    }

    #[test]
    fn resume_policy_lists_every_copy_and_keeps_unknown_parameters() {
        for (path, expected) in [
            ("/Users/u/Items/Resume", "/Users/u/Items"),
            ("/jellyfin/UserItems/Resume", "/jellyfin/Items"),
        ] {
            let mut url =
                url::Url::parse(&format!("http://localhost{path}?X-Future=a&X-Future=b")).unwrap();
            let mut policy = CatalogRequestPolicy::from_url(&url);
            policy.reconcile_playback = true;
            policy.prepare_upstream(&mut url, true);
            assert_eq!(url.path(), expected);
            assert!(has_query_key(&url, &["Recursive"]));
            assert_eq!(
                url.query_pairs()
                    .filter(|(key, _)| key == "X-Future")
                    .count(),
                2
            );
            policy.prepare_upstream(&mut url, true);
            assert_eq!(url.path(), expected);
        }
    }

    #[test]
    fn upstream_pagination_fetches_enough_for_global_page() {
        let mut url = url::Url::parse(
            "http://localhost/Items?StartIndex=20&Limit=10&Recursive=true&Fields=Genres",
        )
        .unwrap();
        normalize_upstream_pagination(
            &mut url,
            Pagination {
                start_index: 20,
                limit: Some(10),
            },
        );

        assert_eq!(
            query_pairs(&url),
            vec![
                ("Recursive".to_string(), "true".to_string()),
                ("Fields".to_string(), "Genres".to_string()),
                ("Limit".to_string(), "30".to_string()),
            ]
        );
    }

    #[test]
    fn unbounded_upstream_pagination_removes_start_index() {
        let mut url =
            url::Url::parse("http://localhost/Items?StartIndex=20&Recursive=true").unwrap();
        normalize_upstream_pagination(
            &mut url,
            Pagination {
                start_index: 20,
                limit: None,
            },
        );

        assert_eq!(
            query_pairs(&url),
            vec![("Recursive".to_string(), "true".to_string())]
        );
    }

    #[test]
    fn upstream_pagination_uses_saturating_limit_math() {
        let mut url = url::Url::parse("http://localhost/Items?Limit=1").unwrap();
        normalize_upstream_pagination(
            &mut url,
            Pagination {
                start_index: usize::MAX,
                limit: Some(10),
            },
        );

        assert_eq!(
            query_pairs(&url),
            vec![("Limit".to_string(), usize::MAX.to_string())]
        );
    }

    #[test]
    fn upstream_page_preserves_non_pagination_parameters() {
        let url = "http://localhost/Items?StartIndex=20&Limit=10&Recursive=true&Fields=Genres";
        let mut request = reqwest::Request::new(http::Method::GET, url.parse().unwrap());
        set_upstream_page(&mut request, 300, 100).unwrap();

        assert_eq!(
            query_pairs(request.url()),
            vec![
                ("Recursive".to_string(), "true".to_string()),
                ("Fields".to_string(), "Genres".to_string()),
                ("EnableTotalRecordCount".to_string(), "true".to_string()),
                ("StartIndex".to_string(), "300".to_string()),
                ("Limit".to_string(), "100".to_string()),
            ]
        );
    }

    #[test]
    fn duplicate_identity_field_only_adds_provider_ids() {
        let mut url = url::Url::parse("http://localhost/Items?SortBy=Name&Fields=Genres").unwrap();
        CatalogRequestPolicy::from_url(&url).prepare_upstream(&mut url, true);

        assert_eq!(
            query_pairs(&url),
            vec![
                ("SortBy".to_string(), "Name".to_string()),
                ("Fields".to_string(), "Genres,ProviderIds".to_string()),
            ]
        );
    }

    #[test]
    fn only_recursive_media_catalogs_are_authoritative_inventories() {
        for query in [
            "ParentId=library&Recursive=true&Limit=100",
            "ParentId=library&Recursive=true&IncludeItemTypes=Movie,Series,Season,Episode,Audio,MusicAlbum,MusicArtist",
        ] {
            let url = url::Url::parse(&format!("http://localhost/Items?{query}")).unwrap();
            assert!(is_authoritative_media_inventory_request(&url), "{query}");
        }

        for query in [
            "ParentId=library&Recursive=true&IncludeItemTypes=Movie&Limit=100",
            "ParentId=library&Recursive=true&IncludeItemTypes=Series",
            "ParentId=library&Recursive=true&IncludeItemTypes=Season",
            "ParentId=library&Recursive=true&IncludeItemTypes=Episode",
            "ParentId=library&Recursive=true&IncludeItemTypes=Movie,Series,Episode",
            "ParentId=library&Recursive=false&IncludeItemTypes=Movie",
            "ParentId=library&Recursive=true&IncludeItemTypes=Audio",
            "ParentId=library&Recursive=true&IncludeItemTypes=Movie&SearchTerm=Alien",
        ] {
            let url = url::Url::parse(&format!("http://localhost/Items?{query}")).unwrap();
            assert!(!is_authoritative_media_inventory_request(&url), "{query}");
        }

        let resume = url::Url::parse(
            "http://localhost/Users/user/Items/Resume?Recursive=true&IncludeItemTypes=Movie",
        )
        .unwrap();
        assert!(!is_authoritative_media_inventory_request(&resume));
    }

    #[test]
    fn show_children_are_additive_even_when_unfiltered() {
        for endpoint in ["Seasons", "Episodes"] {
            for query in [
                "",
                "?SeasonId=season",
                "?IsMissing=false",
                "?IsPlayed=true",
                "?SearchTerm=pilot",
            ] {
                let url =
                    url::Url::parse(&format!("http://localhost/Shows/show/{endpoint}{query}"))
                        .unwrap();
                assert!(!is_authoritative_media_inventory_request(&url));
            }
        }
    }

    #[test]
    fn typed_inventories_cover_only_requested_types_and_never_filtered_results() {
        for (query, expected) in [
            ("Recursive=true&IncludeItemTypes=Movie", vec![MediaKind::Movie]),
            ("Recursive=true&includeItemTypes=Series,Season&IncludeItemTypes=Episode", vec![MediaKind::Series, MediaKind::Season, MediaKind::Episode]),
            ("Recursive=true&IncludeItemTypes=Movie&EnableImages=false&EnableUserData=false&ApiKey=token", vec![MediaKind::Movie]),
            ("Recursive=true&IncludeItemTypes=Audio", vec![MediaKind::Audio]),
            ("Recursive=true&IncludeItemTypes=MusicAlbum,MusicArtist", vec![MediaKind::MusicAlbum,MediaKind::MusicArtist]),
            ("Recursive=true&IncludeItemTypes=Movie&SearchTerm=Movie", vec![]),
            ("Recursive=true&IncludeItemTypes=Movie&IsPlayed=true", vec![]),
            ("Recursive=true&IncludeItemTypes=Movie&Ids=movie", vec![]),
            ("Recursive=false&IncludeItemTypes=Movie", vec![]),
        ] {
            let url = url::Url::parse(&format!("http://localhost/Items?{query}")).unwrap();
            assert_eq!(authoritative_inventory_types(&CatalogQuery::from_url(&url)), expected.into_iter().collect(), "{query}");
        }
    }

    #[test]
    fn aggregate_parent_replacement_only_changes_exact_resolved_values() {
        let url = url::Url::parse(
            "http://localhost/Items?parentid=show&SeriesId=show&SeasonId=season&Other=show",
        )
        .unwrap();
        let replaced = replace_aggregate_parent_id(&url, &"show".into(), &"member-show".into());
        assert_eq!(
            query_pairs(&replaced),
            vec![
                ("parentid".into(), "member-show".into()),
                ("SeriesId".into(), "member-show".into()),
                ("SeasonId".into(), "season".into()),
                ("Other".into(), "show".into()),
            ]
        );
        let replaced = replace_aggregate_parent_id(&url, &"season".into(), &"member-season".into());
        assert_eq!(
            replaced
                .query_pairs()
                .find(|(key, _)| key == "SeriesId")
                .unwrap()
                .1,
            "show"
        );
        assert_eq!(
            replaced
                .query_pairs()
                .find(|(key, _)| key == "SeasonId")
                .unwrap()
                .1,
            "member-season"
        );
    }

    #[test]
    fn latest_requests_include_date_created_for_global_sorting() {
        let mut url = url::Url::parse(
            "http://localhost/Users/u/Items/Latest?Limit=8&Fields=PrimaryImageAspectRatio,Path",
        )
        .unwrap();
        ensure_global_sort_fields(&mut url);

        assert_eq!(
            query_pairs(&url),
            vec![
                ("Limit".to_string(), "8".to_string()),
                (
                    "Fields".to_string(),
                    "PrimaryImageAspectRatio,Path,DateCreated".to_string(),
                ),
            ]
        );
    }

    #[test]
    fn global_sort_fields_include_optional_metadata_from_repeated_sort_keys() {
        let mut url = url::Url::parse(
            "http://localhost/Items?sortBy=DateCreated&sortBy=AlbumArtist,SortName&fields=PrimaryImageAspectRatio&fields=sortname&Limit=10",
        ).unwrap();
        ensure_global_sort_fields(&mut url);
        ensure_global_sort_fields(&mut url);

        let fields = url
            .query_pairs()
            .filter(|(key, _)| key == "Fields")
            .map(|(_, value)| value.into_owned())
            .collect::<Vec<_>>();
        assert_eq!(fields, vec!["PrimaryImageAspectRatio,sortname,DateCreated"]);
        assert_eq!(
            url.query_pairs().filter(|(key, _)| key == "sortBy").count(),
            2
        );
        assert!(url
            .query_pairs()
            .any(|(key, value)| key == "Limit" && value == "10"));
    }

    #[test]
    fn default_catalog_sort_fetches_sort_name_but_explicit_name_sort_does_not() {
        let mut default = url::Url::parse("http://localhost/Items?Fields=Genres").unwrap();
        ensure_global_sort_fields(&mut default);
        assert_eq!(
            query_pairs(&default),
            vec![("Fields".into(), "Genres,SortName".into())]
        );

        let mut explicit =
            url::Url::parse("http://localhost/Items?SortBy=Name&Fields=Genres").unwrap();
        ensure_global_sort_fields(&mut explicit);
        assert_eq!(
            query_pairs(&explicit),
            vec![
                ("SortBy".into(), "Name".into()),
                ("Fields".into(), "Genres".into()),
            ]
        );
    }

    fn sort_pairs(url: &url::Url) -> Vec<(String, String)> {
        query_pairs(url)
            .into_iter()
            .filter(|(key, _)| key == "SortBy" || key == "SortOrder")
            .collect()
    }

    #[test]
    fn paged_scans_drop_random_wherever_it_appears_in_the_sort() {
        for (query, sort_by, sort_order) in [
            ("SortBy=Random", "SortName", "Ascending"),
            (
                "sortBy=IsFavoriteOrLiked&sortBy=Random",
                "IsFavoriteOrLiked,SortName",
                "Ascending",
            ),
            (
                "SortBy=CommunityRating,Random,Name&SortOrder=Descending,Ascending,Descending",
                "CommunityRating,SortName",
                "Descending,Ascending",
            ),
            (
                "SortBy=Studio,SeriesSortName,Random&SortOrder=Descending",
                "Studio,SeriesSortName,SortName",
                "Descending,Descending,Ascending",
            ),
            (
                "SortBy=Studio,SortName,Random&SortOrder=Descending",
                "Studio,SortName",
                "Descending,Descending",
            ),
            ("SortBy=SortName,Random", "SortName", "Ascending"),
        ] {
            let mut url =
                url::Url::parse(&format!("http://localhost/Items?{query}&Limit=20")).unwrap();
            ensure_global_sort_fields(&mut url);
            assert_eq!(
                sort_pairs(&url),
                vec![
                    ("SortBy".into(), sort_by.into()),
                    ("SortOrder".into(), sort_order.into()),
                ],
                "{query}"
            );
        }
    }

    #[test]
    fn bounded_rows_are_first_pages_of_small_uncounted_item_listings() {
        let policy = |query: &str| {
            CatalogRequestPolicy::from_url(
                &url::Url::parse(&format!("http://localhost/Users/u/Items?{query}")).unwrap(),
            )
        };
        let row = "Recursive=true&ParentId=library&IncludeItemTypes=Movie";
        for bounded in [
            format!("{row}&EnableTotalRecordCount=false&Limit=20"),
            format!("{row}&enableTotalRecordCount=False&limit=20&StartIndex=0"),
            "Filters=IsFavorite&Recursive=true&EnableTotalRecordCount=false&Limit=20".into(),
        ] {
            let policy = policy(&bounded);
            assert!(policy.is_bounded_row(), "{bounded}");
            assert!(policy.inventory_types.is_empty(), "{bounded}");
        }
        for strict in [
            format!("{row}&Limit=20"),
            format!("{row}&EnableTotalRecordCount=true&Limit=20"),
            format!("{row}&EnableTotalRecordCount=false"),
            format!("{row}&EnableTotalRecordCount=false&Limit=0"),
            format!("{row}&EnableTotalRecordCount=false&Limit=101"),
            format!("{row}&EnableTotalRecordCount=false&Limit=20&StartIndex=20"),
            format!("{row}&EnableTotalRecordCount=false&EnableTotalRecordCount=true&Limit=20"),
            format!("{row}&EnableTotalRecordCount=false&Limit=20&Filters=IsUnplayed"),
            format!("{row}&EnableTotalRecordCount=false&Limit=20&IsPlayed=false"),
            format!("{row}&EnableTotalRecordCount=false&Limit=20&Ids=a,b"),
        ] {
            assert!(!policy(&strict).is_bounded_row(), "{strict}");
        }
        let resume = CatalogRequestPolicy::from_url(
            &url::Url::parse(
                "http://localhost/UserItems/Resume?EnableTotalRecordCount=false&Limit=20",
            )
            .unwrap(),
        );
        assert!(!resume.is_bounded_row());
    }

    #[test]
    fn bounded_rows_keep_upstream_random_sampling() {
        let mut url = url::Url::parse(
            "http://localhost/Items?limit=20&recursive=true&sortBy=IsFavoriteOrLiked&sortBy=Random&enableTotalRecordCount=false",
        )
        .unwrap();
        CatalogRequestPolicy::from_url(&url).prepare_upstream(&mut url, false);
        assert_eq!(
            url.query_pairs()
                .filter(|(key, _)| key.eq_ignore_ascii_case("SortBy"))
                .map(|(_, value)| value.into_owned())
                .collect::<Vec<_>>(),
            vec!["IsFavoriteOrLiked", "Random"]
        );
    }

    fn query_pairs(url: &url::Url) -> Vec<(String, String)> {
        url.query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }
}
