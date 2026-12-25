//! Titles an administrator shows in another virtual library.
use super::*;
use crate::{
    libraries::service::TitlePlacement,
    servers::Server,
    statistics::inventory::IndexedItem,
    ui::admin::statistics::{move_title, titles, MoveTitle},
};
use axum::{extract::State, Form};

const ANIME: &str = "11111111111111111111111111111111";
const SHOWS: &str = "22222222222222222222222222222222";
const NARUTO: &str = "33333333333333333333333333333333";
const OFFICE: &str = "44444444444444444444444444444444";
const BLEACH: &str = "55555555555555555555555555555555";

fn folder(id: &str, name: &str) -> Value {
    json!({"Id": id, "Name": name, "Type": "CollectionFolder", "CollectionType": "tvshows"})
}

fn show(id: &str, name: &str) -> Value {
    json!({"Id": id, "Name": name, "Type": "Series", "DateCreated": "2026-01-01T00:00:00Z"})
}

fn episode(series: &str, name: &str) -> Value {
    let id = format!("a{}", &series[1..]);
    json!({"Id": id, "Name": format!("{name} pilot"), "Type": "Episode", "SeriesId": series,
        "SeriesName": name, "ParentIndexNumber": 1, "IndexNumber": 1,
        "DateCreated": "2026-01-02T00:00:00Z"})
}

/// A library's ID and name, and those of its shows.
type Library<'a> = (&'a str, &'a str, Vec<(&'a str, &'a str)>);

