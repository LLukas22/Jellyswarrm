//! Genres, studios and people are one entry on all servers, whatever is merged.
use std::collections::BTreeSet;

use wiremock::{Mock, Request, ResponseTemplate};

use super::{access::map_other_viewer, *};
use crate::config::AppConfig;

const DRAMA: &str = "0000000000000000000000000000d001";
/// The other server spells it in two ways.
const DRAMA_LOWER: &str = "0000000000000000000000000000d002";
const DRAMA_DOT: &str = "0000000000000000000000000000d003";
const HORROR: &str = "0000000000000000000000000000d004";
const ACTOR: [&str; 2] = [
    "0000000000000000000000000000a001",
    "0000000000000000000000000000a002",
];
const STUDIO: [&str; 2] = [
    "0000000000000000000000000000c001",
    "0000000000000000000000000000c002",
];

fn movie(n: usize, name: &str, server: usize, genres: &[(&str, &str)]) -> Value {
    let items = genres
        .iter()
        .map(|(id, name)| json!({"Id": id, "Name": name}));
    json!({
        "Id": format!("{n:032x}"), "Type": "Movie", "Name": name,
        "ProviderIds": {"Tmdb": n.to_string()},
        "Genres": genres.iter().map(|(_, name)| name).collect::<Vec<_>>(),
        "GenreItems": items.collect::<Vec<_>>(),
        "Studios": [{"Id": STUDIO[server], "Name": "Warner Bros."}],
        "People": [{"Id": ACTOR[server], "Name": "An Actor", "Type": "Actor"}],
        "UserData": {"PlaybackPositionTicks": 0, "PlayCount": 0, "IsFavorite": false, "Played": false, "Key": "k"},
    })
}

fn entry(id: &str, kind: &str, name: &str, more: Value) -> Value {
    let mut entry = json!({"Id": id, "Type": kind, "Name": name,
        "UserData": {"IsFavorite": false, "Played": false, "PlayCount": 0, "PlaybackPositionTicks": 0, "Key": id}});
    entry
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    entry
}

/// What each server has.
fn library(server: usize) -> Vec<Value> {
    if server == 0 {
        vec![
            movie(1, "Alpha", 0, &[(DRAMA, "Drama")]),
            movie(2, "Shared", 0, &[(DRAMA, "Drama")]),
            entry(DRAMA, "Genre", "Drama", json!({})),
            entry(
                ACTOR[0],
                "Person",
                "An Actor",
                json!({"ProviderIds": {"Tmdb": "7"}}),
            ),
            entry(STUDIO[0], "Studio", "Warner Bros.", json!({})),
        ]
    } else {
        vec![
            movie(2, "Shared", 1, &[(HORROR, "Horror")]),
            movie(3, "Beta", 1, &[(DRAMA_LOWER, "drama")]),
            movie(4, "Gamma", 1, &[(DRAMA_DOT, "DRAMA.")]),
            entry(DRAMA_LOWER, "Genre", "drama", json!({})),
            entry(DRAMA_DOT, "Genre", "DRAMA.", json!({})),
            entry(HORROR, "Genre", "Horror", json!({})),
            entry(ACTOR[1], "Person", "An Actor", json!({})),
            entry(STUDIO[1], "Studio", "Warner Bros", json!({})),
        ]
    }
}

fn list_param(request: &Request, name: &str) -> Option<BTreeSet<String>> {
    let mut query = request.url.query_pairs();
    let (_, value) = query.find(|(key, _)| key.eq_ignore_ascii_case(name))?;
    Some(value.split(',').map(str::to_lowercase).collect())
}

