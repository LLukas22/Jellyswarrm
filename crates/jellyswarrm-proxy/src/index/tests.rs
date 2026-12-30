//! Federated catalog regressions for merging, pagination, scoping, and backend failures.
use fetch::fetch_items;
use request_policy::CatalogRequestPolicy;
use serde_json::{json, Value};
use wiremock::{
    matchers::{method, path, query_param},
    Mock, ResponseTemplate,
};

use crate::{
    index::{
        as_json::{
            get_aggregate_show_items, get_catalog, get_live_tv_programs, get_show_children,
            get_virtual_library_items,
        },
        sources::{
            resolve_plan, CatalogFetchTarget, CatalogPlan, Combine, ResolvedCatalogParent, Sources,
        },
        *,
    },
    libraries::service::VirtualLibraryAccessScope,
    request::ClientRequest,
    services::Services,
    test_support::catalog::*,
};

/// Names what answers `request`.
async fn planned_scope(state: &Services, request: &ClientRequest) -> String {
    let query = request.catalog_query();
    match resolve_plan(state, request, &query, false).await.unwrap() {
        CatalogPlan::Empty => "empty".into(),
        CatalogPlan::SingleServer => "single server".into(),
        CatalogPlan::Listing(sources) => sources.scope().to_owned(),
    }
}

#[tokio::test]
async fn paged_library_preserves_colliding_parent_ids_and_members_across_partial_refresh() {
    let (state, _pool, sessions, upstreams) = setup().await;
    let library = state
        .virtual_library_service
        .create_group("Refresh movies")
        .await
        .unwrap();
    for (index, (_, server)) in sessions.iter().enumerate() {
        // The backend parent collides with a different virtual ID. Only virtual
        // member IDs may enter the shared request construction stage.
        let decoy = state
            .media_storage
            .get_or_create_media_mapping(&"wrong-parent".into(), server)
            .await
            .unwrap();
        let original_parent = decoy.virtual_media_id.into_string();
        state
            .virtual_library_service
            .add_member(
                &library.virtual_id,
                server.id,
                original_parent.as_str(),
                "Movies",
                "movies",
            )
            .await
            .unwrap();
        Mock::given(method("GET")).and(path("/Items"))
            .and(query_param("ParentId", original_parent))
            .and(query_param("Recursive", "true"))
            .respond_with(move |request: &wiremock::Request| {
                let start = request.url.query_pairs().find(|(key, _)| key == "StartIndex").unwrap().1.parse::<usize>().unwrap();
                let items = if start < 2 { vec![json!({"Id": format!("refresh-{index}-{start}"), "Type":"Movie", "Name":format!("Movie {start}"), "ProviderIds":{"Tmdb":format!("{}", 8000 + start)}})] } else { vec![] };
                ResponseTemplate::new(200).set_body_json(json!({"Items":items,"StartIndex":start,"TotalRecordCount":2}))
            }).mount(&upstreams[index]).await;
    }
    let path = format!(
        "/Items?ParentId={}&Recursive=true&IncludeItemTypes=Movie,Series,Season,Episode",
        library.virtual_id
    );
    let load = || get_catalog(&state, request(&path, &sessions));
    let first = load().await.unwrap();
    let first_ids = first["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(first_ids.len(), 2);
    for upstream in &upstreams {
        assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
    }
    // Losing a source does not turn a partial refresh into a pruning inventory.
    upstreams[1].reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&upstreams[1])
        .await;
    state.catalog_snapshots.invalidate_viewer("viewer");
    let partial = load().await.unwrap();
    assert_eq!(upstreams[0].received_requests().await.unwrap().len(), 4);
    let ids = partial["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(ids, first_ids);
    for id in first_ids {
        let group = state
            .media_storage
            .get_media_version_group(&id.as_str().unwrap().into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            state
                .media_storage
                .get_media_version_members(group.id, None)
                .await
                .unwrap()
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn catalog_service_boundaries_preserve_source_and_storage_causes() {
    use crate::index::as_json::get_catalog;
    use crate::index::get_filters;
    use crate::request::ClientRequest;
    let (state, pool, sessions, upstreams) = setup().await;
    let mut ids = Vec::new();
    for (_, server) in &sessions {
        ids.push(
            state
                .media_storage
                .get_or_create_media_mapping(&"movie".into(), server)
                .await
                .unwrap()
                .virtual_media_id
                .into_string(),
        );
    }
    for upstream in &upstreams {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("private-invalid-catalog"))
            .mount(upstream)
            .await;
    }
    for path in [
        "/Users/viewer/Views".to_string(),
        "/Items/Filters".to_string(),
        format!("/Items?Ids={}", ids.join(",")),
    ] {
        let input: ClientRequest = request(&path, &sessions);
        let result = if path.ends_with("/Filters") {
            get_filters(&state, input).await
        } else {
            get_catalog(&state, input).await
        };
        let error = result.unwrap_err();
        let logged = crate::error::diagnostic(&error);
        assert!(
            logged.contains("invalid upstream JSON: expected value"),
            "{path}: {logged}"
        );
        assert!(!format!("{error:?}").contains("private-invalid-catalog"));
    }
    pool.close().await;
    for path in [
        "/Items?ParentId=library",
        "/Items/Filters?ParentId=library",
        "/Items?Ids=unknown",
    ] {
        let input: ClientRequest = request(path, &sessions);
        let result = if path.contains("/Filters") {
            get_filters(&state, input).await
        } else {
            get_catalog(&state, input).await
        };
        let error = result.unwrap_err();

        let mut cause: &(dyn std::error::Error + 'static) = &error;
        while !cause.is::<sqlx::Error>() {
            cause = cause
                .source()
                .expect("storage cause must survive catalog boundary");
        }
    }
}

#[tokio::test]
async fn catalog_query_is_always_derived_from_the_authoritative_wire_request() {
    let (_state, _pool, sessions, _upstreams) = setup().await;
    let mut input: crate::request::ClientRequest =
        request("/Items?ParentId=before&Limit=10", &sessions);
    *input.http.url_mut() = "http://localhost/Items?ParentId=after&Limit=3"
        .parse()
        .unwrap();
    assert_eq!(
        input.catalog_query().identity(),
        jellyswarrm_catalog::CatalogQuery::from_url(input.http.url()).identity()
    );
    assert!(input.catalog_query().identity().contains("ParentId=after"));
    assert!(!input.catalog_query().identity().contains("before"));
}

fn latest_items() -> Value {
    json!([
        {"Id":"movie", "Name":"Movie", "Type":"Movie", "ProviderIds":{"Tmdb":"42"}, "DateCreated":"2026-01-01T00:00:00Z"},
        {"Id":"series", "Name":"Show", "Type":"Series", "ProviderIds":{"Tmdb":"42"}, "DateCreated":"2026-02-01T00:00:00Z"},
        {"Id":"unknown", "Name":"Unidentified", "Type":"Movie", "DateCreated":"2025-01-01T00:00:00Z"}
    ])
}

#[tokio::test]
async fn filtered_views_add_routes_and_incomplete_metadata_preserves_them() {
    let (state, _, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    let scope =
        VirtualLibraryAccessScope::new("viewer", sessions.iter().map(|(_, server)| server.id));
    let views = async |url: &str, items: Vec<Value>| {
        for upstream in &upstreams {
            upstream.reset().await;
            Mock::given(method("GET"))
                .and(path("/UserViews"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "Items":items, "TotalRecordCount":items.len(), "StartIndex":0
                })))
                .mount(upstream)
                .await;
        }
        get_catalog(&state, request(url, &sessions)).await.unwrap()
    };
    let check_routes = async |id: &str| {
        let resolved = state
            .virtual_library_service
            .resolve(id, Some(&scope))
            .await
            .unwrap();
        let crate::libraries::service::VirtualLibraryResolution::Resolved(group) = resolved else {
            panic!("published library {id} has no route");
        };
        assert_eq!(group.members.len(), sessions.len());
    };
    let first = views("/UserViews", library_items(1)).await;
    let original = first["Items"][0]["Id"].as_str().unwrap();
    let filtered = views(
        "/UserViews?IncludeHidden=true&SearchTerm=1",
        vec![library_items(2).pop().unwrap()],
    )
    .await;
    assert_eq!(filtered["TotalRecordCount"], 1);
    let added = filtered["Items"][0]["Id"].as_str().unwrap();
    assert_ne!(original, added);
    check_routes(original).await;
    check_routes(added).await;
    // A failed confirmation must preserve both the successful Home response
    // and the routes of the libraries missing from it.
    for upstream in &upstreams {
        upstream.reset().await;
        Mock::given(path("/UserViews"))
            .and(query_param("IncludeHidden", "true"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(upstream)
            .await;
        Mock::given(path("/UserViews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items":library_items(1), "TotalRecordCount":1, "StartIndex":0
            })))
            .with_priority(10)
            .mount(upstream)
            .await;
    }
    let home = get_catalog(
        &state,
        request("/UserViews?EnableUserData=false", &sessions),
    )
    .await
    .unwrap();
    assert_eq!(home["Items"][0]["Id"], original);
    check_routes(added).await;
    for upstream in &upstreams {
        upstream.verify().await;
    }

    let mut incomplete = library_items(2);
    incomplete[1]
        .as_object_mut()
        .unwrap()
        .remove("CollectionType");
    views("/UserViews?EnableImages=false", incomplete).await;
    check_routes(added).await;
    views(
        "/UserViews?IncludeHidden=true&EnableImageTypes=Primary",
        library_items(1),
    )
    .await;
    assert!(matches!(
        state
            .virtual_library_service
            .resolve(added, Some(&scope))
            .await
            .unwrap(),
        crate::libraries::service::VirtualLibraryResolution::Empty
    ));
}

#[tokio::test]
async fn same_viewer_inventory_supports_plain_automatic_and_configured_roots() {
    let (state, _pool, sessions, upstreams) = setup().await;
    for upstream in &upstreams {
        Mock::given(method("GET"))
            .and(path("/UserViews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": library_items(1), "TotalRecordCount": 1, "StartIndex": 0
            })))
            .mount(upstream)
            .await;
    }
    let views = || get_catalog(&state, request("/UserViews", &sessions));
    let plain = views().await.unwrap();
    assert_eq!(plain["TotalRecordCount"], 2);
    assert_ne!(plain["Items"][0]["Id"], plain["Items"][1]["Id"]);
    // A search parameter on Views must not send folders through media deduplication.
    let filtered = get_catalog(&state, request("/UserViews?SearchTerm=Library", &sessions))
        .await
        .unwrap();
    assert_eq!(filtered["Items"], plain["Items"]);
    state.config.write().await.merge_libraries = true;
    let automatic = views().await.unwrap();
    assert_eq!(automatic["TotalRecordCount"], 1);
    let group = state
        .virtual_library_service
        .create_group("Cinema")
        .await
        .unwrap();
    for (_, server) in &sessions {
        state
            .virtual_library_service
            .add_member(
                &group.virtual_id,
                server.id,
                "library-0",
                "Library 0",
                "movies",
            )
            .await
            .unwrap();
    }
    for automatic in [true, false] {
        state.config.write().await.merge_libraries = automatic;
        let configured = views().await.unwrap();
        assert_eq!(configured["TotalRecordCount"], 1);
        assert_eq!(configured["Items"][0]["Id"], group.virtual_id);
        assert_eq!(configured["Items"][0]["Name"], "Cinema");
    }
}

#[tokio::test]
async fn library_inventory_fetches_capped_pages_before_client_pagination() {
    for merge_libraries in [false, true] {
        let (state, _pool, sessions, upstreams) = setup().await;
        state.config.write().await.merge_libraries = merge_libraries;
        let libraries = library_items(45);
        Mock::given(method("GET"))
            .respond_with(move |request: &wiremock::Request| {
                let start = request
                    .url
                    .query_pairs()
                    .find(|(key, _)| key.eq_ignore_ascii_case("StartIndex"))
                    .and_then(|(_, value)| value.parse::<usize>().ok())
                    .unwrap_or(0);
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": libraries.iter().skip(start).take(20).collect::<Vec<_>>(),
                    "TotalRecordCount": 45, "StartIndex": start
                }))
            })
            .expect(3)
            .mount(&upstreams[0])
            .await;
        let response = get_catalog(
            &state,
            request("/Users/viewer/Views?StartIndex=20&Limit=1", &sessions[..1]),
        )
        .await
        .unwrap();
        assert_eq!(response["Items"].as_array().unwrap().len(), 1);
        assert_eq!(response["TotalRecordCount"], 45);
        let discovered = state
            .virtual_library_service
            .list_discovered_libraries()
            .await
            .unwrap();
        assert_eq!(discovered.len(), 45);
        assert!(discovered
            .iter()
            .any(|library| library.original_library_id == "library-44"));
    }
}

