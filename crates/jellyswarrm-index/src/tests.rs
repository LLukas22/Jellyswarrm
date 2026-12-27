use std::{collections::BTreeSet, sync::Arc};

use jellyswarrm_catalog::{ItemStore, Pagination};
use jellyswarrm_media::{ItemId, MediaItem, PersonalData, UserData};
use serde_json::{json, Value};

use crate::{
    access::{Settings, User, View},
    BackendIds, Batch, Copies, Counts, LibraryCopy, Missing, PreparedPage, Question, RowMap,
    WatchedItems,
};

fn settings(policy: Value) -> Settings {
    let user: User = serde_json::from_value(json!({"Id": "user", "Policy": policy})).unwrap();
    user.settings().unwrap().1
}

fn view() -> View {
    let settings = settings(json!({}));
    let folders = json!([{"Id": "films", "Type": "CollectionFolder"}]);
    let libraries = settings
        .access
        .libraries(serde_json::from_value(folders).unwrap());
    libraries.for_account("viewer", settings).unwrap()
}

fn question(parent: Option<&str>) -> Arc<Question> {
    let url = "https://server/Items?Recursive=true".parse().unwrap();
    Arc::new(Question::parse(&url, parent).unwrap())
}

#[test]
fn shared_access_keeps_private_sources_separate_and_rejects_unknown_permissions() {
    let allowed = settings(json!({}));
    let restricted = settings(json!({"FutureRestriction": true}));
    let folders = json!([{"Id": "films", "Type": "CollectionFolder"}]);
    let libraries = allowed
        .access
        .libraries(serde_json::from_value(folders).unwrap());
    let first = libraries.for_account("first", allowed).unwrap();
    let second = libraries.for_account("second", allowed).unwrap();
    assert!(first.has_same_access(&second));
    assert!(!first.uses(second.own()));
    assert!(libraries.for_account("third", restricted).is_none());
}

#[test]
fn a_view_extends_another_only_with_the_same_access() {
    let view = |policy: Value, ids: &[&str]| {
        let settings = settings(policy);
        let folders = ids.iter();
        let folders = folders.map(|id| json!({"Id": id, "Type": "CollectionFolder"}));
        let folders = serde_json::from_value(folders.collect()).unwrap();
        let libraries = settings.access.libraries(folders);
        libraries.for_account("viewer", settings).unwrap()
    };
    let films = view(json!({}), &["films"]);
    let both = view(json!({}), &["films", "shows"]);
    assert!(both.extends(&films));
    assert!(!films.extends(&both));
    let restricted = view(json!({"FutureRestriction": true}), &["films", "shows"]);
    assert!(!restricted.extends(&films));
}

#[test]
fn resolution_requires_every_authorized_copy() {
    let view = view();
    let denied = question(Some("hidden")).resolve(&view, |_| panic!("unauthorized lookup"));
    assert!(matches!(denied, Err(Missing::Unavailable)));
    let library = Arc::new(LibraryCopy::new(Batch::new(Arc::default()), None));
    let pending = question(None).resolve(&view, |key| {
        if key == view.own() {
            Err(Missing::Reading)
        } else {
            Ok(Arc::clone(&library))
        }
    });
    assert!(matches!(pending, Err(Missing::Reading)));
}

#[test]
fn progress_uses_backend_ids_and_resumes_on_the_translated_copy_only_for_its_viewer() {
    let store = Arc::<ItemStore>::default();
    let mut movie: MediaItem =
        serde_json::from_value(json!({"Id": "original", "Type": "Movie"})).unwrap();
    let ids = BackendIds::of(&movie);
    movie.id = "translated".into();
    movie.user_data = Some(UserData {
        played: true,
        is_favorite: true,
        ..UserData::default()
    });
    let mut batch = Batch::new(Arc::clone(&store));
    batch.append(vec![ids], PreparedPage::new(&store, vec![movie]).unwrap());
    let library = Arc::new(LibraryCopy::new(batch, None));
    let resolved = question(Some("films"))
        .resolve(&view(), |_| Ok(Arc::clone(&library)))
        .unwrap();
    let answer = resolved.select();
    let page = answer.items(&answer.pages(1)[0]).unwrap();
    assert_eq!(page[0].user_data, Some(UserData::default()));

    let listing = store.store_json(json!(page)).unwrap();
    let rows = RowMap::new(1, vec![0], Default::default());
    let progress = Arc::new(PersonalData {
        playback_position_ticks: 123,
        ..PersonalData::default()
    });
    let watched = WatchedItems::from([(ItemId::new("original"), progress)]);
    let personal = rows
        .for_viewer(&listing, [(&answer, &watched, true)].into_iter())
        .unwrap();
    assert_eq!(personal.started[0].1.as_str(), "translated");
    let ticks = |listing: &jellyswarrm_catalog::StoredListing| {
        listing.page(Pagination::unbounded())[0]["UserData"]["PlaybackPositionTicks"].clone()
    };
    assert_eq!(ticks(&personal.listing), 123);
    assert_eq!(ticks(&listing), 0);
}