/// Answers a library's listing with what the host keeps in it.
async fn serve(upstream: &wiremock::MockServer, folders: &[Library<'_>]) {
    let views: Vec<_> = folders
        .iter()
        .map(|(id, name, _)| folder(id, name))
        .collect();
    let views = json!({"Items": views, "TotalRecordCount": views.len(), "StartIndex": 0});
    let libraries: Vec<_> = folders
        .iter()
        .map(|(id, _, shows)| {
            let items = shows
                .iter()
                .flat_map(|(id, name)| [show(id, name), episode(id, name)]);
            ((*id).to_owned(), items.collect::<Vec<_>>())
        })
        .collect();
    Mock::given(path("/UserViews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(views))
        .mount(upstream)
        .await;
    let listing = move |request: &wiremock::Request| {
        let query = |name: &str| {
            let mut pairs = request.url.query_pairs();
            let pair = pairs.find(|(key, _)| key.eq_ignore_ascii_case(name));
            pair.map(|(_, value)| value.into_owned())
        };
        let parent = query("ParentId").unwrap_or_default();
        let types = query("IncludeItemTypes");
        let items: Vec<_> = libraries
            .iter()
            .filter(|(id, _)| *id == parent)
            .flat_map(|(_, items)| items)
            .filter(|item| {
                let kind = item["Type"].as_str().unwrap();
                types.as_ref().is_none_or(|types| types.contains(kind))
            })
            .collect();
        if request.url.path().ends_with("Latest") {
            return ResponseTemplate::new(200).set_body_json(items);
        }
        let page = json!({"Items": items, "TotalRecordCount": items.len(), "StartIndex": 0});
        ResponseTemplate::new(200).set_body_json(page)
    };
    let route = wiremock::matchers::path_regex("^/Items(/Latest)?$");
    let mock = Mock::given(route).respond_with(listing);
    mock.mount(upstream).await;
}

/// The servers in the order of their upstreams.
async fn servers(f: &Fixture) -> Vec<Server> {
    let servers = f.state.server_storage.list_servers().await.unwrap();
    let find = |uri: String| {
        let mut servers = servers.iter();
        servers.find(|s| s.url.as_str().trim_end_matches('/') == uri)
    };
    let ordered = f.upstreams.iter().map(|u| find(u.uri()).unwrap().clone());
    ordered.collect()
}

/// Names in the library shown as `library`, for a query of episodes or shows.
async fn names(f: &Fixture, library: &str, query: &str) -> Vec<String> {
    let root = catalog(f, "/UserViews").await;
    let folders = root["Items"].as_array().unwrap().iter();
    let mut names = Vec::new();
    // Without merging, names end in the server's.
    let named = |folder: &&Value| folder["Name"].as_str().unwrap().starts_with(library);
    for folder in folders.filter(named) {
        let id = folder["Id"].as_str().unwrap();
        let page = catalog(f, &query.replace("{id}", id)).await;
        let items = page["Items"].as_array().or(page.as_array()).unwrap();
        if let Some(total) = page["TotalRecordCount"].as_u64() {
            assert_eq!(total as usize, items.len());
        }
        names.extend(items.iter().map(|i| i["Name"].as_str().unwrap().to_owned()));
    }
    names.sort();
    names
}

const SERIES: &str = "/Items?ParentId={id}&Recursive=true&IncludeItemTypes=Series";
const EPISODES: &str = "/Items?ParentId={id}&Recursive=true&IncludeItemTypes=Episode";
const EVERYTHING: &str = "/Items?ParentId={id}&Recursive=true";
const LATEST: &str = "/Items/Latest?ParentId={id}&IncludeItemTypes=Series&GroupItems=false";

async fn anime_library(f: &Fixture, server: &Server) -> String {
    let libraries = &f.state.virtual_library_service;
    let group = libraries.create_group("Anime").await.unwrap().virtual_id;
    libraries
        .add_member(&group, server.id, ANIME, "Anime", "tvshows")
        .await
        .unwrap();
    group
}

#[tokio::test]
async fn a_moved_show_leaves_its_library_and_returns_on_reset() {
    for (merge, deduplicate) in [(true, true), (true, false), (false, true), (false, false)] {
        let f = Fixture::new().await;
        healthy(&f).await;
        {
            let mut config = f.state.config.write().await;
            config.merge_libraries = merge;
            config.deduplicate_media = deduplicate;
        }
        let servers = servers(&f).await;
        let group = anime_library(&f, &servers[0]).await;
        let folders = [
            (ANIME, "Anime", vec![(BLEACH, "Bleach")]),
            (SHOWS, "Shows", vec![]),
        ];
        serve(&f.upstreams[0], &folders).await;
        let shows = vec![(NARUTO, "Naruto"), (OFFICE, "Office")];
        serve(&f.upstreams[1], &[(SHOWS, "Shows", shows)]).await;
        let context = format!("merge={merge}, deduplicate={deduplicate}");
        assert_eq!(names(&f, "Shows", SERIES).await, ["Naruto", "Office"]);
        assert_eq!(names(&f, "Anime", SERIES).await, ["Bleach"]);

        let libraries = &f.state.virtual_library_service;
        let placement = TitlePlacement {
            server_id: servers[1].id,
            original_item_id: NARUTO.into(),
            original_library_id: SHOWS.into(),
            group_virtual_id: group.clone(),
        };
        libraries.place_titles(&[placement]).await.unwrap();
        for query in [SERIES, LATEST] {
            let shown = names(&f, "Shows", query).await;
            assert_eq!(shown, ["Office"], "{query}, {context}");
            let shown = names(&f, "Anime", query).await;
            assert_eq!(shown, ["Bleach", "Naruto"], "{query}, {context}");
        }
        // Episodes follow their series.
        assert_eq!(names(&f, "Shows", EPISODES).await, ["Office pilot"]);
        let shown = names(&f, "Anime", EPISODES).await;
        assert_eq!(shown, ["Bleach pilot", "Naruto pilot"], "{context}");
        assert_eq!(names(&f, "Anime", EVERYTHING).await.len(), 4, "{context}");

        // Without the target library, the show returns as well.
        let copy = (servers[1].id, NARUTO.to_owned());
        if merge {
            libraries.reset_titles(&[copy]).await.unwrap();
        } else {
            libraries.delete_group(&group).await.unwrap();
        }
        let shown = names(&f, "Shows", SERIES).await;
        assert_eq!(shown, ["Naruto", "Office"], "{context}");
        if merge {
            assert_eq!(names(&f, "Anime", SERIES).await, ["Bleach"]);
        }
    }
}

#[tokio::test]
async fn a_moved_show_stays_put_for_viewers_without_the_other_library() {
    let f = Fixture::new().await;
    healthy(&f).await;
    let servers = servers(&f).await;
    let group = anime_library(&f, &servers[0]).await;
    // This viewer's account on the first server cannot open the anime folder.
    serve(&f.upstreams[0], &[]).await;
    let shows = vec![(NARUTO, "Naruto"), (OFFICE, "Office")];
    serve(&f.upstreams[1], &[(SHOWS, "Shows", shows)]).await;
    let placement = TitlePlacement {
        server_id: servers[1].id,
        original_item_id: NARUTO.into(),
        original_library_id: SHOWS.into(),
        group_virtual_id: group,
    };
    let libraries = &f.state.virtual_library_service;
    libraries.place_titles(&[placement]).await.unwrap();
    assert_eq!(names(&f, "Shows", SERIES).await, ["Naruto", "Office"]);
    assert!(names(&f, "Anime", SERIES).await.is_empty());
}

#[tokio::test]
async fn a_moved_show_is_not_revealed_to_viewers_who_cannot_open_its_library() {
    let f = Fixture::new().await;
    healthy(&f).await;
    let servers = servers(&f).await;
    let group = anime_library(&f, &servers[0]).await;
    serve(
        &f.upstreams[0],
        &[(ANIME, "Anime", vec![(BLEACH, "Bleach")])],
    )
    .await;
    serve(&f.upstreams[1], &[]).await;
    let placement = TitlePlacement {
        server_id: servers[1].id,
        original_item_id: NARUTO.into(),
        original_library_id: SHOWS.into(),
        group_virtual_id: group,
    };
    let libraries = &f.state.virtual_library_service;
    libraries.place_titles(&[placement]).await.unwrap();
    assert_eq!(names(&f, "Anime", SERIES).await, ["Bleach"]);
    let requests = f.upstreams[1].received_requests().await.unwrap();
    assert!(requests.iter().all(|r| r.url.path() != "/Items"));
}

#[tokio::test]
async fn the_statistics_page_moves_a_title_and_puts_it_back() {
    let f = Fixture::new().await;
    healthy(&f).await;
    let servers = servers(&f).await;
    let group = anime_library(&f, &servers[0]).await;
    let bleach = vec![(BLEACH, "Bleach")];
    serve(&f.upstreams[0], &[(ANIME, "Anime", bleach)]).await;
    let shows = vec![(NARUTO, "Naruto"), (OFFICE, "Office")];
    serve(&f.upstreams[1], &[(SHOWS, "Shows", shows)]).await;
    assert_eq!(names(&f, "Shows", SERIES).await, ["Naruto", "Office"]);
    let item = serde_json::from_value(show(NARUTO, "Naruto")).unwrap();
    let item = IndexedItem::new(NARUTO, &item).unwrap();
    let statistics = &f.state.statistics;
    let saved = statistics.save_index(servers[1].id, &f.user.id, vec![item]);
    saved.await.unwrap();
    Mock::given(path("/Users/AuthenticateByName"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "AccessToken": "linked", "ServerId": "test",
            "User": {"Id": "remote", "Name": "remote", "Policy": {"IsAdministrator": false}}
        })))
        .mount(&f.upstreams[1])
        .await;
    Mock::given(path(format!("/Items/{NARUTO}/Ancestors")))
        .and(wiremock::matchers::query_param("userId", "remote"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"Id": "99999999999999999999999999999999", "Name": "disk", "Type": "Folder"},
            folder(SHOWS, "Shows"),
            {"Id": "88888888888888888888888888888888", "Name": "Media", "Type": "UserRootFolder"}
        ])))
        .mount(&f.upstreams[1])
        .await;

    let management = f.state.management.clone();
    let page = |response: axum::response::Response| async {
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX);
        String::from_utf8(body.await.unwrap().to_vec()).unwrap()
    };
    let html = page(titles(State(management.clone())).await).await;
    assert!(html.contains(&format!("<option value=\"{group}\">Anime</option>")));
    let submit = |library: &str| {
        let form =
            json!({"copy_host": servers[1].id.as_i64(), "copy_item": NARUTO, "library": library});
        let form: MoveTitle = serde_json::from_value(form).unwrap();
        move_title(State(management.clone()), Form(form))
    };
    let html = page(submit(&group).await).await;
    assert!(html.contains("shown in <strong>Anime</strong>"), "{html}");
    assert!(html.contains("Moved."), "{html}");
    assert_eq!(names(&f, "Shows", SERIES).await, ["Office"]);
    assert_eq!(names(&f, "Anime", SERIES).await, ["Bleach", "Naruto"]);
    assert!(page(submit("unknown").await).await.contains("cannot show"));
    let html = page(submit("").await).await;
    assert!(!html.contains("shown in <strong>"), "{html}");
    assert_eq!(names(&f, "Shows", SERIES).await, ["Naruto", "Office"]);
}
