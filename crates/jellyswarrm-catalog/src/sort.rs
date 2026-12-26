//! The order of a listing: which criteria a query asks for and how items
//! compare under them.
use crate::{search::Title, CatalogEndpoint, CatalogItem, CatalogQuery, Pagination};
use jellyswarrm_media::{ItemSortBy, MediaItem, MediaSortValue, SortOrder};
use std::{cmp::Ordering, str::FromStr};

/// One `SortBy` field with its `SortOrder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortCriterion {
    field: ItemSortBy,
    order: SortOrder,
}

/// How a query orders its items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SortPolicy {
    Random,
    /// Only the backends know this ranking. Keep the order they returned.
    PreserveUpstream,
    /// When the viewer last played an episode of each show. Only an index that has
    /// the episodes can tell. Without one it is [`Self::PreserveUpstream`].
    ShowsPlayed(SortOrder),
    SeasonOrder,
    EpisodeOrder,
    Fields(Vec<SortCriterion>),
}

/// What is kept of an item to order it, and to index it if the listing is
/// searchable, after its record went to the store.
pub struct SortKey {
    pub(crate) title: Option<Title>,
    values: Box<[MediaSortValue<'static>]>,
    /// Orders items that are equal otherwise, as Jellyfin does.
    name: Option<MediaSortValue<'static>>,
    id: String,
    live_tv_view: bool,
}

impl SortKey {
    pub fn is_live_tv_view(&self) -> bool {
        self.live_tv_view
    }
}

impl SortPolicy {
    pub fn from_query(query: &CatalogQuery) -> Self {
        let endpoint = query.endpoint();
        if endpoint == CatalogEndpoint::NextUp {
            // Jellyfin ranks Next Up using the previously watched episode's date,
            // which cannot be reconstructed from the returned episode's metadata.
            return Self::PreserveUpstream;
        }

        let mut fields = query_list::<ItemSortBy>(query, "SortBy");
        let mut orders = query_list::<SortOrder>(query, "SortOrder");
        if fields.first() == Some(&ItemSortBy::Random) {
            return Self::Random;
        }
        if fields.first() == Some(&ItemSortBy::SeriesDatePlayed) {
            // Whatever comes second, Jellyfin orders the other shows by name.
            return Self::ShowsPlayed(orders.first().copied().unwrap_or_default());
        }
        if fields.iter().any(|field| !MediaItem::supports_sort(*field)) {
            // Do not turn unsupported/backend-only rankings into name or UUID
            // order, including when an unsupported field has a supported tie-breaker.
            return Self::PreserveUpstream;
        }
        if fields.is_empty() {
            match endpoint {
                CatalogEndpoint::ShowSeasons => return Self::SeasonOrder,
                CatalogEndpoint::ShowEpisodes => return Self::EpisodeOrder,
                CatalogEndpoint::Latest => {
                    fields.push(ItemSortBy::DateCreated);
                    orders = vec![SortOrder::Descending];
                }
                CatalogEndpoint::Resume => {
                    fields.push(ItemSortBy::DatePlayed);
                    orders = vec![SortOrder::Descending];
                }
                // Each backend ranks its own recommendations.
                CatalogEndpoint::RecommendedPrograms | CatalogEndpoint::Suggestions => {
                    return Self::PreserveUpstream
                }
                _ => fields.push(ItemSortBy::SortName),
            }
        }

        let default_order = orders.first().copied().unwrap_or_default();
        Self::Fields(
            fields
                .into_iter()
                .enumerate()
                .map(|(index, field)| SortCriterion {
                    field,
                    order: orders.get(index).copied().unwrap_or(default_order),
                })
                .collect(),
        )
    }

    pub fn apply(&self, items: &mut [CatalogItem]) {
        self.sort(items, |left, right| {
            self.compare(
                |_, field| left.cmp_by(right, field),
                || {
                    let names = left.cmp_by(right, ItemSortBy::SortName);
                    names.then_with(|| left.id.cmp(&right.id))
                },
            )
        });
    }

