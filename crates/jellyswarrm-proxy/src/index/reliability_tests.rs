//! Federated handler regressions for incomplete results and backend failure handling.
use std::sync::{Arc, Mutex};

use read::get_listing;
use serde_json::json;
use sources::CatalogFetchTarget;
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

use crate::{
    index::{
        as_json::{get_aggregate_show_items, get_catalog, get_virtual_library_items},
        *,
    },
    test_support::catalog::{fixture_member_parent_ids, outage_request, request, setup},
};

fn offset(request: &wiremock::Request) -> usize {
    request
        .url
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("StartIndex"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0)
}

async fn mount_catalog(upstreams: &[wiremock::MockServer], sort: &str) {
    for upstream in upstreams {
        let sort = sort.to_string();
        Mock::given(method("GET"))
            .and(path("/Items"))
            .respond_with(move |request: &wiremock::Request| {
                // Random client sorts must use a repeatable backend scan.
                if sort == "Random" {
                    assert!(request
                        .url
                        .query_pairs()
                        .any(|(key, value)| key == "SortBy" && value == "SortName"));
                }
                let start = offset(request);
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": (0..6).skip(start).take(2).map(|index| json!({
                        "Id": format!("movie-{index}"), "Type": "Movie", "Name": "Equal",
                        "ProviderIds": {"Tmdb": index.to_string()}
                    })).collect::<Vec<_>>(), "TotalRecordCount": 6, "StartIndex": start
                }))
            })
            .mount(upstream)
            .await;
    }
}

#[tokio::test]
async fn counted_scans_apply_timeout_to_each_page_instead_of_the_whole_catalog() {
    let (state, _, sessions, upstreams) = setup().await;
    let service = &state.services;
    state.config.write().await.timeout = 1;
    for upstream in &upstreams {
        Mock::given(method("GET")).respond_with(|request: &wiremock::Request| {
            let start = offset(request);
            ResponseTemplate::new(200).set_delay(std::time::Duration::from_millis(400))
                .set_body_json(json!({"Items": [{"Id": format!("item-{start}"), "Type": "Movie"}], "StartIndex": start, "TotalRecordCount": 3}))
        }).mount(upstream).await;
    }
    let response = get_catalog(service, request("/Items?Limit=1", &sessions))
        .await
        .unwrap();
    assert_eq!(response["TotalRecordCount"], 6);
    assert_eq!(response["Items"].as_array().unwrap().len(), 1);
    assert_eq!(upstreams[0].received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn partial_search_membership_does_not_veto_recursive_catalog_parent_identity() {
    let (state, pool, mut sessions, mut upstreams) = setup().await;
    let third = wiremock::MockServer::start().await;
    let row = sqlx::query("INSERT INTO servers (name, url, priority, created_at, updated_at) VALUES ('Third', ?, 100, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) RETURNING *")
        .bind(third.uri()).fetch_one(&pool).await.unwrap();
    let session = sessions[0].0.clone();
    sessions.push((
        session,
        crate::servers::storage::Server::from_row(&row).unwrap(),
    ));
    upstreams.push(third);
    for (index, upstream) in upstreams.iter().enumerate() {
        Mock::given(path("/Items")).respond_with(move |request: &wiremock::Request| {
            let search = request.url.query_pairs().any(|(key, _)| key == "SearchTerm");
            let mut items = vec![json!({"Id": "series", "Type": "Series", "Name": format!("Localized {index}"), "ProviderIds": {"Tmdb": "42"}})];
            if search && index == 2 { items.clear(); }
            if !search {
                items.push(json!({"Id": "season", "Type": "Season", "SeriesId": "series", "ParentId": "series", "IndexNumber": 1}));
                items.push(json!({"Id": "episode", "Type": "Episode", "SeriesId": "series", "SeasonId": "season", "ParentId": "season", "ParentIndexNumber": 1, "IndexNumber": 1}));
            }
            ResponseTemplate::new(200).set_body_json(json!({"TotalRecordCount": items.len(), "StartIndex": 0, "Items": items}))
        }).mount(upstream).await;
    }
    let service = &state.services;
    let search = get_catalog(service, request("/Items?SearchTerm=localized", &sessions))
        .await
        .unwrap();
    assert_eq!(search["TotalRecordCount"], 1);
    let mut previous = None;
    for _ in 0..2 {
        state.catalog_snapshots.expire();
        let targets = sessions
            .iter()
            .map(|(session, server)| CatalogFetchTarget {
                session: session.clone(),
                server: server.clone(),
                parent: None,
            })
            .collect();
        let response = get_virtual_library_items(
            service,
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
            3,
            "series, numbered season and numbered episode all merge"
        );
        let series = items.iter().find(|item| item["Type"] == "Series").unwrap();
        let season = items.iter().find(|item| item["Type"] == "Season").unwrap();
        let episode = items.iter().find(|item| item["Type"] == "Episode").unwrap();
        assert_eq!(season["SeriesId"], series["Id"]);
        assert_eq!(season["ParentId"], series["Id"]);
        assert_eq!(episode["SeriesId"], series["Id"]);
        assert_eq!(episode["SeasonId"], season["Id"]);
        assert_eq!(episode["ParentId"], season["Id"]);
        assert_eq!(episode["MediaSourceCount"], 3);
        if let Some(previous) = previous {
            assert_eq!(response, previous);
        }
        previous = Some(response);
    }
}

#[tokio::test]
async fn snapshots_coalesce_builds_and_keep_random_and_tied_pages_stable() {
    for sort in ["SortName", "Random"] {
        let (state, _, sessions, upstreams) = setup().await;
        let service = &state.services;
        mount_catalog(&upstreams, sort).await;
        let query = format!("/Items?SearchTerm=equal&SortBy={sort}");
        let fetch = |start, limit| {
            get_catalog(
                service,
                request(
                    &format!("{query}&StartIndex={start}&Limit={limit}"),
                    &sessions,
                ),
            )
        };
        let (first, second, count) = tokio::join!(fetch(0, 2), fetch(2, 2), fetch(0, 0));
        let first = first.unwrap();
        let second = second.unwrap();
        let count = count.unwrap();
        assert_eq!(count["Items"], json!([]));
        assert_eq!(count["TotalRecordCount"], 6);
        assert_eq!(second["StartIndex"], 2);
        assert!(first["Items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|left| second["Items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|right| left["Id"] != right["Id"])));
        assert_eq!(fetch(0, 2).await.unwrap(), first);
        assert_eq!(fetch(2, 2).await.unwrap(), second);
        assert_eq!(fetch(99, 3).await.unwrap()["TotalRecordCount"], 6);
        for upstream in &upstreams {
            assert_eq!(upstream.received_requests().await.unwrap().len(), 3);
        }
        // Expiration rebuilds, while persisted aggregate IDs remain stable.
        state.catalog_snapshots.expire();
        let rebuilt = fetch(0, 6).await.unwrap();
        assert_eq!(rebuilt["Items"].as_array().unwrap().len(), 6);
        for upstream in &upstreams {
            assert_eq!(upstream.received_requests().await.unwrap().len(), 6);
        }
    }
}

#[tokio::test]
async fn snapshots_are_scoped_to_viewer_targets_and_display_configuration() {
    use crate::libraries::service::VirtualLibraryAccessScope;
    use crate::protocol::caller::JellyfinAuthorization;
    let (state, _, sessions, upstreams) = setup().await;
    let service = &state.services;
    mount_catalog(&upstreams, "SortName").await;
    let build_request = |viewer: &str,
                         token: &str,
                         selected: &[(
        crate::auth::service::AuthorizationSession,
        crate::servers::storage::Server,
    )]| {
        let mut req = request("/Items?SearchTerm=equal&Limit=1", selected);
        req.context = crate::request::caller::RequestContext::new(
            &req.http,
            Some(JellyfinAuthorization::XEmbyToken(token.to_string())),
            None,
            Some(selected.to_vec()),
            Some(VirtualLibraryAccessScope::new(
                viewer,
                selected.iter().map(|(_, server)| server.id),
            )),
        );
        req
    };
    let fetch =
        |viewer: &str, token: &str| get_catalog(service, build_request(viewer, token, &sessions));
    let first = fetch("viewer", "token-a").await.unwrap();
    assert_eq!(fetch("viewer", "token-a").await.unwrap(), first);
    // Another session of the same viewer shares the listing.
    let requests = upstreams[0].received_requests().await.unwrap().len();
    assert_eq!(fetch("viewer", "token-b").await.unwrap(), first);
    assert_eq!(
        upstreams[0].received_requests().await.unwrap().len(),
        requests
    );
    // Another viewer gets a listing of their own, but the same IDs.
    let other = fetch("other", "token-a").await.unwrap();
    assert!(upstreams[0].received_requests().await.unwrap().len() > requests);
    assert_eq!(first["Items"][0]["Id"], other["Items"][0]["Id"]);
    state.config.write().await.include_server_name_in_media = false;
    let _ = fetch("viewer", "token-a").await.unwrap();
    let _ = get_catalog(service, build_request("viewer", "token-a", &sessions[..1]))
        .await
        .unwrap();
    assert_eq!(upstreams[0].received_requests().await.unwrap().len(), 12);
    assert_eq!(upstreams[1].received_requests().await.unwrap().len(), 9);
}

#[tokio::test]
async fn shared_listings_give_each_session_its_own_delivery_token() {
    use crate::libraries::service::VirtualLibraryAccessScope;
    use crate::protocol::caller::JellyfinAuthorization;
    let (state, _, sessions, upstreams) = setup().await;
    for upstream in &upstreams {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .respond_with(|_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": [{
                        "Id": "movie-0", "Type": "Movie", "Name": "Equal",
                        "StreamUrl": "/Videos/movie-0/stream?Static=true&api_key=backend-key"
                    }],
                    "TotalRecordCount": 1, "StartIndex": 0
                }))
            })
            .mount(upstream)
            .await;
    }
    let fetch = |token: &str| {
        let mut req = request("/Items?SearchTerm=equal&Limit=5", &sessions);
        req.http
            .headers_mut()
            .insert("X-Emby-Token", token.parse().unwrap());
        req.context = crate::request::caller::RequestContext::new(
            &req.http,
            Some(JellyfinAuthorization::XEmbyToken(token.to_string())),
            None,
            Some(sessions.clone()),
            Some(VirtualLibraryAccessScope::new(
                "viewer",
                sessions.iter().map(|(_, server)| server.id),
            )),
        );
        get_catalog(&state.services, req)
    };
    let stream_urls = |response: &serde_json::Value| {
        response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["StreamUrl"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let first = fetch("token-a").await.unwrap();
    let requests = upstreams[0].received_requests().await.unwrap().len();
    let second = fetch("token-b").await.unwrap();
    assert_eq!(
        upstreams[0].received_requests().await.unwrap().len(),
        requests,
        "the second session reuses the listing"
    );
    for (urls, token) in [
        (stream_urls(&first), "token-a"),
        (stream_urls(&second), "token-b"),
    ] {
        assert!(!urls.is_empty());
        for url in urls {
            assert!(url.contains(&format!("api_key={token}")), "{url}");
            assert!(
                !url.contains(crate::index::snapshots::SHARED_TOKEN),
                "{url}"
            );
            assert!(!url.contains("backend-key"), "{url}");
        }
    }
}

fn saved_listings(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|viewer| !viewer.file_name().to_string_lossy().starts_with('.'))
        .flat_map(|viewer| {
            std::fs::read_dir(viewer.path())
                .into_iter()
                .flatten()
                .flatten()
        })
        .filter(|file| file.path().extension().is_some_and(|ext| ext == "snap"))
        .count()
}