/// Answers like Jellyfin, as far as these tests need it.
fn answer(library: &[Value], request: &Request) -> ResponseTemplate {
    let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    let path = request.url.path();
    let named = |entries: &Value, ids: &BTreeSet<String>| {
        let mut entries = entries.as_array().into_iter().flatten();
        entries.any(|entry| ids.contains(entry["Id"].as_str().unwrap()))
    };
    let kind = match path {
        "/Items" => "",
        "/Genres" => "Genre",
        "/Studios" => "Studio",
        "/Persons" => "Person",
        "/Items/Filters2" => {
            let genres = library.iter().filter(|item| item["Type"] == "Genre");
            let genres = genres.map(|item| json!({"Id": item["Id"], "Name": item["Name"]}));
            return ok(json!({"Genres": genres.collect::<Vec<_>>(), "Tags": []}));
        }
        _ => {
            let item = library.iter().find(|item| {
                let id = item["Id"].as_str().unwrap();
                path == format!("/Items/{id}")
            });
            return item.map_or(ResponseTemplate::new(404), |item| ok(item.clone()));
        }
    };
    let items: Vec<_> = library
        .iter()
        .filter(|item| kind.is_empty() || item["Type"] == kind)
        .filter(|item| {
            let id = item["Id"].as_str().unwrap();
            match list_param(request, "Ids") {
                Some(ids) => ids.contains(id),
                None => !kind.is_empty() || item["Type"] == "Movie",
            }
        })
        .filter(|item| {
            let filters = [
                ("GenreIds", "GenreItems"),
                ("ParentId", "GenreItems"),
                ("StudioIds", "Studios"),
                ("PersonIds", "People"),
            ];
            filters.iter().all(|(filter, field)| {
                list_param(request, filter).is_none_or(|ids| named(&item[field], &ids))
            })
        })
        .collect();
    ok(json!({"TotalRecordCount": items.len(), "StartIndex": 0, "Items": items}))
}

async fn serve(f: &Fixture, libraries: [Vec<Value>; 2]) {
    for (upstream, library) in f.upstreams.iter().zip(libraries) {
        upstream.reset().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(move |request: &Request| answer(&library, request))
            .mount(upstream)
            .await;
    }
}

async fn fixture(deduplicate_media: bool) -> Fixture {
    let f = Fixture::with_config(AppConfig {
        deduplicate_media,
        merge_libraries: deduplicate_media,
        include_server_name_in_media: true,
        ..AppConfig::default()
    })
    .await;
    f.healthy().await;
    serve(&f, [library(0), library(1)]).await;
    f
}

async fn get(f: &Fixture, path: &str) -> Value {
    let request = f.request(reqwest::Method::GET, path, &f.user, "tv");
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    response.json().await.unwrap()
}

fn names(page: &Value) -> Vec<&str> {
    let items = page["Items"].as_array().unwrap().iter();
    let mut names: Vec<_> = items.map(|item| item["Name"].as_str().unwrap()).collect();
    names.sort_unstable();
    names
}

/// The titles without the server names that are added to them.
fn titles(page: &Value) -> BTreeSet<&str> {
    let names = names(page).into_iter();
    names.map(|name| name.split(" [").next().unwrap()).collect()
}

fn id<'a>(page: &'a Value, name: &str) -> &'a str {
    let mut items = page["Items"].as_array().unwrap().iter();
    let item = items.find(|item| item["Name"] == name);
    item.unwrap()["Id"].as_str().unwrap()
}

async fn server(f: &Fixture, index: usize) -> crate::servers::Server {
    let servers = f.state.server_storage.list_servers().await.unwrap();
    let mut servers = servers.into_iter();
    let server = servers.find(|server| server.name == format!("Server {index}"));
    server.unwrap()
}

/// The ID that stands for one server's entry, which clients never get.
async fn own_id(f: &Fixture, index: usize, original: &str) -> String {
    let (server, original) = (server(f, index).await, original.into());
    let media = &f.state.media_storage;
    let mapping = media.get_or_create_media_mapping(&original, &server);
    mapping.await.unwrap().virtual_media_id.into_string()
}

#[tokio::test]
async fn directories_list_each_name_once_and_its_titles_from_all_servers() {
    for deduplicate in [false, true] {
        let f = fixture(deduplicate).await;
        let genres = get(&f, "/Genres").await;
        assert_eq!(names(&genres), ["Drama", "Horror"]);
        assert_eq!(genres["TotalRecordCount"], 2);
        let second = get(&f, "/Genres?SortBy=SortName&StartIndex=1&Limit=1").await;
        assert_eq!(names(&second), ["Horror"]);
        assert_eq!(second["TotalRecordCount"], 2);
        let studios = get(&f, "/Studios").await;
        assert_eq!(names(&studios), ["Warner Bros."]);
        let people = get(&f, "/Persons").await;
        assert_eq!(names(&people), ["An Actor"]);

        // The backends answer, each for its own spellings.
        let drama = id(&genres, "Drama");
        let by_genre = format!("/Items?Recursive=true&IncludeItemTypes=Movie&GenreIds={drama}");
        let clicked = get(&f, &by_genre).await;
        assert_eq!(
            titles(&clicked),
            BTreeSet::from(["Alpha", "Beta", "Gamma", "Shared"])
        );
        for (filter, page, name) in [
            ("StudioIds", &studios, "Warner Bros."),
            ("PersonIds", &people, "An Actor"),
        ] {
            let entry = id(page, name);
            let path = format!("/Items?Recursive=true&IncludeItemTypes=Movie&{filter}={entry}");
            assert_eq!(titles(&get(&f, &path).await).len(), 4, "{filter}");
        }
        let inside = get(&f, &format!("/Items?Recursive=true&ParentId={drama}")).await;
        assert!(titles(&inside).is_superset(&BTreeSet::from(["Alpha", "Shared"])));
        assert!(titles(&inside).len() > 2);
        let filters = get(&f, "/Items/Filters2?IncludeItemTypes=Movie").await;
        let options = filters["Genres"].as_array().unwrap();
        assert_eq!(options.len(), 2);
        assert!(options.iter().any(|option| option["Id"] == drama));
    }
}