    fn sort<T>(&self, items: &mut [T], compare: impl FnMut(&T, &T) -> Ordering) {
        match self {
            Self::Random => {
                use rand::seq::SliceRandom;
                items.shuffle(&mut rand::rng());
            }
            Self::PreserveUpstream | Self::ShowsPlayed(_) => {}
            _ => items.sort_by(compare),
        }
    }

    fn criteria(&self) -> &[SortCriterion] {
        const SEASON: &[SortCriterion] = &[SortCriterion {
            field: ItemSortBy::IndexNumber,
            order: SortOrder::Ascending,
        }];
        const EPISODE: &[SortCriterion] = &[
            SortCriterion {
                field: ItemSortBy::ParentIndexNumber,
                order: SortOrder::Ascending,
            },
            SortCriterion {
                field: ItemSortBy::IndexNumber,
                order: SortOrder::Ascending,
            },
        ];
        match self {
            Self::Fields(criteria) => criteria,
            Self::SeasonOrder => SEASON,
            Self::EpisodeOrder => EPISODE,
            Self::Random | Self::PreserveUpstream | Self::ShowsPlayed(_) => &[],
        }
    }

    fn compare(
        &self,
        mut compare_field: impl FnMut(usize, ItemSortBy) -> Ordering,
        tie_breaker: impl FnOnce() -> Ordering,
    ) -> Ordering {
        self.criteria()
            .iter()
            .enumerate()
            .find_map(|(index, criterion)| {
                let ordering = compare_field(index, criterion.field);
                (!ordering.is_eq()).then(|| match criterion.order {
                    SortOrder::Ascending => ordering,
                    SortOrder::Descending => ordering.reverse(),
                })
            })
            .unwrap_or_else(tie_breaker)
    }

    /// Whether the criteria leave it open which of two names comes first.
    fn needs_name(&self) -> bool {
        use ItemSortBy::{Name, SortName};
        let by_name = |criterion: &SortCriterion| matches!(criterion.field, Name | SortName);
        matches!(self, Self::Fields(criteria) if !criteria.iter().any(by_name))
    }

    /// The key of an item in a listing that is not indexed.
    pub fn key(&self, item: &MediaItem) -> SortKey {
        SortKey {
            title: None,
            values: self
                .criteria()
                .iter()
                .map(|criterion| item.sort_value(criterion.field).into_owned())
                .collect(),
            name: self
                .needs_name()
                .then(|| item.sort_value(ItemSortBy::SortName).into_owned()),
            id: item.id.clone(),
            live_tv_view: item.is_live_tv_user_view(),
        }
    }

    /// [`Self::key`] for an indexed listing, which also finds the item by
    /// `aliases`, the names of copies merged into it.
    pub fn indexed_key(&self, item: &MediaItem, aliases: Option<&[String]>) -> SortKey {
        SortKey {
            title: Some(Title::new(item, aliases)),
            ..self.key(item)
        }
    }

    pub(crate) fn is_recently_played(&self) -> bool {
        matches!(self, Self::Fields(fields) if matches!(fields.as_slice(),
            [SortCriterion {field: ItemSortBy::DatePlayed, order: SortOrder::Descending}]))
    }

    /// The order of items whose own date is the one that counts.
    pub(crate) fn by_date_played(order: SortOrder) -> Self {
        let field = ItemSortBy::DatePlayed;
        Self::Fields(vec![SortCriterion { field, order }])
    }

    /// Whether the order depends on what the viewer played.
    pub fn is_personal(&self) -> bool {
        use ItemSortBy::{DatePlayed, PlayCount};
        if matches!(self, Self::ShowsPlayed(_)) {
            return true;
        }
        let fields = self.criteria().iter().map(|criterion| criterion.field);
        fields
            .into_iter()
            .any(|field| matches!(field, DatePlayed | PlayCount))
    }

