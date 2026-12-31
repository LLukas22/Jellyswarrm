//! HTTP regressions for virtual-library grouping, discovery, access, and item details.
use super::*;

const LIBRARY: &str = "11111111111111111111111111111111";

async fn configured(f: &Fixture) -> String {
    healthy(f).await;
    let group = f
        .state
        .virtual_library_service
        .create_group("My Movies")
        .await
        .unwrap();
    for server in f.state.server_storage.list_servers().await.unwrap() {
        f.state
            .virtual_library_service
            .add_member(&group.virtual_id, server.id, LIBRARY, "Movies", "movies")
            .await
            .unwrap();
    }
    group.virtual_id
}

fn library(kind: &str) -> Value {
    json!({"Id": LIBRARY, "Type": "CollectionFolder", "CollectionType": kind, "Name": "Movies", "ChildCount": 2, "ImageTags": {"Primary": "art"}})
}

fn list(items: Vec<Value>) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({"TotalRecordCount": items.len(), "StartIndex": 0, "Items": items}))
}

fn unplayed(key: &str) -> Value {
    json!({"PlaybackPositionTicks":0,"PlayCount":0,"IsFavorite":false,"Played":false,"Key":key})
}

/// Honours `StartIndex` and `Limit` like Jellyfin, reporting `total` as given.
fn paged(items: Vec<Value>, total: usize) -> impl Fn(&wiremock::Request) -> ResponseTemplate {
    move |request: &wiremock::Request| {
        let param = |name: &str| {
            request
                .url
                .query_pairs()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .and_then(|(_, v)| v.parse::<usize>().ok())
        };
        let start = param("StartIndex").unwrap_or(0);
        let page = items
            .iter()
            .skip(start)
            .take(param("Limit").unwrap_or(usize::MAX))
            .cloned()
            .collect::<Vec<_>>();
        ResponseTemplate::new(200)
            .set_body_json(json!({"TotalRecordCount": total, "StartIndex": start, "Items": page}))
    }
}

