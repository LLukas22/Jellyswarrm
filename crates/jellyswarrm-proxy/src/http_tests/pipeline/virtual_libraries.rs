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
async fn type_changed_member_excluded_from_browse() {
    let f = Fixture::new().await;
    let id = configured(&f).await;
    for (index, upstream) in f.upstreams.iter().enumerate() {
        Mock::given(path("/UserViews"))
            .respond_with(list(vec![library(if index == 0 {
                "tvshows"
            } else {
                "movies"
            })]))
            .mount(upstream)
            .await;
        Mock::given(path("/Items")).respond_with(list(vec![json!({"Id":format!("{:032x}", index+2),"Type":if index == 0 { "Series" } else { "Movie" },"Name":"Content"})])).mount(upstream).await;
    }
    let root = catalog(&f, "/UserViews").await;
    assert_eq!(root["Items"].as_array().unwrap().len(), 2);
    let browse = catalog(&f, &format!("/Items?ParentId={id}&Recursive=true")).await;
    assert_eq!(browse["TotalRecordCount"], 1);
    assert_eq!(browse["Items"][0]["Type"], "Movie");
}

#[tokio::test]
async fn server_deletion_resets_empty_group_type() {
    for by_name in [false, true] {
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
        if by_name {
            f.state
                .server_storage
                .delete_server_by_name(&servers[0].name)
                .await
                .unwrap();
        } else {
            f.state
                .server_storage
                .delete_server(servers[0].id)
                .await
                .unwrap();
        }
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
        assert!(f
            .state
            .virtual_library_service
            .get_group(&group.virtual_id)
            .await
            .unwrap()
            .unwrap()
            .collection_type
            .is_none());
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
async fn incompatible_assignments_do_not_block_new_automatic_memberships() {
    let f = Fixture::new().await;
    let configured_id = configured(&f).await;
    f.state.config.write().await.merge_libraries = true;
    for upstream in &f.upstreams {
        Mock::given(path("/UserViews"))
            .respond_with(list(vec![library("tvshows")]))
            .mount(upstream)
            .await;
        Mock::given(path("/Items"))
            .respond_with(list(vec![library("tvshows")]))
            .mount(upstream)
            .await;
    }
    let root = catalog(&f, "/UserViews").await;
    let automatic = root["Items"][0]["Id"].as_str().unwrap();
    assert_ne!(automatic, configured_id);
    let lookup = catalog(&f, &format!("/Items?Ids={automatic}")).await;
    assert_eq!(lookup["Items"][0]["Id"], automatic);
    assert_eq!(lookup["Items"][0]["ChildCount"], 4);
    assert_eq!(
        catalog(&f, &format!("/Items?ParentId={configured_id}")).await["TotalRecordCount"],
        0
    );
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
