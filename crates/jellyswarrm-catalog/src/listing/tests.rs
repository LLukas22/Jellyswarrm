use super::*;
use crate::{
    item_store::{Encoded, StoreStats, TRAINING_RECORDS},
    CatalogItem, CatalogQuery, ItemPresentation, ResponseShape,
};
use jellyswarrm_media::MediaItem;
use serde_json::json;

fn all() -> Pagination {
    Pagination::unbounded()
}

fn episode(id: &str, played: bool) -> Value {
    json!({
        "Id": id,
        "Name": format!("Episode {id}"),
        "Type": "Episode",
        "IndexNumber": 3,
        "CommunityRating": 7.25,
        "RunTimeTicks": -1,
        "ProviderIds": {"Tvdb": "12"},
        "ImageBlurHashes": {"Primary": {"4f2a": "hash"}},
        "UserData": {"Played": played, "Key": format!("key-{id}"), "PlayCount": u8::from(played)},
    })
}

#[test]
fn listings_render_exactly_what_was_stored() {
    let store = Arc::new(ItemStore::default());
    let response = json!({
        "Items": [episode("a", false), episode("b", true), {"Id": "c", "UserData": null}, 5, "x"],
        "TotalRecordCount": 5,
        "StartIndex": 0,
        "FutureEnvelope": {"kept": true},
    });
    let listing = store.store_json(response.clone()).unwrap();
    assert_eq!(listing.page(all()), response);
    let page = listing.page(Pagination {
        start_index: 1,
        limit: Some(2),
    });
    assert_eq!(
        page["Items"],
        json!([episode("b", true), {"Id": "c", "UserData": null}])
    );
    assert_eq!(page["StartIndex"], 1);
    assert_eq!(page["TotalRecordCount"], 5);
    assert_eq!(page["FutureEnvelope"], json!({"kept": true}));
    let past_end = listing.page(Pagination {
        start_index: 10,
        limit: Some(2),
    });
    assert_eq!(past_end["Items"], json!([]));

    let bare = json!([episode("a", false)]);
    assert_eq!(store.store_json(bare.clone()).unwrap().page(all()), bare);
}

#[test]
fn raw_pages_are_the_serialized_pages_byte_for_byte() {
    let store = Arc::new(ItemStore::default());
    let shared = store
        .store_json(json!({
            "Items": [episode("a", false), episode("b", false), 5],
            "TotalRecordCount": 3,
            "StartIndex": 0,
            "AFirst": 1,
            "Zed": [2],
        }))
        .unwrap();
    let watched = PersonalData {
        played: true,
        play_count: 1,
        ..PersonalData::default()
    };
    let other_viewer = shared.for_viewer([(0, Arc::new(watched))]);
    for listing in [&shared, &other_viewer] {
        for pagination in [
            all(),
            Pagination {
                start_index: 1,
                limit: Some(1),
            },
        ] {
            assert_eq!(
                listing.raw_page(pagination).into_bytes(),
                serde_json::to_vec(&listing.page(pagination)).unwrap()
            );
        }
    }
    let watched = &other_viewer.page(all())["Items"][0];
    assert_eq!(watched["UserData"]["Played"], true);
    assert_eq!(watched["UserData"]["PlayCount"], 1);
    assert_eq!(watched["UserData"]["Key"], "key-a");
    assert_eq!(
        watched["ImageBlurHashes"],
        episode("a", true)["ImageBlurHashes"]
    );
    let bare = store.store_json(json!([episode("a", false)])).unwrap();
    assert_eq!(
        bare.raw_page(all()).into_bytes(),
        serde_json::to_vec(&json!([episode("a", false)])).unwrap()
    );
}

#[test]
fn raw_page_fields_change_like_json_values() {
    let store = Arc::new(ItemStore::default());
    let listing = store
        .store_json(json!([episode("a", false), {"Name": "no id"}, 5]))
        .unwrap();
    let mut page = listing.raw_page(all());
    assert_eq!(page.item_ids(), vec![Some("a".into()), None, None]);
    let fresh = json!({"Played": true});
    page.set_item_field(0, "UserData", &fresh);
    page.set_item_field(2, "UserData", &fresh);
    let mut expected = episode("a", false);
    expected["UserData"] = fresh;
    assert_eq!(
        serde_json::from_slice::<Value>(&page.into_bytes()).unwrap(),
        json!([expected, {"Name": "no id"}, 5])
    );
}