#[tokio::test]
async fn incomplete_library_inventory_is_not_cached() {
    for failure in ["repeated", "empty", "http", "changed"] {
        let (state, _pool, sessions, upstreams) = setup().await;
        state.config.write().await.merge_libraries = true;
        let libraries = library_items(20);
        Mock::given(method("GET"))
            .respond_with(move |request: &wiremock::Request| {
                let continuation = request
                    .url
                    .query_pairs()
                    .any(|(key, _)| key == "StartIndex");
                if continuation && failure == "http" {
                    return ResponseTemplate::new(500);
                }
                let items = if continuation && failure == "empty" {
                    vec![]
                } else {
                    libraries.clone()
                };
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": items, "TotalRecordCount": if continuation && failure == "changed" { 30 } else { 25 }, "StartIndex": 0
                }))
            })
            .expect(2)
            .mount(&upstreams[0])
            .await;
        let result = get_catalog(&state, request("/Users/viewer/Views", &sessions[..1])).await;
        assert!(result.is_err(), "{failure}");
        assert!(state
            .virtual_library_service
            .list_discovered_libraries()
            .await
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn series_tv_schedule_only_queries_the_series_server() {
    let (state, _pool, sessions, upstreams) = setup().await;
    let mapping = state
        .media_storage
        .get_or_create_media_mapping(&"upstream-series".into(), &sessions[1].1)
        .await
        .unwrap();
    let guide = format!(
        "/LiveTv/Programs?LibrarySeriesId={}",
        mapping.virtual_media_id.as_str()
    );
    let selected = request(&guide, &sessions)
        .select_backend(&state)
        .await
        .unwrap();
    assert!(selected.named);
    assert_eq!(selected.server.id, sessions[1].1.id);

    Mock::given(method("GET"))
        .and(path("/LiveTv/Programs"))
        .and(query_param("LibrarySeriesId", "upstream-series"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items": [{"Id": "matching-program", "Type": "Program"}],
            "TotalRecordCount": 1,
            "StartIndex": 0
        })))
        .expect(1)
        .mount(&upstreams[1])
        .await;

    let preprocessed = request(&guide, &sessions);
    let response = get_live_tv_programs(&state, preprocessed).await.unwrap();
    assert_eq!(response["Items"].as_array().unwrap().len(), 1);
    assert!(upstreams[0].received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn channel_tv_schedule_only_queries_the_channel_server() {
    let (state, _pool, sessions, upstreams) = setup().await;
    let mapping = state
        .media_storage
        .get_or_create_media_mapping(&"upstream-channel".into(), &sessions[1].1)
        .await
        .unwrap();
    let guide = format!(
        "/LiveTv/Programs?ChannelIds={}",
        mapping.virtual_media_id.as_str()
    );
    let selected = request(&guide, &sessions)
        .select_backend(&state)
        .await
        .unwrap();
    assert!(selected.named);
    assert_eq!(selected.server.id, sessions[1].1.id);

    Mock::given(method("GET"))
        .and(path("/LiveTv/Programs"))
        .and(query_param("ChannelIds", "upstream-channel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items": [{"Id": "channel-program", "Type": "Program"}],
            "TotalRecordCount": 1,
            "StartIndex": 0
        })))
        .expect(1)
        .mount(&upstreams[1])
        .await;

    let preprocessed = request(&guide, &sessions);
    let response = get_live_tv_programs(&state, preprocessed).await.unwrap();
    assert_eq!(response["Items"].as_array().unwrap().len(), 1);
    assert!(upstreams[0].received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn guide_programs_remap_channel_ids_on_each_server() {
    let (state, _pool, sessions, upstreams) = setup().await;
    let mut channel_ids = Vec::new();
    let mut timer_ids = Vec::new();
    for (index, (_, server)) in sessions.iter().enumerate() {
        let original_id = format!("channel-{index}");
        let mapping = state
            .media_storage
            .get_or_create_media_mapping(&original_id.as_str().into(), server)
            .await
            .unwrap();
        channel_ids.push(mapping.virtual_media_id.into_string());
        timer_ids.push(
            state
                .media_storage
                .get_or_create_media_mapping(&format!("timer-{index}").into(), server)
                .await
                .unwrap()
                .virtual_media_id
                .into_string(),
        );
        Mock::given(method("GET"))
            .and(path("/LiveTv/Programs"))
            .respond_with(move |request: &wiremock::Request| {
                let ids = request
                    .url
                    .query_pairs()
                    .find(|(key, _)| key.eq_ignore_ascii_case("ChannelIds"))
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_default();
                if !ids.split(',').any(|id| id == original_id) {
                    return ResponseTemplate::new(400);
                }
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": [{"Id": format!("program-{index}"), "Type": "Program", "ChannelId": original_id,
                        "SeriesTimerId": format!("timer-{index}")}],
                    "TotalRecordCount": 1,
                    "StartIndex": 0
                }))
            })
            .expect(1)
            .mount(&upstreams[index])
            .await;
    }
    let path = format!("/LiveTv/Programs?ChannelIds={}", channel_ids.join(","));
    let response = get_live_tv_programs(&state, request(&path, &sessions))
        .await
        .unwrap();
    assert_eq!(response["Items"].as_array().unwrap().len(), 2);
    let returned_channels = response["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|program| program["ChannelId"].as_str().unwrap())
        .collect::<Vec<_>>();
    for channel_id in &channel_ids {
        assert!(returned_channels.contains(&channel_id.as_str()));
    }
    let returned_timers = response["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|program| program["SeriesTimerId"].as_str().unwrap())
        .collect::<Vec<_>>();
    for (index, timer_id) in timer_ids.iter().enumerate() {
        assert!(returned_timers.contains(&timer_id.as_str()));
        let timer = format!("/LiveTv/Timers?SeriesTimerId={timer_id}");
        let timer = request(&timer, &sessions);
        let target = timer.resolve_target(&state).await.unwrap();
        assert_eq!(target.server().id, sessions[index].1.id);
        let sent = timer.build_for(&state, &target).await.unwrap();
        let expected = format!("SeriesTimerId=timer-{index}");
        assert_eq!(sent.url().query(), Some(&*expected));
    }
}

#[tokio::test]
async fn show_navigation_preserves_parents_and_skips_servers_without_the_season() {
    check_show_season_navigation(false).await;
}

#[tokio::test]
async fn merged_library_show_routes_merge_localized_seasons_and_keep_navigation() {
    let (state, _pool, sessions, upstreams) = setup().await;
    state.config.write().await.include_server_name_in_media = true;
    let library = state
        .virtual_library_service
        .create_group("Shows")
        .await
        .unwrap();
    for (index, (_, server)) in sessions.iter().enumerate() {
        state
            .virtual_library_service
            .add_member(
                &library.virtual_id,
                server.id,
                &format!("library-{index}"),
                "Shows",
                "tvshows",
            )
            .await
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/Items"))
            .and(query_param("ParentId", format!("library-{index}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": format!("series-{index}"), "Type": "Series", "Name": "Death Note",
                    "ProviderIds": if index == 0 { json!({"Imdb": "tt0877057", "Tmdb": "13916"}) }
                                   else { json!({"Imdb": "tt0877057"}) }}],
                "TotalRecordCount": 1, "StartIndex": 0
            })))
            .mount(&upstreams[index])
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/Shows/series-{index}/Seasons")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": format!("season-{index}"), "Type": "Season",
                    "SeriesId": format!("series-{index}"), "ParentId": format!("series-{index}"),
                    "Name": if index == 0 { "Season 1" } else { "Staffel 1" }, "IndexNumber": 1}],
                "TotalRecordCount": 1, "StartIndex": 0
            })))
            .mount(&upstreams[index])
            .await;
        Mock::given(method("GET"))
            .and(path("/Items"))
            .and(query_param("ParentId", format!("series-{index}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": format!("season-{index}"), "Type": "Season",
                    "SeriesId": format!("series-{index}"), "ParentId": format!("series-{index}"),
                    "Name": if index == 0 { "Season 1" } else { "Staffel 1" }, "IndexNumber": 1}],
                "TotalRecordCount": 1, "StartIndex": 0
            })))
            .mount(&upstreams[index])
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/Shows/series-{index}/Episodes")))
            .and(query_param("SeasonId", format!("season-{index}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": format!("episode-{index}"), "Type": "Episode",
                    "SeriesId": format!("series-{index}"), "SeasonId": format!("season-{index}"),
                    "ParentId": format!("season-{index}"), "ParentIndexNumber": 1, "IndexNumber": 1,
                    "Name": if index == 0 { "Rebirth" } else { "Wiedergeburt" },
                    "ProviderIds": if index == 0 { json!({"Imdb": "tt0967942"}) } else { json!({}) }}],
                "TotalRecordCount": 1, "StartIndex": 0
            })))
            .mount(&upstreams[index])
            .await;
    }
    let shows = get_catalog(
        &state,
        request(
            &format!(
                "/Items?ParentId={}&IncludeItemTypes=Series",
                library.virtual_id
            ),
            &sessions,
        ),
    )
    .await
    .unwrap();
    assert_eq!(shows["Items"].as_array().unwrap().len(), 1);
    let series_id = shows["Items"][0]["Id"].as_str().unwrap();
    let path = format!("/Shows/{series_id}/Seasons?UserId=viewer&Fields=ItemCounts,PrimaryImageAspectRatio,CanDelete,MediaSourceCount");
    let mut season_id = String::new();
    for _ in 0..2 {
        let seasons = get_show_children(&state, request(&path, &sessions))
            .await
            .unwrap();
        assert_eq!(seasons["TotalRecordCount"], 1);
        assert_eq!(seasons["Items"].as_array().unwrap().len(), 1);
        let season = &seasons["Items"][0];
        assert_eq!(season["SeriesId"], series_id);
        assert_eq!(season["ParentId"], series_id);
        assert_eq!(season["IndexNumber"], 1);
        assert!(matches!(
            season["Name"].as_str(),
            Some("Season 1" | "Staffel 1")
        ));
        let id = season["Id"].as_str().unwrap();
        if !season_id.is_empty() {
            assert_eq!(id, season_id);
        }
        season_id = id.to_string();
        assert_eq!(
            state
                .media_storage
                .copies(&id.into(), None)
                .await
                .unwrap()
                .len(),
            2
        );
    }
    let items_seasons = get_catalog(
        &state,
        request(
            &format!("/Items?ParentId={series_id}&IncludeItemTypes=Season"),
            &sessions,
        ),
    )
    .await
    .unwrap();
    assert_eq!(items_seasons["Items"].as_array().unwrap().len(), 1);
    assert_eq!(items_seasons["Items"][0]["Id"], season_id);
    assert_eq!(items_seasons["Items"][0]["SeriesId"], series_id);
    assert_eq!(items_seasons["Items"][0]["ParentId"], series_id);
    let episodes = get_show_children(
        &state,
        request(
            &format!("/Shows/{series_id}/Episodes?SeasonId={season_id}"),
            &sessions,
        ),
    )
    .await
    .unwrap();
    assert_eq!(episodes["Items"].as_array().unwrap().len(), 1);
    assert_eq!(episodes["Items"][0]["SeasonId"], season_id);
    assert_eq!(episodes["Items"][0]["ParentId"], season_id);
    assert_eq!(episodes["Items"][0]["SeriesId"], series_id);
    assert_eq!(episodes["Items"][0]["MediaSourceCount"], 2);
    assert!(matches!(
        episodes["Items"][0]["Name"].as_str(),
        Some("Rebirth" | "Wiedergeburt")
    ));
}