#[test]
fn private_items_make_a_copy_unsafe_to_share_even_after_restart() {
    let store = Arc::<ItemStore>::default();
    for kind in ["Playlist", "TvChannel"] {
        let item = serde_json::from_value(json!({"Id": "private", "Type": kind})).unwrap();
        let mut batch = Batch::new(Arc::clone(&store));
        let ids = BackendIds::of(&item);
        batch.append(vec![ids], PreparedPage::new(&store, vec![item]).unwrap());
        let copy = LibraryCopy::new(batch, None);
        assert!(!copy.is_shareable());

        // Simulate a copy written by a version that included private items.
        let now = chrono::Utc::now();
        let reach = crate::Reach {
            read: now,
            until: now,
        };
        let bytes = copy.save(reach, Vec::new()).unwrap();
        let (_, restored) = LibraryCopy::load(bytes.as_slice(), &store).unwrap();
        assert!(!restored.is_shareable());
    }
}

fn append(batch: &mut Batch, store: &ItemStore, page: Value) {
    let items: Vec<MediaItem> = serde_json::from_value(page).unwrap();
    let ids = items.iter().map(BackendIds::of).collect();
    batch.append(ids, PreparedPage::new(store, items).unwrap());
}

#[test]
fn progress_counts_playable_episodes_across_pages_and_after_changes() {
    let store = Arc::<ItemStore>::default();
    let mut batch = Batch::new(Arc::clone(&store));
    let state = |count| UserData {
        unplayed_item_count: Some(count),
        ..UserData::default()
    };
    let shows = json!([
        {"Id":"show","Type":"Series","UserData":state(1)},
        {"Id":"season","Type":"Season","SeriesId":"show","UserData":state(1)},
        {"Id":"other","Type":"Series","UserData":state(7)},
        {"Id":"empty","Type":"Season","SeriesId":"show","UserData":state(0)}
    ]);
    append(&mut batch, &store, shows.clone());
    append(
        &mut batch,
        &store,
        json!([
            {"Id":"one","Type":"Episode","SeriesId":"show","SeasonId":"season","UserData":(UserData { played:true, ..UserData::default() })},
            {"Id":"two","Type":"Episode","SeriesId":"show","SeasonId":"season","UserData":UserData::default()},
            {"Id":"missing","Type":"Episode","SeriesId":"show","SeasonId":"season","LocationType":"Virtual"}
        ]),
    );
    let copy = LibraryCopy::new(batch, None);
    let initial = copy.read(&[0, 1, 2, 3]).unwrap();
    for item in &initial[..2] {
        assert_eq!(
            item.user_data.as_ref().unwrap().unplayed_item_count,
            Some(2)
        );
    }
    assert!(initial[2].user_data.is_none());
    assert!(!initial[3].user_data.as_ref().unwrap().played);

    let played = Arc::new(PersonalData {
        played: true,
        ..PersonalData::default()
    });
    let watched = ["one", "missing"]
        .map(|id| (ItemId::new(id), Arc::clone(&played)))
        .into();
    let touched = copy.touched(&watched, true);
    for row in [0, 1] {
        assert_eq!(touched[&row].played_percentage, Some(50.0));
        assert_eq!(touched[&row].unplayed_item_count, Some(1));
    }

    // The delta has no episodes and a different order of item kinds.
    let mut change = Batch::new(Arc::clone(&store));
    append(&mut change, &store, json!([shows[1], shows[0]]));
    assert!(copy.updated(&Default::default(), change).is_none());
    let remaining = copy
        .updated(&[ItemId::new("two")].into(), Batch::new(Arc::clone(&store)))
        .unwrap();
    let touched = remaining.touched(&watched, true);
    assert!(touched[&0].played && touched[&1].played);
    assert_eq!(touched[&0].unplayed_item_count, Some(0));
    let remaining = remaining
        .updated(&[ItemId::new("show")].into(), Batch::new(store))
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining.id(0), ItemId::new("other"));
}