#[tokio::test]
async fn listings_survive_a_restart_and_leave_with_the_viewers_inventory() {
    use crate::libraries::service::VirtualLibraryAccessScope;
    use crate::protocol::caller::JellyfinAuthorization;
    let (mut state, _, sessions, upstreams) = setup().await;
    mount_catalog(&upstreams, "SortName").await;
    let dir = tempfile::tempdir().unwrap();
    let start = || {
        std::sync::Arc::new(
            crate::index::snapshots::CatalogSnapshots::new(
                crate::config::CatalogCacheSettings::default(),
            )
            .with_disk(dir.path().to_owned()),
        )
    };
    let request_as = |token: &str| {
        let mut req = request("/Items?Recursive=true&SortBy=SortName", &sessions);
        req.http
            .headers_mut()
            .insert("X-Emby-Token", token.parse().unwrap());
        req.context = crate::request::caller::RequestContext::new(
            &req.http,
            Some(JellyfinAuthorization::XEmbyToken(token.to_string())),
            None,
            Some(sessions.clone()),
            Some(VirtualLibraryAccessScope::new(
                "viewer",
                sessions.iter().map(|(_, server)| server.id),
            )),
        );
        req
    };
    state.services.catalog_snapshots = start();
    let first = get_catalog(&state.services, request_as("token-a"))
        .await
        .unwrap();
    assert_eq!(first["TotalRecordCount"], 12);
    for _ in 0..250 {
        if saved_listings(dir.path()) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(saved_listings(dir.path()), 1);

    // After a restart, with every backend unreachable, another session is
    // still served the listing. Its refresh fails and keeps it.
    state.services.catalog_snapshots = start();
    for upstream in &upstreams {
        upstream.reset().await;
    }
    let restored = get_catalog(&state.services, request_as("token-b"))
        .await
        .unwrap();
    assert_eq!(restored, first);
    state.catalog_snapshots.settle().await;
    assert_eq!(
        get_catalog(&state.services, request_as("token-b"))
            .await
            .unwrap(),
        first
    );

    // A change to what the viewer may see removes their saved listings.
    state.catalog_snapshots.invalidate_viewer("viewer");
    assert_eq!(saved_listings(dir.path()), 0);
    state.services.catalog_snapshots = start();
    assert!(get_catalog(&state.services, request_as("token-b"))
        .await
        .is_err());
}

/// The same movie on every server, under one ID per server.
fn shared_movie() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "Items": [{"Id": "movie", "Type": "Movie", "Name": "Movie", "ProviderIds": {"Tmdb": "42"}}],
        "TotalRecordCount": 1, "StartIndex": 0
    }))
}

#[tokio::test]
async fn a_listing_built_during_an_outage_is_never_restored_from_disk() {
    let (mut state, _, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    for upstream in &upstreams {
        Mock::given(path("/Items"))
            .respond_with(shared_movie())
            .mount(upstream)
            .await;
    }
    let dir = tempfile::tempdir().unwrap();
    let start = || {
        std::sync::Arc::new(
            crate::index::snapshots::CatalogSnapshots::default().with_disk(dir.path().to_owned()),
        )
    };
    let saved = || async {
        for _ in 0..250 {
            if saved_listings(dir.path()) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Leave time for a write that should not happen.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        saved_listings(dir.path())
    };
    let query = "/Items?Recursive=true";
    state.services.catalog_snapshots = start();
    let alone = get_catalog(&state.services, outage_request(query, &sessions, 1))
        .await
        .unwrap();
    let merged = get_catalog(&state.services, outage_request(query, &sessions, 2))
        .await
        .unwrap();
    assert_eq!(merged["TotalRecordCount"], 1);
    assert_ne!(alone["Items"][0]["Id"], merged["Items"][0]["Id"]);
    assert_eq!(saved().await, 1, "only the complete listing is saved");
    // Neither the next outage nor a restart brings the earlier ID back.
    for restart in [false, true] {
        if restart {
            state.services.catalog_snapshots = start();
        }
        let again = get_catalog(&state.services, outage_request(query, &sessions, 1))
            .await
            .unwrap();
        assert_eq!(again["Items"][0]["Id"], merged["Items"][0]["Id"]);
    }
}

#[tokio::test]
async fn a_full_build_that_outlives_its_server_replaces_listings_of_the_outage() {
    let (state, _, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    Mock::given(path("/Items"))
        .respond_with(shared_movie())
        .mount(&upstreams[0])
        .await;
    Mock::given(path("/Items"))
        .respond_with(shared_movie().set_delay(std::time::Duration::from_secs(1)))
        .mount(&upstreams[1])
        .await;
    let query = "/Items?Recursive=true";
    let read = |usable| get_catalog(&state.services, outage_request(query, &sessions, usable));
    let reads = || async { upstreams[0].received_requests().await.unwrap().len() };
    let outage = async {
        // The full build is waiting for the second server when it is lost.
        while upstreams[1].received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        read(1).await.unwrap();
        let before = reads().await;
        read(1).await.unwrap();
        assert_eq!(reads().await, before, "reused during the outage");
        before
    };
    let (full, before) = tokio::join!(read(2), outage);
    full.unwrap();
    read(1).await.unwrap();
    assert!(reads().await > before, "rebuilt after the full build ended");
}

#[tokio::test]
async fn id_lookups_ignore_listings_of_an_earlier_outage() {
    let (state, _, sessions, upstreams) = setup().await;
    let named = |name: &str| {
        ResponseTemplate::new(200).set_body_json(json!({
            "Items": [{"Id": "movie", "Type": "Movie", "Name": name}],
            "TotalRecordCount": 1, "StartIndex": 0
        }))
    };
    Mock::given(path("/Items"))
        .and(wiremock::matchers::query_param("Recursive", "true"))
        .respond_with(named("Inventory"))
        .mount(&upstreams[0])
        .await;
    Mock::given(path("/Items"))
        .and(wiremock::matchers::query_param("Ids", "movie"))
        .respond_with(named("Upstream"))
        .mount(&upstreams[0])
        .await;
    let read = |path: String, usable| {
        let request = outage_request(&path, &sessions, usable);
        let state = &state;
        async move { get_catalog(&state.services, request).await.unwrap() }
    };
    let listing = read("/Items?Recursive=true".into(), 1).await;
    let lookup = format!("/Items?Ids={}", listing["Items"][0]["Id"].as_str().unwrap());
    let name = |page: serde_json::Value| page["Items"][0]["Name"].as_str().unwrap().to_owned();
    assert!(name(read(lookup.clone(), 1).await).starts_with("Inventory"));
    // The second server returns and is lost again.
    read(lookup.clone(), 2).await;
    assert!(name(read(lookup, 1).await).starts_with("Upstream"));
}

#[tokio::test]
async fn home_rows_use_the_feed_cache_during_an_outage_but_counts_do_not() {
    for merged in [true, false] {
        let (state, _, sessions, upstreams) = setup().await;
        {
            let mut config = state.config.write().await;
            config.deduplicate_media = merged;
            config.merge_libraries = merged;
        }
        Mock::given(path("/Items/Latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"Id": "movie", "Type": "Movie", "Name": "Movie"}
            ])))
            .mount(&upstreams[0])
            .await;
        Mock::given(method("GET"))
            .respond_with(shared_movie())
            .mount(&upstreams[0])
            .await;
        let fetch = |path: &str| get_catalog(&state.services, outage_request(path, &sessions, 1));
        let reads = || async { upstreams[0].received_requests().await.unwrap().len() };
        // A complete index of the remaining server must not answer for both.
        fetch("/Items?Recursive=true&Fields=DateCreated,Genres,Tags,MediaStreams")
            .await
            .unwrap();
        for path in [
            "/Items/Latest?Limit=10",
            "/UserItems/Resume?Limit=10",
            "/Shows/NextUp?Limit=10",
        ] {
            let before = reads().await;
            for expected in [1, 1, 1, 2] {
                if expected == 2 {
                    state.catalog_snapshots.age();
                }
                fetch(path).await.unwrap();
                assert_eq!(reads().await - before, expected, "{path}, merged: {merged}");
            }
        }
        use crate::index::read::read_projection as read;
        use jellyswarrm_catalog::Projection;
        let counts = outage_request("/Items/Counts", &sessions, 1);
        assert!(read(
            &state.services,
            &counts,
            &counts.catalog_query(),
            Projection::Counts
        )
        .await
        .is_none());
    }
}

#[tokio::test]
async fn incomplete_sources_are_discarded_without_caching_degraded_results_or_pruning_sightings() {
    use crate::index::as_json::get_virtual_library_items;
    use crate::index::sources::CatalogFetchTarget;
    let (state, pool, sessions, upstreams) = setup().await;
    let service = &state.services;
    mount_catalog(&upstreams, "SortName").await;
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
    let fetch = || {
        get_virtual_library_items(
            service,
            request("/Items?Recursive=true&Limit=1", &sessions),
            "configured:library".into(),
            targets(),
            0,
        )
    };
    let original = fetch().await.unwrap();
    for failure in ["total", "offset", "repeat", "empty", "failed", "deadline"] {
        state.catalog_snapshots.expire();
        upstreams[0].reset().await;
        state.config.write().await.timeout = 1;
        Mock::given(method("GET")).respond_with(move |request: &wiremock::Request| {
            let start = offset(request);
            if start == 0 {
                return ResponseTemplate::new(200).set_body_json(json!({"Items": [{"Id": "movie-0", "Type": "Movie", "ProviderIds": {"Tmdb": "0"}}], "TotalRecordCount": 2, "StartIndex": 0}));
            }
            if failure == "failed" { return ResponseTemplate::new(503); }
            if failure == "deadline" { return ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(2)); }
            ResponseTemplate::new(200).set_body_json(json!({
                "Items": if failure == "empty" { vec![] } else { vec![json!({"Id": if failure == "repeat" { "movie-0" } else { "movie-1" }, "Type": "Movie"})] },
                "TotalRecordCount": if failure == "total" { 3 } else { 2 },
                "StartIndex": if failure == "offset" { 0 } else { 1 }
            }))
        }).mount(&upstreams[0]).await;
        for _ in 0..2 {
            let response = fetch().await.unwrap();
            assert_eq!(response["TotalRecordCount"], 6, "{failure}");
            assert_eq!(response["Items"].as_array().unwrap().len(), 1);
            assert_eq!(
                response["Items"][0]["MediaSourceCount"], 1,
                "only the healthy source is visible"
            );
        }
        assert_eq!(
            upstreams[0].received_requests().await.unwrap().len(),
            4,
            "failed refresh must be retried"
        );
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_sightings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 12, "{failure}");
        assert_eq!(
            state
                .media_storage
                .copies(&original["Items"][0]["Id"].as_str().unwrap().into(), None)
                .await
                .unwrap()
                .len(),
            2
        );
    }
    upstreams[0].reset().await;
    upstreams[1].reset().await;
    for upstream in &upstreams {
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0})),
            )
            .mount(upstream)
            .await;
    }
    assert_eq!(fetch().await.unwrap()["TotalRecordCount"], 0);
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_sightings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    state.catalog_snapshots.expire();
    for upstream in &upstreams {
        upstream.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(upstream)
            .await;
    }
    assert!(matches!(
        fetch().await.unwrap_err(),
        ApplicationError::Shared(cause) if matches!(cause.as_ref(), ApplicationError::SourcesFailed(_))
    ));
}