    pub(crate) fn sort_compact(&self, items: &mut [(usize, SortKey)]) {
        self.sort(items, |(_, left), (_, right)| {
            self.compare(
                |index, _| left.values[index].compare(&right.values[index]),
                || {
                    let names = left.name.as_ref().zip(right.name.as_ref());
                    let names = names.map_or(Ordering::Equal, |(l, r)| l.compare(r));
                    names.then_with(|| left.id.cmp(&right.id))
                },
            )
        });
    }

    /// Order `rows`, drop those before the item `start_id` and cut them to
    /// `page`. Returns how many rows there were before the cut.
    pub fn arrange(
        &self,
        rows: &mut Vec<(usize, SortKey)>,
        start_id: Option<&str>,
        page: Pagination,
    ) -> usize {
        self.sort_compact(rows);
        if let Some(start_id) = start_id {
            let start = rows.iter().position(|(_, key)| key.id == start_id);
            rows.drain(..start.unwrap_or(rows.len()));
        }
        let total = rows.len();
        rows.drain(..page.start_index.min(total));
        rows.truncate(page.limit.unwrap_or(usize::MAX));
        total
    }

    /// Optional item fields the listing needs to be sorted by this policy.
    pub fn required_fields(&self) -> Vec<&'static str> {
        if matches!(self, Self::Random | Self::ShowsPlayed(_)) {
            return vec!["SortName"];
        }
        let Self::Fields(criteria) = self else {
            return Vec::new();
        };
        let fields = criteria
            .iter()
            .filter_map(|criterion| match criterion.field {
                ItemSortBy::SortName => Some("SortName"),
                ItemSortBy::DateCreated => Some("DateCreated"),
                ItemSortBy::DateLastContentAdded => Some("DateLastMediaAdded"),
                _ => None,
            });
        let name = self.needs_name().then_some("SortName");
        fields.chain(name).collect()
    }
}