#[test]
fn a_merged_show_counts_each_episode_once_whichever_server_it_was_watched_on() {
    let store = Arc::<ItemStore>::default();
    let source = |prefix: &str, episodes: &[(i64, i64)]| {
        let id = |name: String| format!("{prefix}-{name}");
        let state = |unplayed: usize| UserData {
            unplayed_item_count: unplayed.try_into().ok(),
            ..UserData::default()
        };
        let mut items = vec![json!({
            "Id": id("show".into()), "Type": "Series", "UserData": state(episodes.len())
        })];
        for season in episodes
            .iter()
            .map(|(season, _)| season)
            .collect::<BTreeSet<_>>()
        {
            let in_season = episodes.iter().filter(|(other, _)| other == season).count();
            items.push(json!({
                "Id": id(format!("season{season}")), "Type": "Season", "IndexNumber": season,
                "SeriesId": id("show".into()), "UserData": state(in_season)
            }));
        }
        for (season, number) in episodes {
            items.push(json!({
                "Id": id(format!("{season}x{number}")), "Type": "Episode",
                "ParentIndexNumber": season, "IndexNumber": number,
                "SeriesId": id("show".into()), "SeasonId": id(format!("season{season}")),
                "UserData": UserData::default()
            }));
        }
        let mut batch = Batch::new(Arc::clone(&store));
        append(&mut batch, &store, json!(items));
        let library = Arc::new(LibraryCopy::new(batch, None));
        let url = "https://server/Items?Recursive=true&IncludeItemTypes=Series\
            &Fields=ChildCount,RecursiveItemCount";
        let question = Question::parse(&url.parse().unwrap(), Some("films")).unwrap();
        Arc::new(question)
            .resolve(&view(), |_| Ok(Arc::clone(&library)))
            .unwrap()
            .select()
    };
    // Together they have five episodes of three seasons.
    let a = source("a", &[(1, 1), (1, 2), (2, 1)]);
    let b = source("b", &[(1, 2), (1, 3), (3, 1)]);
    let contents = [a.contents(), b.contents()];
    let counts = Counts::of(&contents.each_ref().map(|contents| &contents[&0]));
    assert_eq!((counts.seasons, counts.episodes, counts.played), (3, 5, 0));
    let mut show = a.items(&a.pages(1)[0]).unwrap().remove(0);
    assert_eq!(show.child_count, Some(2));
    counts.apply(&mut show);
    assert_eq!(show.child_count, Some(3));
    assert_eq!(show.number("RecursiveItemCount"), Some(5));
    assert_eq!(
        show.user_data.as_ref().unwrap().unplayed_item_count,
        Some(5)
    );

    let listing = store.store_json(json!([show])).unwrap();
    let copies = Copies {
        items: vec![0, 1],
        counts: Some(Box::new(counts)),
    };
    let rows = RowMap::new(3, [2], vec![copies]);
    let unplayed = |on_a: &WatchedItems, on_b: &WatchedItems, complete| {
        let sources = [(&a, on_a, complete), (&b, on_b, complete)].into_iter();
        let viewer = rows.for_viewer(&listing, sources).unwrap();
        let page = viewer.listing.page(Pagination::unbounded());
        page[0]["UserData"]["UnplayedItemCount"].clone()
    };
    let watched = |ids: &[&str]| -> WatchedItems {
        let played = Arc::new(PersonalData {
            played: true,
            ..PersonalData::default()
        });
        let ids = ids.iter();
        ids.map(|id| (ItemId::new(id), Arc::clone(&played)))
            .collect()
    };
    let nothing = WatchedItems::new();
    assert_eq!(unplayed(&nothing, &nothing, true), 5);
    // All that one server has is not all there is.
    let all_of_a = watched(&["a-1x1", "a-1x2", "a-2x1"]);
    assert_eq!(unplayed(&all_of_a, &nothing, true), 2);
    assert_eq!(unplayed(&all_of_a, &watched(&["b-1x2", "b-3x1"]), true), 1);
    // Before the history is known, a server only tells how many are left.
    let left = |id: &str, count| -> WatchedItems {
        let data = PersonalData {
            unplayed_item_count: Some(count),
            ..PersonalData::default()
        };
        [(ItemId::new(id), Arc::new(data))].into()
    };
    assert_eq!(unplayed(&left("a-show", 0), &left("b-show", 3), false), 2);
}