#[test]
fn sorting_uses_original_names_then_stable_ids_before_display_labels() {
    use crate::index::postprocessing::FederatedItems;
    use jellyswarrm_catalog::ItemNamePolicy;
    use jellyswarrm_catalog::ResponseShape;
    use jellyswarrm_media::MediaItem;
    let item = |id: &str| {
        serde_json::from_value::<MediaItem>(json!({"Id": id, "Name": "Equal", "Type": "Movie"}))
            .unwrap()
    };
    let items = vec![
        ItemNamePolicy::IncludeServerName.annotate(item("b"), "Alpha"),
        ItemNamePolicy::IncludeServerName.annotate(item("a"), "Zulu"),
    ];
    let response = FederatedItems::from_merged_items(items).into_response(
        &url::Url::parse("http://localhost/Items?SortBy=SortName").unwrap(),
        ResponseShape::Counted,
    );
    let value = serde_json::to_value(response).unwrap();
    assert_eq!(value["Items"][0]["Id"], "a");
    assert_eq!(value["Items"][0]["Name"], "Equal [Zulu]");
}

#[tokio::test]
async fn numbered_episode_versions_keep_ranges_distinct_and_route_same_server_copies() {
    use crate::details::sources::merge_media_detail;
    use crate::details::sources::record_playback_sources;
    use crate::details::sources::DetailMergeContext;
    use crate::handlers::playback::target::PlaybackIntent;
    use crate::servers::storage::Server;
    use jellyswarrm_media::MediaSource;
    let (state, pool, mut sessions, mut upstreams) = setup().await;
    let third = wiremock::MockServer::start().await;
    let row = sqlx::query("INSERT INTO servers (name, url, priority, created_at, updated_at) VALUES ('Third', ?, 100, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) RETURNING *")
        .bind(third.uri()).fetch_one(&pool).await.unwrap();
    let session = sessions[0].0.clone();
    sessions.push((session, Server::from_row(&row).unwrap()));
    upstreams.push(third);
    let owner = |number| format!("{number:032x}");
    let aggregate = "00000000000000000000000000000100";
    for (index, upstream) in upstreams.iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/System/Info/Public"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ServerName": "Backend"})),
            )
            .mount(upstream)
            .await;
        let mut episodes = vec![
            json!({"Id": owner(100), "Type": "Episode", "Name": "Pilot", "SeriesId": "series", "ParentIndexNumber": 1, "IndexNumber": 1, "ProviderIds": {"Tvdb": "42"}}),
            json!({"Id": owner(200), "Type": "Episode", "Name": "Combined", "SeriesId": "series", "ParentIndexNumber": 1, "IndexNumber": 1, "IndexNumberEnd": 2, "ProviderIds": {"Tvdb": "42"}}),
            json!({"Id": owner(300), "Type": "Episode", "Name": "Invalid range", "SeriesId": "series", "ParentIndexNumber": 1, "IndexNumber": 1, "IndexNumberEnd": 0, "ProviderIds": {"Tvdb": "42"}}),
        ];
        if index == 0 {
            let mut copy = episodes[0].clone();
            copy["Id"] = json!(owner(101));
            episodes.push(copy);
        }
        Mock::given(method("GET"))
            .and(path("/Shows/series/Episodes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"TotalRecordCount": episodes.len(), "StartIndex": 0, "Items": episodes}),
            ))
            .mount(upstream)
            .await;
        for number in if index == 0 {
            vec![100, 101]
        } else {
            vec![100]
        } {
            Mock::given(method("GET")).and(path(format!("/Items/{}", owner(number))))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Id": owner(number), "Type": "Episode", "Name": "Pilot", "MediaSources": [{"Id": owner(number + 1000), "Type": "Default"}]}))).mount(upstream).await;
        }
    }
    state.server_storage.check_servers_health().await;
    let member_parent_ids = fixture_member_parent_ids(&state, &sessions, "series").await;
    let targets = sessions
        .iter()
        .map(|(session, server)| CatalogFetchTarget {
            session: session.clone(),
            server: server.clone(),
            parent: Some(crate::index::sources::ResolvedCatalogParent {
                backend: "series".into(),
                member: member_parent_ids[&server.id].clone().into(),
                requested: aggregate.into(),
            }),
        })
        .collect();
    let response = get_aggregate_show_items(
        &state,
        request(&format!("/Shows/{aggregate}/Episodes"), &sessions),
        aggregate.into(),
        targets,
        0,
    )
    .await
    .unwrap();
    let items = response["Items"].as_array().unwrap();
    assert_eq!(
        items.len(),
        5,
        "single, combined, and three unmergeable invalid ranges"
    );
    let single = items
        .iter()
        .find(|item| item["MediaSourceCount"] == 4)
        .unwrap();
    let combined = items
        .iter()
        .find(|item| item["MediaSourceCount"] == 3)
        .unwrap();
    assert_eq!(combined["IndexNumberEnd"], 2);
    let single_id = single["Id"].as_str().unwrap();
    let group = state
        .media_storage
        .get_media_version_group(&single_id.into())
        .await
        .unwrap()
        .unwrap();
    let members = state
        .media_storage
        .get_media_version_members(group.id, None)
        .await
        .unwrap();
    assert_eq!(members.len(), 4);
    let base = members
        .iter()
        .find(|member| {
            member.mapping.server_id == sessions[0].1.id
                && member.mapping.original_media_id == owner(100).into()
        })
        .unwrap();
    let mut detail_request = request(&format!("/Items/{single_id}"), &sessions);
    let mut payload = json!({"Id": base.mapping.virtual_media_id.as_str(), "Type": "Episode", "Name": "Pilot", "MediaSources": []});
    // Use translated source IDs for the base item, as the real detail handler does.
    let source = state
        .media_storage
        .get_or_create_media_mapping(&owner(1100).as_str().into(), &sessions[0].1)
        .await
        .unwrap();
    payload["MediaSources"] = json!([{"Id": source.virtual_media_id.as_str(), "Type": "Default"}]);
    let generation = state
        .media_storage
        .begin_media_reconciliation()
        .await
        .unwrap();
    merge_media_detail(
        &state,
        DetailMergeContext {
            requested_item_id: single_id,
            selected_group: None,
            base_server: &sessions[0].1,
            request: &detail_request,
            source_generation: generation,
        },
        &mut payload,
    )
    .await
    .unwrap();
    assert_eq!(payload["MediaSourceCount"], 4);
    let sibling = members
        .iter()
        .find(|member| member.mapping.original_media_id == owner(101).into())
        .unwrap();
    let selected = state
        .media_storage
        .get_media_mapping_by_original(&owner(1101).as_str().into(), sessions[0].1.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        state
            .media_storage
            .get_media_version_source_route(group.id, &selected.virtual_media_id)
            .await
            .unwrap()
            .unwrap()
            .id,
        sibling.mapping.id
    );
    detail_request
        .http
        .url_mut()
        .set_path(&format!("/Items/{single_id}/PlaybackInfo"));
    let route = PlaybackIntent {
        item: &single_id.into(),
        source: Some(&selected.virtual_media_id),
        binding: None,
    }
    .select(
        &state,
        &detail_request.context,
        detail_request.context.target(sessions[0].1.id).unwrap(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(route.backend.server().id, sessions[0].1.id);
    let member_virtual_id = &route.member.as_ref().unwrap().virtual_media_id;
    assert_eq!(member_virtual_id, &sibling.mapping.virtual_media_id);
    let mut normalized = detail_request.http.try_clone().unwrap();
    *normalized.url_mut() = crate::protocol::url::replace_path_id(
        normalized.url(),
        "Items",
        member_virtual_id.as_str(),
    )
    .unwrap();
    let built = state
        .translation
        .to_backend(&route.backend, &normalized)
        .await
        .unwrap();
    assert_eq!(
        built.url().path(),
        format!("/Items/{}/PlaybackInfo", owner(101))
    );
    let mut sources: Vec<MediaSource> = serde_json::from_value(
        json!([{"Id": selected.virtual_media_id.as_str(), "Type": "Default"}]),
    )
    .unwrap();
    let generation = state
        .media_storage
        .begin_media_reconciliation()
        .await
        .unwrap();
    record_playback_sources(
        &state.media_storage,
        &single_id.into(),
        route.backend.server(),
        &owner(101).as_str().into(),
        generation,
        &mut sources,
    )
    .await
    .unwrap();
    assert_eq!(
        state
            .media_storage
            .get_media_version_source_route(group.id, &selected.virtual_media_id)
            .await
            .unwrap()
            .unwrap()
            .id,
        sibling.mapping.id
    );
}

/// A backend whose listing is far larger than any home-screen row.
async fn mount_large_listing(upstream: &wiremock::MockServer, server: usize) {
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"/Items$"))
        .respond_with(move |request: &wiremock::Request| {
            let start = offset(request);
            let limit = request
                .url
                .query_pairs()
                .find(|(key, _)| key.eq_ignore_ascii_case("Limit"))
                .and_then(|(_, value)| value.parse().ok())
                .unwrap_or(100);
            ResponseTemplate::new(200).set_body_json(json!({
                "Items": (start..start + limit).map(|index| json!({
                    "Id": format!("server-{server}-item-{index}"), "Type": "Movie",
                    "Name": format!("Movie {index:05}"),
                    "ProviderIds": {"Tmdb": format!("{server}-{index}")}
                })).collect::<Vec<_>>(),
                "TotalRecordCount": 0, "StartIndex": start
            }))
        })
        .mount(upstream)
        .await;
}