#[tokio::test]
async fn an_indexed_genre_finds_titles_seen_before_the_other_server_named_it() {
    for deduplicate in [false, true] {
        let f = fixture(deduplicate).await;
        let all = get(
            &f,
            "/Items?Recursive=true&IncludeItemTypes=Movie&Fields=Genres,Tags",
        )
        .await;
        let mut movies = all["Items"].as_array().unwrap().iter();
        let alpha = movies.find(|item| item["Name"].as_str().unwrap().starts_with("Alpha"));
        let drama = alpha.unwrap()["GenreItems"][0]["Id"].as_str().unwrap();
        // Only the second server calls the shared title a horror film.
        let second = server(&f, 1).await;
        let horror = f.state.media_storage.virtual_media_id(HORROR, &second);
        let horror = horror.await.unwrap();
        for upstream in &f.upstreams {
            upstream.reset().await;
        }
        let by_genre = |genre: &str| {
            format!("/Items?Recursive=true&IncludeItemTypes=Movie&GenreIds={genre}&Fields=Genres")
        };
        let clicked = get(&f, &by_genre(drama)).await;
        assert_eq!(
            titles(&clicked),
            BTreeSet::from(["Alpha", "Beta", "Gamma", "Shared"])
        );
        assert_eq!(clicked["TotalRecordCount"], 4);
        let clicked = get(&f, &by_genre(&horror)).await;
        assert_eq!(titles(&clicked), BTreeSet::from(["Shared"]));
        // Clients that filter by name get one spelling, which finds all of them.
        let filters = get(&f, "/Items/Filters?IncludeItemTypes=Movie").await;
        let listed = filters["Genres"].as_array().unwrap();
        assert_eq!(listed.len(), 2, "{listed:?}");
        for spelling in ["Drama", "drama", "DRAMA."] {
            let filtered = get(
                &f,
                &format!(
                    "/Items?Recursive=true&IncludeItemTypes=Movie&Genres={spelling}&Fields=Genres"
                ),
            )
            .await;
            assert_eq!(titles(&filtered), titles(&get(&f, &by_genre(drama)).await));
        }
        f.no_upstream_requests().await;
    }
}