#[test]
fn an_episode_without_a_number_counts_once_if_any_provider_id_is_shared() {
    let store = Arc::<ItemStore>::default();
    let source = |ids: &[Value]| {
        let episodes = ids.iter().enumerate().map(|(n, ids)| {
            json!({"Id": format!("{n}"), "Type": "Episode", "SeriesId": "show",
                "ProviderIds": ids, "UserData": UserData::default()})
        });
        let unplayed = i32::try_from(ids.len()).unwrap();
        let show = json!({"Id": "show", "Type": "Series",
            "UserData": UserData {unplayed_item_count: Some(unplayed), ..UserData::default()}});
        let items: Vec<_> = std::iter::once(show).chain(episodes).collect();
        let mut batch = Batch::new(Arc::clone(&store));
        append(&mut batch, &store, json!(items));
        // The IDs have to survive a change and a restart as well.
        let mut other = Batch::new(Arc::clone(&store));
        append(&mut other, &store, json!([{"Id": "film", "Type": "Movie"}]));
        let copy = LibraryCopy::new(batch, None)
            .updated(&Default::default(), other)
            .unwrap();
        let now = chrono::Utc::now();
        let reach = crate::Reach {
            read: now,
            until: now,
        };
        let bytes = copy.save(reach, Vec::new()).unwrap();
        LibraryCopy::load(bytes.as_slice(), &store).unwrap().1
    };
    let copies = [
        source(&[json!({"Imdb": "tt1", "Tvdb": "1"}), json!({"Imdb": "tt2"})]),
        source(&[json!({"Tvdb": "1"}), json!({"Imdb": "tt3", "Tvdb": "3"})]),
        source(&[json!({"Tmdb": "1", "Tvdb": "1"}), json!({"Tmdb": "2"})]),
    ];
    let played = Arc::new(PersonalData {
        played: true,
        ..PersonalData::default()
    });
    let contents = copies.map(|copy| {
        let state = |_, id| (id == ItemId::new("0")).then(|| Arc::clone(&played));
        copy.contents([(ItemId::new("show"), 0)], state)
    });
    let counts = Counts::of(&contents.each_ref().map(|contents| &contents[&0]));
    assert_eq!((counts.episodes, counts.played), (4, 1));
}

#[test]
fn a_corrected_provider_id_no_longer_joins_an_episode_without_a_number() {
    let store = Arc::<ItemStore>::default();
    let batch = |ids: &Value| {
        let mut batch = Batch::new(Arc::clone(&store));
        let show = json!({"Id": "show", "Type": "Series",
            "UserData": UserData {unplayed_item_count: Some(1), ..UserData::default()}});
        let episode = json!({"Id": "0", "Type": "Episode", "SeriesId": "show",
            "ProviderIds": ids, "UserData": UserData::default()});
        append(&mut batch, &store, json!([show, episode]));
        batch
    };
    let old = json!({"Imdb": "tt1", "Tvdb": "1"});
    for (wrong, corrected) in [
        (json!({"Tvdb": "1"}), json!({"Imdb": "tt1", "Tvdb": "2"})),
        (json!({"Imdb": "tt1"}), json!({"Imdb": "tt2", "Tvdb": "1"})),
    ] {
        let before = LibraryCopy::new(batch(&old), None);
        let after = before.updated(&Default::default(), batch(&corrected));
        let other = LibraryCopy::new(batch(&wrong), None);
        let episodes = |copy: &LibraryCopy| {
            let contents =
                [copy, &other].map(|copy| copy.contents([(ItemId::new("show"), 0)], |_, _| None));
            Counts::of(&contents.each_ref().map(|contents| &contents[&0])).episodes
        };
        assert_eq!((episodes(&before), episodes(&after.unwrap())), (1, 2));
    }
}