fn query_value(request: &wiremock::Request, name: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.into_owned())
}

#[tokio::test]
async fn home_screen_rows_fetch_one_bounded_page_per_backend() {
    let (state, _, sessions, upstreams) = setup().await;
    for (index, upstream) in upstreams.iter().enumerate() {
        mount_large_listing(upstream, index).await;
    }
    // The favorites row from the webOS home screen (issue #231).
    let response = get_catalog(
        &state.services,
        request(
            "/Users/viewer/Items?SortBy=SeriesSortName,SortName&SortOrder=Ascending&Filters=IsFavorite&Recursive=true&EnableTotalRecordCount=false&Limit=20&IncludeItemTypes=Movie",
            &sessions,
        ),
    )
    .await
    .unwrap();
    assert_eq!(response["Items"].as_array().unwrap().len(), 20);
    for upstream in &upstreams {
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "a row must not scan the backend");
        assert_eq!(query_value(&requests[0], "Limit").as_deref(), Some("20"));
        assert_eq!(query_value(&requests[0], "StartIndex"), None);
        assert_eq!(
            query_value(&requests[0], "EnableTotalRecordCount").as_deref(),
            Some("false"),
            "keep the client's opt-out of the expensive upstream count"
        );
        assert_eq!(
            query_value(&requests[0], "Filters").as_deref(),
            Some("IsFavorite")
        );
    }
}

#[tokio::test]
async fn random_rows_sample_each_backend_once() {
    let (state, _, sessions, upstreams) = setup().await;
    for (index, upstream) in upstreams.iter().enumerate() {
        mount_large_listing(upstream, index).await;
    }
    // The search suggestions row from jellyfin-web.
    for _ in 0..2 {
        let response = get_catalog(
        &state.services,
        request(
            "/Items?userId=viewer&limit=20&recursive=true&includeItemTypes=Movie&includeItemTypes=Series&sortBy=IsFavoriteOrLiked&sortBy=Random&imageTypeLimit=0&enableTotalRecordCount=false&enableImages=false",
            &sessions,
        ),
    )
    .await
    .unwrap();
        assert_eq!(response["Items"].as_array().unwrap().len(), 20);
    }
    for upstream in &upstreams {
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0]
            .url
            .query_pairs()
            .any(|(key, value)| key.eq_ignore_ascii_case("SortBy") && value == "Random"));
    }
}

#[tokio::test]
async fn rows_serve_available_backends_when_one_fails() {
    let (state, _, sessions, upstreams) = setup().await;
    mount_large_listing(&upstreams[0], 0).await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&upstreams[1])
        .await;
    let fetch = || {
        get_catalog(
            &state.services,
            request(
                "/Items?Recursive=true&EnableTotalRecordCount=false&Limit=12",
                &sessions,
            ),
        )
    };
    let response = fetch().await.unwrap();
    let items = response["Items"].as_array().unwrap();
    assert_eq!(items.len(), 12);
    assert!(items
        .iter()
        .all(|item| item["Name"].as_str().unwrap().starts_with("Movie")));
    let before = all_requests(&upstreams).await;
    fetch().await.unwrap();
    assert!(
        all_requests(&upstreams).await > before,
        "partial rows must retry"
    );
}

#[tokio::test]
async fn rows_fail_only_when_every_backend_fails() {
    let (state, _, sessions, upstreams) = setup().await;
    for upstream in &upstreams {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(upstream)
            .await;
    }
    assert!(get_catalog(
        &state.services,
        request(
            "/Items?Recursive=true&EnableTotalRecordCount=false&Limit=12",
            &sessions,
        ),
    )
    .await
    .is_err());
}

async fn mount_movies(upstream: &wiremock::MockServer, movies: Vec<(String, String)>) {
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"/Items$"))
        .respond_with(move |request: &wiremock::Request| {
            let start = offset(request);
            let limit = query_value(request, "Limit")
                .map(|value| value.parse().unwrap())
                .unwrap_or(movies.len());
            let counted =
                query_value(request, "EnableTotalRecordCount").as_deref() != Some("false");
            ResponseTemplate::new(200).set_body_json(json!({
                "Items": movies.iter().skip(start).take(limit).map(|(id, tmdb)| json!({
                    "Id": id, "Type": "Movie", "Name": format!("Movie {tmdb}"),
                    "ProviderIds": {"Tmdb": tmdb}
                })).collect::<Vec<_>>(),
                "TotalRecordCount": if counted { movies.len() } else { 0 }, "StartIndex": start
            }))
        })
        .mount(upstream)
        .await;
}

const FAVORITES_ROW: &str = "/Users/viewer/Items?SortBy=SeriesSortName,SortName&SortOrder=Ascending&Filters=IsFavorite&Recursive=true&EnableTotalRecordCount=false&Limit=20&IncludeItemTypes=Movie";