#[tokio::test]
async fn episode_playback_queue_spans_servers_and_applies_start_before_pagination() {
    let (state, _pool, sessions, upstreams) = setup().await;
    let library = state
        .virtual_library_service
        .create_group("Shows")
        .await
        .unwrap();
    for (index, (_, server)) in sessions.iter().enumerate() {
        state
            .virtual_library_service
            .add_member(
                &library.virtual_id,
                server.id,
                "library",
                "Shows",
                "tvshows",
            )
            .await
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/Items"))
            .and(query_param("ParentId", "library"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": "series", "Type": "Series", "ProviderIds": {"Tvdb": "42"}}],
                "TotalRecordCount": 1, "StartIndex": 0
            })))
            .mount(&upstreams[index])
            .await;
        let numbers = if index == 0 {
            vec![1, 2]
        } else {
            vec![2, 3, 4]
        };
        let episodes = numbers.into_iter().map(|number| json!({
            "Id": format!("episode-{number}"), "Type": "Episode", "SeriesId": "series",
            "Name": format!("Episode {number}"),
            "ParentIndexNumber": if number == 4 { 2 } else { 1 },
            "IndexNumber": if number == 4 { 1 } else { number },
            "UserData": {"Played": false, "PlaybackPositionTicks": 0, "PlayCount": 0,
                "IsFavorite": false, "Key": format!("episode-{number}"), "ItemId": format!("episode-{number}")}
        })).collect::<Vec<_>>();
        Mock::given(method("GET"))
            .and(path("/Shows/series/Episodes"))
            .respond_with(move |request: &wiremock::Request| {
                // A backend cannot resolve another server's anchor (nor a
                // proxy aggregate ID). Model that failure rather than ignoring
                // the filter, so this regression fails if it is forwarded.
                let items = if request
                    .url
                    .query_pairs()
                    .any(|(key, _)| key.eq_ignore_ascii_case("StartItemId"))
                {
                    vec![]
                } else {
                    episodes.clone()
                };
                ResponseTemplate::new(200).set_body_json(json!({
                    "TotalRecordCount": items.len(), "StartIndex": 0, "Items": items
                }))
            })
            .mount(&upstreams[index])
            .await;
    }
    let shows = get_catalog(
        &state,
        request(
            &format!(
                "/Items?ParentId={}&IncludeItemTypes=Series",
                library.virtual_id
            ),
            &sessions,
        ),
    )
    .await
    .unwrap();
    let series_id = shows["Items"][0]["Id"].as_str().unwrap();
    let endpoint = format!("/Shows/{series_id}/Episodes");
    let listing = get_show_children(&state, request(&endpoint, &sessions))
        .await
        .unwrap();
    let ids = listing["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Id"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 4);
    let alternate = state
        .media_storage
        .get_or_create_media_mapping(&"episode-2".into(), &sessions[1].1)
        .await
        .unwrap()
        .virtual_media_id;
    let formatted_anchor = uuid::Uuid::parse_str(&ids[1])
        .unwrap()
        .hyphenated()
        .to_string()
        .to_uppercase();
    for (anchor, key, offset, limit, expected, total) in [
        (ids[0].as_str(), "StartItemId", 0, 100, &ids[..], 4),
        (ids[1].as_str(), "startItemId", 0, 100, &ids[1..], 3),
        (alternate.as_str(), "STARTITEMID", 0, 100, &ids[1..], 3),
        (
            formatted_anchor.as_str(),
            "StartItemId",
            0,
            100,
            &ids[1..],
            3,
        ),
        (ids[0].as_str(), "StartItemId", 1, 1, &ids[1..2], 4),
        // Same snapshot, different client page: do not apply the anchor twice.
        (ids[0].as_str(), "StartItemId", 2, 2, &ids[2..], 4),
        (ids[2].as_str(), "StartItemId", 0, 100, &ids[2..], 2),
        (ids[3].as_str(), "StartItemId", 0, 100, &ids[3..], 1),
    ] {
        let queue = get_show_children(
            &state,
            request(&format!("{endpoint}?{key}={anchor}&StartIndex={offset}&Limit={limit}&IsMissing=false&IsVirtualUnaired=false&Fields=MediaSources"), &sessions),
        ).await.unwrap();
        let actual = queue["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "anchor={anchor}, offset={offset}");
        assert_eq!(queue["TotalRecordCount"], total);
        assert_eq!(queue["StartIndex"], offset);
        assert!(queue["Items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["SeriesId"] == series_id));
    }
    let requests = upstreams[1].received_requests().await.unwrap();
    assert!(requests
        .iter()
        .filter(|request| request.url.path().ends_with("/Episodes"))
        .all(|request| !request
            .url
            .query_pairs()
            .any(|(key, _)| key.eq_ignore_ascii_case("StartItemId"))));
}

#[tokio::test]
async fn a_show_lists_its_episodes_under_the_ids_they_have_in_their_library() {
    let (state, _pool, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    let libraries = &state.virtual_library_service;
    let library = libraries.create_group("Shows").await.unwrap();
    for (upstream, (_, server)) in upstreams.iter().zip(&sessions) {
        let id = &library.virtual_id;
        let added = libraries.add_member(id, server.id, "library", "Shows", "tvshows");
        added.await.unwrap();
        let episodes = [1, 2, 3].map(|number| {
            json!({"Id": format!("episode-{number}"), "Type": "Episode", "SeriesId": "series",
                "Name": format!("Episode {number}"), "ParentIndexNumber": 1, "IndexNumber": number})
        });
        let show = json!({"Id": "series", "Type": "Series", "Name": "Show", "ProviderIds": {"Tvdb": "42"}});
        let all = std::iter::once(&show).chain(&episodes).collect::<Vec<_>>();
        for (route, items) in [
            ("/Items", json!(all)),
            ("/Shows/series/Episodes", json!(episodes)),
        ] {
            let total = items.as_array().unwrap().len();
            let page = json!({"Items": items, "TotalRecordCount": total, "StartIndex": 0});
            Mock::given(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(page))
                .mount(upstream)
                .await;
        }
    }
    let ids = |page: &Value| {
        let items = page["Items"].as_array().unwrap().iter();
        let ids = items.map(|item| item["Id"].as_str().unwrap().to_owned());
        ids.collect::<Vec<_>>()
    };
    // The same show has other IDs in the list of all libraries, which is older.
    let list = async |url: &str| get_catalog(&state, request(url, &sessions)).await.unwrap();
    let everywhere = ids(&list("/Items?Recursive=true&SortBy=SortName").await);
    let library = format!("/Items?ParentId={}&Recursive=true", library.virtual_id);
    let listed = ids(&list(&format!("{library}&SortBy=SortName")).await);
    assert_eq!(listed.len(), 4);
    let (episodes, show) = (&listed[..3], &listed[3]);
    assert!(!everywhere.contains(show));
    // The index holds no media sources, so the backends are asked.
    for (anchor, expected) in [
        (None, episodes),
        (Some(&episodes[1]), &episodes[1..]),
        (Some(&everywhere[1]), &episodes[1..]),
    ] {
        let mut url = format!("/Shows/{show}/Episodes?Fields=MediaSources");
        if let Some(anchor) = anchor {
            url = format!("{url}&StartItemId={anchor}");
        }
        let page = get_show_children(&state, request(&url, &sessions));
        let page = page.await.unwrap();
        assert_eq!(ids(&page), expected, "{url}");
        assert_eq!(page["Items"][0]["SeriesId"], **show);
    }
    // Without a hint, an item leads to the show that its library lists.
    let copy = state
        .media_storage
        .get_or_create_media_mapping(&"series".into(), &sessions[0].1)
        .await
        .unwrap()
        .virtual_media_id;
    let parents = state.media_storage.media_parent_groups(
        std::collections::HashSet::from([copy.clone()]),
        Some("viewer"),
        &[],
    );
    assert_eq!(parents.await.unwrap()[&copy].as_str(), show);
}

#[tokio::test]
async fn client_pages_are_applied_after_scanning_capped_catalogs() {
    for (kind, endpoint) in [
        ("search", "/Items?SearchTerm=movie"),
        ("browse", "/Items?Recursive=true"),
        ("unmerged", "/Items?Recursive=true"),
        ("episodes", "/Shows/aggregate/Episodes?UserId=viewer"),
        ("seasons", "/Shows/aggregate/Seasons?UserId=viewer"),
    ] {
        let (state, _pool, sessions, upstreams) = setup().await;
        state.config.write().await.deduplicate_media = kind != "unmerged";
        let member_parent_ids = if matches!(kind, "episodes" | "seasons") {
            fixture_member_parent_ids(&state, &sessions, "show").await
        } else {
            std::collections::HashMap::new()
        };
        for (server_index, upstream) in upstreams.iter().enumerate() {
            let upstream_path = match kind {
                "episodes" => "/Shows/show/Episodes",
                "seasons" => "/Shows/show/Seasons",
                _ => "/Items",
            };
            Mock::given(method("GET")).and(path(upstream_path))
                .respond_with(move |req: &wiremock::Request| {
                    let start = req.url.query_pairs().find(|(key, _)| key == "StartIndex")
                        .map(|(_, value)| value.parse::<usize>().unwrap()).unwrap_or(0);
                    let items = (start..(start + 2).min(5)).map(|index| {
                        let number = index + if kind == "unmerged" { server_index * 5 } else { 0 };
                        json!({"Id": format!("item-{index}"), "Name": format!("Item {number:02}"),
                            "Type": match kind { "episodes" => "Episode", "seasons" => "Season", _ => "Movie" },
                            "IndexNumber": number, "ParentIndexNumber": 1,
                            "ProviderIds": {"Tmdb": format!("{number}")}})
                    }).collect::<Vec<_>>();
                    ResponseTemplate::new(200).set_body_json(json!({"Items": items, "TotalRecordCount": 5, "StartIndex": start}))
                }).mount(upstream).await;
        }
        for (start, limit) in [(3, 2), (100, 2), (0, 0)] {
            let req = request(
                &format!(
                    "{}&StartIndex={start}&Limit={limit}&SortBy=Name",
                    endpoint.replace("aggregate", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                ),
                &sessions,
            );
            let targets = || {
                sessions
                    .iter()
                    .map(|(session, server)| CatalogFetchTarget {
                        session: session.clone(),
                        server: server.clone(),
                        parent: if matches!(kind, "episodes" | "seasons") {
                            Some(ResolvedCatalogParent {
                                backend: "show".into(),
                                requested: Some("show".into()),
                                member: member_parent_ids[&server.id].clone().into(),
                            })
                        } else {
                            None
                        },
                    })
                    .collect()
            };
            let result = match kind {
                "browse" => {
                    get_virtual_library_items(&state, req, "test:viewer".into(), targets(), 0).await
                }
                "episodes" | "seasons" => {
                    get_aggregate_show_items(
                        &state,
                        req,
                        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                        targets(),
                        0,
                    )
                    .await
                }
                _ => get_catalog(&state, req).await,
            }
            .unwrap_or_else(|status| panic!("{kind}: {status}"));
            assert_eq!(
                result["TotalRecordCount"],
                if kind == "unmerged" { 10 } else { 5 },
                "{kind}"
            );
            assert_eq!(result["StartIndex"], start, "{kind}");
            let items = result["Items"].as_array().unwrap();
            if start == 3 {
                assert_eq!(items.len(), 2, "{kind}");
                assert!(
                    items[0]["Name"].as_str().unwrap().starts_with("Item 03"),
                    "{kind}"
                );
                assert!(
                    items[1]["Name"].as_str().unwrap().starts_with("Item 04"),
                    "{kind}"
                );
            } else {
                assert!(items.is_empty(), "{kind}");
            }
        }
    }
}

#[tokio::test]
async fn catalog_pagination_follows_backend_caps_and_detects_stalled_pages() {
    for (counted, stalled) in [(true, false), (false, false), (true, true)] {
        let (state, _pool, sessions, upstreams) = setup().await;
        for upstream in &upstreams {
            Mock::given(method("GET"))
                .and(path("/Items"))
                .respond_with(move |req: &wiremock::Request| {
                    let offset = if stalled { 0 } else {
                        req.url.query_pairs().find(|(key, _)| key == "StartIndex")
                            .unwrap().1.parse::<usize>().unwrap()
                    };
                    // This backend caps pages at two items regardless of Limit.
                    let items = (offset..(offset + 2).min(5)).map(|index| json!({
                        "Id": format!("item-{index}"), "Type": "Movie", "Name": format!("Movie {index}")
                    })).collect::<Vec<_>>();
                    ResponseTemplate::new(200).set_body_json(if counted {
                        json!({"Items": items, "TotalRecordCount": 5, "StartIndex": offset})
                    } else { json!(items) })
                })
                .mount(upstream).await;
        }
        let req = request("/Items?Recursive=true", &sessions);
        let policy = CatalogRequestPolicy::from_url(req.http.url());
        let targets = sessions
            .iter()
            .map(|(session, server)| CatalogFetchTarget {
                session: session.clone(),
                server: server.clone(),
                parent: None,
            })
            .collect();
        let sources = Sources {
            targets,
            skipped: 0,
            combine: Combine::Interleave,
        };
        let catalog = fetch_items(&state, &req.http, &policy, sources).await;
        if stalled {
            assert!(matches!(catalog, Err(ApplicationError::SourcesFailed(_))));
        } else {
            for result in catalog.unwrap().sources {
                assert_eq!(result.items.len(), 5);
                assert_eq!(result.outcome, crate::index::report::FetchOutcome::Complete);
            }
        }
        let mut offsets = upstreams[0]
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .map(|req| {
                req.url
                    .query_pairs()
                    .find(|(key, _)| key == "StartIndex")
                    .unwrap()
                    .1
                    .parse::<usize>()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        offsets.sort_unstable();
        // After a short page the next page is probed alone. A stalled backend
        // repeats its first page there, which ends the scan.
        assert_eq!(
            offsets,
            match (counted, stalled) {
                (true, true) => vec![0, 2],
                (true, false) => vec![0, 2, 4],
                (false, _) => vec![0, 2, 4, 5],
            }
        );
    }
}

#[tokio::test]
async fn catalog_cache_contains_only_final_visible_items_and_titles() {
    let (state, _pool, sessions, upstreams) = setup().await;
    state.config.write().await.include_server_name_in_media = true;
    for (index, upstream) in upstreams.iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [
                    {"Id": format!("first-{index}"), "Type": "Movie", "Name": "A movie", "ProviderIds": {"Tmdb": "1"}},
                    {"Id": format!("second-{index}"), "Type": "Movie", "Name": "Z movie", "ProviderIds": {"Tmdb": "2"}}
                ], "TotalRecordCount": 2, "StartIndex": 0
            })))
            .mount(upstream).await;
    }
    let token = "catalog-client";
    let mut req = request("/Items?SearchTerm=movie&Limit=1", &sessions);
    req.http
        .headers_mut()
        .insert("X-Emby-Token", token.parse().unwrap());
    let result = get_catalog(&state, req).await.unwrap();
    assert_eq!(result["Items"].as_array().unwrap().len(), 1);
    let visible = &result["Items"][0];
    let cached = state
        .client_sessions
        .media_metadata(token, visible["Id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(cached["Name"], "A movie");
    for (index, (_, server)) in sessions.iter().enumerate() {
        for prefix in ["first", "second"] {
            let mapping = state
                .media_storage
                .get_or_create_media_mapping(&format!("{prefix}-{index}").into(), server)
                .await
                .unwrap();
            assert!(state
                .client_sessions
                .media_metadata(token, mapping.virtual_media_id.as_str())
                .await
                .is_none());
        }
    }
    // An unmerged listing opts into presentation after translation. Its final
    // display title is also the title exposed to remote controls.
    state.config.write().await.deduplicate_media = false;
    let mut req = request("/Items?Limit=1", &sessions);
    req.http
        .headers_mut()
        .insert("X-Emby-Token", token.parse().unwrap());
    let result = get_catalog(&state, req).await.unwrap();
    let visible = &result["Items"][0];
    assert!(visible["Name"]
        .as_str()
        .unwrap()
        .starts_with("A movie [Server "));
    assert_eq!(
        state
            .client_sessions
            .media_metadata(token, visible["Id"].as_str().unwrap())
            .await
            .unwrap()["Name"],
        visible["Name"]
    );
}

#[tokio::test]
async fn search_first_show_children_merge_and_keep_viewer_scoped_parent_links() {
    let (state, _pool, sessions, upstreams) = setup().await;
    for (index, upstream) in upstreams.iter().enumerate() {
        Mock::given(method("GET")).and(path("/Items"))
            .and(query_param("SearchTerm", "show"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [
                    {"Id": "show", "Type": "Series", "Name": "Show", "ProviderIds": {"Tmdb": "42"}},
                    {"Id": "season", "Type": "Season", "SeriesId": "show", "ParentId": "show", "IndexNumber": 1,
                     "Name": if index == 0 { "Season 1" } else { "Staffel 1" }},
                    {"Id": "episode", "Type": "Episode", "SeriesId": "show", "SeasonId": "season", "ParentId": "season",
                     "IndexNumber": 1, "ParentIndexNumber": 1, "Name": if index == 0 { "Rebirth" } else { "Wiedergeburt" }}
                ], "TotalRecordCount": 3, "StartIndex": 0
            }))).mount(upstream).await;
    }
    // No browse/latest requests have established identities beforehand.
    let result = get_catalog(
        &state,
        request("/Items?SearchTerm=show&Recursive=true", &sessions),
    )
    .await
    .unwrap();
    let items = result["Items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let show = items.iter().find(|item| item["Type"] == "Series").unwrap();
    let season = items.iter().find(|item| item["Type"] == "Season").unwrap();
    let episode = items.iter().find(|item| item["Type"] == "Episode").unwrap();
    assert_eq!(season["SeriesId"], show["Id"]);
    assert_eq!(season["ParentId"], show["Id"]);
    assert_eq!(episode["SeriesId"], show["Id"]);
    assert_eq!(episode["SeasonId"], season["Id"]);
    assert_eq!(episode["ParentId"], season["Id"]);
    for (_, server) in &sessions {
        let mapping = state
            .media_storage
            .get_or_create_media_mapping(&"show".into(), server)
            .await
            .unwrap();
        assert_eq!(
            state
                .media_storage
                .get_media_parent_group_id(&mapping.virtual_media_id, Some("viewer"), &[])
                .await
                .unwrap()
                .as_ref()
                .map(|id| id.as_str()),
            show["Id"].as_str()
        );
        assert!(state
            .media_storage
            .get_media_parent_group_id(&mapping.virtual_media_id, Some("other-viewer"), &[])
            .await
            .unwrap()
            .is_none());
    }
}

#[tokio::test]
async fn search_merges_movies_and_series_without_server_tags() {
    let (state, _pool, sessions, upstreams) = setup().await;
    state.config.write().await.include_server_name_in_media = true;
    for (index, upstream) in upstreams.iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .and(query_param("SearchTerm", "Death"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [
                    {"Id": format!("movie-{index}"), "Type": "Movie", "Name": "Death Note [Live Action]", "ProviderIds": {"Tmdb": "13916"}},
                    {"Id": format!("series-{index}"), "Type": "Series", "Name": "Death Note", "ProviderIds": {"Tmdb": "13916"}}
                ],
                "TotalRecordCount": 2, "StartIndex": 0
            })))
            .mount(upstream).await;
    }
    let mut ids = None;
    for term_key in ["SearchTerm", "searchterm"] {
        let query = format!("/Items?{term_key}=Death&Recursive=true&Limit=10");
        let scope = planned_scope(&state, &request(&query, &sessions)).await;
        assert!(scope.starts_with("search:"), "{scope}");
    }
    for _ in 0..2 {
        let result = get_catalog(
            &state,
            request("/Items?SearchTerm=Death&Recursive=true&Limit=10", &sessions),
        )
        .await
        .unwrap();
        assert_eq!(result["TotalRecordCount"], 2);
        let items = result["Items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["Name"], "Death Note");
        assert_eq!(items[1]["Name"], "Death Note [Live Action]");
        let current = (items[0]["Id"].clone(), items[1]["Id"].clone());
        if let Some(previous) = &ids {
            assert_eq!(previous, &current);
        }
        ids = Some(current);
    }
}