#[test]
fn identical_items_are_stored_once_and_freed_with_their_last_listing() {
    let store = Arc::new(ItemStore::default());
    let by_name = store
        .store_json(json!([episode("a", false), episode("b", false)]))
        .unwrap();
    let after_one = store.stats();
    // Same items in another order: no new records at all.
    let reversed = json!([episode("b", false), episode("a", false)]);
    let reversed_listing = store.store_json(reversed.clone()).unwrap();
    assert_eq!(store.stats(), after_one);
    drop(by_name);
    assert_eq!(store.stats(), after_one);
    assert_eq!(reversed_listing.page(all()), reversed);
    drop(reversed_listing);
    assert_eq!(store.stats(), StoreStats::default());
}

#[test]
fn a_narrow_response_never_renders_fields_from_a_richer_one() {
    let store = Arc::new(ItemStore::default());
    let rich = store
        .store_json(json!([{"Id": "a", "Name": "A", "Overview": "plot"}]))
        .unwrap();
    let narrow = store.store_json(json!([{"Id": "a", "Name": "A"}])).unwrap();
    assert_eq!(narrow.page(all()), json!([{"Id": "a", "Name": "A"}]));
    assert_eq!(
        rich.page(all()),
        json!([{"Id": "a", "Name": "A", "Overview": "plot"}])
    );
    // Numbers of different types are different values.
    let int = store.store_json(json!([{"Id": "n", "Value": 1}])).unwrap();
    let float = store
        .store_json(json!([{"Id": "n", "Value": 1.0}]))
        .unwrap();
    assert_eq!(int.page(all()), json!([{"Id": "n", "Value": 1}]));
    assert_eq!(float.page(all()), json!([{"Id": "n", "Value": 1.0}]));
}

fn scope(sort: &str) -> (SortPolicy, SearchScope) {
    let url = format!("http://localhost/Items?Recursive=true&SortBy={sort}");
    let query = CatalogQuery::from_url(&url.parse().unwrap());
    let sort = SortPolicy::from_query(&query);
    let request = SearchRequest::new(&query, "viewer", sort.clone(), |_| [0; 32]).unwrap();
    (sort, request.scope)
}

fn assert_ids(page: RawPage, expected: &[&str]) {
    let ids = page.item_ids().into_iter().flatten().collect::<Vec<_>>();
    assert_eq!(ids, expected);
}

#[test]
fn finishing_sorts_rows_and_index_together_and_releases_the_rest() {
    let store = Arc::new(ItemStore::default());
    let items = ["c", "merged-away", "a", "b"].map(|name| -> MediaItem {
        serde_json::from_value(json!({"Id": name, "Type": "Movie", "Name": name})).unwrap()
    });
    for (search, shape) in [
        (true, ResponseShape::Counted),
        (true, ResponseShape::Bare),
        (false, ResponseShape::Counted),
    ] {
        let (sort, scope) = scope("Name");
        let mut listing = ItemList::new(store.clone());
        listing
            .extend_values(items.iter().map(|item| serde_json::to_value(item).unwrap()))
            .unwrap();
        let mut rows: Vec<_> = [0, 2, 3]
            .map(|position| {
                let item = &items[position];
                let key = if search {
                    sort.indexed_key(item, None)
                } else {
                    sort.key(item)
                };
                (position, key)
            })
            .into();
        let listing = {
            let total = sort.arrange(&mut rows, None, all());
            listing.finish(rows, total, shape, search.then_some(scope))
        };

        assert_ids(listing.raw_page(all()), &["a", "b", "c"]);
        assert_eq!(store.stats().records, 3);
        assert_eq!(
            listing.shared.envelope.is_some(),
            shape == ResponseShape::Counted
        );
        let index = listing.index();
        assert_eq!(index.is_some(), search);
        if let Some(index) = index {
            assert_eq!(index.position("merged-away"), None);
            let rows = ["c", "a"].map(|id| index.position(id).unwrap());
            assert_ids(listing.raw_items(rows.into()), &["c", "a"]);
        }
    }
}