#[tokio::test]
async fn rows_without_a_library_collapse_copies_and_stay_full() {
    let (state, _, sessions, upstreams) = setup().await;
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_movies(
            upstream,
            (0..20)
                .map(|index| (format!("server-{server}-{index}"), format!("{index}")))
                .collect(),
        )
        .await;
    }
    let response = get_catalog(&state.services, request(FAVORITES_ROW, &sessions))
        .await
        .unwrap();
    let items = response["Items"].as_array().unwrap();
    assert_eq!(
        items.len(),
        20,
        "every movie exists twice, the row is still full"
    );
    let names = items
        .iter()
        .map(|item| item["Name"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(names.len(), 20, "copies collapse into one item");
    assert!(items.iter().all(|item| item["MediaSourceCount"] == 2));
}

#[tokio::test]
async fn favorites_pages_use_the_same_merged_listing() {
    let (state, _, sessions, upstreams) = setup().await;
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_movies(
            upstream,
            ["A", "B"]
                .map(|id| (format!("{server}-{id}"), id.to_owned()))
                .to_vec(),
        )
        .await;
    }
    let row = "/Items?SortBy=SortName&Filters=IsFavorite&EnableTotalRecordCount=false&Limit=1";
    for (start, name) in [(0, "Movie A"), (1, "Movie B")] {
        let page = get_catalog(
            &state.services,
            request(&format!("{row}&StartIndex={start}"), &sessions),
        )
        .await
        .unwrap();
        let items = page["Items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["Name"], name);
        assert_eq!(items[0]["MediaSourceCount"], 2);
    }
    let end = get_catalog(
        &state.services,
        request(&format!("{row}&StartIndex=2"), &sessions),
    )
    .await
    .unwrap();
    assert!(end["Items"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn rows_with_backend_only_sorts_take_items_from_every_backend() {
    let (state, _, sessions, upstreams) = setup().await;
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_movies(
            upstream,
            (0..20)
                .map(|index| {
                    (
                        format!("server-{server}-{index}"),
                        format!("{server}-{index}"),
                    )
                })
                .collect(),
        )
        .await;
    }
    // SeriesSortName is ranked by the backends, not the proxy.
    let response = get_catalog(&state.services, request(FAVORITES_ROW, &sessions))
        .await
        .unwrap();
    let items = response["Items"].as_array().unwrap();
    assert_eq!(items.len(), 20);
    for server in 0..2 {
        assert_eq!(
            items
                .iter()
                .filter(|item| item["Name"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("Movie {server}-")))
                .count(),
            10,
            "server {server}"
        );
    }
}

/// A counted listing of `total` movies that returns at most `cap` per page.
async fn mount_counted_listing(
    upstream: &wiremock::MockServer,
    server: usize,
    total: usize,
    cap: usize,
    delay: std::time::Duration,
    arrivals: Arc<Mutex<Vec<(usize, std::time::Instant)>>>,
) {
    Mock::given(method("GET"))
        .and(path("/Items"))
        .respond_with(move |request: &wiremock::Request| {
            let start = offset(request);
            arrivals
                .lock()
                .unwrap()
                .push((start, std::time::Instant::now()));
            let limit = query_value(request, "Limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(total);
            let end = total.min(start + limit.min(cap));
            ResponseTemplate::new(200)
                .set_delay(delay)
                .set_body_json(json!({
                    "Items": (start..end).map(|index| json!({
                        "Id": format!("server-{server}-item-{index}"), "Type": "Movie",
                        "Name": format!("Movie {index:05}"),
                    })).collect::<Vec<_>>(),
                    "TotalRecordCount": total, "StartIndex": start
                }))
        })
        .mount(upstream)
        .await;
}

fn upstream_offsets(requests: &[wiremock::Request]) -> Vec<usize> {
    let mut offsets = requests.iter().map(offset).collect::<Vec<_>>();
    offsets.sort_unstable();
    offsets
}

#[tokio::test]
async fn full_scans_fetch_large_pages_several_at_a_time() {
    let (state, _, sessions, upstreams) = setup().await;
    let delay = std::time::Duration::from_secs(1);
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_counted_listing(upstream, server, 2_300, usize::MAX, delay, arrivals.clone()).await;
    }
    let response = get_catalog(
        &state.services,
        request("/Items?Recursive=true&Limit=10", &sessions),
    )
    .await
    .unwrap();
    assert_eq!(response["TotalRecordCount"], 4_600);
    // One page to learn the total, then the remaining four together: they
    // all arrive before the first of them could have been answered.
    let continuations = arrivals
        .lock()
        .unwrap()
        .iter()
        .filter(|(start, _)| *start > 0)
        .map(|(_, at)| *at)
        .collect::<Vec<_>>();
    let first = continuations.iter().min().unwrap();
    let last = continuations.iter().max().unwrap();
    assert!(
        last.duration_since(*first) < delay,
        "continuation pages were fetched one after another"
    );
    for upstream in &upstreams {
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(
            upstream_offsets(&requests),
            vec![0, 500, 1_000, 1_500, 2_000]
        );
        assert!(requests
            .iter()
            .all(|request| query_value(request, "Limit").as_deref() == Some("500")));
    }
}

#[tokio::test]
async fn compact_scan_releases_staged_records_after_a_failed_continuation() {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    let (state, _, sessions, upstreams) = setup().await;
    let saw_staged_items = Arc::new(AtomicBool::new(false));
    let snapshots = Arc::clone(&state.catalog_snapshots);
    let saw_staged = Arc::clone(&saw_staged_items);
    Mock::given(method("GET"))
        .and(path("/Items"))
        .respond_with(move |request: &wiremock::Request| {
            if offset(request) == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": [{"Id": "staged-only", "Type": "Movie"}],
                    "StartIndex": 0,
                    "TotalRecordCount": 2
                }))
            } else {
                saw_staged.store(snapshots.store_stats().records > 0, Ordering::Relaxed);
                ResponseTemplate::new(503)
            }
        })
        .mount(&upstreams[0])
        .await;
    Mock::given(method("GET"))
        .and(path("/Items"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items": [],
            "StartIndex": 0,
            "TotalRecordCount": 0
        })))
        .mount(&upstreams[1])
        .await;

    let response = get_catalog(
        &state.services,
        request("/Items?Recursive=true&Limit=10", &sessions),
    )
    .await
    .unwrap();
    assert_eq!(response["Items"], json!([]));
    assert_eq!(response["TotalRecordCount"], 0);
    assert!(saw_staged_items.load(Ordering::Relaxed));
    assert_eq!(state.catalog_snapshots.store_stats().records, 0);
}

#[tokio::test]
async fn full_scans_resume_after_a_short_page_without_gaps_or_duplicates() {
    let (state, _, sessions, upstreams) = setup().await;
    for (server, upstream) in upstreams.iter().enumerate() {
        // The backend caps every page at 300 items, below the requested 500.
        mount_counted_listing(
            upstream,
            server,
            1_000,
            300,
            Default::default(),
            Default::default(),
        )
        .await;
    }
    let response = get_catalog(
        &state.services,
        request("/Items?Recursive=true&Limit=2000", &sessions),
    )
    .await
    .unwrap();
    let items = response["Items"].as_array().unwrap();
    assert_eq!(response["TotalRecordCount"], 2_000);
    assert_eq!(
        items
            .iter()
            .map(|item| item["Id"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        2_000
    );
    for upstream in &upstreams {
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(upstream_offsets(&requests), vec![0, 300, 600, 900]);
    }
}

/// Run explicitly when changing scan or snapshot performance.
#[tokio::test]
#[ignore = "scans two 22,000-episode catalogs"]
async fn large_episode_catalog_reuses_snapshot_for_deep_pages() {
    let (state, _, sessions, upstreams) = setup().await;
    for (server, upstream) in upstreams.iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .respond_with(move |req: &wiremock::Request| {
                let start = offset(req);
                let limit: usize = query_value(req, "Limit").unwrap().parse().unwrap();
                let items = (start..22_000.min(start + limit))
                    .map(|index| {
                        json!({
                            "Id": format!("{:032x}", 1 + server * 22_000 + index),
                            "Type": "Episode",
                            "ProviderIds": {"Tvdb": (index + 1).to_string()},
                            "Name": format!("Episode {index:05}"),
                            "Overview": "description ".repeat(40),
                            "IndexNumber": index + 1,
                            "ParentIndexNumber": 1
                        })
                    })
                    .collect::<Vec<_>>();
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": items, "TotalRecordCount": 22_000, "StartIndex": start
                }))
            })
            .mount(upstream)
            .await;
    }
    for merged in [false, true] {
        let total = if merged { 22_000 } else { 44_000 };
        let copies = if merged { 1 } else { 2 };
        for start in [0, total - 10, total / 2, total] {
            let url = format!("/Items?Recursive=true&IncludeItemTypes=Episode&SortBy=SortName&Limit=10&StartIndex={start}");
            let request = request(&url, &sessions);
            let began = std::time::Instant::now();
            let page = if merged {
                let targets = sessions
                    .iter()
                    .map(|(session, server)| CatalogFetchTarget {
                        session: session.clone(),
                        server: server.clone(),
                        parent: None,
                    })
                    .collect();
                get_virtual_library_items(
                    &state.services,
                    request,
                    "configured:episodes".into(),
                    targets,
                    0,
                )
                .await
            } else {
                get_catalog(&state.services, request).await
            }
            .unwrap();
            eprintln!(
                "merged={merged}, offset={start}, elapsed={:?}",
                began.elapsed()
            );
            assert_eq!(page["TotalRecordCount"], total);
            assert_eq!(page["StartIndex"], start);
            let items = page["Items"].as_array().unwrap();
            assert_eq!(items.len(), if start == total { 0 } else { 10 });
            for (i, item) in items.iter().enumerate() {
                assert_eq!(item["IndexNumber"], (start + i) / copies + 1);
            }
            for upstream in &upstreams {
                let scans = if merged { 2 } else { 1 };
                let expected = (0..22_000)
                    .step_by(500)
                    .flat_map(|n| std::iter::repeat_n(n, scans))
                    .collect::<Vec<_>>();
                assert_eq!(
                    upstream_offsets(&upstream.received_requests().await.unwrap()),
                    expected
                );
            }
        }
    }
}

/// Two movies per backend whose watched state follows `played`. Batch `Ids`
/// lookups return only the requested movies.
async fn mount_watchable(
    upstream: &wiremock::MockServer,
    server: usize,
    played: Arc<std::sync::atomic::AtomicBool>,
) {
    mount_watchable_movies(upstream, server, 2, None, played).await;
}

/// `count` movies on one backend. With `shared`, every backend's movie N has
/// the same TMDB ID, so the copies are merged.
async fn mount_watchable_movies(
    upstream: &wiremock::MockServer,
    server: usize,
    count: usize,
    shared: Option<()>,
    played: Arc<std::sync::atomic::AtomicBool>,
) {
    Mock::given(method("GET"))
        .and(path("/Items"))
        .respond_with(move |request: &wiremock::Request| {
            let ids = query_value(request, "Ids");
            let played = played.load(std::sync::atomic::Ordering::SeqCst);
            let items = (0..count)
                .map(|index| (index, format!("server-{server}-movie-{index}")))
                .filter(|(_, id)| ids.as_ref().is_none_or(|ids| ids.split(',').any(|wanted| wanted == id)))
                .map(|(index, id)| json!({
                    "Id": id, "Type": "Movie",
                    "Name": shared.map_or_else(|| id.clone(), |()| format!("Movie {index}")),
                    "ProviderIds": if shared.is_some() { json!({"Tmdb": index.to_string()}) } else { json!({}) },
                    "UserData": {"Played": played, "Key": id, "ItemId": id, "PlaybackPositionTicks": 0, "PlayCount": 0, "IsFavorite": false}
                }))
                .collect::<Vec<_>>();
            ResponseTemplate::new(200).set_body_json(json!({
                "TotalRecordCount": items.len(), "StartIndex": offset(request), "Items": items
            }))
        })
        .mount(upstream)
        .await;
}