#[tokio::test]
async fn item_catalog_seasons_use_their_provider_matched_series_parent() {
    use crate::index::as_json::get_virtual_library_items;
    use crate::index::sources::CatalogFetchTarget;

    let (state, _pool, sessions, upstreams) = setup().await;
    let targets = || {
        sessions
            .iter()
            .map(|(session, server)| CatalogFetchTarget {
                session: session.clone(),
                server: server.clone(),
                parent: None,
            })
            .collect()
    };
    for upstream in &upstreams {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .and(query_param("IncludeItemTypes", "Series"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": "series", "Type": "Series", "ProviderIds": {"Imdb": "tt0877057"}}],
                "TotalRecordCount": 1, "StartIndex": 0
            })))
            .mount(upstream)
            .await;
    }
    let series = get_virtual_library_items(
        &state,
        request("/Items?IncludeItemTypes=Series", &sessions),
        "configured:shows".into(),
        targets(),
        0,
    )
    .await
    .unwrap();
    assert_eq!(series["Items"].as_array().unwrap().len(), 1);

    for (index, upstream) in upstreams.iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .and(query_param("IncludeItemTypes", "Season"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [
                    {"Id": "specials", "Type": "Season", "SeriesId": "series", "IndexNumber": 0,
                     "Name": if index == 0 { "Specials" } else { "Extras" }},
                    {"Id": "season", "Type": "Season", "SeriesId": "series", "IndexNumber": 1,
                     "Name": if index == 0 { "Season 1" } else { "Staffel 1" }}
                ],
                "TotalRecordCount": 2, "StartIndex": 0
            })))
            .mount(upstream)
            .await;
    }
    let seasons = get_virtual_library_items(
        &state,
        request("/Items?IncludeItemTypes=Season", &sessions),
        "configured:shows".into(),
        targets(),
        0,
    )
    .await
    .unwrap();
    let seasons = seasons["Items"].as_array().unwrap();
    assert_eq!(seasons.len(), 2);
    for season in seasons {
        let members = state
            .media_storage
            .copies(&season["Id"].as_str().unwrap().into(), None)
            .await
            .unwrap();
        assert_eq!(members.len(), 2);
    }
}