#[test]
fn labelled_rows_are_indexed_by_their_original_names() {
    let store = Arc::new(ItemStore::default());
    let rows = [("b", "Second"), ("a", "First")].map(|(id, name)| CatalogItem {
        item: serde_json::from_value(json!({"Id": id, "Type": "Movie", "Name": name})).unwrap(),
        presentation: ItemPresentation::Duplicate("Server".into()),
    });
    let (sort, scope) = scope("Name");
    let mut listing = ItemList::new(store);
    let mut keys = Vec::new();
    for (position, row) in rows.into_iter().enumerate() {
        keys.push((position, sort.indexed_key(&row, row.merged_names())));
        listing
            .extend_values([serde_json::to_value(row.present()).unwrap()])
            .unwrap();
    }
    let listing = listing.finish(keys, 2, ResponseShape::Counted, Some(scope));
    assert_eq!(
        listing.page(all()),
        json!({"Items": [
            {"Id": "b", "Type": "Movie", "Name": "Second [Server]"},
            {"Id": "a", "Type": "Movie", "Name": "First [Server]"}
        ], "TotalRecordCount": 2, "StartIndex": 0})
    );
    assert_eq!(listing.index().unwrap().position("a"), Some(1));
    let query = CatalogQuery::from_url(
        &"http://localhost/Items?Recursive=true&SortBy=Name&SearchTerm=first"
            .parse()
            .unwrap(),
    );
    let sort = SortPolicy::from_query(&query);
    let mut search = SearchRequest::new(&query, "viewer", sort, |_| [0; 32]).unwrap();
    search.exact_name = true;
    assert_eq!(listing.search_positions(&search), Some((vec![1], 1)));
}

#[test]
fn records_are_compressed_once_trained_and_read_back_exactly() {
    let store = Arc::new(ItemStore::default());
    let item = |index: usize| {
        json!({
            "Id": format!("{:032x}", index as u128 * 0x9e37_79b9_7f4a_7c15),
            "Name": format!("Episode {index}"), "Type": "Episode",
            "SeriesName": "Show", "RunTimeTicks": 1_200_000 + index,
            "ImageBlurHashes": {"Primary": {format!("{index:032x}"): "LKO2?U%2Tw=w]~RBVZRi};RPxuwH"}},
            "UserData": {"Played": index.is_multiple_of(2), "Key": format!("key-{index}")},
        })
    };
    let response = json!((0..=TRAINING_RECORDS).map(item).collect::<Vec<_>>());
    let listing = store.store_json(response.clone()).unwrap();
    assert!(store.dictionary().is_some());
    // Items after training are compressed, and everything reads back as stored.
    let records = store.read();
    let last = *listing.shared.rows.entries().last().unwrap();
    assert!(matches!(records.get(last.item), Encoded::Packed(_)));
    drop(records);
    assert_eq!(listing.page(all()), response);
    // The same items again are the same records.
    let before = store.stats();
    let _again = store.store_json(response).unwrap();
    assert_eq!(store.stats().records, before.records);
    // Far smaller than the JSON text.
    let text = serde_json::to_vec(&item(TRAINING_RECORDS)).unwrap().len();
    let records = store.read();
    let last = records.get(last.item).len();
    assert!(last * 2 < text, "{last} of {text} bytes");
}