async fn listing_scans(upstreams: &[wiremock::MockServer]) -> usize {
    let mut scans = 0;
    for upstream in upstreams {
        scans += upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| query_value(request, "Ids").is_none())
            .count();
    }
    scans
}

#[tokio::test]
async fn watched_changes_refresh_the_page_instead_of_rescanning_the_library() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable(upstream, server, played.clone()).await;
    }
    let listing = || {
        get_catalog(
            &state.services,
            request("/Items?Recursive=true&Limit=10", &sessions),
        )
    };
    let watched = |response: &serde_json::Value| {
        response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["UserData"]["Played"].as_bool().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(watched(&listing().await.unwrap()), vec![false; 4]);
    let scans = listing_scans(&upstreams).await;

    played.store(true, std::sync::atomic::Ordering::SeqCst);
    state.catalog_snapshots.user_data_changed("viewer");
    assert_eq!(watched(&listing().await.unwrap()), vec![true; 4]);
    assert_eq!(
        listing_scans(&upstreams).await,
        scans,
        "inventory is reused"
    );

    // Any other write discards the cached listing.
    state.catalog_snapshots.invalidate_viewer("viewer");
    listing().await.unwrap();
    assert!(listing_scans(&upstreams).await > scans);
}

#[tokio::test]
async fn listings_filtered_by_watched_state_are_rebuilt_after_watched_changes() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable(upstream, server, played.clone()).await;
    }
    let unwatched = || {
        get_catalog(
            &state.services,
            request(
                "/Items?Recursive=true&Filters=IsUnplayed&Limit=10",
                &sessions,
            ),
        )
    };
    unwatched().await.unwrap();
    let scans = listing_scans(&upstreams).await;
    unwatched().await.unwrap();
    assert_eq!(
        listing_scans(&upstreams).await,
        scans,
        "cached while unchanged"
    );
    state.catalog_snapshots.user_data_changed("viewer");
    unwatched().await.unwrap();
    assert!(
        listing_scans(&upstreams).await > scans,
        "membership may have changed"
    );
}

#[tokio::test]
async fn stale_listings_are_answered_at_once_and_rebuilt_in_the_background() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable(upstream, server, played.clone()).await;
    }
    let listing = || {
        get_catalog(
            &state.services,
            request("/Items?Recursive=true&Limit=10", &sessions),
        )
    };
    let first = listing().await.unwrap();
    let scans = listing_scans(&upstreams).await;
    state.catalog_snapshots.age();
    assert_eq!(
        listing().await.unwrap(),
        first,
        "the stale listing is served"
    );
    state.catalog_snapshots.settle().await;
    assert!(
        listing_scans(&upstreams).await > scans,
        "and rebuilt behind it"
    );
    let rescanned = listing_scans(&upstreams).await;
    listing().await.unwrap();
    assert_eq!(
        listing_scans(&upstreams).await,
        rescanned,
        "the rebuild is fresh"
    );
}

fn watched(response: &serde_json::Value) -> Vec<bool> {
    response["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["UserData"]["Played"].as_bool().unwrap())
        .collect()
}

#[tokio::test]
async fn watched_changes_refresh_merged_copies() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable_movies(upstream, server, 2, Some(()), played.clone()).await;
    }
    let listing = || {
        let targets = sessions
            .iter()
            .map(
                |(session, server)| crate::index::sources::CatalogFetchTarget {
                    session: session.clone(),
                    server: server.clone(),
                    parent: None,
                },
            )
            .collect();
        get_virtual_library_items(
            &state.services,
            request("/Items?Recursive=true&Limit=10", &sessions),
            "configured:movies".into(),
            targets,
            0,
        )
    };
    let first = listing().await.unwrap();
    assert_eq!(watched(&first), vec![false; 2], "copies are merged");
    let scans = listing_scans(&upstreams).await;

    played.store(true, std::sync::atomic::Ordering::SeqCst);
    state.catalog_snapshots.user_data_changed("viewer");
    assert_eq!(watched(&listing().await.unwrap()), vec![true; 2]);
    assert_eq!(
        listing_scans(&upstreams).await,
        scans,
        "inventory is reused"
    );
}

#[tokio::test]
async fn unlimited_listings_are_rebuilt_after_watched_changes() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable(upstream, server, played.clone()).await;
    }
    let everything = || get_catalog(&state.services, request("/Items?Recursive=true", &sessions));
    everything().await.unwrap();
    let scans = listing_scans(&upstreams).await;
    played.store(true, std::sync::atomic::Ordering::SeqCst);
    state.catalog_snapshots.user_data_changed("viewer");
    assert_eq!(watched(&everything().await.unwrap()), vec![true; 4]);
    assert!(
        listing_scans(&upstreams).await > scans,
        "a whole library is not refreshed by ID"
    );
}

#[tokio::test]
async fn large_pages_refresh_user_data_in_bounded_lookups() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    mount_watchable_movies(&upstreams[0], 0, 250, None, played.clone()).await;
    mount_watchable_movies(&upstreams[1], 1, 0, None, played.clone()).await;
    let listing = || {
        get_catalog(
            &state.services,
            request("/Items?Recursive=true&Limit=300", &sessions),
        )
    };
    listing().await.unwrap();
    played.store(true, std::sync::atomic::Ordering::SeqCst);
    state.catalog_snapshots.user_data_changed("viewer");
    assert_eq!(watched(&listing().await.unwrap()), vec![true; 250]);
    let lookups = upstreams[0]
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|request| query_value(&request, "Ids"))
        .map(|ids| ids.split(',').count())
        .collect::<Vec<_>>();
    assert_eq!(lookups.iter().sum::<usize>(), 250);
    assert!(lookups.iter().all(|&ids| ids <= 100), "{lookups:?}");
}

#[tokio::test]
async fn a_single_short_page_does_not_shrink_the_rest_of_the_scan() {
    let (state, _, sessions, upstreams) = setup().await;
    for (server, upstream) in upstreams.iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .respond_with(move |request: &wiremock::Request| {
                let start = offset(request);
                let limit: usize = query_value(request, "Limit").unwrap().parse().unwrap();
                // One page comes back short; every other page is full.
                let end = 2_300.min(start + if start == 500 { 200 } else { limit });
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": (start..end).map(|index| json!({
                        "Id": format!("server-{server}-item-{index}"), "Type": "Movie",
                        "Name": format!("Movie {index:05}"),
                    })).collect::<Vec<_>>(),
                    "TotalRecordCount": 2_300, "StartIndex": start
                }))
            })
            .mount(upstream)
            .await;
    }
    let response = get_catalog(
        &state.services,
        request("/Items?Recursive=true&Limit=10", &sessions),
    )
    .await
    .unwrap();
    assert_eq!(response["TotalRecordCount"], 4_600);
    for upstream in &upstreams {
        let requests = upstream.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|request| query_value(request, "Limit").as_deref() == Some("500")),
            "{:?}",
            requests
                .iter()
                .map(|request| query_value(request, "Limit"))
                .collect::<Vec<_>>()
        );
        // The pages fetched alongside the short one are discarded, the next
        // page is probed alone, and batching resumes from there.
        assert_eq!(
            upstream_offsets(&requests),
            vec![0, 500, 700, 1_000, 1_200, 1_500, 1_700, 2_000, 2_200]
        );
    }
}

fn user_data_lookups(requests: &[wiremock::Request]) -> usize {
    requests
        .iter()
        .filter(|request| query_value(request, "Ids").is_some())
        .count()
}

#[tokio::test]
async fn small_and_large_pages_share_one_snapshot() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable(upstream, server, played.clone()).await;
    }
    let page = |query: &'static str| get_catalog(&state.services, request(query, &sessions));
    page("/Items?Recursive=true&Limit=10").await.unwrap();
    let scans = listing_scans(&upstreams).await;
    page("/Items?Recursive=true&Limit=500").await.unwrap();
    page("/Items?Recursive=true").await.unwrap();
    assert_eq!(listing_scans(&upstreams).await, scans, "one snapshot");

    // A page too large to refresh by ID waits for a rebuild, which then
    // serves the small pages too.
    played.store(true, std::sync::atomic::Ordering::SeqCst);
    state.catalog_snapshots.user_data_changed("viewer");
    assert_eq!(
        watched(&page("/Items?Recursive=true").await.unwrap()),
        vec![true; 4]
    );
    let rebuilt = listing_scans(&upstreams).await;
    assert!(rebuilt > scans);
    assert_eq!(
        watched(&page("/Items?Recursive=true&Limit=10").await.unwrap()),
        vec![true; 4]
    );
    assert_eq!(listing_scans(&upstreams).await, rebuilt);
    for upstream in &upstreams {
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(user_data_lookups(&requests), 0, "the rebuild is current");
    }
}

#[tokio::test]
async fn incomplete_progress_refresh_is_retried_on_the_next_page_view() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable(upstream, server, played.clone()).await;
    }
    let listing = || {
        get_catalog(
            &state.services,
            request("/Items?Recursive=true&Limit=10", &sessions),
        )
    };
    assert_eq!(watched(&listing().await.unwrap()), vec![false; 4]);
    played.store(true, std::sync::atomic::Ordering::SeqCst);
    state.catalog_snapshots.user_data_changed("viewer");
    Mock::given(method("GET"))
        .and(path("/Items"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"Items": [], "TotalRecordCount": 0})),
        )
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&upstreams[0])
        .await;
    let partial = watched(&listing().await.unwrap());
    assert!(partial.contains(&false));
    assert!(partial.contains(&true));
    assert_eq!(watched(&listing().await.unwrap()), vec![true; 4]);
}