#[tokio::test]
async fn first_recursive_catalog_merges_series_and_numbered_seasons_together() {
    use crate::index::as_json::get_virtual_library_items;
    use crate::index::sources::CatalogFetchTarget;
    let (state, _pool, sessions, upstreams) = setup().await;
    for (index, upstream) in upstreams.iter().enumerate() {
        Mock::given(method("GET")).and(path("/Items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [
                    {"Id": format!("series-{index}"), "Type": "Series", "ProviderIds": {"Tmdb": "13916"}},
                    {"Id": format!("season-{index}"), "Type": "Season", "SeriesId": format!("series-{index}"),
                     "ParentId": format!("series-{index}"), "IndexNumber": 1,
                     "Name": if index == 0 { "Season 1" } else { "Staffel 1" }}
                ], "TotalRecordCount": 2, "StartIndex": 0
            }))).mount(upstream).await;
    }
    let mut previous_ids = None;
    for _ in 0..2 {
        let targets = sessions
            .iter()
            .map(|(session, server)| CatalogFetchTarget {
                session: session.clone(),
                server: server.clone(),
                parent: None,
            })
            .collect();
        let response = get_virtual_library_items(
            &state,
            request("/Items?Recursive=true", &sessions),
            "configured:shows".into(),
            targets,
            0,
        )
        .await
        .unwrap();
        let items = response["Items"].as_array().unwrap();
        assert_eq!(
            items.len(),
            2,
            "the first response must merge both series and season"
        );
        let show = items.iter().find(|item| item["Type"] == "Series").unwrap();
        let season = items.iter().find(|item| item["Type"] == "Season").unwrap();
        assert_eq!(season["SeriesId"], show["Id"]);
        assert_eq!(season["ParentId"], show["Id"]);
        let ids = (show["Id"].clone(), season["Id"].clone());
        if let Some(previous) = &previous_ids {
            assert_eq!(&ids, previous);
        }
        previous_ids = Some(ids);
    }
    // The additive parent pass must not prevent the final complete inventory
    // from removing a season that has disappeared from both backends.
    state.catalog_snapshots.expire();
    for (index, upstream) in upstreams.iter().enumerate() {
        upstream.reset().await;
        Mock::given(method("GET")).and(path("/Items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [
                    {"Id": format!("series-{index}"), "Type": "Series", "ProviderIds": {"Tmdb": "13916"}},
                    {"Id": format!("new-season-{index}"), "Type": "Season", "SeriesId": format!("series-{index}"),
                     "IndexNumber": 2, "Name": "Season 2"}
                ], "TotalRecordCount": 2, "StartIndex": 0
            }))).mount(upstream).await;
    }
    let targets = sessions
        .iter()
        .map(|(session, server)| CatalogFetchTarget {
            session: session.clone(),
            server: server.clone(),
            parent: None,
        })
        .collect();
    let response = get_virtual_library_items(
        &state,
        request("/Items?Recursive=true", &sessions),
        "configured:shows".into(),
        targets,
        0,
    )
    .await
    .unwrap();
    assert_eq!(response["Items"].as_array().unwrap().len(), 2);
    let removed_season = previous_ids.unwrap().1;
    assert!(state
        .media_storage
        .copies(&removed_season.as_str().unwrap().into(), None)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn numbered_seasons_with_same_server_duplicates_are_not_hidden() {
    use crate::index::as_json::get_aggregate_show_items;
    use crate::index::sources::CatalogFetchTarget;
    let (state, _pool, sessions, upstreams) = setup().await;
    let member_parent_ids = fixture_member_parent_ids(&state, &sessions, "series").await;
    let aggregate = "00000000000000000000000000000100";
    for (index, upstream) in upstreams.iter().enumerate() {
        let mut seasons =
            vec![json!({"Id": "season", "Type": "Season", "IndexNumber": 1, "Name": "Season 1"})];
        if index == 0 {
            seasons.push(json!({"Id": "duplicate", "Type": "Season", "IndexNumber": 1, "Name": "Season 1 copy"}));
        }
        Mock::given(method("GET"))
            .and(path("/Shows/series/Seasons"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "TotalRecordCount": seasons.len(), "StartIndex": 0, "Items": seasons
            })))
            .mount(upstream)
            .await;
    }
    let targets = sessions
        .iter()
        .map(|(session, server)| CatalogFetchTarget {
            session: session.clone(),
            server: server.clone(),
            parent: Some(ResolvedCatalogParent {
                backend: "series".into(),
                member: member_parent_ids[&server.id].clone().into(),
                requested: Some(aggregate.into()),
            }),
        })
        .collect();
    let response = get_aggregate_show_items(
        &state,
        request(&format!("/Shows/{aggregate}/Seasons"), &sessions),
        aggregate.into(),
        targets,
        0,
    )
    .await
    .unwrap();
    let seasons = response["Items"].as_array().unwrap();
    assert_eq!(seasons.len(), 3);
    for season in seasons {
        assert!(state
            .media_storage
            .get_media_version_group(&season["Id"].as_str().unwrap().into())
            .await
            .unwrap()
            .is_none());
    }
}

#[tokio::test]
async fn show_seasons_with_reused_or_conflicting_provider_ids_merge_by_number() {
    check_show_season_navigation(true).await;
}

async fn check_show_season_navigation(with_provider_ids: bool) {
    use crate::index::as_json::get_aggregate_show_items;
    use crate::index::sources::CatalogFetchTarget;
    use wiremock::matchers::path;
    use wiremock::matchers::query_param;

    let (state, _pool, sessions, upstreams) = setup().await;
    let member_parent_ids = fixture_member_parent_ids(&state, &sessions, "series").await;
    let aggregate = "00000000000000000000000000000100";
    for (server_index, (upstream, available_seasons)) in [
        (&upstreams[0], &[(1, "season-one"), (2, "season-two")][..]),
        (&upstreams[1], &[(1, "season-one")][..]),
    ]
    .into_iter()
    .enumerate()
    {
        let seasons = available_seasons
            .iter()
            .map(|&(number, id)| {
                json!({
                    "Id": id, "Type": "Season", "SeriesId": "series",
                    "Name": if server_index == 0 { format!("Season {number}") } else { format!("Staffel {number}") },
                    "IndexNumber": number,
                    "ProviderIds": if with_provider_ids { json!({"Tmdb": format!("show-{server_index}")}) } else { json!({}) }
                })
            })
            .collect::<Vec<_>>();
        Mock::given(method("GET"))
            .and(path("/Shows/series/Seasons"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "TotalRecordCount": seasons.len(), "StartIndex": 0, "Items": seasons
            })))
            .expect(1)
            .mount(upstream)
            .await;
        for &(number, season) in available_seasons {
            Mock::given(method("GET"))
                .and(path("/Shows/series/Episodes"))
                .and(query_param("seasonId", season))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "TotalRecordCount": 1, "StartIndex": 0, "Items": [{
                        "Id": format!("episode-{number}"), "Type": "Episode",
                        "SeriesId": "series", "SeasonId": season,
                        "ParentIndexNumber": number, "IndexNumber": 2,
                        "ProviderIds": {"Tmdb": format!("20{number}")}
                    }]
                })))
                .expect(1)
                .mount(upstream)
                .await;
        }
    }
    let targets = || {
        sessions
            .iter()
            .map(|(session, server)| CatalogFetchTarget {
                session: session.clone(),
                server: server.clone(),
                parent: Some(ResolvedCatalogParent {
                    backend: "series".into(),
                    member: member_parent_ids[&server.id].clone().into(),
                    requested: Some(aggregate.into()),
                }),
            })
            .collect()
    };
    let seasons = get_aggregate_show_items(&state,
        request(&format!("/Shows/{aggregate}/Seasons?userId=viewer&Fields=ItemCounts,PrimaryImageAspectRatio,CanDelete,MediaSourceCount"), &sessions),
        aggregate.into(), targets(), 0).await.unwrap();
    let seasons = seasons["Items"].as_array().unwrap();
    assert_eq!(seasons.len(), 2);
    for (index, season) in seasons.iter().enumerate() {
        assert_eq!(season["SeriesId"], aggregate);
        assert_eq!(season["IndexNumber"], index + 1);
        let episodes = get_aggregate_show_items(
            &state,
            request(
                &format!(
                    "/Shows/{}/Episodes?seasonId={}",
                    season["SeriesId"].as_str().unwrap(),
                    season["Id"].as_str().unwrap()
                ),
                &sessions,
            ),
            aggregate.into(),
            targets(),
            0,
        )
        .await
        .unwrap();
        let episodes = episodes["Items"].as_array().unwrap();
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0]["SeriesId"], aggregate);
        assert_eq!(episodes[0]["SeasonId"], season["Id"]);
        assert_eq!(episodes[0]["ParentIndexNumber"], index + 1);
        if index == 0 {
            assert_eq!(episodes[0]["MediaSourceCount"], 2);
        }
    }
    // No stray request carrying a virtual season was sent to the other server.
    assert_eq!(upstreams[0].received_requests().await.unwrap().len(), 3);
    assert_eq!(upstreams[1].received_requests().await.unwrap().len(), 2);

    let member = state
        .media_storage
        .get_media_mapping_by_original(&"season-one".into(), sessions[0].1.id)
        .await
        .unwrap()
        .unwrap();
    let mut detail = json!({
        "Id": "selected-episode", "Type": "Episode", "SeriesId": aggregate,
        "SeasonId": member.virtual_media_id.as_str(), "ParentId": member.virtual_media_id.as_str(),
        "MediaSources": [{"Id": "selected-source"}]
    });
    let preprocessed = request("/Items/selected-episode", &sessions);
    crate::details::sources::merge_media_detail(
        &state,
        crate::details::sources::DetailMergeContext {
            requested_item_id: "selected-episode",
            selected_group: None,
            base_server: &sessions[0].1,
            request: &preprocessed,
            source_generation: state
                .media_storage
                .begin_media_reconciliation()
                .await
                .unwrap(),
        },
        &mut detail,
    )
    .await
    .unwrap();
    assert_eq!(detail["Id"], "selected-episode");
    assert_eq!(detail["MediaSources"][0]["Id"], "selected-source");
    assert_eq!(detail["SeasonId"], seasons[0]["Id"]);
    assert_eq!(detail["ParentId"], seasons[0]["Id"]);
}