#[test]
fn arranging_sorts_then_starts_at_the_anchor_and_cuts_the_page() {
    let (sort, _) = scope("Name");
    let arrange = |sort: &SortPolicy, start, page| {
        let mut rows = ["c", "a", "d", "b"]
            .into_iter()
            .enumerate()
            .map(|(position, id)| {
                let item: MediaItem =
                    serde_json::from_value(json!({"Id": id, "Type": "Movie", "Name": id})).unwrap();
                (position, sort.key(&item))
            })
            .collect();
        let total = sort.arrange(&mut rows, start, page);
        (
            rows.into_iter().map(|(at, _)| at).collect::<Vec<_>>(),
            total,
        )
    };
    let page = |start_index, limit| Pagination { start_index, limit };
    assert_eq!(arrange(&sort, None, all()), (vec![1, 3, 0, 2], 4));
    assert_eq!(arrange(&sort, Some("b"), page(1, Some(1))), (vec![0], 3));
    assert_eq!(arrange(&sort, Some("gone"), all()), (vec![], 0));
    assert_eq!(arrange(&sort, None, page(9, Some(1))), (vec![], 4));
    // An order only the backends know still finds the anchor.
    let upstream = SortPolicy::PreserveUpstream;
    assert_eq!(arrange(&upstream, Some("a"), all()), (vec![1, 2, 3], 3));
}

fn request(query: &str) -> SearchRequest {
    let url = format!("http://localhost/Items?Recursive=true&{query}");
    let query = CatalogQuery::from_url(&url.parse().unwrap());
    let sort = SortPolicy::from_query(&query);
    SearchRequest::new(&query, "viewer", sort, |_| [0; 32]).unwrap()
}

/// A show with three episodes and two movies, as nobody touched them.
fn library(store: &Arc<ItemStore>) -> StoredListing {
    let episode = |number: u8| {
        json!({"Id": format!("e{number}"), "Type": "Episode", "Name": format!("Part {number}"),
            "MediaType": "Video", "SeriesId": "show", "ParentIndexNumber": 1, "IndexNumber": number})
    };
    let movie = |id: &str, name: &str| json!({"Id": id, "Type": "Movie", "Name": name, "MediaType": "Video"});
    let items = [
        movie("m1", "Alpha"),
        movie("m2", "Beta"),
        episode(1),
        episode(2),
        episode(3),
        json!({"Id": "show", "Type": "Series", "Name": "Show"}),
    ];
    listing_of(store, "", items)
}

fn listing_of(
    store: &Arc<ItemStore>,
    filter: &str,
    items: impl IntoIterator<Item = Value>,
) -> StoredListing {
    let request = request(&format!("SortBy=SortName{filter}"));
    let mut list = ItemList::new(Arc::clone(store));
    let mut keys = Vec::new();
    for (position, mut item) in items.into_iter().enumerate() {
        item["UserData"] = json!({"Played": false, "IsFavorite": false, "PlayCount": 0,
            "PlaybackPositionTicks": 0});
        let typed = serde_json::from_value(item.clone()).unwrap();
        keys.push((position, request.scope.sort.indexed_key(&typed, None)));
        list.extend_values([item]).unwrap();
    }
    let total = keys.len();
    list.finish(keys, total, ResponseShape::Counted, Some(request.scope))
}

/// `library` for a viewer who last played `played` on the given days of a
/// month and is in the middle of `started`.
fn viewer(library: &StoredListing, played: &[(&str, u8)], started: &[&str]) -> StoredListing {
    let index = library.index().unwrap();
    let started_only = started
        .iter()
        .filter(|id| !played.iter().any(|(other, _)| other == *id));
    let played = played.iter().map(|(id, day)| (*id, Some(*day)));
    let touched = played.chain(started_only.map(|id| (*id, None)));
    library.for_viewer(touched.map(|(id, day)| {
        let started = started.contains(&id);
        let data = PersonalData {
            played: day.is_some() && !started,
            play_count: day.is_some().into(),
            playback_position_ticks: if started { 5 } else { 0 },
            last_played_date: day.map(|day| format!("2026-01-{day:02}T00:00:00Z")),
            ..PersonalData::default()
        };
        (index.position(id).unwrap(), Arc::new(data))
    }))
}

/// The items `query` finds, in order.
fn found(listing: &StoredListing, query: &str) -> Vec<String> {
    found_by(listing, request(query))
}

fn found_by(listing: &StoredListing, request: SearchRequest) -> Vec<String> {
    assert!(request.accepts(&listing.index().unwrap(), &request.keys));
    let (rows, total) = listing.search_positions(&request).unwrap();
    let page = listing.render_search_page(&request, rows, total).unwrap();
    page.item_ids().into_iter().flatten().collect()
}