fn query_list<T>(query: &CatalogQuery, expected_key: &str) -> Vec<T>
where
    T: FromStr,
{
    // SDK clients send repeated keys; legacy clients send comma-separated
    // lists. Both encodings must preserve every criterion and its order.
    let mut values = Vec::new();
    for (key, value) in query.parameters() {
        if key.eq_ignore_ascii_case(expected_key) {
            values.extend(
                value
                    .split(',')
                    .filter_map(|value| value.trim().parse().ok()),
            );
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sorted(url: &url::Url, items: Vec<MediaItem>) -> Vec<MediaItem> {
        let mut items = items.into_iter().map(CatalogItem::from).collect::<Vec<_>>();
        SortPolicy::from_query(&CatalogQuery::from_url(url)).apply(&mut items);
        items.into_iter().map(|entry| entry.item).collect()
    }

    #[test]
    fn repeated_sort_fields_and_orders_preserve_all_criteria() {
        let url = url::Url::parse(
            "http://localhost/Items?sortBy=AlbumArtist&SortBy=DateCreated,%20SortName&sortOrder=Ascending&SortOrder=Descending,Ascending",
        ).unwrap();
        let SortPolicy::Fields(criteria) = SortPolicy::from_query(&CatalogQuery::from_url(&url))
        else {
            panic!("expected field sorting");
        };
        assert_eq!(
            criteria,
            vec![
                SortCriterion {
                    field: ItemSortBy::AlbumArtist,
                    order: SortOrder::Ascending
                },
                SortCriterion {
                    field: ItemSortBy::DateCreated,
                    order: SortOrder::Descending
                },
                SortCriterion {
                    field: ItemSortBy::SortName,
                    order: SortOrder::Ascending
                },
            ]
        );
    }

    #[test]
    fn unsupported_sort_does_not_replace_backend_order_with_name_or_id_order() {
        for sort in ["FutureBackendRank,SortName", "SeriesDatePlayed,SortName"] {
            let url = url::Url::parse(&format!("http://localhost/Items?SortBy={sort}")).unwrap();
            let items = vec![
                named_media_item("z", "Zulu"),
                named_media_item("a", "Alpha"),
            ];
            let result = sorted(&url, items);
            assert_eq!(item_ids(&result), vec!["z", "a"]);
        }
    }

    #[test]
    fn episodes_of_all_servers_are_ordered_by_show_first() {
        let url = "http://localhost/Items?IncludeItemTypes=Episode&SortBy=SeriesSortName,SortName";
        let episode = |id: &str, show: &str| MediaItem {
            series_name: Some(show.into()),
            ..named_media_item(id, id)
        };
        let items = vec![
            episode("b1", "Beta"),
            episode("a2", "Alpha"),
            episode("b0", "Beta"),
            episode("a1", "Alpha"),
        ];
        let result = sorted(&url.parse().unwrap(), items);
        assert_eq!(item_ids(&result), vec!["a1", "a2", "b0", "b1"]);
    }

    #[test]
    fn equal_items_follow_their_name_and_a_year_stands_for_a_missing_date() {
        let item = |id: &str, name: &str, year, date: Option<&str>| MediaItem {
            production_year: Some(year),
            premiere_date: date.map(Into::into),
            ..named_media_item(id, name)
        };
        let items = vec![
            item("1", "Zulu", 2001, None),
            item("2", "Later", 2001, Some("2001-06-01T00:00:00Z")),
            item("3", "Alpha", 2001, None),
            item("4", "Before", 2000, Some("2000-12-31T00:00:00Z")),
        ];
        for (order, expected) in [
            ("Ascending", ["4", "3", "1", "2"]),
            ("Descending", ["2", "3", "1", "4"]),
        ] {
            let url = format!("http://localhost/Items?SortBy=PremiereDate&SortOrder={order}");
            let url = url.parse().unwrap();
            assert_eq!(item_ids(&sorted(&url, items.clone())), expected);
            let policy = SortPolicy::from_query(&CatalogQuery::from_url(&url));
            let keys = items.iter().map(|item| policy.key(item)).enumerate();
            let mut keys: Vec<_> = keys.collect();
            policy.sort_compact(&mut keys);
            let ids: Vec<_> = keys.iter().map(|(_, key)| key.id.as_str()).collect();
            assert_eq!(ids, expected);
        }
    }

    #[test]
    fn folder_sort_orders_mixed_libraries_across_servers() {
        let url = url::Url::parse("http://localhost/Items?SortBy=IsFolder,SortName").unwrap();
        let folder = |id: &str, name: &str| MediaItem {
            is_folder: Some(true),
            ..named_media_item(id, name)
        };
        let items = vec![
            named_media_item("movie-b", "B"),
            folder("show-z", "Z"),
            named_media_item("movie-a", "A"),
            folder("show-c", "C"),
        ];
        let result = sorted(&url, items);
        assert_eq!(
            item_ids(&result),
            vec!["show-c", "show-z", "movie-a", "movie-b"]
        );
    }

    #[test]
    fn sorting_honors_requested_order() {
        let url =
            url::Url::parse("http://localhost/Items?SortBy=SortName&SortOrder=Descending").unwrap();
        let items = vec![
            named_media_item("a", "Alpha"),
            named_media_item("b", "Beta"),
        ];

        let response = sorted(&url, items);

        assert_eq!(item_ids(&response), vec!["b", "a"]);
    }

    #[test]
    fn album_sorts_use_requested_field_and_direction() {
        let albums = vec![
            album_item("a", "Zulu", "alpha", "Beta", "2026-01-01T01:00:00+01:00"),
            album_item("b", "Alpha", "zulu", "Alpha", "2025-12-31T23:30:00Z"),
            album_item("c", "Beta", "beta", "Alpha", "2026-01-01T01:30:00Z"),
        ];

        for (field, ascending) in [
            ("Name", vec!["b", "c", "a"]),
            ("SortName", vec!["a", "c", "b"]),
            ("AlbumArtist,SortName", vec!["c", "b", "a"]),
            ("DateCreated,SortName", vec!["b", "a", "c"]),
        ] {
            for (order, expected) in [
                ("Ascending", ascending.clone()),
                ("Descending", ascending.into_iter().rev().collect()),
            ] {
                let url = url::Url::parse(&format!(
                    "http://localhost/Users/u/Items?IncludeItemTypes=MusicAlbum&SortBy={field}&SortOrder={order}"
                ))
                .unwrap();
                let response = sorted(&url, albums.clone());
                assert_eq!(item_ids(&response), expected, "{field} {order}");
            }
        }
    }

    #[test]
    fn song_sorts_cover_album_artist_and_release_date_tiebreakers() {
        let songs = vec![
            song_item("a", "Zulu", "Same", "Beta", "Charlie", 2025),
            song_item("b", "Alpha", "Same", "Alpha", "Beta", 2025),
            song_item("c", "Beta", "Zulu", "Alpha", "Alpha", 2024),
        ];

        for (fields, ascending) in [
            ("Name", vec!["b", "c", "a"]),
            ("Album,AlbumArtist,SortName", vec!["b", "a", "c"]),
            ("AlbumArtist,Album,SortName", vec!["b", "c", "a"]),
            ("Artist,Album,SortName", vec!["c", "b", "a"]),
            (
                "ProductionYear,PremiereDate,AlbumArtist,Album,SortName",
                vec!["c", "b", "a"],
            ),
        ] {
            for (order, expected) in [
                ("Ascending", ascending.clone()),
                ("Descending", ascending.into_iter().rev().collect()),
            ] {
                let url = url::Url::parse(&format!(
                    "http://localhost/Users/u/Items?IncludeItemTypes=Audio&SortBy={fields}&SortOrder={order}"
                ))
                .unwrap();
                let response = sorted(&url, songs.clone());
                assert_eq!(item_ids(&response), expected, "{fields} {order}");
            }
        }
    }

    #[test]
    fn recently_updated_lists_of_all_servers_come_first() {
        let url = url::Url::parse(
            "http://localhost/Users/u/Items?IncludeItemTypes=Playlist&SortBy=DateLastContentAdded,SortName&SortOrder=Descending",
        )
        .unwrap();
        let list = |id: &str, name: &str, day: u8| {
            let mut item = named_media_item(id, name);
            let date = format!("2026-01-{day:02}T00:00:00Z");
            item.extra.insert("DateLastMediaAdded".into(), date.into());
            item
        };
        let response = sorted(
            &url,
            vec![list("older", "Zulu", 1), list("newer", "Alpha", 2)],
        );
        let policy = SortPolicy::from_query(&CatalogQuery::from_url(&url));
        assert!(policy.required_fields().contains(&"DateLastMediaAdded"));

        assert_eq!(item_ids(&response), vec!["newer", "older"]);
    }

    #[test]
    fn legacy_random_with_sort_name_tiebreaker_keeps_all_items() {
        let url = url::Url::parse(
            "http://localhost/Users/u/Items?IncludeItemTypes=MusicAlbum&SortBy=Random,SortName",
        )
        .unwrap();
        let response = sorted(
            &url,
            vec![
                named_media_item("first", "Zulu"),
                named_media_item("second", "Alpha"),
            ],
        );

        assert!(matches!(
            SortPolicy::from_query(&CatalogQuery::from_url(&url)),
            SortPolicy::Random
        ));
        let mut ids = item_ids(&response);
        ids.sort();
        assert_eq!(ids, vec!["first", "second"]);
    }

    #[test]
    fn sorting_orders_latest_by_date_created() {
        let url = url::Url::parse("http://localhost/Users/u/Items/Latest").unwrap();
        let mut older = named_media_item("old", "Older");
        older.date_created = Some("2025-01-01T00:00:00Z".to_string());
        let mut newer = named_media_item("new", "Newer");
        newer.date_created = Some("2026-01-01T00:00:00Z".to_string());

        let response = sorted(&url, vec![older, newer]);

        assert_eq!(item_ids(&response), vec!["new", "old"]);
    }

    #[test]
    fn sorting_orders_legacy_resume_by_last_played_date() {
        assert_resume_items_are_sorted_by_last_played_date("http://localhost/Users/u/Items/Resume");
    }

    #[test]
    fn sorting_orders_modern_resume_by_last_played_date() {
        assert_resume_items_are_sorted_by_last_played_date("http://localhost/UserItems/Resume");
    }

    #[test]
    fn next_up_preserves_upstream_order() {
        for endpoint in ["/Shows/NextUp", "/jellyfin/shows/nextup/"] {
            let url = url::Url::parse(&format!("http://localhost{endpoint}")).unwrap();
            let response = sorted(
                &url,
                vec![
                    named_media_item("first", "Zulu"),
                    named_media_item("second", "Alpha"),
                    named_media_item("third", "Beta"),
                ],
            );

            assert_eq!(item_ids(&response), vec!["first", "second", "third"]);
        }
    }

    #[test]
    fn sorting_defaults_to_sort_name() {
        let url = url::Url::parse("http://localhost/Items").unwrap();
        let items = vec![
            named_media_item("b", "Beta"),
            named_media_item("a", "Alpha"),
        ];

        let response = sorted(&url, items);

        assert_eq!(item_ids(&response), vec!["a", "b"]);
    }

    #[test]
    fn show_children_preserve_explicit_sort() {
        let url = url::Url::parse(
            "http://localhost/Shows/show/Episodes?SortBy=SortName&SortOrder=Descending",
        )
        .unwrap();
        let items = vec![
            named_media_item("a", "Alpha"),
            named_media_item("b", "Beta"),
        ];
        let response = sorted(&url, items);
        assert_eq!(item_ids(&response), vec!["b", "a"]);
    }

    fn item_ids(items: &[MediaItem]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    fn named_media_item(id: &str, name: &str) -> MediaItem {
        serde_json::from_value(json!({
            "Id": id,
            "Name": name,
            "SortName": name,
            "Type": "Movie",
        }))
        .unwrap()
    }

    fn album_item(
        id: &str,
        name: &str,
        sort_name: &str,
        album_artist: &str,
        date_created: &str,
    ) -> MediaItem {
        serde_json::from_value(json!({
            "Id": id,
            "Name": name,
            "SortName": sort_name,
            "AlbumArtist": album_artist,
            "DateCreated": date_created,
            "Type": "MusicAlbum",
        }))
        .unwrap()
    }

    fn song_item(
        id: &str,
        name: &str,
        album: &str,
        album_artist: &str,
        artist: &str,
        year: i32,
    ) -> MediaItem {
        serde_json::from_value(json!({
            "Id": id,
            "Name": name,
            "SortName": name,
            "Album": album,
            "AlbumArtist": album_artist,
            "Artists": [artist],
            "ProductionYear": year,
            "Type": "Audio",
        }))
        .unwrap()
    }

    fn assert_resume_items_are_sorted_by_last_played_date(url: &str) {
        let url = url::Url::parse(url).unwrap();
        let response = sorted(
            &url,
            vec![
                last_played_media_item("older", "Alpha", "2025-01-01T00:00:00Z"),
                last_played_media_item("newer", "Zulu", "2026-01-01T00:00:00Z"),
            ],
        );

        assert_eq!(item_ids(&response), vec!["newer", "older"]);
    }

    fn last_played_media_item(id: &str, name: &str, last_played_date: &str) -> MediaItem {
        serde_json::from_value(json!({
            "Id": id,
            "Name": name,
            "SortName": name,
            "Type": "Movie",
            "UserData": {
                "PlaybackPositionTicks": 1,
                "PlayCount": 0,
                "IsFavorite": false,
                "Played": false,
                "Key": id,
                "ItemId": id,
                "LastPlayedDate": last_played_date
            }
        }))
        .unwrap()
    }
}