#[tokio::test]
async fn latest_routes_collapse_before_sort_and_limit_and_retain_partial_identity() {
    let (state, pool, sessions, upstreams) = setup().await;
    for upstream in &upstreams {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(latest_items()))
            .mount(upstream)
            .await;
    }
    let mut stable_ids = Vec::new();
    for path in [
        "/Users/viewer/Items/Latest?Limit=2&Fields=Path",
        "/Items/Latest?UserId=viewer&Limit=2&Fields=Path",
    ] {
        let response = get_catalog(&state, request(path, &sessions)).await.unwrap();
        let items = response
            .as_array()
            .expect("latest must remain a bare array");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["Type"], "Series");
        assert_eq!(items[1]["Type"], "Movie");
        let ids = items
            .iter()
            .map(|item| item["Id"].clone())
            .collect::<Vec<_>>();
        if stable_ids.is_empty() {
            stable_ids = ids;
        } else {
            assert_eq!(ids, stable_ids);
        }
    }
    for upstream in &upstreams {
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "both latest aliases share one window");
        for request in requests {
            let fields = request
                .url
                .query_pairs()
                .find(|(key, _)| key == "Fields")
                .unwrap()
                .1
                .into_owned();
            for field in ["Path", "ProviderIds", "DateCreated"] {
                assert!(fields.split(',').any(|value| value == field), "{fields}");
            }
            assert!(!request
                .url
                .query_pairs()
                .any(|(key, _)| key == "StartIndex"));
        }
    }
    let response = get_catalog(
        &state,
        request("/Items/Latest?StartIndex=1&Limit=1", &sessions),
    )
    .await
    .unwrap();
    assert_eq!(response[0]["Id"], stable_ids[1]);

    // A later window and an unavailable server must not remove older sightings.
    upstreams[0].reset().await;
    upstreams[1].reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([latest_items()[1].clone()])))
        .mount(&upstreams[0])
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&upstreams[1])
        .await;
    let degraded = get_catalog(&state, request("/Items/Latest?Limit=1", &sessions))
        .await
        .unwrap();
    assert_eq!(degraded[0]["Id"], stable_ids[0]);
    for active_sessions in [&sessions[..1]] {
        let response = get_catalog(&state, request("/Items/Latest?Limit=1", active_sessions))
            .await
            .unwrap();
        assert_eq!(response[0]["Id"], stable_ids[0]);
    }
    let (sightings,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_sightings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sightings, 6);
    let (scopes,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_scopes WHERE scope_key LIKE 'latest:%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(scopes, 1);
}

#[tokio::test]
async fn latest_virtual_parent_reuses_browse_scope_and_member_routes() {
    let (state, pool, sessions, upstreams) = setup().await;
    let group = state
        .virtual_library_service
        .create_group("Movies")
        .await
        .unwrap();
    for (index, (_, server)) in sessions.iter().enumerate() {
        state
            .virtual_library_service
            .add_member(
                &group.virtual_id,
                server.id,
                &format!("library{index}"),
                "Movies",
                "movies",
            )
            .await
            .unwrap();
        Mock::given(method("GET"))
            .and(move |request: &wiremock::Request| {
                request.url.query_pairs().any(|(key, value)| {
                    key.eq_ignore_ascii_case("ParentId") && value == format!("library{index}")
                })
            })
            .respond_with(move |request: &wiremock::Request| {
                let fields = request
                    .url
                    .query_pairs()
                    .filter(|(key, _)| key.eq_ignore_ascii_case("Fields"))
                    .collect::<Vec<_>>();
                // Jellyfin does not reliably bind repeated comma-separated field lists.
                if fields.len() != 1 || fields[0].0 != "Fields" {
                    return ResponseTemplate::new(400);
                }
                let mut values = fields[0].1.split(',').collect::<Vec<_>>();
                values.sort_unstable();
                let expected = [
                    "DateCreated",
                    "Path",
                    "PrimaryImageAspectRatio",
                    "ProviderIds",
                    "SortName",
                ];
                if values != expected {
                    return ResponseTemplate::new(400);
                }
                if request
                    .url
                    .query_pairs()
                    .any(|(key, value)| key == "StartIndex" && value != "0")
                {
                    return ResponseTemplate::new(200).set_body_json(json!([]));
                }
                let mut items = latest_items();
                for item in items.as_array_mut().unwrap() {
                    item["Path"] = json!(format!(
                        "/server{index}/{}.mkv",
                        item["Id"].as_str().unwrap()
                    ));
                }
                ResponseTemplate::new(200).set_body_json(items)
            })
            // The bare listing takes two pages. Both Latest aliases share one request.
            .expect(3)
            .mount(&upstreams[index])
            .await;
    }
    let mut scope_key = None;
    let mut ids = None;
    for endpoint in ["/Items", "/Users/viewer/Items/Latest", "/Items/Latest"] {
        let fields = if endpoint == "/Items" {
            "Fields=PrimaryImageAspectRatio,Path,DateCreated,SortName"
        } else {
            "fields=PrimaryImageAspectRatio&fields=Path"
        };
        let path = format!(
            "{endpoint}?userId=viewer&parentId={}&limit=10&{fields}&imageTypeLimit=1&enableImageTypes=Primary&enableImageTypes=Thumb",
            group.virtual_id
        );
        let preprocessed = request(&path, &sessions);
        let scope = planned_scope(&state, &preprocessed).await;
        assert!(scope.starts_with("configured:"), "{scope}");
        assert_eq!(scope_key.get_or_insert_with(|| scope.clone()), &scope);
        let response = get_catalog(&state, preprocessed)
            .await
            .unwrap_or_else(|status| panic!("{path}: {status}"));
        let mut current_ids = response
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        current_ids.sort();
        assert_eq!(current_ids.len(), 4);
        if let Some(expected) = &ids {
            assert_eq!(&current_ids, expected);
        } else {
            ids = Some(current_ids);
        }
    }
    let (scopes,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_scopes WHERE scope_key LIKE 'latest:%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(scopes, 0);
    let mapping = state
        .media_storage
        .get_or_create_media_mapping(&"unmerged-library".into(), &sessions[0].1)
        .await
        .unwrap();
    let id = mapping.virtual_media_id.as_str();
    let latest = request(&format!("/Items/Latest?ParentId={id}"), &sessions);
    assert_eq!(planned_scope(&state, &latest).await, "single server");
}

#[tokio::test]
async fn latest_does_not_collapse_same_server_ambiguity() {
    let (state, _, sessions, upstreams) = setup().await;
    let movie = latest_items()[0].clone();
    let mut alternate = movie.clone();
    alternate["Id"] = json!("alternate");
    for (upstream, items) in upstreams
        .iter()
        .zip([json!([movie.clone(), alternate]), json!([movie])])
    {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(items))
            .mount(upstream)
            .await;
    }
    let response = get_catalog(&state, request("/Items/Latest?Limit=10", &sessions))
        .await
        .unwrap();
    assert_eq!(response.as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn latest_preserves_unknown_identity_and_disabled_behavior() {
    let (state, _, sessions, upstreams) = setup().await;
    for upstream in &upstreams {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(latest_items()))
            .mount(upstream)
            .await;
    }
    for (enabled, expected) in [(true, 4), (false, 6)] {
        state.config.write().await.deduplicate_media = enabled;
        let response = get_catalog(&state, request("/Items/Latest?Limit=10", &sessions))
            .await
            .unwrap();
        assert_eq!(response.as_array().unwrap().len(), expected);
    }
    for (deduplicate, path, scope) in [
        (false, "/Items/Latest", "listing"),
        (false, "/UserItems/Resume", "listing"),
        (false, "/Shows/NextUp", "listing"),
        (true, "/Items", "listing"),
        (true, "/Items/Suggestions", "row:"),
        (true, "/UserItems/Resume", "resume:"),
        (true, "/Shows/NextUp", "nextup:"),
    ] {
        state.config.write().await.deduplicate_media = deduplicate;
        let planned = planned_scope(&state, &request(path, &sessions)).await;
        assert!(planned.starts_with(scope), "{path}: {planned}");
    }
}

#[tokio::test]
async fn local_search_uses_merged_titles_filters_and_pages_without_backend_reads() {
    let (state, _, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    for (index, server) in upstreams.iter().enumerate() {
        let title = if index == 0 { "The Red Planet" } else { "Mars" };
        Mock::given(path("/Items")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items":[
                {"Id":"1","Type":"Movie","Name":title,"OriginalTitle":"Roter Planet","ProviderIds":{"Tmdb":"1"}},
                {"Id":"2","Type":"Movie","Name":"Mars Attacks","ProviderIds":{"Tmdb":"2"}},
                {"Id":"3","Type":"Movie","Name":"A Trip to Mars","ProviderIds":{"Tmdb":"3"}},
                {"Id":"4","Type":"Series","Name":"Mars","ProviderIds":{"Tmdb":"4"}}
            ], "TotalRecordCount":4,"StartIndex":0
        }))).expect(1).mount(server).await;
    }
    let all = get_catalog(
        &state,
        request(
            "/Items?Recursive=true&IncludeItemTypes=Movie,Series&SortBy=SortName&Limit=1",
            &sessions,
        ),
    )
    .await
    .unwrap();
    assert_eq!(all["TotalRecordCount"], 4);
    let search = async |term: &str| {
        get_catalog(
            &state,
            request(
                &format!("/Items?Recursive=true&IncludeItemTypes=Movie&SearchTerm={term}"),
                &sessions,
            ),
        )
        .await
        .unwrap()
    };
    let page = search("mArS&Limit=1&StartIndex=1").await;
    assert_eq!(page["TotalRecordCount"], 3);
    assert_eq!(page["StartIndex"], 1);
    assert_eq!(page["Items"][0]["Name"], "Mars Attacks");
    let id = search("Mars").await["Items"][0]["Id"].clone();
    assert!(id.is_string());
    for name in ["Red%20Planet", "Roter"] {
        assert_eq!(search(name).await["Items"][0]["Id"], id);
    }
    assert_eq!(search("nothing").await["TotalRecordCount"], 0);
    assert_eq!(
        search("mars&SortBy=SortName").await["Items"][0]["Name"],
        "A Trip to Mars"
    );
}

#[tokio::test]
async fn local_search_reuses_only_complete_matching_directories() {
    let (state, _, sessions, upstreams) = setup().await;
    for (route, kind, filter) in [
        (
            "/Persons",
            "Person",
            "ExcludePersonTypes=Artist,AlbumArtist",
        ),
        ("/Studios", "Studio", ""),
        ("/Artists", "MusicArtist", ""),
    ] {
        for (i, server) in upstreams.iter().enumerate() {
            Mock::given(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "Items":[{"Id":"id","Type":kind,"Name":if i==0 {"Jane"} else {"John"}}],
                    "TotalRecordCount":1,"StartIndex":0
                })))
                .expect(1)
                .mount(server)
                .await;
        }
        let url = format!("{route}?{filter}");
        let all = get_catalog(&state, request(&url, &sessions)).await.unwrap();
        let results = get_catalog(
            &state,
            request(
                &format!("{url}&SearchTerm=jAn&EnableTotalRecordCount=false&Limit=100"),
                &sessions,
            ),
        )
        .await
        .unwrap();
        assert_eq!(results["TotalRecordCount"], 1, "{route}");
        assert_eq!(results["Items"][0]["Id"], all["Items"][0]["Id"]);
    }
}