#[tokio::test]
async fn an_entry_is_looked_up_once_and_changed_on_the_preferred_server() {
    for deduplicate in [false, true] {
        let f = fixture(deduplicate).await;
        let genres = get(&f, "/Genres").await;
        let drama = id(&genres, "Drama");
        let found = get(&f, &format!("/Items?Ids={drama},{drama}&Fields=Overview")).await;
        assert_eq!(names(&found), ["Drama"]);
        assert_eq!(id(&found, "Drama"), drama);
        assert_eq!(get(&f, &format!("/Items/{drama}")).await["Id"], drama);
        // Its state is kept by the preferred server.
        for upstream in &f.upstreams {
            upstream.reset().await;
            Mock::given(wiremock::matchers::method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
                .mount(upstream)
                .await;
        }
        let favorite = format!("/UserFavoriteItems/{drama}");
        let favorite = f.request(reqwest::Method::POST, &favorite, &f.user, "tv");
        assert_eq!(favorite.send().await.unwrap().status(), StatusCode::OK);
        let sent = f.upstreams[0].received_requests().await.unwrap();
        assert_eq!(sent[0].url.path(), format!("/UserFavoriteItems/{DRAMA}"));
        assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn an_entry_that_one_server_deleted_is_read_from_the_other() {
    let f = fixture(true).await;
    let genres = get(&f, "/Genres").await;
    let drama = id(&genres, "Drama");
    let mut without = library(0);
    without.retain(|item| item["Id"] != DRAMA);
    serve(&f, [without, library(1)]).await;
    let detail = get(&f, &format!("/Items/{drama}")).await;
    assert_eq!(detail["Id"], drama);
    assert_ne!(detail["Name"], "Drama");
}

#[tokio::test]
async fn sharing_an_entry_gives_no_access_to_the_other_server() {
    let f = fixture(true).await;
    // The other viewer only has an account on the first server.
    map_other_viewer(&f).await;
    let genres = get(&f, "/Genres").await;
    let (drama, horror) = (id(&genres, "Drama"), id(&genres, "Horror"));
    let foreign = own_id(&f, 1, DRAMA_LOWER).await;
    serve(&f, [library(0), library(1)]).await;
    let send = async |path: String| {
        let request = f.request(reqwest::Method::GET, &path, &f.other, "tv");
        request.send().await.unwrap()
    };
    let clicked = send(format!("/Items?Recursive=true&GenreIds={drama}")).await;
    assert_eq!(clicked.status(), StatusCode::OK);
    let clicked: Value = clicked.json().await.unwrap();
    assert_eq!(titles(&clicked), BTreeSet::from(["Alpha", "Shared"]));
    for refused in [horror, &foreign] {
        for path in [
            format!("/Items?Recursive=true&GenreIds={refused}"),
            format!("/Items?ParentId={refused}"),
            format!("/Items/{refused}"),
        ] {
            assert_eq!(send(path).await.status(), StatusCode::FORBIDDEN);
        }
        let batch = send(format!("/Items?Ids={refused}")).await;
        let batch: Value = batch.json().await.unwrap();
        assert_eq!(batch["Items"], json!([]));
    }
    // Not even once the genre is gone from the viewer's own server.
    let mut without = library(0);
    without.retain(|item| item["Id"] != DRAMA);
    serve(&f, [without, library(1)]).await;
    let detail = send(format!("/Items/{drama}")).await;
    assert_eq!(detail.status(), StatusCode::NOT_FOUND);
    assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_genre_guide_asks_every_server_that_has_the_genre() {
    let f = fixture(false).await;
    let genres = get(&f, "/Genres").await;
    let drama = id(&genres, "Drama").to_owned();
    for (index, upstream) in f.upstreams.iter().enumerate() {
        let program = json!({"Id": format!("program-{index}"), "Type": "Program", "Name": format!("Program {index}")});
        Mock::given(wiremock::matchers::path("/LiveTv/Programs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"Items": [program], "TotalRecordCount": 1, "StartIndex": 0}),
                ),
            )
            .with_priority(1)
            .mount(upstream)
            .await;
    }
    let guide = get(&f, &format!("/LiveTv/Programs?GenreIds={drama}")).await;
    assert_eq!(titles(&guide), BTreeSet::from(["Program 0", "Program 1"]));
}

#[tokio::test]
async fn opening_a_genre_as_a_folder_keeps_the_merged_titles_outside_it() {
    let f = fixture(true).await;
    let libraries = [0, 1].map(|server| {
        let mut library = library(server);
        library.push(movie(5, "Outside", server, &[]));
        let spelling = [(DRAMA, "Drama"), (DRAMA_DOT, "DRAMA.")][server];
        library.push(movie(6, "Spelled", server, &[spelling]));
        library
    });
    serve(&f, libraries).await;
    let all = get(&f, "/Items?Recursive=true").await;
    let outside = id(&all, "Outside");
    let media_id = outside.into();
    let mut items = all["Items"].as_array().unwrap().iter();
    let spelled = items.find(|item| item["Name"] == "Spelled").unwrap();
    assert_eq!(spelled["Genres"], json!(["Drama"]));
    assert_eq!(spelled["GenreItems"].as_array().unwrap().len(), 1);
    let filters = get(&f, "/Items/Filters2?IncludeItemTypes=Movie").await;
    let names = filters["Genres"].as_array().unwrap().iter();
    assert_eq!(names.filter(|genre| genre["Name"] == "Drama").count(), 1);
    let copies = f.state.media_storage.copies(&media_id, None);
    assert_eq!(copies.await.unwrap().len(), 2);
    let genres = get(&f, "/Genres").await;
    let drama = id(&genres, "Drama");
    for types in ["", "&IncludeItemTypes=Movie"] {
        get(
            &f,
            &format!("/Items?Recursive=true&ParentId={drama}{types}"),
        )
        .await;
        let detail = get(&f, &format!("/Items/{outside}")).await;
        assert_eq!(detail["Id"], outside);
        let viewer = Some(f.user.id.as_str());
        let copies = f.state.media_storage.copies(&media_id, viewer);
        assert_eq!(copies.await.unwrap().len(), 2, "{types}");
    }
}