#[test]
fn a_changed_backend_parent_matters_even_if_the_public_link_is_unchanged() {
    let store = Arc::<ItemStore>::default();
    let batch = |series| {
        let mut batch = Batch::new(Arc::clone(&store));
        let mut episode: MediaItem = serde_json::from_value(json!({
            "Id":"episode","Type":"Episode","SeriesId":series
        }))
        .unwrap();
        let ids = BackendIds::of(&episode);
        episode.series_id = Some("public".into());
        batch.append(vec![ids], PreparedPage::new(&store, vec![episode]).unwrap());
        batch
    };
    let before = LibraryCopy::new(batch("old"), None);
    let after = before.updated(&Default::default(), batch("new")).unwrap();
    assert!(!after.knows(ItemId::new("old")));
    assert!(after.knows(ItemId::new("new")));
    assert!(before.knows(ItemId::new("old")));
}

#[test]
fn invalid_saved_kind_is_rejected_before_selecting_rows() {
    let store = Arc::<ItemStore>::default();
    let now = chrono::Utc::now();
    let reach = crate::Reach {
        read: now,
        until: now,
    };
    let mut batch = Batch::new(Arc::clone(&store));
    append(&mut batch, &store, json!([{"Id":"a","Type":"Movie"}]));
    let copy = LibraryCopy::new(batch, None);
    let rows = json!([{"id":1,"series":0,"season":0,"parent":0,"kind":0,"place":0,"playable_episode":false,"state":"Item"}]);
    let bytes = copy
        .items()
        .save(
            &(reach, false, (Vec::<String>::new(), json!({})), rows),
            Vec::new(),
        )
        .unwrap();
    let error = LibraryCopy::load(bytes.as_slice(), &store).err().unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn reordered_rows_use_only_the_progress_of_their_contributing_copies() {
    let store = Arc::<ItemStore>::default();
    let movie = |id: &str| json!({"Id":id, "Type":"Movie", "UserData":UserData::default()});
    let source = |ids: &[&str]| {
        let mut batch = Batch::new(Arc::clone(&store));
        append(
            &mut batch,
            &store,
            Value::Array(ids.iter().map(|id| movie(id)).collect()),
        );
        let library = Arc::new(LibraryCopy::new(batch, None));
        question(Some("films"))
            .resolve(&view(), |_| Ok(Arc::clone(&library)))
            .unwrap()
            .select()
    };
    let a = source(&["left", "hidden", "original"]);
    let b = source(&["right", "renamed"]);
    let listing = store
        .store_json(json!([
            movie("renamed"),
            movie("original"),
            movie("merged")
        ]))
        .unwrap();
    // Five source positions, followed by two rewrites. The second server is preferred.
    let copies = [vec![3, 0], vec![4]].map(|items| Copies {
        items,
        counts: None,
    });
    let rows = RowMap::new(7, [6, 2, 5], copies.into());
    assert!(rows.page_ids(&[2], [&a, &b].into_iter()).is_none());
    let ids: Vec<_> = (1..=5).map(|id| format!("{id:032x}")).collect();
    let left = source(&[&ids[0], &ids[1], &ids[2]]);
    let right = source(&[&ids[3], &ids[4]]);
    let selected = rows.page_ids(&[2, 0], [&left, &right].into_iter()).unwrap();
    assert_eq!(
        selected,
        [
            vec![ItemId::from(1)],
            vec![ItemId::from(4), ItemId::from(5)]
        ]
    );
    let state = |id: &str, ticks, favorite| {
        (
            ItemId::new(id),
            Arc::new(PersonalData {
                playback_position_ticks: ticks,
                is_favorite: favorite,
                ..PersonalData::default()
            }),
        )
    };
    let first = WatchedItems::from([
        state("left", 91, false),
        state("hidden", 0, true),
        state("original", 12, false),
    ]);
    let second = WatchedItems::from([state("right", 0, true), state("renamed", 30, false)]);
    let personal = rows
        .for_viewer(
            &listing,
            [(&a, &first, true), (&b, &second, true)].into_iter(),
        )
        .unwrap();
    let page = personal.listing.page(Pagination::unbounded());
    for (row, ticks) in [30, 12, 91].into_iter().enumerate() {
        assert_eq!(page[row]["UserData"]["PlaybackPositionTicks"], ticks);
        assert_eq!(page[row]["UserData"]["IsFavorite"], row == 2);
    }
    assert!(personal
        .started
        .iter()
        .any(|(account, id, _)| *account == 1 && id.as_str() == "renamed"));
}