#[tokio::test]
async fn configured_and_automatic_libraries_survive_batch_lookup() {
    for automatic in [false, true] {
        let f = Fixture::new().await;
        let configured_id = if automatic {
            f.state.config.write().await.merge_libraries = true;
            healthy(&f).await;
            None
        } else {
            Some(configured(&f).await)
        };
        for upstream in &f.upstreams {
            Mock::given(path("/UserViews"))
                .respond_with(list(vec![library("movies")]))
                .mount(upstream)
                .await;
            Mock::given(path("/Items"))
                .respond_with(list(vec![library("movies")]))
                .mount(upstream)
                .await;
            Mock::given(path(format!("/Items/{LIBRARY}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(library("movies")))
                .mount(upstream)
                .await;
        }
        let root = catalog(&f, "/UserViews").await;
        let id = root["Items"][0]["Id"].as_str().unwrap();
        if let Some(configured_id) = configured_id {
            assert_eq!(id, configured_id);
        }
        assert_eq!(catalog(&f, &format!("/Items/{id}")).await["Id"], id);
        let batch = catalog(&f, &format!("/Items?Ids={id},{id}&Fields=ChildCount")).await;
        assert_eq!(batch["TotalRecordCount"], 1);
        for field in [
            "Id",
            "Name",
            "DisplayPreferencesId",
            "ChildCount",
            "PrimaryImageItemId",
            "PrimaryImageTag",
        ] {
            assert_eq!(
                batch["Items"][0][field], root["Items"][0][field],
                "{field}, automatic={automatic}"
            );
        }
        // The second viewer has no mapped servers; server authorization is
        // never inferred from another viewer's library inventory.
        let foreign = f
            .request(
                reqwest::Method::GET,
                &format!("/Items?Ids={id}"),
                &f.other,
                "tv",
            )
            .send()
            .await
            .unwrap();
        assert!(!foreign.status().is_success());
    }
}

#[tokio::test]
async fn home_first_keeps_hidden_assignments_and_allowed_libraries_for_editing() {
    use crate::libraries::service::{
        DiscoveredLibrary, VirtualLibraryAccessScope, VirtualLibraryResolution,
    };
    let f = Fixture::new().await;
    f.healthy().await;
    let servers = f.state.server_storage.list_servers().await.unwrap();
    let libraries = &f.state.virtual_library_service;
    let group = libraries.create_group("My Movies").await.unwrap();
    libraries
        .add_member(
            &group.virtual_id,
            servers[0].id,
            LIBRARY,
            "Movies",
            "movies",
        )
        .await
        .unwrap();
    let allowed = servers[1].id;
    libraries
        .track_discovered_libraries(&[DiscoveredLibrary {
            server_id: allowed,
            original_library_id: LIBRARY.into(),
            name: "Movies".into(),
            collection_type: "movies".into(),
        }])
        .await
        .unwrap();
    let limits = [(allowed, Some([LIBRARY.to_owned()].into()))].into();
    libraries
        .set_library_limits(&f.user.id, &limits)
        .await
        .unwrap();
    for upstream in &f.upstreams {
        Mock::given(path("/UserViews"))
            .and(wiremock::matchers::query_param("IncludeHidden", "true"))
            .respond_with(list(vec![library("movies")]))
            .mount(upstream)
            .await;
        Mock::given(path("/UserViews"))
            .respond_with(list(vec![]))
            .with_priority(10)
            .mount(upstream)
            .await;
    }
    assert_eq!(catalog(&f, "/UserViews").await["TotalRecordCount"], 0);
    let scope = VirtualLibraryAccessScope::new(&f.user.id, servers.iter().map(|s| s.id));
    let assigned = libraries
        .resolve(&group.virtual_id, Some(&scope))
        .await
        .unwrap();
    let editor = catalog(&f, "/UserViews?IncludeHidden=true").await;
    assert_eq!(editor["TotalRecordCount"], 2, "{editor}");
    assert!(matches!(assigned, VirtualLibraryResolution::Resolved(g) if g.members.len() == 1));
}

#[tokio::test]
async fn configured_detail_uses_visible_member_and_falls_back_before_discovery() {
    for (discover_first, status) in [
        (true, 404),
        (false, 404),
        (false, 403),
        (false, 401),
        (false, 503),
    ] {
        let f = Fixture::new().await;
        let id = configured(&f).await;
        for (index, upstream) in f.upstreams.iter().enumerate() {
            Mock::given(path("/UserViews"))
                .respond_with(list(if index == 0 {
                    vec![]
                } else {
                    vec![library("movies")]
                }))
                .mount(upstream)
                .await;
            Mock::given(path(format!("/Items/{LIBRARY}")))
                .respond_with(if index == 0 {
                    ResponseTemplate::new(status)
                } else {
                    ResponseTemplate::new(200).set_body_json(library("movies"))
                })
                .mount(upstream)
                .await;
            Mock::given(path("/Items")).respond_with(if index == 0 { ResponseTemplate::new(404) } else { list(vec![json!({"Id":"22222222222222222222222222222222","Type":"Movie","Name":"Visible"})]) }).mount(upstream).await;
        }
        if discover_first {
            assert_eq!(catalog(&f, "/UserViews").await["Items"][0]["Id"], id);
            assert_eq!(
                catalog(&f, &format!("/Items?ParentId={id}")).await["TotalRecordCount"],
                1
            );
        }
        let detail = catalog(&f, &format!("/Items/{id}")).await;
        assert_eq!(detail["Id"], id);
        assert_eq!(detail["Name"], "My Movies");
        let attempted = f.upstreams[0]
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path().starts_with("/Items"))
            .count();
        assert_eq!(attempted, usize::from(!discover_first));
    }
}

#[tokio::test]
async fn configured_members_of_different_types_present_one_mixed_library() {
    let mut untyped = library("movies");
    untyped.as_object_mut().unwrap().remove("CollectionType");
    for (first, shared) in [
        (library("movies"), Some("movies")),
        (library("tvshows"), None),
        (untyped, None),
    ] {
        let f = Fixture::new().await;
        let id = configured(&f).await;
        for (index, (upstream, folder)) in f
            .upstreams
            .iter()
            .zip([first, library("movies")])
            .enumerate()
        {
            Mock::given(path("/UserViews"))
                .respond_with(list(vec![folder.clone()]))
                .mount(upstream)
                .await;
            Mock::given(path(format!("/Items/{LIBRARY}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(&folder))
                .mount(upstream)
                .await;
            Mock::given(path(format!("/Items/{:032x}/Ancestors", index + 2)))
                .respond_with(ResponseTemplate::new(200).set_body_json([&folder]))
                .mount(upstream)
                .await;
            Mock::given(path("/Items"))
                .and(wiremock::matchers::query_param("Ids", LIBRARY))
                .respond_with(list(vec![folder]))
                .mount(upstream)
                .await;
            Mock::given(path("/Items"))
                .respond_with(list(vec![json!({"Id":format!("{:032x}", index+2),"Type":"Movie","Name":format!("Content {index}")})]))
                .mount(upstream)
                .await;
        }
        let root = catalog(&f, "/UserViews").await;
        assert_eq!(root["Items"].as_array().unwrap().len(), 1);
        let detail = catalog(&f, &format!("/Items/{id}")).await;
        let batch = catalog(&f, &format!("/Items?Ids={id}")).await;
        for folder in [&root["Items"][0], &detail, &batch["Items"][0]] {
            assert_eq!(folder["Id"], id);
            assert_eq!(folder["CollectionType"].as_str(), shared);
        }
        let browse = catalog(&f, &format!("/Items?ParentId={id}&Recursive=true")).await;
        assert_eq!(browse["TotalRecordCount"], 2);
        let mut items = browse["Items"].as_array().unwrap().iter();
        let movie = items.find(|item| item["Name"] == "Content 0").unwrap();
        let movie = movie["Id"].as_str().unwrap();
        let ancestors = catalog(&f, &format!("/Items/{movie}/Ancestors")).await;
        for field in [
            "Id",
            "Name",
            "SortName",
            "DisplayPreferencesId",
            "CollectionType",
        ] {
            assert_eq!(ancestors[0].get(field), detail.get(field), "{field}");
        }
    }
}

#[tokio::test]
async fn server_deletion_resets_empty_group_type() {
    let f = Fixture::new().await;
    let group = f
        .state
        .virtual_library_service
        .create_group("Reusable")
        .await
        .unwrap();
    let servers = f.state.server_storage.list_servers().await.unwrap();
    f.state
        .virtual_library_service
        .add_member(
            &group.virtual_id,
            servers[0].id,
            LIBRARY,
            "Movies",
            "movies",
        )
        .await
        .unwrap();
    let before = f.state.virtual_library_service.index().await.unwrap();
    assert_eq!(
        before
            .assignment(servers[0].id, LIBRARY)
            .unwrap()
            .virtual_id,
        group.virtual_id
    );
    f.state
        .server_storage
        .delete_server(servers[0].id)
        .await
        .unwrap();
    assert!(f
        .state
        .virtual_library_service
        .index()
        .await
        .unwrap()
        .groups
        .iter()
        .find(|(g, _)| g.virtual_id == group.virtual_id)
        .unwrap()
        .1
        .is_empty());
    let index = f.state.virtual_library_service.index().await.unwrap();
    let emptied = index.group(&group.virtual_id).unwrap();
    assert!(emptied.collection_type.is_none());
    f.state
        .virtual_library_service
        .add_member(
            &group.virtual_id,
            servers[1].id,
            LIBRARY,
            "Shows",
            "tvshows",
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_viewer_refresh_preserves_members_and_recovery_updates_them() {
    let f = Fixture::new().await;
    let id = configured(&f).await;
    let fail = Arc::new(AtomicBool::new(false));
    let removed = Arc::new(AtomicBool::new(false));
    for (index, upstream) in f.upstreams.iter().enumerate() {
        let fail = fail.clone();
        let removed = removed.clone();
        Mock::given(path("/UserViews"))
            .respond_with(move |_: &wiremock::Request| {
                if index == 0 && fail.load(Ordering::SeqCst) {
                    ResponseTemplate::new(503)
                } else {
                    list(if index == 0 && removed.load(Ordering::SeqCst) {
                        vec![]
                    } else {
                        vec![library("movies")]
                    })
                }
            })
            .mount(upstream)
            .await;
    }
    let scope = crate::libraries::service::VirtualLibraryAccessScope::new(
        &f.user.id,
        f.state
            .server_storage
            .list_servers()
            .await
            .unwrap()
            .into_iter()
            .map(|server| server.id),
    );
    for (failing, missing, expected) in [
        (false, false, 2),
        (true, false, 2),
        (false, true, 1),
        (false, false, 2),
    ] {
        fail.store(failing, Ordering::SeqCst);
        removed.store(missing, Ordering::SeqCst);
        // The cached root is served while it refreshes, and the refresh
        // updates the members.
        f.state.catalog_snapshots.age();
        assert_eq!(catalog(&f, "/UserViews").await["Items"][0]["Id"], id);
        f.state.catalog_snapshots.settle().await;
        let crate::libraries::service::VirtualLibraryResolution::Resolved(library) = f
            .state
            .virtual_library_service
            .resolve(&id, Some(&scope))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(library.members.len(), expected);
    }
}

#[tokio::test]
async fn assigned_libraries_never_merge_automatically_after_a_type_change() {
    let f = Fixture::new().await;
    let configured_id = configured(&f).await;
    f.state.config.write().await.merge_libraries = true;
    let mut other = library("tvshows");
    other["Id"] = json!("33333333333333333333333333333333");
    for upstream in &f.upstreams {
        for route in ["/UserViews", "/Items"] {
            Mock::given(path(route))
                .respond_with(list(vec![library("tvshows"), other.clone()]))
                .mount(upstream)
                .await;
        }
    }
    let root = catalog(&f, "/UserViews").await;
    let ids: Vec<_> = root["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    let automatic = ids.iter().find(|id| **id != configured_id).unwrap();
    for (id, name) in [
        (configured_id.as_str(), "My Movies"),
        (*automatic, "Movies"),
    ] {
        let lookup = catalog(&f, &format!("/Items?Ids={id}")).await;
        assert_eq!(lookup["Items"][0]["Name"], name);
        assert_eq!(lookup["Items"][0]["ChildCount"], 4);
    }
}

#[tokio::test]
async fn cached_library_roots_follow_library_group_changes() {
    let f = Fixture::new().await;
    let id = configured(&f).await;
    for upstream in &f.upstreams {
        Mock::given(path("/UserViews"))
            .respond_with(list(vec![library("movies")]))
            .mount(upstream)
            .await;
    }
    let views = || async {
        let mut total = 0;
        for upstream in &f.upstreams {
            total += upstream
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path() == "/UserViews")
                .count();
        }
        total
    };
    let first = catalog(&f, "/UserViews").await;
    assert_eq!(first["Items"][0]["Name"], "My Movies");
    let fetched = views().await;
    // Served from the cache.
    assert_eq!(catalog(&f, "/UserViews").await, first);
    assert_eq!(views().await, fetched);
    // An administrator renames the group: the next root shows it at once.
    f.state
        .virtual_library_service
        .rename_group(&id, "Films")
        .await
        .unwrap();
    let renamed = catalog(&f, "/UserViews").await;
    assert_eq!(renamed["Items"][0]["Name"], "Films");
    assert!(views().await > fetched);
}

#[tokio::test]
async fn batched_root_preserves_assignments_and_catalog_sort_across_servers() {
    const SECOND: &str = "22222222222222222222222222222222";
    let f = Fixture::new().await;
    let first = configured(&f).await;
    let libraries = &f.state.virtual_library_service;
    libraries.create_group("Empty").await.unwrap();
    let second = libraries.create_group("Animation").await.unwrap();
    for server in f.state.server_storage.list_servers().await.unwrap() {
        libraries
            .add_member(&second.virtual_id, server.id, SECOND, "Cartoons", "movies")
            .await
            .unwrap();
    }
    for (i, upstream) in f.upstreams.iter().enumerate() {
        let mut cartoon = library("movies");
        cartoon["Id"] = json!(SECOND);
        cartoon["Name"] = json!("Cartoons");
        cartoon["ChildCount"] = json!(5);
        let mut items = vec![cartoon, library("movies")];
        if i % 2 == 1 {
            items.reverse();
        }
        Mock::given(path("/UserViews"))
            .respond_with(list(items))
            .mount(upstream)
            .await;
    }
    let root = catalog(&f, "/UserViews").await;
    assert_eq!(root["TotalRecordCount"], 2);
    // The catalog applies its default SortName ordering after grouping.
    for (item, (id, count)) in root["Items"]
        .as_array()
        .unwrap()
        .iter()
        .zip([(second.virtual_id, 5), (first, 2)])
    {
        assert_eq!(item["Id"], id);
        assert_eq!(item["ChildCount"], count * f.upstreams.len());
    }
}

#[tokio::test]
async fn music_library_links_artists_albums_tracks_and_routes_each_audio_source() {
    use wiremock::matchers::query_param;
    let f = Fixture::new().await;
    healthy(&f).await;
    {
        let mut config = f.state.config.write().await;
        config.merge_libraries = true;
        config.deduplicate_media = true;
    }
    for (n, upstream) in f.upstreams.iter().enumerate() {
        let artist = format!("{:032x}", 10 + n);
        let album = format!("{:032x}", 20 + n);
        let track = format!("{:032x}", 30 + n);
        let source = format!("{:032x}", 40 + n);
        let singer = json!({"Id":artist,"Type":"MusicArtist","Name":"Singer","ProviderIds":{"MusicBrainzArtist":"artist-id"}});
        let release = json!({"Id":album,"Type":"MusicAlbum","Name":"Record","AlbumArtists":[{"Name":"Singer","Id":artist}],"ProviderIds":{"MusicBrainzAlbum":"album-id"}});
        let song = json!({"Id":track,"Type":"Audio","Name":"Song","AlbumId":album,"ParentId":album,"ArtistItems":[{"Name":"Singer","Id":artist}],"ProviderIds":{"MusicBrainzTrack":"track-id"}});
        Mock::given(path("/UserViews"))
            .respond_with(list(vec![library("music")]))
            .mount(upstream)
            .await;
        Mock::given(path("/Items"))
            .and(query_param("ParentId", LIBRARY))
            .respond_with(list(vec![singer.clone(), release, song.clone()]))
            .mount(upstream)
            .await;
        Mock::given(path("/Artists/AlbumArtists"))
            .respond_with(list(vec![singer]))
            .mount(upstream)
            .await;
        Mock::given(path("/Items"))
            .and(query_param("ParentId", album.clone()))
            .and(query_param("ArtistIds", artist))
            .respond_with(list(vec![song.clone()]))
            .expect(1)
            .mount(upstream)
            .await;
        let mut detail = song;
        detail["MediaSources"] = json!([{"Id":source,"Type":"Default"}]);
        Mock::given(path(format!("/Items/{track}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(detail))
            .mount(upstream)
            .await;
        Mock::given(path(format!("/Audio/{track}/stream")))
            .and(query_param("MediaSourceId", source))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!("server-{n}")))
            .expect(1)
            .mount(upstream)
            .await;
    }
    let root = catalog(&f, "/UserViews").await;
    let library = root["Items"][0]["Id"].as_str().unwrap();
    let result = catalog(&f,&format!("/Items?ParentId={library}&Recursive=true&IncludeItemTypes=Audio,MusicAlbum,MusicArtist")).await;
    assert_eq!(result["TotalRecordCount"], 3, "{result}");
    let by_type = |kind: &str| {
        result["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Type"] == kind)
            .unwrap()
    };
    let artist = &by_type("MusicArtist")["Id"];
    let album = by_type("MusicAlbum");
    let track = by_type("Audio");
    assert_eq!(album["AlbumArtists"][0]["Id"], *artist);
    assert_eq!(track["ArtistItems"][0]["Id"], *artist);
    assert_eq!(track["ParentId"], album["Id"]);
    assert_eq!(track["AlbumId"], album["Id"]);
    assert_eq!(track["MediaSourceCount"], 2);
    let tracks = catalog(
        &f,
        &format!(
            "/Items?ParentId={}&ArtistIds={}&IncludeItemTypes=Audio",
            album["Id"].as_str().unwrap(),
            artist.as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(tracks["TotalRecordCount"], 1);
    assert_eq!(
        catalog(&f, "/Artists/AlbumArtists").await["TotalRecordCount"],
        1
    );
    let id = track["Id"].as_str().unwrap();
    let detail = catalog(&f, &format!("/Items/{id}")).await;
    let sources = detail["MediaSources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    for source in sources {
        let source = source["Id"].as_str().unwrap();
        let response = f
            .request(
                reqwest::Method::GET,
                &format!("/Audio/{id}/stream?MediaSourceId={source}"),
                &f.user,
                "tv",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn local_search_in_a_configured_library_uses_the_viewers_complete_snapshot() {
    let f = Fixture::new().await;
    f.state.config.write().await.deduplicate_media = true;
    let group = configured(&f).await;
    for (i, upstream) in f.upstreams.iter().enumerate() {
        Mock::given(path("/Items")).respond_with(list(vec![
            json!({"Id":"movie","Type":"Movie","Name":if i == 0 {"Sunrise"} else {"Sonnenaufgang"},"ProviderIds":{"Tmdb":"123"}}),
            json!({"Id":"book","Type":"Book","Name":"Sunrise"})
        ])).expect(1).mount(upstream).await;
    }
    let base = format!("/Items?ParentId={group}&Recursive=true&Fields=PrimaryImageAspectRatio,CanDelete,MediaSourceCount&ImageTypeLimit=1");
    let full = catalog(&f, &base).await;
    let movie = full["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["Type"] == "Movie")
        .unwrap();
    let result = catalog(&f, &format!("{base}&IncludeItemTypes=Movie&SearchTerm=Sunrise&Limit=800&EnableTotalRecordCount=false")).await;
    assert_eq!(result["TotalRecordCount"], 1, "{result}");
    assert_eq!(result["Items"][0]["Id"], movie["Id"]);
    let batch = catalog(
        &f,
        &format!(
            "/Items?Ids={}&ImageTypeLimit=1",
            movie["Id"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(batch["Items"][0]["Id"], movie["Id"]);
    let books = catalog(
        &f,
        &format!("{base}&IncludeItemTypes=Book,AudioBook&SearchTerm=Sunrise"),
    )
    .await;
    assert_eq!(books["TotalRecordCount"], 2);
    assert_eq!(books["Items"][0]["Type"], "Book");
}

#[tokio::test]
async fn root_aliases_share_pages_and_new_singleton_types_index_only_their_owner() {
    let f = Fixture::new().await;
    healthy(&f).await;
    f.state.config.write().await.merge_libraries = true;
    for (index, upstream) in f.upstreams.iter().enumerate() {
        let folders = if index == 0 {
            vec![
                library("futurecollection"),
                json!({"Id":"22222222222222222222222222222222","Name":"Other","Type":"CollectionFolder","CollectionType":"musicvideos"}),
            ]
        } else {
            vec![]
        };
        Mock::given(path("/UserViews"))
            .respond_with(list(folders))
            .expect(1)
            .mount(upstream)
            .await;
    }
    let first = catalog(&f, &format!("/UserViews?userId={}&limit=1", f.user.id)).await;
    assert_eq!(first["TotalRecordCount"], 2);
    assert_eq!(first["Items"].as_array().unwrap().len(), 1);
    let next = catalog(
        &f,
        &format!("/Users/{}/Views?StartIndex=1&Limit=1", f.user.id),
    )
    .await;
    let all = catalog(&f, "/Library/MediaFolders").await;
    assert_eq!(next["Items"][0], all["Items"][1]);
    assert_eq!(all["Items"].as_array().unwrap().len(), 2);
    let id = all["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["CollectionType"] == "futurecollection")
        .unwrap()["Id"]
        .as_str()
        .unwrap();
    Mock::given(path("/Items")).and(wiremock::matchers::query_param("ParentId",LIBRARY))
        .respond_with(list(vec![
            json!({"Id":"33333333333333333333333333333333","Name":"Alpha","Type":"Movie","ProductionYear":2025}),
            json!({"Id":"44444444444444444444444444444444","Name":"Beta","Type":"Movie","ProductionYear":2000}),
        ])).expect(1).mount(&f.upstreams[0]).await;
    Mock::given(path("/Items"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&f.upstreams[1])
        .await;
    let base = format!("/Items?ParentId={id}&Recursive=true&IncludeItemTypes=Movie");
    assert_eq!(
        catalog(&f, &format!("{base}&Limit=1")).await["Items"][0]["Name"],
        "Alpha"
    );
    let legacy = format!(
        "/Users/{}/Items?parentId={id}&recursive=true&includeItemTypes=Movie",
        f.user.id
    );
    for suffix in [
        "&StartIndex=1",
        "&SearchTerm=Beta",
        "&SortBy=ProductionYear",
    ] {
        assert_eq!(
            catalog(&f, &format!("{legacy}{suffix}&Limit=1")).await["Items"][0]["Name"],
            "Beta",
            "{suffix}"
        );
    }
    for upstream in &f.upstreams {
        upstream.verify().await;
    }
}

#[tokio::test]
async fn global_inventory_answers_media_routes_without_requerying_the_backends() {
    let f = Fixture::new().await;
    healthy(&f).await;
    {
        let mut settings = f.state.config.write().await;
        settings.deduplicate_media = true;
        settings.merge_libraries = true;
    }
    for server in &f.upstreams {
        Mock::given(path("/Items")).respond_with(list(vec![json!({
            "Id":"movie", "Name":"Sunrise", "Type":"Movie", "MediaType":"Video",
            "ProductionYear":2020,"DateCreated":"2020-01-02T00:00:00Z",
            "ProviderIds":{"Tmdb":"123"},"Genres":["Drama"],"Tags":["Day"],
            "UserData":{"PlaybackPositionTicks":45,"PlayCount":1,"Played":false,
                        "IsFavorite":true,"Key":"movie","ItemId":"movie","LastPlayedDate":"2021-01-01T00:00:00Z"}
        })])).expect(1).mount(server).await;
    }
    let full = catalog(
        &f,
        "/Items?Recursive=true&Fields=DateCreated,Genres,Tags&Limit=1",
    )
    .await;
    let id = full["Items"][0]["Id"].as_str().unwrap();
    let viewer = &f.user.id;
    for route in [
        format!("/Users/{viewer}/Items?Ids={id}"),
        "/Items?Recursive=true&Filters=IsFavorite&EnableTotalRecordCount=false&Limit=10".to_owned(),
        "/UserItems/Resume?MediaTypes=Video&Limit=12".to_owned(),
        format!("/Users/{viewer}/Items/Resume?Limit=12"),
    ] {
        let page = catalog(&f, &route).await;
        assert_eq!(page["Items"][0]["Id"], id, "{route} {page}");
    }
    let excluded = catalog(
        &f,
        "/UserItems/Resume?ExcludeItemTypes=Movie&ExcludeActiveSessions=false",
    )
    .await;
    assert_eq!(excluded["TotalRecordCount"], 0);
    let latest = catalog(&f, "/Items/Latest?IncludeItemTypes=Movie&Limit=8").await;
    assert_eq!(latest[0]["Id"], id);
    let hints = catalog(&f, "/Search/Hints?SearchTerm=sun&IncludeItemTypes=Movie").await;
    assert_eq!(hints["SearchHints"][0]["ItemId"], id);
    let counts = catalog(&f, "/Items/Counts?IsFavorite=true").await;
    assert_eq!(counts["MovieCount"], 1);
    let filters = catalog(&f, "/Items/Filters?IncludeItemTypes=Movie").await;
    assert_eq!(filters["Genres"], json!(["Drama"]));
    assert_eq!(filters["Years"], json!([2020]));
    assert_eq!(filters["Tags"], json!(["Day"]));
}

#[tokio::test]
async fn backend_defined_pages_reuse_only_the_current_viewers_revision() {
    let f = Fixture::new().await;
    healthy(&f).await;
    let next = json!({"Id":"next","Type":"Movie","Name":"Next"});
    let category = json!([{"RecommendationType":"SimilarToLikedItem","Items":[next]}]);
    Mock::given(path("/Movies/Recommendations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(category))
        .expect(2)
        .mount(&f.upstreams[0])
        .await;
    let route = "/Movies/Recommendations?ItemLimit=4";
    let first = catalog(&f, route).await;
    assert_eq!(catalog(&f, route).await, first);
    f.state.catalog_snapshots.user_data_changed(&f.user.id);
    assert_eq!(catalog(&f, route).await, first);
}

/// Without the index, every server is asked for its part of them.
#[tokio::test]
async fn trailers_and_upcoming_episodes_come_from_all_servers() {
    use wiremock::matchers::query_param;
    let f = Fixture::new().await;
    healthy(&f).await;
    let day = chrono::Utc::now().date_naive();
    let yesterday = format!("{}T00:00:00Z", day - chrono::Days::new(1));
    for (i, server) in f.upstreams.iter().enumerate() {
        for (kind, name) in [("Trailer", "Preview"), ("Episode", "Next")] {
            let date = format!("{}T00:00:00Z", day + chrono::Days::new(2 - i as u64));
            let mut mock = Mock::given(path("/Items"))
                .and(query_param("IncludeItemTypes", kind))
                .and(query_param("Recursive", "true"));
            if kind == "Episode" {
                mock = mock.and(query_param("MinPremiereDate", yesterday.as_str()));
            }
            mock.respond_with(list(vec![json!({"Id": format!("{kind}{i}"), "Type": kind,
                "Name": format!("{name} {i}"), "SortName": format!("{name} {i}"),
                "PremiereDate": date})]))
                .expect(1)
                .mount(server)
                .await;
        }
    }
    let names = |page: Value| -> Vec<String> {
        let items = page["Items"].as_array().unwrap().iter();
        let names = items.map(|item| item["Name"].as_str().unwrap()[..].to_owned());
        let names = names.map(|name| name.split(" [").next().unwrap().to_owned());
        names.collect()
    };
    let mut trailers = names(catalog(&f, "/Trailers").await);
    trailers.sort();
    assert_eq!(trailers, ["Preview 0", "Preview 1"]);
    let upcoming = catalog(&f, "/Shows/Upcoming?Limit=48&Fields=AirTime").await;
    assert_eq!(names(upcoming), ["Next 1", "Next 0"], "the next one first");
}

#[tokio::test]
async fn indexed_show_links_drive_seasons_episodes_next_up_and_grouped_latest() {
    let f = Fixture::new().await;
    healthy(&f).await;
    {
        let mut settings = f.state.config.write().await;
        settings.deduplicate_media = true;
        settings.merge_libraries = true;
    }
    for (i, server) in f.upstreams.iter().enumerate() {
        let series = format!("show-{i}");
        let season = format!("season-{i}");
        let mut items = vec![
            json!({"Id":series,"Type":"Series","Name":"Winter","ProviderIds":{"Tmdb":"123"}}),
            json!({"Id":season,"Type":"Season","SeriesId":series,"IndexNumber":1,"Name":"Season one"}),
        ];
        for n in 1..=3 {
            items.push(json!({"Id":format!("ep-{i}-{n}"),"Type":"Episode","Name":format!("Episode {}",4-n),
                "IndexNumber":n,"ParentIndexNumber":1,"SeriesId":series,"SeasonId":season,
                "DateCreated":format!("2026-01-0{n}T00:00:00Z"),"Path":"/media/tv","Overview":"Plot",
                "UserData":{"PlaybackPositionTicks":0,"PlayCount":1,"Played":n==1,"IsFavorite":false,
                    "Key":"key","ItemId":format!("ep-{i}-{n}"),"LastPlayedDate":"2026-01-05T00:00:00Z"}}));
        }
        Mock::given(path("/Items"))
            .respond_with(list(items))
            .expect(1)
            .mount(server)
            .await;
    }
    let full = catalog(
        &f,
        "/Items?Recursive=true&Fields=DateCreated,MediaSourceCount,Overview,Path",
    )
    .await;
    let items = full["Items"].as_array().unwrap();
    let id = |kind: &str| {
        items.iter().find(|item| item["Type"] == kind).unwrap()["Id"]
            .as_str()
            .unwrap()
    };
    let series = id("Series");
    let season = id("Season");
    let seasons = catalog(&f, &format!("/Shows/{series}/Seasons")).await;
    assert_eq!(seasons["Items"][0]["Id"], season);
    let episodes = catalog(
        &f,
        &format!("/Shows/{series}/Episodes?SeasonId={season}&StartIndex=1&Limit=1&Fields=Overview"),
    )
    .await;
    assert_eq!(episodes["TotalRecordCount"], 3);
    assert_eq!(episodes["Items"][0]["IndexNumber"], 2);
    assert_eq!(episodes["Items"][0]["Overview"], "Plot");
    assert!(episodes["Items"][0].get("Path").is_none());
    // The index lists the merged season, not the copies it consists of. Only
    // its server can tell what is in one.
    let episode = json!({"Id":"ep-0-1","Type":"Episode","SeriesId":"show-0","SeasonId":"season-0",
        "IndexNumber":1,"ParentIndexNumber":1});
    Mock::given(path("/Shows/show-0/Episodes"))
        .respond_with(list(vec![episode]))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let servers = f.state.server_storage.list_servers().await.unwrap();
    let is_first =
        |server: &&crate::servers::Server| server.url.as_str().starts_with(&f.upstreams[0].uri());
    let server = servers.iter().find(is_first).unwrap();
    let storage = &f.state.media_storage;
    let copy = "season-0".into();
    let copy = storage.get_or_create_media_mapping(&copy, server);
    let copy = copy.await.unwrap().virtual_media_id;
    let route = format!("/Shows/{series}/Episodes?SeasonId={}", copy.as_str());
    assert_eq!(catalog(&f, &route).await["TotalRecordCount"], 1);
    let anchor = episodes["Items"][0]["Id"].as_str().unwrap();
    let rest = catalog(
        &f,
        &format!("/Shows/{series}/Episodes?StartItemId={anchor}"),
    )
    .await;
    assert_eq!(rest["TotalRecordCount"], 2);
    assert_eq!(rest["Items"][0]["Id"], anchor);
    let global = concat!(
        "/Shows/NextUp?NextUpDateCutoff=2026-01-01",
        "&EnableRewatching=false&EnableResumable=false&Limit=1"
    );
    for route in [
        format!("/Shows/NextUp?SeriesId={series}&Fields=MediaSourceCount"),
        global.to_owned(),
    ] {
        assert_eq!(catalog(&f, &route).await["Items"][0]["Id"], anchor);
    }
    assert_eq!(
        catalog(&f, "/Shows/NextUp?NextUpDateCutoff=2026-02-01").await["TotalRecordCount"],
        0
    );
    let latest = catalog(&f, "/Items/Latest?IncludeItemTypes=Episode&Limit=2").await;
    assert_eq!(latest.as_array().unwrap().len(), 1);
    assert_eq!(latest[0]["Id"], series);

    for server in &f.upstreams {
        Mock::given(path("/Shows/NextUp"))
            .respond_with(list(vec![]))
            .expect(1)
            .mount(server)
            .await;
    }
    let rewatch = catalog(&f, "/Shows/NextUp?EnableRewatching=true").await;
    assert_eq!(rewatch["TotalRecordCount"], 0);
}

#[tokio::test]
async fn album_tracks_use_the_index_and_details_stay_with_the_owner() {
    let f = Fixture::new().await;
    healthy(&f).await;
    f.state.config.write().await.deduplicate_media = false;
    for (i, server) in f.upstreams.iter().enumerate() {
        let items = if i == 0 {
            vec![
                json!({"Id":"album","Type":"MusicAlbum","Name":"Record","Overview":"Notes","Path":"/music","DateCreated":"2026-03-01T00:00:00Z"}),
                json!({"Id":"track2","Type":"Audio","Name":"Alpha","AlbumId":"album","IndexNumber":2,"ParentIndexNumber":1,"DateCreated":"2026-03-01T00:00:00Z","UserData":unplayed("track2")}),
                json!({"Id":"track1","Type":"Audio","Name":"Bravo","AlbumId":"album","IndexNumber":1,"ParentIndexNumber":1,"DateCreated":"2026-03-02T00:00:00Z","UserData":unplayed("track1")}),
            ]
        } else {
            Vec::new()
        };
        Mock::given(path("/Items"))
            .respond_with(list(items))
            .expect(1)
            .mount(server)
            .await;
    }
    let full = catalog(&f, "/Items?Recursive=true&Fields=DateCreated,Overview,Path").await;
    let album = full["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["Type"] == "MusicAlbum")
        .unwrap()["Id"]
        .as_str()
        .unwrap();
    // Jellyfin ignores Fields on a detail request and always returns its full
    // DTO. A projected listing row would silently drop fields.
    Mock::given(wiremock::matchers::path_regex(r"/Items/album$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Id":"album","Type":"MusicAlbum","Name":"Record","Overview":"Notes",
            "Path":"/music","ChildCount":2
        })))
        .expect(2)
        .mount(&f.upstreams[0])
        .await;
    let detail = catalog(&f, &format!("/Items/{album}?Fields=Overview")).await;
    assert_eq!(detail["Id"], album);
    assert_eq!(detail["ChildCount"], 2);
    let legacy = catalog(
        &f,
        &format!("/Users/{}/Items/{album}?Fields=Overview", f.user.id),
    )
    .await;
    assert_eq!(legacy["Id"], album);
    assert_eq!(legacy["ChildCount"], 2);
    let tracks = catalog(
        &f,
        &format!("/Items?ParentId={album}&SortBy=ParentIndexNumber,IndexNumber,SortName&Limit=1"),
    )
    .await;
    assert_eq!(tracks["TotalRecordCount"], 2);
    assert_eq!(tracks["Items"][0]["IndexNumber"], 1);
    let latest = catalog(&f, "/Items/Latest?IncludeItemTypes=Audio&Limit=2").await;
    assert_eq!(latest.as_array().unwrap().len(), 1);
    assert_eq!(latest[0]["Id"], album);
}

#[tokio::test]
async fn indexed_filters2_and_facet_queries_use_translated_ids_and_stream_languages() {
    let f = Fixture::new().await;
    healthy(&f).await;
    f.state.config.write().await.deduplicate_media = false;
    for (i, server) in f.upstreams.iter().enumerate() {
        let lang = if i == 0 { "eng" } else { "deu" };
        Mock::given(path("/Items")).respond_with(list(vec![json!({
            "Id":"movie","Type":"Movie","Name":lang,"Genres":["Drama"],"Tags":["Popular"],
            "GenreItems":[{"Id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","Name":"Drama"}],
            "MediaStreams":[{"Index":0,"Type":"Audio","Language":lang},{"Index":1,"Type":"Subtitle","Language":"spa"}]
        })])).expect(1).mount(server).await;
    }
    let all = catalog(
        &f,
        "/Items?Recursive=true&Fields=Genres,Tags,MediaStreams&IncludeItemTypes=Movie",
    )
    .await;
    let modern = catalog(&f, "/Items/Filters2?IncludeItemTypes=Movie").await;
    assert_eq!(modern["Genres"].as_array().unwrap().len(), 1);
    assert_eq!(modern["AudioLanguages"].as_array().unwrap().len(), 2);
    assert_eq!(modern["SubtitleLanguages"][0]["Value"], "spa");
    let item = &all["Items"][0];
    let genre = item["GenreItems"][0]["Id"].as_str().unwrap();
    assert_ne!(genre, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert!(modern["Genres"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["Id"] == genre));
    let query = format!("/Items?Recursive=true&IncludeItemTypes=Movie&GenreIds={genre}");
    assert_eq!(catalog(&f, &query).await["TotalRecordCount"], 2);
    let language = item["MediaStreams"][0]["Language"].as_str().unwrap();
    let query = format!(
        "/Items?Recursive=true&IncludeItemTypes=Movie&GenreIds={genre}\
         &AudioLanguages={language}&SubtitleLanguages=spa"
    );
    let results = catalog(&f, &query).await;
    assert_eq!(results["TotalRecordCount"], 1);
    assert_eq!(results["Items"][0]["Id"], item["Id"]);
    assert!(results["Items"][0].get("MediaStreams").is_none());
}

#[tokio::test]
async fn indexed_reads_keep_user_data_dates_and_trailers_local_and_ancestors_with_the_owner() {
    let f = Fixture::new().await;
    f.healthy().await;
    f.state.config.write().await.deduplicate_media = false;
    f.state.config.write().await.include_server_name_in_media = false;
    let today = chrono::Utc::now().date_naive();
    let date = |days| format!("{}T00:00:00Z", today + chrono::Duration::days(days));
    let items = vec![
        // A real recursive listing has no library roots. The series' parent
        // is a physical folder that Jellyfin translates for Ancestors.
        json!({"Id":"rock","Name":"Rock","Type":"MusicGenre"}),
        json!({"Id":"folder","Name":"tv-shows","Type":"Folder","ParentId":"aggregate"}),
        json!({"Id":"show","Name":"Series","Type":"Series","ParentId":"folder"}),
        json!({"Id":"episode","Name":"Future","Type":"Episode","ParentId":"show","PremiereDate":date(7),
            "UserData":{"PlaybackPositionTicks":45,"PlayCount":2,"IsFavorite":true,"Played":false,
            "ItemId":"episode","Key":"abc","Rating":7.5,"Likes":true}}),
        json!({"Id":"recent","Name":"Yesterday","Type":"Episode","PremiereDate":date(-1)}),
        json!({"Id":"old","Name":"Old","Type":"Episode","PremiereDate":date(-2)}),
        json!({"Id":"trailer","Name":"Preview","Type":"Trailer"}),
    ];
    for (i, server) in f.upstreams.iter().enumerate() {
        Mock::given(path("/Items"))
            .respond_with(list(if i == 0 { items.clone() } else { vec![] }))
            .expect(1)
            .mount(server)
            .await;
    }
    let full = catalog(&f, "/Items?Recursive=true&Fields=ParentId").await;
    let id = full["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["Name"] == "Future")
        .unwrap()["Id"]
        .as_str()
        .unwrap();
    let data = catalog(
        &f,
        &format!("/UserItems/{id}/UserData?userId={}", f.user.id),
    )
    .await;
    assert_eq!(data["ItemId"], id);
    assert_eq!(data["Rating"], 7.5);
    assert_eq!(data["Likes"], true);
    assert_eq!(data["PlaybackPositionTicks"], 45);
    Mock::given(path("/Items/episode/Ancestors"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"Id":"show","Name":"Series","Type":"Series","ParentId":"folder"},
            {"Id":"library","Name":"TV","Type":"CollectionFolder","ParentId":"root"},
            {"Id":"root","Name":"Media Folders","Type":"UserRootFolder"}
        ])))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let parents = catalog(&f, &format!("/Items/{id}/Ancestors")).await;
    let kinds = parents
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["Type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["Series", "CollectionFolder", "UserRootFolder"]);
    let genre = catalog(&f, "/MusicGenres/Rock").await;
    assert_eq!(genre["Type"], "MusicGenre");
    let trailers = catalog(&f, "/Trailers?Limit=1").await;
    assert_eq!(trailers["Items"][0]["Name"], "Preview");
    let upcoming = catalog(&f, "/Shows/Upcoming?StartIndex=1&Limit=1").await;
    assert_eq!(upcoming["Items"][0]["Id"], id);
    assert_eq!(upcoming["Items"].as_array().unwrap().len(), 1);
    // Only the listing and the owner's Ancestors reached a backend.
    for (server, expected) in f.upstreams.iter().zip([2, 1]) {
        assert_eq!(server.received_requests().await.unwrap().len(), expected);
    }
}

#[tokio::test]
async fn indexed_directory_details_use_exact_names_and_translated_ids() {
    let f = Fixture::new().await;
    f.healthy().await;
    f.state.config.write().await.deduplicate_media = false;
    for (dir, kind) in [
        ("Genres", "Genre"),
        ("Persons", "Person"),
        ("Studios", "Studio"),
        ("Artists", "MusicArtist"),
        ("Years", "Year"),
    ] {
        let (name, encoded) = if dir == "Years" {
            ("2025", "2025")
        } else {
            ("A & B", "A%20%26%20B")
        };
        for (i, server) in f.upstreams.iter().enumerate() {
            let items = if i == 0 {
                vec![json!({"Id":format!("id-{dir}"),"Type":kind,"Name":name})]
            } else {
                vec![]
            };
            let mock = Mock::given(path(format!("/{dir}")));
            // Jellyfin's /Years total counts media items.
            let mock = if dir == "Years" {
                mock.respond_with(paged(items, 40))
            } else {
                mock.respond_with(list(items))
            };
            mock.expect(1).mount(server).await;
        }
        let listing = catalog(&f, &format!("/{dir}")).await;
        let item = catalog(&f, &format!("/{dir}/{encoded}")).await;
        assert_eq!(item["Id"], listing["Items"][0]["Id"]);
        assert_eq!(item["Name"], listing["Items"][0]["Name"]);
    }
}

/// Jellyfin's `/Years` counts the media items behind the years, not the years
/// it lists. The scan must not treat that count as an incomplete inventory.
#[tokio::test]
async fn years_scan_completes_despite_jellyfins_item_count_total() {
    let f = Fixture::new().await;
    f.healthy().await;
    f.state.config.write().await.deduplicate_media = false;
    f.state.config.write().await.include_server_name_in_media = false;
    for (i, server) in f.upstreams.iter().enumerate() {
        let years = if i == 0 {
            vec!["2024", "2025"]
        } else {
            vec!["2026"]
        };
        let items = years
            .iter()
            .map(|year| json!({"Id":format!("year-{i}-{year}"),"Type":"Year","Name":year}))
            .collect();
        // As in Jellyfin 12.4: far more "records" than years.
        Mock::given(path("/Years"))
            .respond_with(paged(items, 40))
            .mount(server)
            .await;
    }
    let years = catalog(&f, "/Years").await;
    let mut names = years["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|year| year["Name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["2024", "2025", "2026"]);
    assert_eq!(years["TotalRecordCount"], 3);
}

#[tokio::test]
async fn global_hints_include_directories_and_page_once() {
    let f = Fixture::new().await;
    f.healthy().await;
    f.state.config.write().await.deduplicate_media = false;
    for (route, kind) in [
        ("Items", "Movie"),
        ("Artists", "MusicArtist"),
        ("Persons", "Person"),
        ("Genres", "Genre"),
        ("Studios", "Studio"),
    ] {
        for (i, server) in f.upstreams.iter().enumerate() {
            let items = if i == 0 {
                vec![json!({"Id":format!("id-{route}"),"Type":kind,"Name":"Sun"})]
            } else {
                vec![]
            };
            Mock::given(path(format!("/{route}")))
                .respond_with(list(items))
                .expect(1)
                .mount(server)
                .await;
        }
        catalog(
            &f,
            &format!(
                "/{route}{}",
                if route == "Items" {
                    "?Recursive=true"
                } else {
                    ""
                }
            ),
        )
        .await;
    }
    let all = catalog(&f, "/Search/Hints?SearchTerm=sun").await;
    assert_eq!(all["TotalRecordCount"], 5);
    assert_eq!(all["SearchHints"].as_array().unwrap().len(), 5);
    let part = catalog(
        &f,
        "/Search/Hints?SearchTerm=sun&IncludeMedia=false&StartIndex=1&Limit=1",
    )
    .await;
    assert_eq!(part["TotalRecordCount"], 4);
    assert_eq!(part["SearchHints"], json!([all["SearchHints"][2]]));
    for server in &f.upstreams {
        assert_eq!(server.received_requests().await.unwrap().len(), 5);
    }
}

#[tokio::test]
async fn hints_without_every_directory_forward_the_original_search() {
    let f = Fixture::new().await;
    f.healthy().await;
    f.state.config.write().await.deduplicate_media = false;
    let answer = json!({"SearchHints":[],"TotalRecordCount":0});
    for server in &f.upstreams {
        Mock::given(path("/Items"))
            .respond_with(list(vec![
                json!({"Id":"movie","Type":"Movie","Name":"Sun"}),
            ]))
            .expect(1)
            .mount(server)
            .await;
        Mock::given(path("/Search/Hints"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&answer))
            .mount(server)
            .await;
    }
    catalog(&f, "/Items?Recursive=true").await;
    let query = "SearchTerm=sun&IncludeStudios=false&StartIndex=1&Limit=3";
    assert_eq!(catalog(&f, &format!("/Search/Hints?{query}")).await, answer);
    let mut forwarded = Vec::new();
    for server in &f.upstreams {
        let requests = server.received_requests().await.unwrap();
        forwarded.extend(
            requests
                .into_iter()
                .filter(|request| request.url.path() == "/Search/Hints"),
        );
    }
    let [request] = forwarded.as_slice() else {
        panic!("expected one forwarded search, got {}", forwarded.len());
    };
    assert_eq!(request.url.query(), Some(query));
}

#[tokio::test]
async fn incomplete_ancestors_and_backend_collections_reuse_only_fresh_source_pages() {
    let f = Fixture::new().await;
    f.healthy().await;
    f.state.config.write().await.deduplicate_media = false;
    for (i, server) in f.upstreams.iter().enumerate() {
        let items = if i == 0 {
            vec![json!({"Id":"movie","Type":"Movie","Name":"Film","ParentId":"unknown"})]
        } else {
            vec![]
        };
        Mock::given(path("/Items"))
            .respond_with(list(items))
            .expect(1)
            .mount(server)
            .await;
    }
    let full = catalog(&f, "/Items?Recursive=true&Fields=ParentId").await;
    let id = full["Items"][0]["Id"].as_str().unwrap();
    for (route, original, body) in [
        (
            format!("/Items/{id}/Ancestors"),
            "/Items/movie/Ancestors",
            json!([{"Id":"parent","Type":"Folder","Name":"Library"}]),
        ),
        (
            format!("/Items/{id}/Collections"),
            "/Items/movie/Collections",
            json!({"Items":[{"Id":"set","Type":"BoxSet","Name":"Films"}],"TotalRecordCount":1}),
        ),
        (
            "/UserViews/GroupingOptions".to_owned(),
            "/UserViews/GroupingOptions",
            json!([{"Id":"library","Name":"Library"}]),
        ),
    ] {
        Mock::given(path(original))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(2)
            .mount(&f.upstreams[0])
            .await;
        let first = catalog(&f, &route).await;
        assert_eq!(catalog(&f, &route).await, first);
        f.state.catalog_snapshots.invalidate_viewer(&f.user.id);
        assert_eq!(catalog(&f, &route).await, first);
    }
}

#[tokio::test]
async fn indexed_read_preserves_owner_for_conditional_requests_and_writes() {
    use wiremock::matchers::{header, query_param};
    let f = Fixture::new().await;
    f.healthy().await;
    f.state.config.write().await.deduplicate_media = false;
    let original = f.original(1).await;
    let id = &f.items[1];
    let route = format!("/UserItems/{id}/UserData");
    let owner_route = format!("/UserItems/{original}/UserData");
    let data = json!({"PlaybackPositionTicks":5,"PlayCount":1,"IsFavorite":false,
        "Played":false,"Key":"key","ItemId":original});
    for (i, server) in f.upstreams.iter().enumerate() {
        let items = if i == 1 {
            vec![json!({"Type":"Movie","Id":original,"Name":"Movie","UserData":data})]
        } else {
            vec![]
        };
        Mock::given(path("/Items"))
            .respond_with(list(items))
            .expect(1)
            .mount(server)
            .await;
    }
    catalog(&f, "/Items?Recursive=true").await;
    assert_eq!(catalog(&f, &route).await["PlaybackPositionTicks"], 5);
    Mock::given(method("GET"))
        .and(path(&owner_route))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .mount(&f.upstreams[1])
        .await;
    let response = f
        .request(reqwest::Method::GET, &route, &f.user, "tv")
        .header("If-None-Match", "\"v1\"")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    Mock::given(method("POST"))
        .and(path(&owner_route))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&f.upstreams[1])
        .await;
    let response = f
        .request(reqwest::Method::POST, &route, &f.user, "tv")
        .json(&json!({"PlaybackPositionTicks":10}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    Mock::given(method("GET"))
        .and(path(&owner_route))
        .and(query_param("UserId", "backend-user-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"PlaybackPositionTicks":10})))
        .expect(1)
        .mount(&f.upstreams[1])
        .await;
    assert_eq!(
        catalog(&f, &format!("{route}?UserId={}", f.user.id)).await["PlaybackPositionTicks"],
        10
    );
    assert_eq!(f.upstreams[0].received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn web_latest_reads_the_right_library_window_from_the_merged_index() {
    let f = Fixture::new().await;
    f.state.config.write().await.deduplicate_media = true;
    let group = configured(&f).await;
    for (i, backend) in f.upstreams.iter().enumerate() {
        Mock::given(path("/Items"))
            .respond_with(list(vec![
                json!({"Id":"movie", "Type":"Movie", "Name":"Shared",
                    "ProviderIds":{"Tmdb":"123"}, "Path":"/shared",
                    "UserData":unplayed("movie"),
                    "DateCreated":"2026-01-03T00:00:00Z"}),
                json!({"Id":"other", "Type":"Movie", "Name":format!("Movie {i}"),
                    "UserData":unplayed("other"),
                    "Path":format!("/other/{i}"),
                    "DateCreated":format!("2026-01-0{}T00:00:00Z",i+1)}),
            ]))
            .expect(1)
            .mount(backend)
            .await;
    }
    let full = catalog(&f, &format!("/Items?ParentId={group}&Recursive=true&Fields=DateCreated,Path,PrimaryImageAspectRatio&Limit=1")).await;
    assert_eq!(full["TotalRecordCount"], 3);
    let latest = format!("/Items/Latest?UserId={}&ParentId={group}&Fields=PrimaryImageAspectRatio,Path&ImageTypeLimit=1&EnableImageTypes=Primary,Backdrop,Thumb&Limit=1",f.user.id);
    for (start, path) in [
        (0, "/shared"),
        (1, "/other/1"),
        (2, "/other/0"),
        (0, "/shared"),
    ] {
        let row = catalog(&f, &format!("{latest}&StartIndex={start}")).await;
        assert_eq!(row.as_array().unwrap().len(), 1);
        assert_eq!(row[0]["Path"], path);
    }
    for backend in &f.upstreams {
        backend.verify().await;
    }
}

/// jellyfin-kodi builds its library list from `/Users/{id}/Items` (without
/// ParentId) plus `/Users/{id}/Views`. Both must return the same virtual
/// library, otherwise assigned originals show up as well.
#[tokio::test]
async fn kodi_library_union_shows_only_virtual_libraries() {
    use wiremock::matchers::path_regex;
    let f = Fixture::new().await;
    let group = configured(&f).await;
    for upstream in &f.upstreams {
        for pattern in ["^/Users/[^/]+/Views$", "^/Users/[^/]+/Items$"] {
            Mock::given(path_regex(pattern))
                .respond_with(list(vec![library("movies")]))
                .mount(upstream)
                .await;
        }
    }
    let views = catalog(&f, &format!("/Users/{}/Views", f.user.id)).await;
    let root = catalog(&f, &format!("/Users/{}/Items", f.user.id)).await;
    let ids = |value: &Value| {
        value["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&views), vec![group.clone()], "Views");
    assert_eq!(
        ids(&root),
        vec![group.clone()],
        "Items without ParentId: {root}"
    );
    let modern = catalog(&f, &format!("/Items?userId={}", f.user.id)).await;
    assert_eq!(ids(&modern), vec![group], "Items?userId: {modern}");
}

/// jellyfin-kodi (`find_library`) assigns an item to a synced library by the
/// first ancestor whose ID is one of `/Users/{id}/Views`. Returns those view
/// IDs and the Ancestors route of a movie on the first server.
async fn kodi_ancestors(f: &Fixture) -> (Vec<String>, String) {
    use wiremock::matchers::path_regex;
    for (i, upstream) in f.upstreams.iter().enumerate() {
        Mock::given(path_regex("^/Users/[^/]+/Views$"))
            .respond_with(list(vec![library("movies")]))
            .mount(upstream)
            .await;
        let movies = if i == 0 {
            vec![json!({"Id":"movie","Type":"Movie","Name":"Film","ParentId":"folder"})]
        } else {
            vec![]
        };
        Mock::given(path("/Items"))
            .respond_with(list(movies))
            .mount(upstream)
            .await;
    }
    Mock::given(path("/Items/movie/Ancestors"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"Id":"folder","Type":"Folder","Name":"Movies","ParentId":LIBRARY},
            library("movies"),
            {"Id":"root","Type":"AggregateFolder","Name":"Media Folders"}
        ])))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let views = catalog(f, &format!("/Users/{}/Views", f.user.id)).await;
    let views = views["Items"].as_array().unwrap().iter();
    let views = views
        .map(|v| v["Id"].as_str().unwrap().to_string())
        .collect();
    let listing = catalog(f, "/Items?Recursive=true&IncludeItemTypes=Movie").await;
    let id = listing["Items"][0]["Id"].as_str().unwrap();
    let route = format!("/Items/{id}/Ancestors?UserId={}", f.user.id);
    (views, route)
}

fn first_view<'a>(ancestors: &'a Value, views: &[String]) -> Option<&'a Value> {
    let mut ancestors = ancestors.as_array().unwrap().iter();
    ancestors.find(|a| views.iter().any(|view| a["Id"] == view.as_str()))
}

#[tokio::test]
async fn ancestors_name_the_virtual_library_kodi_synced() {
    for automatic in [false, true] {
        let f = Fixture::new().await;
        f.state.config.write().await.deduplicate_media = false;
        let (group, name) = if automatic {
            f.state.config.write().await.merge_libraries = true;
            f.healthy().await;
            (None, "Movies")
        } else {
            (Some(configured(&f).await), "My Movies")
        };
        let (views, route) = kodi_ancestors(&f).await;
        // The second answer comes from the cached backend page.
        for _ in 0..2 {
            let ancestors = catalog(&f, &route).await;
            let found = first_view(&ancestors, &views)
                .unwrap_or_else(|| panic!("no ancestor in {views:?}: {ancestors}"));
            assert_eq!(found["Type"], "CollectionFolder", "automatic={automatic}");
            assert_eq!(found["Name"], name);
            if let Some(group) = &group {
                assert_eq!(found["Id"], group.as_str());
            }
            // The folder below points at the same library, the rest is kept.
            assert_eq!(ancestors[0]["ParentId"], found["Id"]);
            assert_eq!(ancestors[2]["Type"], "AggregateFolder");
        }
        f.upstreams[0].verify().await;
    }
}

#[tokio::test]
async fn ancestors_keep_a_library_the_viewer_may_not_see_out_of_its_group() {
    let f = Fixture::new().await;
    f.state.config.write().await.deduplicate_media = false;
    let group = configured(&f).await;
    let (_, route) = kodi_ancestors(&f).await;
    let servers = f.state.server_storage.list_servers().await.unwrap();
    // The movie is on the first server. The group still has the second one.
    let hidden = [(servers[0].id, Some(Default::default()))].into();
    f.state
        .virtual_library_service
        .set_library_limits(f.user.id.as_str(), &hidden)
        .await
        .unwrap();
    let views = catalog(&f, &format!("/Users/{}/Views", f.user.id)).await;
    assert_eq!(views["Items"][0]["Id"], group.as_str());
    let ancestors = catalog(&f, &route).await;
    assert_eq!(first_view(&ancestors, &[group]), None, "{ancestors}");
}

#[tokio::test]
async fn ancestors_of_an_ungrouped_library_keep_the_server_library_id() {
    let f = Fixture::new().await;
    f.state.config.write().await.deduplicate_media = false;
    f.state.config.write().await.merge_libraries = false;
    f.healthy().await;
    let (views, route) = kodi_ancestors(&f).await;
    let ancestors = catalog(&f, &route).await;
    let found = first_view(&ancestors, &views).unwrap();
    assert_eq!(found, &ancestors[1]);
    assert_eq!(found["Name"], "Movies");
}