#[tokio::test]
async fn refreshed_user_data_is_remembered_until_the_next_change() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable(upstream, server, played.clone()).await;
    }
    let listing = || {
        get_catalog(
            &state.services,
            request("/Items?Recursive=true&Limit=10", &sessions),
        )
    };
    let lookups = || async {
        let mut lookups = 0;
        for upstream in &upstreams {
            lookups += user_data_lookups(&upstream.received_requests().await.unwrap());
        }
        lookups
    };
    listing().await.unwrap();
    played.store(true, std::sync::atomic::Ordering::SeqCst);
    state.catalog_snapshots.user_data_changed("viewer");
    assert_eq!(watched(&listing().await.unwrap()), vec![true; 4]);
    let refreshed = lookups().await;
    assert!(refreshed > 0);
    assert_eq!(watched(&listing().await.unwrap()), vec![true; 4]);
    assert_eq!(lookups().await, refreshed, "remembered");

    played.store(false, std::sync::atomic::Ordering::SeqCst);
    state.catalog_snapshots.user_data_changed("viewer");
    assert_eq!(watched(&listing().await.unwrap()), vec![false; 4]);
    assert!(
        lookups().await > refreshed,
        "refreshed again after a change"
    );
}

#[tokio::test]
async fn bounded_rows_reuse_the_listing_snapshot() {
    let (state, _, sessions, upstreams) = setup().await;
    let played = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_watchable(upstream, server, played.clone()).await;
    }
    let page = |query: &'static str| get_catalog(&state.services, request(query, &sessions));
    let ids = |response: &serde_json::Value| {
        response["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let row = "/Items?Recursive=true&SortBy=SortName&EnableTotalRecordCount=false&Limit=2";
    let second = page(
        "/Items?Recursive=true&SortBy=SortName&EnableTotalRecordCount=false&Limit=2&StartIndex=2",
    )
    .await
    .unwrap();
    let before = all_requests(&upstreams).await;
    let first = page(row).await.unwrap();
    assert_eq!(
        all_requests(&upstreams).await,
        before,
        "served from the snapshot"
    );
    let mut all = ids(&first);
    all.extend(ids(&second));
    let unique = all.iter().collect::<std::collections::BTreeSet<_>>();
    assert_eq!((all.len(), unique.len()), (4, 4), "{all:?}");

    // Without an inventory the row is fetched once and cached independently.
    state.catalog_snapshots.expire();
    let before = all_requests(&upstreams).await;
    assert_eq!(ids(&page(row).await.unwrap()), ids(&first));
    assert!(all_requests(&upstreams).await > before);
    state.catalog_snapshots.settle().await;
    let before = all_requests(&upstreams).await;
    assert_eq!(ids(&page(row).await.unwrap()), ids(&first));
    assert_eq!(all_requests(&upstreams).await, before);
    let larger = page("/Items?Recursive=true&SortBy=SortName&EnableTotalRecordCount=false&Limit=3")
        .await
        .unwrap();
    assert_eq!(ids(&larger).len(), 3);
    assert_eq!(all_requests(&upstreams).await, before + 2);
    let later = page(
        "/Items?Recursive=true&SortBy=SortName&EnableTotalRecordCount=false&Limit=2&StartIndex=2",
    )
    .await
    .unwrap();
    assert_eq!(ids(&later), ids(&second));
    assert!(
        all_requests(&upstreams).await > before + 2,
        "a row cannot supply later pages"
    );
}

#[tokio::test]
async fn simultaneous_home_rows_share_work_and_writes_invalidate_the_window() {
    let (state, _, sessions, upstreams) = setup().await;
    for (index, upstream) in upstreams.iter().enumerate() {
        mount_large_listing(upstream, index).await;
    }
    let row = || {
        get_catalog(
            &state.services,
            request(
                "/Items?Filters=IsFavorite&Recursive=true&EnableTotalRecordCount=false&Limit=20",
                &sessions,
            ),
        )
    };
    let (left, right) = tokio::join!(row(), row());
    assert_eq!(left.unwrap(), right.unwrap());
    assert_eq!(all_requests(&upstreams).await, 2);
    state.catalog_snapshots.user_data_changed("viewer");
    row().await.unwrap();
    assert_eq!(all_requests(&upstreams).await, 4);
}

#[tokio::test]
async fn next_up_and_resume_page_the_same_scan_across_window_sizes() {
    for endpoint in ["/Shows/NextUp", "/UserItems/Resume"] {
        let (state, _, sessions, upstreams) = setup().await;
        state.config.write().await.deduplicate_media = false;
        for (index, upstream) in upstreams.iter().enumerate() {
            Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": (0..3).map(|i| json!({"Id":format!("{index}-{i}"), "Type":"Episode", "Name":"First scan"})).collect::<Vec<_>>(),
                "TotalRecordCount":3,"StartIndex":0
            }))).up_to_n_times(1).mount(upstream).await;
        }
        let first = get_catalog(
            &state.services,
            request(&format!("{endpoint}?Limit=1"), &sessions),
        )
        .await
        .unwrap();
        assert_eq!(first["Items"].as_array().unwrap().len(), 1);
        assert_eq!(first["TotalRecordCount"], 6);
        // Only a cached page can succeed. Both backends now return 404.
        let second = get_catalog(
            &state.services,
            request(&format!("{endpoint}?StartIndex=2&Limit=3"), &sessions),
        )
        .await
        .unwrap();
        assert_eq!(second["StartIndex"], 2);
        assert_eq!(second["Items"].as_array().unwrap().len(), 3);
        assert!(second["Items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["Id"] != first["Items"][0]["Id"]));
        state.catalog_snapshots.settle().await;
        assert_eq!(all_requests(&upstreams).await, 2, "fresh feed is local");
        state.catalog_snapshots.user_data_changed("viewer");
        assert!(get_catalog(&state.services, request(endpoint, &sessions))
            .await
            .is_err());
        assert_eq!(
            all_requests(&upstreams).await,
            4,
            "playback invalidates the feed"
        );
    }
}

fn names(page: &serde_json::Value) -> Vec<&str> {
    page["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Name"].as_str().unwrap())
        .collect()
}

/// A home row needs only the first page of each backend: one request each.
/// Resume stays a Resume request, and recommendations keep each backend's
/// order.
#[tokio::test]
async fn home_feeds_ask_each_backend_for_its_first_page_only() {
    for merged in [false, true] {
        for (endpoint, expected) in [
            ("/Shows/NextUp", ["0-0", "1-0"]),
            ("/UserItems/Resume", ["1-0", "0-0"]),
            ("/LiveTv/Programs/Recommended", ["0-0", "1-0"]),
        ] {
            let (state, _, sessions, upstreams) = setup().await;
            {
                let mut config = state.config.write().await;
                config.deduplicate_media = merged;
                config.include_server_name_in_media = false;
            }
            for (index, upstream) in upstreams.iter().enumerate() {
                Mock::given(method("GET"))
                    .and(path(endpoint))
                    .respond_with(move |_: &wiremock::Request| {
                        ResponseTemplate::new(200).set_body_json(json!({
                        "Items": (0..2).map(|i| {
                            let id = format!("{index}-{i}");
                            json!({"Id": id, "Name": id, "Type": "Episode", "UserData": {
                                "PlaybackPositionTicks": 1, "PlayCount": 0, "Played": false,
                                "IsFavorite": false, "Key": id, "ItemId": id,
                                "LastPlayedDate": format!("2026-03-{:02}T0{index}:00:00Z", 20 - i)
                            }})
                        }).collect::<Vec<_>>(),
                        "TotalRecordCount": 5000, "StartIndex": 0
                    }))
                    })
                    .mount(upstream)
                    .await;
            }
            let page = get_catalog(
                &state.services,
                request(
                    &format!("{endpoint}?Limit=2&EnableTotalRecordCount=false"),
                    &sessions,
                ),
            )
            .await
            .unwrap();
            assert_eq!(names(&page), expected, "{endpoint}");
            for upstream in &upstreams {
                let requests = upstream.received_requests().await.unwrap();
                assert_eq!(requests.len(), 1, "{endpoint}");
                assert_eq!(requests[0].url.path(), endpoint);
                let query = |name: &str| {
                    requests[0]
                        .url
                        .query_pairs()
                        .find(|(key, _)| key.eq_ignore_ascii_case(name))
                        .map(|(_, value)| value.into_owned())
                };
                assert_eq!(query("Limit").as_deref(), Some("2"), "{endpoint}");
                assert_eq!(query("StartIndex").as_deref().unwrap_or("0"), "0");
            }
        }
    }
}

#[tokio::test]
async fn slow_feed_refresh_finishes_after_the_reader_gets_the_previous_page() {
    use std::time::Duration;
    let (state, _, sessions, upstreams) = setup().await;
    state.config.write().await.deduplicate_media = false;
    state.config.write().await.include_server_name_in_media = false;
    for (index, upstream) in upstreams.iter().enumerate() {
        for version in ["old", "new"] {
            let response = ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": index.to_string(), "Name": format!("{version}-{index}"), "Type": "Episode"}],
                "TotalRecordCount": 1, "StartIndex": 0
            }));
            let delay = if version == "new" && index == 1 { 7 } else { 0 };
            Mock::given(path("/Shows/NextUp"))
                .respond_with(response.set_delay(Duration::from_secs(delay)))
                .up_to_n_times(1)
                .mount(upstream)
                .await;
        }
    }
    let read = || {
        get_catalog(
            &state.services,
            request(
                "/Shows/NextUp?Limit=2&EnableTotalRecordCount=false",
                &sessions,
            ),
        )
    };
    assert_eq!(names(&read().await.unwrap()), ["old-0", "old-1"]);
    state.catalog_snapshots.user_data_changed("viewer");
    let previous = tokio::time::timeout(Duration::from_secs(6), read())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(names(&previous), ["old-0", "old-1"]);
    state.catalog_snapshots.settle().await;
    assert_eq!(names(&read().await.unwrap()), ["new-0", "new-1"]);
    assert_eq!(all_requests(&upstreams).await, 4);
}

