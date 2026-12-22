use super::*;
use crate::CatalogItem;
use crate::{
    item_store::{StoreStats, TRAINING_RECORDS},
    CatalogQuery, ItemPresentation,
};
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
    // The second viewer's "a" differs only in UserData: an overlay.
    let other_viewer = store
        .store_json(json!({
            "Items": [episode("a", true), episode("b", false), 5],
            "TotalRecordCount": 3,
            "StartIndex": 0,
            "AFirst": 1,
            "Zed": [2],
        }))
        .unwrap();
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
    assert_eq!(other_viewer.page(all())["Items"][0], episode("a", true));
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
    let reversed = store
        .store_json(json!([episode("b", false), episode("a", false)]))
        .unwrap();
    assert_eq!(store.stats(), after_one);
    assert_eq!(reversed.new_record_bytes(), 0);
    // Another viewer watched "a": only that UserData record is new.
    let other_viewer = store
        .store_json(json!([episode("a", true), episode("b", false)]))
        .unwrap();
    assert_eq!(store.stats().records, after_one.records + 1);
    assert_eq!(
        other_viewer.page(all()),
        json!([episode("a", true), episode("b", false)])
    );
    drop(by_name);
    drop(reversed);
    // The unwatched UserData of "a" had no other owner and is gone.
    assert_eq!(store.stats().records, after_one.records);
    assert_eq!(
        other_viewer.page(all()),
        json!([episode("a", true), episode("b", false)])
    );
    drop(other_viewer);
    assert_eq!(store.stats(), StoreStats::default());
}

#[test]
fn a_listing_with_changed_rows_shares_the_others() {
    let store = Arc::new(ItemStore::default());
    let old = store
        .store_json(json!([
            episode("a", false),
            episode("b", false),
            episode("c", false)
        ]))
        .unwrap();
    let changed = store
        .store_json(json!([
            episode("c", false),
            episode("b", true),
            episode("d", false)
        ]))
        .unwrap();
    assert!(old.same_row(2, &changed, 0));
    assert!(!old.same_row(1, &changed, 1));

    let mut new = old.retained(|row| row == 0);
    new.append(changed);
    assert_eq!(new.referenced_bytes, {
        let copy = store.store_json(new.page(all())).unwrap();
        copy.referenced_bytes
    });
    let joint = StoredListing::joint_bytes(&[&old, &new]);
    let own = old.own_bytes() + new.own_bytes();
    assert_eq!(joint, own + store.stats().bytes);
    drop(old);
    assert_ids(new.raw_page(all()), &["a", "c", "b", "d"]);
    drop(new);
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
        let mut listing = StoredListing::new(store.clone());
        listing
            .extend_values(items.iter().map(serde_json::to_value))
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
            listing.envelope().is_some(),
            shape == ResponseShape::Counted
        );
        let index = listing.index();
        assert_eq!(index.is_some(), search);
        if let Some(index) = index {
            assert_eq!(index.position("merged-away"), None);
            let ids = ["c", "a"].map(String::from);
            assert_ids(listing.by_ids(&ids).unwrap(), &["c", "a"]);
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
    let mut listing = StoredListing::new(store);
    let mut keys = Vec::new();
    for (position, row) in rows.into_iter().enumerate() {
        keys.push((position, sort.indexed_key(&row, row.merged_names())));
        listing
            .extend_values(std::iter::once(serde_json::to_value(row.present())))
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
    assert_ids(listing.by_ids(&["a".into()]).unwrap(), &["a"]);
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
fn overlays_replace_item_fields_when_written() {
    let merged = |item: Value, overlay: Value| {
        let mut out = Vec::new();
        write_merged(
            &mut out,
            &serde_json::to_vec(&item).unwrap(),
            &serde_json::to_vec(&overlay).unwrap(),
        )
        .unwrap();
        serde_json::from_slice::<Value>(&out).unwrap()
    };
    let item = json!({
        "Id": "a", "Name": "Show, \"quoted\" }", "Nested": {"Name": [1, {"x": "]"}]},
        "Path": "C:\\", "SeriesName": "Show"
    });
    let overlay = json!({"Name": "Show [A]", "SeriesName": "Show [A]",
                         "UserData": {"Played": true}});
    let mut expected = item.clone();
    expected
        .as_object_mut()
        .unwrap()
        .extend(overlay.as_object().unwrap().clone());
    assert_eq!(merged(item, overlay), expected);
    assert_eq!(merged(json!({}), json!({"A": 1})), json!({"A": 1}));
    assert_eq!(merged(json!({"A": 1}), json!({})), json!({"A": 1}));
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
    let response = json!((0..TRAINING_RECORDS).map(item).collect::<Vec<_>>());
    let listing = store.store_json(response.clone()).unwrap();
    assert!(store.dictionary().is_some());
    // Items after training are compressed, and everything reads back as
    // stored, also in the form written to disk.
    let records = store.read();
    let last = listing.entries.last().unwrap();
    assert!(matches!(records.get(last.item), Encoded::Packed(_)));
    drop(records);
    assert_eq!(listing.page(all()), response);
    let mut written = Vec::new();
    listing.write_items(&mut written).unwrap();
    let written: Value = serde_json::from_slice(&written).unwrap();
    assert_eq!(written, response);
    // The same items again are the same records.
    let before = store.stats();
    let again = store.store_json(response).unwrap();
    assert_eq!(again.new_record_bytes(), 0);
    assert_eq!(store.stats().records, before.records);
    // Far smaller than the JSON text.
    let text = serde_json::to_vec(&item(TRAINING_RECORDS - 1))
        .unwrap()
        .len();
    let records = store.read();
    let last = records.get(listing.entries.last().unwrap().item).len();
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