fn next_up(listing: &StoredListing) -> Vec<String> {
    let mut request = request("SortBy=SortName&Limit=9");
    request.is_home = true;
    request.selection = Some(crate::Selection::NextUp {
        series: None,
        cutoff: None,
        resumable: true,
    });
    found_by(listing, request)
}

#[test]
fn shows_are_ordered_by_their_last_played_episode() {
    let store = Arc::new(ItemStore::default());
    let shows = ["a", "b", "c", "d"];
    let items = shows.into_iter().flat_map(|show| {
        let episode = |number: u8| {
            json!({"Id": format!("{show}{number}"), "Type": "Episode", "Name": "Part",
                "SeriesId": show, "ParentIndexNumber": 1, "IndexNumber": number})
        };
        let show = json!({"Id": show, "Type": "Series", "Name": show});
        [show, episode(1), episode(2)]
    });
    let library = listing_of(&store, "", items);
    let played = [("b1", 2), ("b2", 5), ("c1", 7), ("a1", 1), ("d1", 9)];
    // Somebody only opened the episode of the last show.
    let viewer = viewer(&library, &played, &["d1"]);
    let sort = "IncludeItemTypes=Series&SortBy=SeriesDatePlayed,SortName";
    let last_first = format!("{sort}&SortOrder=Descending");
    assert_eq!(found(&viewer, &last_first), ["c", "b", "a", "d"]);
    assert_eq!(found(&viewer, sort), ["d", "a", "b", "c"]);

    // A list of shows alone cannot tell.
    let show = json!({"Id": "a", "Type": "Series", "Name": "a"});
    let shows = listing_of(&store, "&IncludeItemTypes=Series", [show]);
    let request = request(sort);
    assert!(!request.accepts(&shows.index().unwrap(), &request.keys));
}

#[test]
fn viewers_share_the_items_but_not_what_they_played() {
    let store = Arc::new(ItemStore::default());
    let library = library(&store);
    let records = store.stats();
    let first = viewer(&library, &[("e1", 1), ("m1", 3), ("m2", 2)], &["m2"]);
    let second = viewer(&library, &[("e1", 1), ("e2", 4)], &[]);
    let third = viewer(&library, &[], &["m1"]);
    assert_eq!(store.stats(), records);

    let played = "SortBy=SortName&IsPlayed=true";
    assert_eq!(found(&first, played), ["m1", "e1"]);
    assert_eq!(found(&second, played), ["e1", "e2"]);
    assert!(found(&third, played).is_empty());

    let resume = "Filters=IsResumable&SortBy=DatePlayed&SortOrder=Descending";
    assert_eq!(found(&first, resume), ["m2"]);
    assert!(found(&second, resume).is_empty());
    assert_eq!(found(&third, resume), ["m1"]);

    assert_eq!(next_up(&first), ["e2"]);
    assert_eq!(next_up(&second), ["e3"]);
    assert!(next_up(&third).is_empty());
    // An episode that was skipped does not come back.
    assert_eq!(next_up(&viewer(&library, &[("e2", 1)], &[])), ["e3"]);

    // Pages hold the viewer's own state.
    for (listing, expected) in [
        (&library, [0; 6]),
        (&first, [1, 1, 1, 0, 0, 0]),
        (&second, [0, 0, 1, 1, 0, 0]),
    ] {
        let page = listing.page(all())["Items"].take();
        let counts = page.as_array().unwrap().iter();
        let counts: Vec<_> = counts
            .map(|item| item["UserData"]["PlayCount"].clone())
            .collect();
        assert_eq!(counts, expected);
    }
}