/// With nothing cached, the row shows the backends that answered. Slow
/// requests go on, and the next read uses their answers.
#[tokio::test]
async fn a_cold_feed_uses_a_late_answer_on_the_next_read() {
    use std::time::Duration;
    // Backends that are all slow must not take turns in the row.
    for delays in [[0, 7], [6, 7]] {
        let (state, _, sessions, upstreams) = setup().await;
        state.config.write().await.deduplicate_media = false;
        state.config.write().await.include_server_name_in_media = false;
        for (index, upstream) in upstreams.iter().enumerate() {
            Mock::given(path("/Shows/NextUp"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({
                            "Items": [{"Id": index.to_string(), "Name": index.to_string(), "Type": "Episode"}],
                            "TotalRecordCount": 1, "StartIndex": 0
                        }))
                        .set_delay(Duration::from_secs(delays[index])),
                )
                .mount(upstream)
                .await;
        }
        let read = || {
            get_catalog(
                &state.services,
                request(
                    "/Shows/NextUp?Limit=2&EnableTotalRecordCount=false",
                    &sessions,
                ),
            )
        };
        assert_eq!(names(&read().await.unwrap()), ["0"]);
        // The second read completes the row and the third finds it cached.
        for _ in 0..2 {
            assert_eq!(names(&read().await.unwrap()), ["0", "1"]);
        }
        assert_eq!(all_requests(&upstreams).await, 2);
    }
}

#[tokio::test]
async fn merged_resume_checks_a_known_copy_finished_elsewhere() {
    use wiremock::matchers::query_param;
    let (state, _, sessions, upstreams) = setup().await;
    let movie = |played: bool, day: u8| {
        json!({"Id":"movie", "Name":"Movie", "Type":"Movie", "MediaType":"Video",
        "ProviderIds":{"Tmdb":"7"}, "UserData":{
            "PlaybackPositionTicks": if played {0} else {100}, "Played":played, "PlayCount":i32::from(played),
            "IsFavorite":false,"Key":"movie","ItemId":"movie","LastPlayedDate":format!("2026-03-{day:02}T00:00:00Z")}})
    };
    let page = |items: Vec<serde_json::Value>| {
        ResponseTemplate::new(200).set_body_json(json!({
        "Items":items, "TotalRecordCount":items.len(),"StartIndex":0}))
    };
    for upstream in &upstreams {
        Mock::given(path("/Items"))
            .and(query_param("Recursive", "true"))
            .respond_with(page(vec![movie(false, 1)]))
            .expect(1)
            .mount(upstream)
            .await;
    }
    let inventory = request("/Items?Recursive=true&Limit=1", &sessions);
    let query = inventory.catalog_query();
    get_listing(&state.services, inventory, query, true)
        .await
        .unwrap();
    state.catalog_snapshots.user_data_changed("viewer");
    Mock::given(path("/UserItems/Resume"))
        .respond_with(page(vec![movie(false, 2)]))
        .mount(&upstreams[0])
        .await;
    Mock::given(path("/UserItems/Resume"))
        .respond_with(page(vec![]))
        .mount(&upstreams[1])
        .await;
    Mock::given(path("/Items"))
        .and(query_param("Ids", "movie"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&upstreams[1])
        .await;
    Mock::given(path("/Items"))
        .and(query_param("Ids", "movie"))
        .respond_with(page(vec![movie(true, 3)]))
        .expect(1)
        .mount(&upstreams[1])
        .await;
    let read = || {
        get_catalog(
            &state.services,
            request(
                "/UserItems/Resume?Limit=12&EnableTotalRecordCount=false&Fields=Overview",
                &sessions,
            ),
        )
    };
    assert_eq!(read().await.unwrap()["Items"].as_array().unwrap().len(), 1);
    assert_eq!(read().await.unwrap()["Items"], json!([]));
    let requests = upstreams[1].received_requests().await.unwrap();
    let lookup = requests
        .iter()
        .rfind(|request| request.url.path() == "/Items")
        .unwrap();
    assert!(lookup.url.query().unwrap().contains("Overview"));

    // The copy is gone since the last inventory. That is an answer too.
    state.catalog_snapshots.user_data_changed("viewer");
    Mock::given(path("/Items"))
        .and(query_param("Ids", "movie"))
        .respond_with(page(vec![]))
        .expect(1)
        .with_priority(1)
        .mount(&upstreams[1])
        .await;
    for _ in 0..2 {
        assert_eq!(read().await.unwrap()["Items"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn merged_next_up_checks_a_known_series_outside_the_other_page() {
    use wiremock::matchers::query_param;
    let (state, _, sessions, upstreams) = setup().await;
    let page = |items: Vec<serde_json::Value>| {
        ResponseTemplate::new(200).set_body_json(json!({
        "Items":items, "TotalRecordCount":items.len(),"StartIndex":0}))
    };
    for upstream in &upstreams {
        Mock::given(path("/Items"))
            .and(query_param("Recursive", "true"))
            .respond_with(page(vec![
                json!({"Id":"series","Type":"Series","Name":"Show","ProviderIds":{"Tvdb":"42"}}),
            ]))
            .expect(1)
            .mount(upstream)
            .await;
    }
    let inventory = request("/Items?Recursive=true&Limit=1", &sessions);
    let query = inventory.catalog_query();
    get_listing(&state.services, inventory, query, true)
        .await
        .unwrap();
    state.catalog_snapshots.user_data_changed("viewer");
    let episode = |n: u8| {
        json!({"Id":format!("episode-{n}"),"Type":"Episode","Name":format!("Episode {n}"),
        "SeriesId":"series","ParentIndexNumber":1,"IndexNumber":n})
    };
    Mock::given(path("/Shows/NextUp"))
        .respond_with(page(vec![episode(3)]))
        .expect(1)
        .mount(&upstreams[0])
        .await;
    Mock::given(path("/Shows/NextUp"))
        .and(query_param("SeriesId", "series"))
        .and(query_param("Limit", "1"))
        .respond_with(page(vec![episode(8)]))
        .expect(1)
        .mount(&upstreams[1])
        .await;
    Mock::given(path("/Shows/NextUp"))
        .respond_with(page(vec![
            json!({"Id":"other","Name":"Other","Type":"Episode"}),
        ]))
        .expect(1)
        .mount(&upstreams[1])
        .await;
    let row = get_catalog(
        &state.services,
        request(
            "/Shows/NextUp?Limit=1&EnableTotalRecordCount=false",
            &sessions,
        ),
    )
    .await
    .unwrap();
    assert_eq!(row["Items"][0]["IndexNumber"], 8);
}

async fn all_requests(upstreams: &[wiremock::MockServer]) -> usize {
    let mut count = 0;
    for upstream in upstreams {
        count += upstream.received_requests().await.unwrap().len();
    }
    count
}

/// Time the catalog service with two local Jellyfin stand-ins. Force a new
/// Next Up and library root merge each round, then measure a warm favorites row.
#[tokio::test]
#[ignore = "home page benchmark; run in release with --nocapture"]
async fn home_page_latency() {
    let (state, _, sessions, upstreams) = setup().await;
    state.config.write().await.merge_libraries = true;
    for (server, upstream) in upstreams.iter().enumerate() {
        mount_large_listing(upstream, server).await;
        let libraries = (0..20)
            .map(|index| {
                json!({
                    "Id":format!("{:032x}",index+1), "Type":"CollectionFolder",
                    "Name":format!("Movies {index}"), "CollectionType":"movies", "ChildCount":50
                })
            })
            .collect::<Vec<_>>();
        Mock::given(method("GET"))
            .and(path("/UserViews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items":libraries, "TotalRecordCount":20, "StartIndex":0
            })))
            .mount(upstream)
            .await;
        let episodes = (0..100).map(|index| json!({
            "Id": format!("episode-{index}"), "Type": "Episode", "Name": format!("Episode {index}"),
            "SeriesId": format!("series-{index}"), "SeasonId": format!("season-{index}"),
            "IndexNumber": 1, "ParentIndexNumber": 1,
            "ProviderIds": {"Tvdb": (index + 1).to_string()}
        })).collect::<Vec<_>>();
        Mock::given(method("GET"))
            .and(path("/Shows/NextUp"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": episodes, "TotalRecordCount": 100, "StartIndex": 0
            })))
            .mount(upstream)
            .await;
    }
    for (url, rebuild) in [
        ("/UserViews", true),
        ("/Shows/NextUp?Limit=20", true),
        (
            "/Items?Filters=IsFavorite&Recursive=true&EnableTotalRecordCount=false&Limit=20",
            false,
        ),
    ] {
        let fetch = || get_catalog(&state.services, request(url, &sessions));
        fetch().await.unwrap();
        let before = all_requests(&upstreams).await;
        let mut times = Vec::new();
        for _ in 0..21 {
            if rebuild {
                state.catalog_snapshots.expire();
            }
            let start = std::time::Instant::now();
            let response = fetch().await.unwrap();
            times.push(start.elapsed());
            assert_eq!(response["Items"].as_array().unwrap().len(), 20);
        }
        times.sort();
        eprintln!(
            "{url} median {:?}, {} upstream requests",
            times[10],
            all_requests(&upstreams).await - before
        );
    }
}