#[tokio::test]
async fn local_search_falls_back_for_missing_coverage_or_changed_accounts() {
    let (state, _, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    for server in &upstreams {
        Mock::given(path("/Items")).respond_with(|r: &wiremock::Request| {
            let name = if r.url.query_pairs().any(|(k,_)| k=="SearchTerm") {"Backend"} else {"Cached"};
            ResponseTemplate::new(200).set_body_json(json!({"Items":[{"Id":"1","Name":name,"Type":"Movie"}],"TotalRecordCount":1,"StartIndex":0}))
        }).mount(server).await;
    }
    let base = "/Items?Recursive=true&IncludeItemTypes=Movie";
    get_catalog(&state, request(base, &sessions)).await.unwrap();
    let mut changed = sessions.clone();
    changed[0].0.original_user_id = "another-account".into();
    for (query, targets) in [
        ("&SearchTerm=Backend&Filters=IsFavorite", &sessions),
        ("&SearchTerm=Backend&Fields=People", &sessions),
        ("&SearchTerm=Backend", &changed),
        ("&SearchTerm=Backend&ParentId=unknown", &sessions),
    ] {
        let result = get_catalog(&state, request(&format!("{base}{query}"), targets))
            .await
            .unwrap();
        assert_eq!(result["TotalRecordCount"], 2, "{query}");
    }
    state.catalog_snapshots.age();
    let stale = get_catalog(
        &state,
        request(&format!("{base}&SearchTerm=stale"), &sessions),
    )
    .await
    .unwrap();
    assert_eq!(stale["TotalRecordCount"], 2);
    state.catalog_snapshots.expire();
    get_catalog(&state, request(base, &sessions)).await.unwrap();
    state.catalog_snapshots.invalidate_viewer("viewer");
    let result = get_catalog(
        &state,
        request(&format!("{base}&SearchTerm=Backend"), &sessions),
    )
    .await
    .unwrap();
    assert_eq!(result["TotalRecordCount"], 2);
}

#[tokio::test]
async fn local_search_never_uses_a_bounded_home_row_as_a_complete_inventory() {
    let (state, _, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    for server in &upstreams {
        Mock::given(path("/Items"))
            .respond_with(|r: &wiremock::Request| {
                let search = r.url.query_pairs().any(|(key, _)| key == "SearchTerm");
                let name = if search { "Outside" } else { "Row" };
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items":[{"Id":name,"Name":name,"Type":"Movie"}],
                    "TotalRecordCount":1,"StartIndex":0
                }))
            })
            .expect(2)
            .mount(server)
            .await;
    }
    let base = "/Items?Recursive=true&IncludeItemTypes=Movie&EnableTotalRecordCount=false&Limit=1";
    get_catalog(&state, request(base, &sessions)).await.unwrap();
    let results = get_catalog(
        &state,
        request(&format!("{base}&SearchTerm=Outside"), &sessions),
    )
    .await
    .unwrap();
    assert!(results["Items"][0]["Name"]
        .as_str()
        .unwrap()
        .starts_with("Outside"));
}

#[tokio::test]
async fn local_sort_reorders_before_paging_and_filter_reads_follow_access_changes() {
    let (state, _, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    for backend in &upstreams {
        Mock::given(path("/Items")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items":[
                {"Id":"1","Type":"Movie","Name":"Alpha","ProductionYear":2025,"ProviderIds":{"Tmdb":"1"}},
                {"Id":"2","Type":"Movie","Name":"Beta","ProductionYear":2000,"ProviderIds":{"Tmdb":"2"}}
            ],"TotalRecordCount":2,"StartIndex":0
        }))).expect(1).mount(backend).await;
        Mock::given(path("/Items/Filters2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Years":[2000,2025]})))
            .expect(2)
            .mount(backend)
            .await;
    }
    let base = "/Items?recursive=true&includeItemTypes=Movie&limit=1";
    for (sort, page, expected) in [
        ("SortName", 0, "Alpha"),
        ("ProductionYear", 0, "Beta"),
        ("ProductionYear", 1, "Alpha"),
    ] {
        let response = get_catalog(
            &state,
            request(
                &format!("{base}&sortBy={sort}&startIndex={page}"),
                &sessions,
            ),
        )
        .await
        .unwrap();
        assert_eq!(response["Items"][0]["Name"], expected);
        assert_eq!(response["TotalRecordCount"], 2);
    }
    for i in 0..3 {
        if i == 2 {
            state.catalog_snapshots.invalidate_viewer("viewer");
        }
        let mut input = request("/Items/Filters2?includeItemTypes=Movie", &sessions);
        *input.http.body_mut() = Some(reqwest::Body::from(""));
        let filters = crate::index::get_filters(&state, input).await.unwrap();
        assert_eq!(filters["Years"], json!([2000, 2025]));
    }
}

#[tokio::test]
async fn warm_inventory_serves_batches_rows_and_filters_without_upstream_reads() {
    let (state, _, sessions, servers) = setup().await;
    state.config.write().await.merge_libraries = true;
    for server in &servers {
        Mock::given(path("/Items")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items": (1..=3).map(|id|json!({
                "Id":format!("{id:032}"), "Type":"Movie","Name":format!("Movie {id}"),"ProviderIds":{"Tmdb":id.to_string()},
                "ProductionYear": 2000+id, "Genres":["Drama"],"Tags":["Tag"],"OfficialRating":"PG",
                "ImageTags":{"Primary":"cover","Thumb":"thumb"},
                "UserData":{"PlaybackPositionTicks":if id==2 {42} else {0},"PlayCount":0,"Played":id==1,"IsFavorite":id==3,"Key":"key","ItemId":format!("{id:032}")}
            })).collect::<Vec<_>>(), "TotalRecordCount":3,"StartIndex":0
        }))).expect(1).mount(server).await;
    }
    let read = async |url: &str| get_catalog(&state, request(url, &sessions)).await.unwrap();
    let all = read("/Items?Recursive=true&IncludeItemTypes=Movie,Series&Fields=Genres,Tags").await;
    let ids = all["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 3);
    for _ in 0..2 {
        let batch = read(&format!(
            "/Items?Ids={},{},{}&StartIndex=1&Limit=1",
            ids[2], ids[0], ids[2]
        ))
        .await;
        assert_eq!(batch["Items"][0]["Id"], ids[0]);
        assert_eq!(batch["TotalRecordCount"], 2);
    }
    for (params, selected) in [
        ("Filters=IsFavorite", 2),
        ("IsPlayed=true", 0),
        ("Filters=IsResumable", 1),
        ("Years=2002&Genres=Drama&Tags=Tag&OfficialRatings=PG", 1),
    ] {
        let result = read(&format!(
            "/Items?Recursive=true&IncludeItemTypes=Movie&{params}"
        ))
        .await;
        assert_eq!(result["TotalRecordCount"], 1, "{params}");
        assert_eq!(result["Items"][0]["Id"], ids[selected], "{params}");
    }
    let random = read("/Items?Recursive=true&IncludeItemTypes=Movie&SortBy=Random&EnableTotalRecordCount=false&Limit=2").await;
    assert_eq!(random["Items"].as_array().unwrap().len(), 2);
    assert_ne!(random["Items"][0]["Id"], random["Items"][1]["Id"]);
    let row=read("/Items?Recursive=true&IncludeItemTypes=Movie&EnableTotalRecordCount=false&Limit=2&EnableImageTypes=Primary").await;
    assert_eq!(row["Items"].as_array().unwrap().len(), 2);
    assert_eq!(
        row["Items"][0]["ImageTags"],
        json!({"Primary":all["Items"][0]["ImageTags"]["Primary"]})
    );
}

#[tokio::test]
async fn mixed_batch_fetches_only_missing_ids_and_keeps_request_order() {
    let (state, _, mut sessions, servers) = setup().await;
    sessions.truncate(1);
    let backend = &servers[0];
    let response = |id: &str| {
        ResponseTemplate::new(200).set_body_json(json!({
            "Items":[{"Id":id,"Type":"Movie","Name":id}],"TotalRecordCount":1,"StartIndex":0
        }))
    };
    Mock::given(path("/Items"))
        .and(query_param("Recursive", "true"))
        .respond_with(response("indexed"))
        .expect(1)
        .mount(backend)
        .await;
    Mock::given(path("/Items"))
        .and(query_param("Ids", "missing"))
        .respond_with(response("missing"))
        .expect(1)
        .mount(backend)
        .await;
    let page = get_catalog(
        &state,
        request("/Items?Recursive=true&IncludeItemTypes=Movie", &sessions),
    )
    .await
    .unwrap();
    let indexed = page["Items"][0]["Id"].as_str().unwrap();
    let missing = state
        .media_storage
        .get_or_create_media_mapping(&"missing".into(), &sessions[0].1)
        .await
        .unwrap()
        .virtual_media_id;
    let batch = format!("/Items?Ids={},{}", missing.as_str(), indexed);
    let page = get_catalog(&state, request(&batch, &sessions))
        .await
        .unwrap();
    assert_eq!(page["TotalRecordCount"], 2);
    assert_eq!(page["Items"][0]["Id"], missing.as_str());
    assert_eq!(page["Items"][1]["Id"], indexed);

    // The client's window applies once, to the restored batch.
    backend.reset().await;
    Mock::given(path("/Items"))
        .and(query_param("Ids", "missing"))
        .and(query_param("StartIndex", "0"))
        .respond_with(response("missing"))
        .expect(1)
        .mount(backend)
        .await;
    let page = get_catalog(
        &state,
        request(&format!("{batch}&StartIndex=1&Limit=1"), &sessions),
    )
    .await
    .unwrap();
    assert_eq!(page["TotalRecordCount"], 2);
    assert_eq!(page["StartIndex"], 1);
    assert_eq!(page["Items"].as_array().unwrap().len(), 1);
    assert_eq!(page["Items"][0]["Id"], indexed);
}

#[tokio::test]
async fn a_miss_sends_the_backend_the_clients_own_query() {
    let (state, _, mut sessions, servers) = setup().await;
    sessions.truncate(1);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items":[{"Id":"movie","Type":"Movie","Name":"Movie"}],
            "TotalRecordCount":1,"StartIndex":0
        })))
        .mount(&servers[0])
        .await;
    get_catalog(&state, request("/Items?Recursive=true", &sessions))
        .await
        .unwrap();
    let extensions = [("X-Future", "a"), ("x-future", "b")];
    for (route, client) in [
        (
            "/Items/Latest?X-Future=a&GroupItems=false&x-future=b",
            vec![("GroupItems", "false")],
        ),
        (
            "/Shows/NextUp?X-Future=a&EnableRewatching=false&x-future=b",
            vec![("EnableRewatching", "false")],
        ),
        (
            "/Items?Recursive=true&X-Future=a&sortBy=AlbumArtist&SortBy=DateCreated,SortName&x-future=b&sortOrder=Ascending&SortOrder=Descending,Ascending",
            vec![
                ("sortBy", "AlbumArtist"),
                ("SortBy", "DateCreated,SortName"),
                ("sortOrder", "Ascending"),
                ("SortOrder", "Descending,Ascending"),
            ],
        ),
    ] {
        get_catalog(&state, request(route, &sessions)).await.unwrap();
        let sent = servers[0].received_requests().await.unwrap().pop().unwrap();
        assert_eq!(sent.url.path(), route.split_once('?').unwrap().0);
        for expected in [&extensions[..], &client] {
            let names = expected
                .iter()
                .map(|(key, _)| key.to_ascii_lowercase())
                .collect::<Vec<_>>();
            let pairs = sent
                .url
                .query_pairs()
                .filter(|(key, _)| names.contains(&key.to_ascii_lowercase()))
                .collect::<Vec<_>>();
            let pairs = pairs.iter().map(|(k, v)| (&**k, &**v)).collect::<Vec<_>>();
            assert_eq!(pairs, expected, "{route}");
        }
    }
}