#[test]
fn an_order_is_shared_unless_it_depends_on_the_viewer() {
    let library = library(&Arc::new(ItemStore::default()));
    let first = viewer(&library, &[("e1", 1), ("m1", 3)], &[]);
    let second = viewer(&library, &[("e2", 2), ("e3", 9), ("e1", 1)], &[]);
    for _ in 0..2 {
        let recent = "SortBy=DatePlayed,Name&SortOrder=Descending&Limit=2";
        assert_eq!(found(&first, recent), ["m1", "e1"]);
        assert_eq!(found(&second, recent), ["e3", "e2"]);
        let by_name = "SortBy=Name&SortOrder=Descending&Limit=2";
        assert_eq!(found(&first, by_name), ["show", "e3"]);
        assert_eq!(found(&second, by_name), ["show", "e3"]);
    }
}

#[test]
fn collected_items_keep_what_the_viewer_did_apart() {
    let store = Arc::new(ItemStore::default());
    let request = request("SortBy=SortName");
    let item = |id: &str, played: bool| -> MediaItem {
        let data = json!({"Played": played, "Key": id, "PlayCount": u8::from(played),
            "IsFavorite": false, "PlaybackPositionTicks": 0});
        let item = json!({"Id": id, "Type": "Movie", "Name": id, "UserData": data});
        serde_json::from_value(item).unwrap()
    };
    let collect = |items: [(&str, bool); 3]| {
        let mut list = ItemList::new(store.clone());
        let mut keys = Vec::new();
        for (position, (id, played)) in items.into_iter().enumerate() {
            let mut item = item(id, played);
            keys.push((position, request.scope.sort.indexed_key(&item, None)));
            let data = item.user_data.as_mut().and_then(UserData::take_personal);
            assert_eq!(data.is_some(), played);
            list.push(item, data).unwrap();
        }
        let total = request.scope.sort.arrange(&mut keys, None, all());
        let scope = Some(request.scope.clone());
        list.finish(keys, total, ResponseShape::Counted, scope)
    };
    let first = collect([("c", true), ("a", false), ("b", false)]);
    let records = store.stats().records;
    let second = collect([("a", true), ("b", true), ("c", false)]);
    assert_eq!(store.stats().records, records);

    let played = "SortBy=SortName&IsPlayed=true";
    assert_eq!(found(&first, played), ["c"]);
    assert_eq!(found(&second, played), ["a", "b"]);
    assert_eq!(found(&first, "SortBy=SortName&IsPlayed=false"), ["a", "b"]);
    let page = second.page(all());
    let expected = [("a", true), ("b", true), ("c", false)];
    for (row, (id, played)) in expected.into_iter().enumerate() {
        assert_eq!(
            page["Items"][row],
            serde_json::to_value(item(id, played)).unwrap()
        );
    }
}

#[test]
fn shared_rows_are_charged_once_and_go_with_their_last_listing() {
    let store = Arc::new(ItemStore::default());
    let cached = || store.stats().cached_bytes;
    let library = library(&store);
    let first = viewer(&library, &[("e1", 1)], &[]);
    let second = viewer(&library, &[("e1", 1), ("m1", 2)], &[]);
    drop(library);
    assert_eq!(cached(), 0);
    first.mark_cached();
    let one = cached();
    assert!(one > first.own_bytes());
    assert!(first.standalone_bytes() >= one);
    second.mark_cached();
    assert_eq!(cached(), one);
    first.unmark_cached();
    assert_eq!(cached(), one);
    drop(first);
    assert_eq!(
        found(&second, "SortBy=SortName&IsPlayed=true"),
        ["m1", "e1"]
    );
    second.unmark_cached();
    assert_eq!(cached(), 0);
    second.mark_cached();
    drop(second);
    assert_eq!(store.stats(), StoreStats::default());
}

#[test]
fn listings_built_and_dropped_at_the_same_time_leave_nothing_behind() {
    let store = Arc::new(ItemStore::default());
    std::thread::scope(|scope| {
        for movie in ["m1", "m2"].repeat(4) {
            let store = &store;
            scope.spawn(move || {
                for day in 1..28 {
                    let listing = viewer(&library(store), &[("e1", day), (movie, day)], &[]);
                    listing.mark_cached();
                    let played = found(&listing, "SortBy=SortName&IsPlayed=true");
                    assert_eq!(played, [movie, "e1"]);
                }
            });
        }
    });
    assert_eq!(store.stats(), StoreStats::default());
}