#[tokio::test]
async fn indexed_ids_require_current_account_fields_and_playback_revision() {
    let (state, _, mut sessions, servers) = setup().await;
    sessions.truncate(1);
    let response = |name: &str| {
        ResponseTemplate::new(200).set_body_json(json!({
            "Items":[{"Id":"movie","Type":"Movie","Name":name}],"TotalRecordCount":1,"StartIndex":0
        }))
    };
    Mock::given(path("/Items"))
        .and(query_param("Recursive", "true"))
        .respond_with(response("Inventory"))
        .expect(1)
        .mount(&servers[0])
        .await;
    Mock::given(path("/Items"))
        .and(query_param("Ids", "movie"))
        .respond_with(response("Upstream"))
        .expect(3)
        .mount(&servers[0])
        .await;
    let page = get_catalog(&state, request("/Items?Recursive=true", &sessions))
        .await
        .unwrap();
    let url = format!("/Items?Ids={}", page["Items"][0]["Id"].as_str().unwrap());
    let mut other = sessions.clone();
    other[0].0.original_user_id = "another-account".into();
    for (accounts, extra, expected) in [
        (&sessions, "", page["Items"][0]["Name"].as_str().unwrap()),
        (&other, "", "Upstream"),
        (&sessions, "&Fields=People", "Upstream"),
    ] {
        let items = get_catalog(&state, request(&format!("{url}{extra}"), accounts))
            .await
            .unwrap();
        assert_eq!(items["Items"][0]["Name"], expected);
    }
    state.catalog_snapshots.user_data_changed("viewer");
    let items = get_catalog(&state, request(&url, &sessions)).await.unwrap();
    assert_eq!(items["Items"][0]["Name"], "Upstream");
}

#[tokio::test]
async fn home_windows_follow_playback_and_keep_filters_and_offsets_separate() {
    let (state, _, sessions, servers) = setup().await;
    {
        let mut config = state.config.write().await;
        config.deduplicate_media = false;
        config.include_server_name_in_media = false;
    }
    for (i, backend) in servers.iter().enumerate() {
        let series = format!("show-{i}");
        let mut items = vec![json!({"Id":series, "Type":"Series","Name":series,
            "UserData":{"PlaybackPositionTicks":0,"PlayCount":0,"Played":false,
                        "IsFavorite":false,"Key":series,"ItemId":series}})];
        for n in 1..=3 {
            let id = format!("episode-{i}-{n}");
            items.push(json!({
                "Id":id, "Name":id, "Type":"Episode", "MediaType":"Video",
                "SeriesId":series, "SeasonId":format!("season-{i}"),
                "IndexNumber":n, "ParentIndexNumber":1,
                "DateCreated":format!("2026-02-0{}T00:00:00Z",i+1),
                "UserData":{"PlaybackPositionTicks":if n==2 { 10 } else { 0 },
                    "Played":n==1, "PlayCount":u32::from(n==1),
                    "IsFavorite":false, "Key":id, "ItemId":id,
                    "LastPlayedDate":format!("2026-01-0{}T00:00:00Z",i+1)}
            }));
        }
        Mock::given(path("/Items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items":items, "TotalRecordCount":4, "StartIndex":0
            })))
            .expect(1)
            .mount(backend)
            .await;
    }
    let read = |url: &str| get_catalog(&state, request(url, &sessions));
    read("/Items?Recursive=true&Fields=DateCreated&Limit=1")
        .await
        .unwrap();
    let resume = "/UserItems/Resume?MediaTypes=Video&Limit=1";
    for aged in [false, true] {
        // An aged inventory still answers while it is refreshed.
        if aged {
            state.catalog_snapshots.age();
        }
        assert_eq!(
            read(resume).await.unwrap()["Items"][0]["Name"],
            "episode-1-2"
        );
        assert_eq!(
            read(&format!("{resume}&StartIndex=1")).await.unwrap()["Items"][0]["Name"],
            "episode-0-2"
        );
        assert_eq!(
            read("/Shows/NextUp?Limit=1&EnableResumable=false")
                .await
                .unwrap()["TotalRecordCount"],
            0
        );
        assert_eq!(
            read("/Shows/NextUp?Limit=1&NextUpDateCutoff=2026-01-02")
                .await
                .unwrap()["TotalRecordCount"],
            1
        );
        assert_eq!(
            read("/Shows/NextUp?Limit=1").await.unwrap()["TotalRecordCount"],
            2
        );
        assert_eq!(
            read("/Items/Latest?IncludeItemTypes=Episode&Limit=1")
                .await
                .unwrap()[0]["Name"],
            "show-1"
        );
    }
    state.catalog_snapshots.user_data_changed("viewer");
    let resume = request(resume, &sessions);
    assert!(read::read_projection(
        &state,
        &resume,
        &resume.catalog_query(),
        jellyswarrm_catalog::Projection::Resume
    )
    .await
    .is_none());
}

#[tokio::test]
async fn indexed_merge_keeps_singletons_and_routes_only_matched_children_to_the_group() {
    let (state, _, sessions, servers) = setup().await;
    {
        let mut config = state.config.write().await;
        config.merge_libraries = true;
        config.deduplicate_media = true;
    }
    for (i, backend) in servers.iter().enumerate() {
        let items = json!([
            {"Id":"shared","Type":"Series","Name":"Shared", "ProviderIds":{"Tvdb":"42"}},
            {"Id":"episode","Type":"Episode","Name":"Pilot","SeriesId":"shared","ParentIndexNumber":1,"IndexNumber":1},
            {"Id":"local","Type":"Series","Name":format!("Local {i}")},
            {"Id":"child","Type":"Episode","Name":format!("Child {i}"),"SeriesId":"local","ParentIndexNumber":1,"IndexNumber":1}
        ]);
        Mock::given(path("/Items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items":items, "TotalRecordCount":4, "StartIndex":0
            })))
            .expect(1)
            .mount(backend)
            .await;
    }
    let page = get_catalog(&state, request("/Items?Recursive=true&Limit=20", &sessions))
        .await
        .unwrap();
    let items = page["Items"].as_array().unwrap();
    assert_eq!(items.len(), 6);
    let named = |name: &str| items.iter().find(|row| row["Name"] == name).unwrap();
    assert_eq!(named("Pilot")["SeriesId"], named("Shared")["Id"]);
    assert_eq!(named("Pilot")["MediaSourceCount"], 2);
    for i in 0..2 {
        assert_eq!(
            named(&format!("Child {i}"))["SeriesId"],
            named(&format!("Local {i}"))["Id"]
        );
    }
}

/// Compact, merged and typed builds each reach the index on their own path.
#[tokio::test]
async fn every_listing_build_resolves_ids_and_parents_to_its_rendered_rows() {
    for (build, in_library, deduplicate_media, rows) in [
        ("compact", false, false, 8),
        ("merged", true, true, 6),
        ("typed", true, false, 8),
    ] {
        let (state, _, sessions, servers) = setup().await;
        state.config.write().await.deduplicate_media = deduplicate_media;
        let library = state
            .virtual_library_service
            .create_group("Shows")
            .await
            .unwrap();
        for (i, backend) in servers.iter().enumerate() {
            state
                .virtual_library_service
                .add_member(
                    &library.virtual_id,
                    sessions[i].1.id,
                    "parent",
                    "Shows",
                    "tvshows",
                )
                .await
                .unwrap();
            let items = json!([
                {"Id":"child","Type":"Episode","Name":format!("B child {i}"),"SeriesId":"local","ParentIndexNumber":1,"IndexNumber":1},
                {"Id":"shared","Type":"Series","Name":"D shared","ProviderIds":{"Tvdb":"42"}},
                {"Id":"local","Type":"Series","Name":format!("C local {i}")},
                {"Id":"pilot","Type":"Episode","Name":"A pilot","SeriesId":"shared","ParentIndexNumber":1,"IndexNumber":1}
            ]);
            Mock::given(path("/Items"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "Items":items, "TotalRecordCount":4, "StartIndex":0
                })))
                .expect(1)
                .mount(backend)
                .await;
        }
        let mut url = "/Items?Recursive=true&SortBy=SortName&SortOrder=Descending".to_string();
        if in_library {
            url.push_str(&format!("&ParentId={}", library.virtual_id));
        }
        let page = get_catalog(&state, request(&url, &sessions)).await.unwrap();
        let items = page["Items"].as_array().unwrap();
        assert_eq!(items.len(), rows, "{build}");
        // Equal titles tie on their ID, before server labels are added.
        let initials = items.iter().map(|row| &row["Name"].as_str().unwrap()[..1]);
        assert!(initials.is_sorted_by(|a, b| a >= b));

        let snapshots = state.catalog_snapshots.cached_snapshots();
        let [snapshot] = snapshots.as_slice() else {
            panic!("expected one listing")
        };
        let index = snapshot.listing.index().unwrap();
        for (position, row) in items.iter().enumerate() {
            let id = row["Id"].as_str().unwrap();
            assert_eq!(index.position(id), Some(position), "{build}");
            let batch = get_catalog(&state, request(&format!("/Items?Ids={id}"), &sessions))
                .await
                .unwrap();
            assert_eq!(batch["Items"], json!([row]));
            if row["Type"] == "Series" {
                let url = format!("/Shows/{id}/Episodes");
                let children = get_show_children(&state, request(&url, &sessions))
                    .await
                    .unwrap();
                let expected = items
                    .iter()
                    .filter(|child| child["SeriesId"] == *id)
                    .collect::<Vec<_>>();
                assert_eq!(expected.len(), 1, "{build}");
                assert_eq!(children["Items"], json!(expected));
            }
        }
    }
}

#[tokio::test]
async fn resume_video_window_keeps_mixed_media_and_filtered_totals_separate() {
    let (state, _, sessions, servers) = setup().await;
    state.config.write().await.merge_libraries = true;
    for (i, backend) in servers.iter().enumerate() {
        let items = ["Video", "Audio"].map(|media| {
            let id = format!("{media}-{i}");
            json!({"Id":id, "Name":id, "Type":if media=="Video" {"Movie"}else{"Audio"},
                "MediaType":media, "UserData":{"PlaybackPositionTicks":1,"PlayCount":0,
                "Played":i==0,"IsFavorite":false,"Key":id,"ItemId":id,
                "LastPlayedDate":format!("2026-03-0{}T00:00:00Z",i+1)}})
        });
        Mock::given(path("/Items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items":items, "TotalRecordCount":2, "StartIndex":0
            })))
            .expect(1)
            .mount(backend)
            .await;
    }
    let read = |url: &str| get_catalog(&state, request(url, &sessions));
    read("/Items?Recursive=true&Limit=1").await.unwrap();
    let video = read("/UserItems/Resume?MediaTypes=Video&Limit=1&StartIndex=1")
        .await
        .unwrap();
    assert_eq!(video["TotalRecordCount"], 2);
    assert_eq!(video["Items"][0]["Name"], "Video-0");
    let all = read("/UserItems/Resume?Limit=1").await.unwrap();
    assert_eq!(all["TotalRecordCount"], 4);
    let played = read("/UserItems/Resume?MediaTypes=Video&IsPlayed=true&Limit=1")
        .await
        .unwrap();
    assert_eq!(played["TotalRecordCount"], 1);
    assert_eq!(played["Items"][0]["Name"], "Video-0");
}
