//! Which source answers a read, and what the client receives from it.
//!
//! Each contract loads the index through a listing request, then checks the
//! exact backend requests of the operation. "Hit" means none at all.
use super::*;
use crate::config::AppConfig;
use axum::http::HeaderMap;
use reqwest::{Method, RequestBuilder};
use std::sync::atomic::{AtomicUsize, Ordering};
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

const INVENTORY: &str = "/Items?Recursive=true";

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    #[track_caller]
    fn json(&self) -> Value {
        assert_eq!(self.status, StatusCode::OK);
        assert_eq!(self.headers["content-type"], "application/json");
        serde_json::from_slice(&self.body).unwrap()
    }

    #[track_caller]
    fn assert_bodyless(&self, context: &str) {
        assert!(self.body.is_empty(), "{context}");
    }
}

/// Backend traffic caused by one client request, as `<server> <method> <path>`.
async fn send(f: &Fixture, request: RequestBuilder) -> (Reply, Vec<String>) {
    let (reply, requests) = send_recorded(f, request).await;
    let requests = requests
        .iter()
        .map(|(server, request)| format!("{server} {} {}", request.method, request.url.path()))
        .collect();
    (reply, requests)
}

async fn send_recorded(
    f: &Fixture,
    request: RequestBuilder,
) -> (Reply, Vec<(usize, wiremock::Request)>) {
    let mut before = Vec::new();
    for upstream in &f.upstreams {
        before.push(upstream.received_requests().await.unwrap().len());
    }
    let response = request.send().await.unwrap();
    let reply = Reply {
        status: response.status(),
        headers: response.headers().clone(),
        body: response.bytes().await.unwrap().to_vec(),
    };
    let mut requests = Vec::new();
    for (server, upstream) in f.upstreams.iter().enumerate() {
        let received = upstream.received_requests().await.unwrap();
        requests.extend(
            received
                .into_iter()
                .skip(before[server])
                .map(|request| (server, request)),
        );
    }
    (reply, requests)
}

fn get(f: &Fixture, route: &str) -> RequestBuilder {
    f.request(Method::GET, route, &f.user, "tv")
}

/// The index answers: 200 JSON without any backend request.
async fn hit(f: &Fixture, route: &str) -> Value {
    let (reply, requests) = send(f, get(f, route)).await;
    assert_eq!(requests, [""; 0], "{route}");
    reply.json()
}

/// The index cannot answer: exactly these backend requests, once each.
async fn miss(f: &Fixture, route: &str, expected: &[&str]) -> Value {
    let (reply, requests) = send(f, get(f, route)).await;
    assert_eq!(requests, expected, "{route}");
    reply.json()
}

fn list(items: Vec<Value>) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({"TotalRecordCount": items.len(), "StartIndex": 0, "Items": items}))
}

fn document(value: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(value)
}

async fn mount(f: &Fixture, server: usize, route: &str, response: ResponseTemplate) {
    Mock::given(path(route))
        .respond_with(response)
        .mount(&f.upstreams[server])
        .await;
}

/// Jellyfin's `/Items`: a full listing, or the requested `Ids` or kinds.
async fn mount_items(f: &Fixture, server: usize, items: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path("/Items"))
        .respond_with(move |request: &wiremock::Request| {
            let wanted = |name: &str, value: &Value| {
                let mut query = request.url.query_pairs();
                let list = query.find(|(key, _)| key.eq_ignore_ascii_case(name));
                list.is_none_or(|(_, list)| list.split(',').any(|wanted| value == wanted))
            };
            let items = items.iter().filter(|item| {
                wanted("Ids", &item["Id"]) && wanted("IncludeItemTypes", &item["Type"])
            });
            list(items.cloned().collect())
        })
        .mount(&f.upstreams[server])
        .await;
}

fn movie(id: &str, name: &str) -> Value {
    json!({"Id": id, "Name": name, "Type": "Movie", "UserData": {
        "ItemId": id, "Key": "key", "PlayCount": 1, "PlaybackPositionTicks": 5,
        "Played": false, "IsFavorite": true
    }})
}

fn config() -> AppConfig {
    AppConfig {
        merge_libraries: false,
        deduplicate_media: false,
        // Listings label rows with their server, forwarded documents do not.
        include_server_name_in_media: false,
        ..Default::default()
    }
}

async fn fixture() -> Fixture {
    let f = Fixture::with_config(config()).await;
    f.healthy().await;
    f
}

/// One movie per server, `items[0]` and `items[1]`.
async fn movies() -> Fixture {
    let f = fixture().await;
    mount_movies(&f).await;
    f
}

async fn mount_movies(f: &Fixture) {
    for (server, name) in ["Sunrise", "Sunset"].into_iter().enumerate() {
        let id = f.original(server).await;
        mount_items(f, server, vec![movie(&id, name)]).await;
    }
}

async fn index(f: &Fixture, route: &str) {
    get(f, route)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

/// Sign the second user in to one server only.
async fn map_other(f: &Fixture, server: usize) {
    let server = f
        .state
        .server_storage
        .list_servers()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.name == format!("Server {server}"))
        .unwrap();
    f.state
        .user_authorization
        .add_server_mapping(&f.other.id, &server, "bob", &"password".into())
        .await
        .unwrap();
    f.state
        .user_authorization
        .bind_fixture_login(
            &f.other.id,
            &server,
            &Authorization::parse(&auth(&f.other, "tv")).unwrap(),
            "bob-token".into(),
            "bob-backend-user".into(),
            None,
        )
        .await
        .unwrap();
}

// --- Index hit versus miss --------------------------------------------------

#[tokio::test]
async fn counts_come_from_the_inventory_unless_the_index_lacks_an_option() {
    let f = movies().await;
    mount(&f, 0, "/Items/Counts", document(json!({"MovieCount": 7}))).await;
    let ask = ["0 GET /Items/Counts"];
    let scan = ["0 GET /Items", "1 GET /Items"];
    assert_eq!(miss(&f, "/Items/Counts", &scan).await["MovieCount"], 2);
    for route in ["/Items/Counts", "/Items/Counts?IsFavorite=true"] {
        assert_eq!(hit(&f, route).await["MovieCount"], 2, "{route}");
    }
    assert_eq!(
        hit(&f, "/Items/Counts?IsFavorite=false").await["MovieCount"],
        0
    );
    // The index does not implement this option, whatever it means.
    assert_eq!(
        miss(&f, "/Items/Counts?Future=1", &ask).await["MovieCount"],
        7
    );
    f.state.catalog_snapshots.invalidate_viewer(&f.user.id);
    assert_eq!(miss(&f, "/Items/Counts", &scan).await["MovieCount"], 2);
}

#[tokio::test]
async fn counts_have_each_title_once_and_leave_out_offline_servers() {
    let f = Fixture::with_config(AppConfig {
        deduplicate_media: true,
        ..config()
    })
    .await;
    f.healthy().await;
    let title = |id: &str, kind: &str, tmdb: &str| {
        let mut item = movie(id, id);
        item["Type"] = kind.into();
        item["ProviderIds"] = json!({ "Tmdb": tmdb });
        item
    };
    let libraries = [
        vec![title("a", "Movie", "1"), title("b", "Movie", "2")],
        vec![title("c", "Movie", "1"), title("d", "Series", "1")],
    ];
    for offline in [&[][..], &[1]] {
        if !offline.is_empty() {
            super::access::take_offline(&f, offline).await;
        }
        for (server, items) in libraries.iter().enumerate() {
            mount_items(&f, server, items.clone()).await;
        }
        let shows = usize::from(offline.is_empty());
        for (route, movies, shows) in [
            ("/Items/Counts", 2, shows),
            ("/Items/Counts?IsFavorite=true", 2, shows),
            ("/Items/Counts?IsFavorite=false", 0, 0),
        ] {
            let (reply, _) = send(&f, get(&f, route)).await;
            let counts = reply.json();
            let found = ["MovieCount", "SeriesCount", "BookCount", "ItemCount"];
            let found = found.map(|field| counts[field].as_u64().unwrap() as usize);
            let expected = [movies, shows, 0, movies + shows];
            assert_eq!(found, expected, "{route} without {offline:?}");
            assert_eq!(counts.as_object().unwrap().len(), 12, "{route}");
        }
    }
}

/// The item route receives spellings that the route table does not list. Its
/// fallback sends the client's own request and returns the backend's own document.
#[tokio::test]
async fn counts_on_the_item_route_ignore_case_and_are_never_treated_as_an_item() {
    let f = movies().await;
    let counts = json!({"MovieCount": 7, "SeriesCount": 3});
    for route in ["/Items/COUNTS", "/items/Counts"] {
        mount(&f, 0, route, document(counts.clone())).await;
        let (reply, requests) = send_recorded(&f, get(&f, &format!("{route}?Future=1"))).await;
        assert_eq!(reply.json(), counts, "{route}");
        let [(0, request)] = requests.as_slice() else {
            panic!("{route}: {} requests", requests.len());
        };
        assert_eq!(request.url.query(), Some("Future=1"), "{route}");
    }
    index(&f, INVENTORY).await;
    for route in ["/Items/COUNTS", "/items/Counts"] {
        assert_eq!(hit(&f, route).await["MovieCount"], 2, "{route}");
    }
    // An item in the index still comes from its owner.
    let (_, requests) = send(&f, get(&f, &format!("/Items/{}", f.items[0]))).await;
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn hints_use_covered_directories_and_otherwise_forward_once() {
    let f = movies().await;
    let id = f.original(0).await;
    mount(
        &f,
        0,
        "/Search/Hints",
        document(
            json!({"SearchHints": [{"Id": id, "ItemId": id, "Name": "Backend"}],
            "TotalRecordCount": 1}),
        ),
    )
    .await;
    let global = "/Search/Hints?SearchTerm=sun";
    let movies = "/Search/Hints?SearchTerm=sun&IncludeItemTypes=Movie";
    let ask = ["0 GET /Search/Hints"];
    for route in [global, movies] {
        let fetched = miss(&f, route, &ask).await;
        assert_eq!(fetched["SearchHints"][0]["Name"], "Backend");
        assert_eq!(fetched["SearchHints"][0]["ItemId"], f.items[0]);
        // The backend's page is reused for an identical request.
        assert_eq!(hit(&f, route).await, fetched);
    }
    index(&f, INVENTORY).await;
    let local = hit(&f, movies).await;
    assert_eq!(local["TotalRecordCount"], 2);
    assert_eq!(local["SearchHints"][0]["ItemId"], f.items[0]);
    assert_eq!(local["SearchHints"][1]["ItemId"], f.items[1]);
    // A global search also covers people, genres, studios and artists. Known
    // titles alone must not answer it.
    let partial = miss(&f, "/Search/Hints?SearchTerm=sunr", &ask).await;
    assert_eq!(partial["SearchHints"][0]["Name"], "Backend");
    for directory in ["Persons", "Genres", "Studios", "Artists"] {
        for server in 0..2 {
            mount(&f, server, &format!("/{directory}"), list(vec![])).await;
        }
        index(&f, &format!("/{directory}")).await;
    }
    // Local rows now win over the backend page saved for this request.
    assert_eq!(hit(&f, global).await["TotalRecordCount"], 2);
}

#[tokio::test]
async fn named_directories_need_one_exact_name_and_otherwise_forward_every_time() {
    let f = fixture().await;
    for (directory, kind) in [
        ("Genres", "Genre"),
        ("Persons", "Person"),
        ("Studios", "Studio"),
        ("Artists", "MusicArtist"),
    ] {
        let row = |id: &str, name: &str| json!({"Id": id, "Name": name, "Type": kind});
        let root = format!("/{directory}");
        mount(
            &f,
            0,
            &root,
            list(vec![row("only", "Only"), row("a", "Both")]),
        )
        .await;
        mount(&f, 1, &root, list(vec![row("b", "Both")])).await;
        for name in ["Only", "Both"] {
            mount(
                &f,
                0,
                &format!("{root}/{name}"),
                document(row("a", "Backend")),
            )
            .await;
        }
        let route = format!("{root}/Only");
        let ask = [format!("0 GET {route}")];
        for _ in 0..2 {
            let fetched = miss(&f, &route, &[&ask[0]]).await;
            assert_eq!(fetched["Name"], "Backend");
        }
        index(&f, &root).await;
        assert_eq!(hit(&f, &route).await["Name"], "Only");
        // Two servers have this name: the index must not pick one.
        let both = format!("{root}/Both");
        assert_eq!(
            miss(&f, &both, &[&format!("0 GET {both}")]).await["Name"],
            "Backend"
        );
        // A name the index lacks keeps the backend's own answer.
        let (reply, requests) = send(&f, get(&f, &format!("{root}/Missing"))).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(requests, [format!("0 GET {root}/Missing")]);
    }
}

#[tokio::test]
async fn music_genre_lookup_never_accepts_a_similarly_named_genre() {
    let f = fixture().await;
    let genre = |kind: &str| json!({"Id": kind, "Name": "Rock", "Type": kind});
    mount_items(&f, 0, vec![genre("Genre")]).await;
    mount_items(&f, 1, vec![]).await;
    mount(&f, 0, "/MusicGenres/Rock", document(genre("MusicGenre"))).await;
    index(&f, INVENTORY).await;
    let fetched = miss(&f, "/MusicGenres/Rock", &["0 GET /MusicGenres/Rock"]).await;
    assert_eq!(fetched["Type"], "MusicGenre");
}

#[tokio::test]
async fn id_batches_fetch_only_missing_ids_and_page_once_in_request_order() {
    let f = fixture().await;
    let id = f.original(0).await;
    let late = f.original(1).await;
    mount_items(&f, 0, vec![movie(&id, "Sunrise"), movie("extra", "Extra")]).await;
    // Added after the inventory was scanned: only an ID lookup finds it.
    let row = movie(&late, "Late");
    let matching = wiremock::matchers::query_param("Ids", late.clone());
    Mock::given(path("/Items"))
        .and(matching)
        .respond_with(list(vec![row]))
        .mount(&f.upstreams[1])
        .await;
    mount(&f, 1, "/Items", list(vec![])).await;
    let (known, new) = (f.items[0].clone(), f.items[1].clone());
    let ids = |page: &Value| -> Vec<String> {
        page["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Id"].as_str().unwrap().to_owned())
            .collect()
    };

    let mixed = format!("/Items?Ids={new},{known},{new}");
    let cold = miss(&f, &mixed, &["0 GET /Items", "1 GET /Items"]).await;
    assert_eq!(ids(&cold), [new.clone(), known.clone()]);
    index(&f, INVENTORY).await;
    let listed = hit(&f, INVENTORY).await;
    let extra = ids(&listed).into_iter().find(|id| *id != known).unwrap();

    let known_only = hit(&f, &format!("/Items?Ids={extra},{known}")).await;
    assert_eq!(ids(&known_only), [extra.clone(), known.clone()]);

    let (reply, requests) = send_recorded(&f, get(&f, &mixed)).await;
    assert_eq!(reply.json(), cold);
    assert_eq!(requests.len(), 1, "only the missing ID's owner is asked");
    let (server, request) = &requests[0];
    assert_eq!(*server, 1);
    let sent = request
        .url
        .query_pairs()
        .filter(|(key, _)| key == "Ids")
        .map(|(_, value)| value.into_owned())
        .collect::<Vec<_>>();
    assert_eq!(sent, [late]);

    let batch = format!("/Items?Ids={extra},{new},{known}");
    for (window, expected) in [
        ("&StartIndex=1&Limit=1", vec![&new]),
        ("&StartIndex=1", vec![&new, &known]),
        ("&Limit=2", vec![&extra, &new]),
        ("&StartIndex=3", vec![]),
    ] {
        let page = miss(&f, &format!("{batch}{window}"), &["1 GET /Items"]).await;
        assert_eq!(ids(&page).iter().collect::<Vec<_>>(), expected, "{window}");
        assert_eq!(page["TotalRecordCount"], 3, "{window}");
    }
}

#[tokio::test]
async fn an_empty_covered_page_is_a_hit() {
    let f = fixture().await;
    for server in 0..2 {
        mount_items(&f, server, vec![]).await;
    }
    index(&f, "/Items?Recursive=true&Fields=DateCreated").await;
    let counts = hit(&f, "/Items/Counts").await;
    assert_eq!(counts["ItemCount"], 0);
    assert_eq!(counts["MovieCount"], 0);
    let hints = "/Search/Hints?SearchTerm=sun&IncludeItemTypes=Movie";
    assert_eq!(
        hit(&f, hints).await,
        json!({"SearchHints": [], "TotalRecordCount": 0})
    );
    assert_eq!(
        hit(&f, "/Items/Latest?IncludeItemTypes=Movie").await,
        json!([])
    );
    let viewer = f.user.id.clone();
    for route in [
        "/Trailers".to_owned(),
        "/Shows/Upcoming".to_owned(),
        "/Items?Recursive=true&IncludeItemTypes=Movie".to_owned(),
        "/Items?Recursive=true&SearchTerm=sun".to_owned(),
        "/UserItems/Resume".to_owned(),
        format!("/Users/{viewer}/Items/Resume"),
    ] {
        assert_eq!(
            hit(&f, &route).await,
            json!({"Items": [], "StartIndex": 0, "TotalRecordCount": 0}),
            "{route}"
        );
    }
}

#[tokio::test]
async fn a_miss_forwards_the_original_request() {
    let f = movies().await;
    index(&f, INVENTORY).await;
    mount(&f, 0, "/Items/Counts", document(json!({}))).await;
    mount(&f, 0, "/Search/Hints", document(json!({}))).await;
    let query = "SearchTerm=a%26b+c&Limit=3&startIndex=1&Future=x&Future=y";
    for route in ["/Items/Counts", "/Search/Hints"] {
        let (_, requests) = send_recorded(&f, get(&f, &format!("{route}?{query}"))).await;
        let [(0, request)] = requests.as_slice() else {
            panic!("{route}: {} requests", requests.len());
        };
        let sent = request
            .url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            assert!(
                sent.contains(&(key.to_string(), value.to_string())),
                "{route}: {key}={value} missing from {sent:?}"
            );
        }
        // Options that only serve the index probe never leave the proxy.
        assert!(!sent
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("Recursive")));
    }
}

// --- Access -----------------------------------------------------------------

#[tokio::test]
async fn a_denied_selection_is_never_retried_as_a_miss() {
    let f = movies().await;
    map_other(&f, 0).await;
    let foreign = &f.items[1];
    let routes = [
        format!("/Items/Counts?ParentId={foreign}"),
        format!("/items/counts?parentid={foreign}"),
        format!("/ITEMS/COUNTS?ParentId={foreign}"),
        format!("/Search/Hints?SearchTerm=sun&ParentId={foreign}"),
        format!("/Trailers?ParentId={foreign}"),
        format!("/Shows/Upcoming?ParentId={foreign}"),
        format!("/Genres/Drama?ParentId={foreign}"),
        format!("/UserItems/{foreign}/UserData"),
        format!("/Items?Recursive=true&ParentId={foreign}"),
    ];
    // Neither an index of either viewer nor a request that skips the index
    // may turn the denial into a read.
    for indexed in [false, true] {
        if indexed {
            index(&f, INVENTORY).await;
            let own = f.request(Method::GET, INVENTORY, &f.other, "tv");
            let (reply, requests) = send(&f, own).await;
            assert_eq!(reply.json()["TotalRecordCount"], 1);
            assert_eq!(requests, ["0 GET /Items"]);
        }
        for route in &routes {
            for conditional in [false, true] {
                let mut request = f.request(Method::GET, route, &f.other, "tv");
                if conditional {
                    request = request.header("If-None-Match", "\"v1\"");
                }
                let (reply, requests) = send(&f, request).await;
                let context = format!("{route}, indexed={indexed}, conditional={conditional}");
                assert_eq!(reply.status, StatusCode::FORBIDDEN, "{context}");
                assert_eq!(requests, [""; 0], "{context}");
                reply.assert_bodyless(&context);
            }
        }
    }
    // A batch omits the foreign ID and answers the rest.
    let batch = format!("/Items?Ids={foreign},{}", f.items[0]);
    let (reply, requests) = send(&f, f.request(Method::GET, &batch, &f.other, "tv")).await;
    assert_eq!(reply.json()["TotalRecordCount"], 1);
    assert_eq!(reply.json()["Items"][0]["Id"], f.items[0]);
    assert_eq!(requests, [""; 0]);
}

#[tokio::test]
async fn callers_without_a_known_token_never_read_the_index() {
    let f = movies().await;
    for (server, upstream) in f.upstreams.iter().enumerate() {
        Mock::given(path("/Items/Counts"))
            .respond_with(move |request: &wiremock::Request| {
                let known = request
                    .headers
                    .get("authorization")
                    .is_some_and(|value| value.to_str().unwrap().contains("backend-token"));
                assert!(!known, "server {server} received borrowed credentials");
                ResponseTemplate::new(401)
            })
            .mount(upstream)
            .await;
    }
    index(&f, INVENTORY).await;
    let client = reqwest::Client::new();
    for (token, forwarded_status) in [
        (None, StatusCode::NOT_FOUND),
        (Some("unknown"), StatusCode::UNAUTHORIZED),
    ] {
        let request = |route: &str| {
            let request = client.get(format!("{}{route}", f.url));
            match token {
                Some(token) => request.header("X-Emby-Token", token),
                None => request,
            }
        };
        for route in [
            "/Search/Hints?SearchTerm=sun&IncludeItemTypes=Movie",
            "/Trailers",
            "/Shows/Upcoming",
            "/Genres/Drama",
            &format!("/UserItems/{}/UserData", f.items[0]),
        ] {
            let (reply, requests) = send(&f, request(route)).await;
            assert_eq!(reply.status, forwarded_status, "{route} {token:?}");
            assert_eq!(requests, [""; 0], "{route} {token:?}");
        }
        for route in [INVENTORY, &format!("/Items?Ids={}", f.items[0])] {
            let (reply, requests) = send(&f, request(route)).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{route} {token:?}");
            assert_eq!(requests, [""; 0], "{route} {token:?}");
        }
        // Counts shares the item route, which leaves the decision to the
        // backend. It must not lend the caller an account or local counts.
        let (reply, _) = send(&f, request("/Items/Counts")).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{token:?}");
        reply.assert_bodyless("counts");
    }
}

#[tokio::test]
async fn viewers_of_one_server_keep_their_own_index_and_user_data() {
    let f = fixture().await;
    map_other(&f, 0).await;
    let id = f.original(0).await;
    let rows = [
        ("backend-token-0", vec![(5, id.as_str()), (6, "second")]),
        ("bob-token", vec![(99, id.as_str())]),
    ];
    for (token, rows) in rows {
        let items = rows
            .into_iter()
            .map(|(ticks, id)| {
                let mut item = movie(id, "Sunrise");
                item["UserData"]["PlaybackPositionTicks"] = json!(ticks);
                item
            })
            .collect::<Vec<_>>();
        Mock::given(path("/Items"))
            .and(wiremock::matchers::header_regex("authorization", token))
            .respond_with(list(items))
            .mount(&f.upstreams[0])
            .await;
    }
    mount(&f, 1, "/Items", list(vec![])).await;
    for user in [&f.user, &f.other] {
        f.request(Method::GET, INVENTORY, user, "tv")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    for (user, movies, ticks) in [(&f.user, 2, 5), (&f.other, 1, 99), (&f.user, 2, 5)] {
        let read = |route: String| send(&f, f.request(Method::GET, &route, user, "tv"));
        let (counts, requests) = read("/Items/Counts".into()).await;
        assert_eq!(counts.json()["MovieCount"], movies);
        assert_eq!(requests, [""; 0]);
        let (data, requests) = read(format!("/UserItems/{}/UserData", f.items[0])).await;
        assert_eq!(data.json()["PlaybackPositionTicks"], ticks);
        assert_eq!(data.json()["ItemId"], f.items[0]);
        assert_eq!(requests, [""; 0]);
    }
    // Naming another viewer does not select that viewer's index.
    mount(&f, 0, "/Items/Counts", document(json!({"MovieCount": 40}))).await;
    let route = format!("/Items/Counts?UserId={}", f.user.id);
    let (reply, requests) = send_recorded(&f, f.request(Method::GET, &route, &f.other, "tv")).await;
    assert_eq!(reply.json()["MovieCount"], 40);
    assert_eq!(requests.len(), 1);
    let authorization = requests[0].1.headers["authorization"].to_str().unwrap();
    assert!(authorization.contains("bob-token"), "{authorization}");
}

// --- Aliases ----------------------------------------------------------------

/// Every spelling of a route takes the same decision, with the URL prefix, at
/// the root, or with a prefix that looks like a route.
async fn alias_contract(prefix: Option<&str>) {
    let f = Fixture::with_prefix(config(), prefix).await;
    f.healthy().await;
    mount_movies(&f).await;
    for server in 0..2 {
        mount(
            &f,
            server,
            "/Genres",
            list(if server == 0 {
                vec![json!({"Id": "drama", "Name": "Film Noir", "Type": "Genre"})]
            } else {
                vec![]
            }),
        )
        .await;
    }
    let (viewer, id) = (&f.user.id, &f.items[0]);
    let groups = [
        vec![
            "/Items/Counts".to_owned(),
            "/items/counts".into(),
            "/ITEMS/Counts".into(),
            "/iTeMs/cOuNtS".into(),
            "/Items/Counts/".into(),
            "/Items/Counts?Recursive=TRUE".into(),
        ],
        vec![
            "/Search/Hints?SearchTerm=sun&IncludeItemTypes=Movie".into(),
            "/search/hints?searchterm=sun&includeitemtypes=Movie".into(),
            "/SEARCH/HINTS?SEARCHTERM=sun&INCLUDEITEMTYPES=Movie".into(),
        ],
        vec![
            "/Genres/Film%20Noir".into(),
            "/genres/film%20noir".into(),
            "/GENRES/Film%20Noir".into(),
            format!("/Genres/Film%20Noir?userId={viewer}"),
        ],
        vec![
            format!("/UserItems/{id}/UserData"),
            format!("/useritems/{id}/userdata"),
            format!("/USERITEMS/{id}/USERDATA?USERID={viewer}"),
        ],
        vec!["/Trailers".into(), "/trailers".into(), "/TRAILERS/".into()],
        vec![
            format!("/Items?Ids={id}"),
            format!("/items?ids={id}"),
            format!("/Users/{viewer}/Items?Ids={id}"),
            format!("/users/{viewer}/items?IDS={id}"),
        ],
        vec![
            INVENTORY.into(),
            "/items?recursive=true".into(),
            format!("/Items?userId={viewer}&Recursive=true"),
            format!("/Users/{viewer}/Items?Recursive=true"),
            format!("/users/{viewer}/items?recursive=true"),
        ],
    ];
    index(&f, INVENTORY).await;
    index(&f, "/Genres").await;
    for group in &groups {
        let canonical = hit(&f, &group[0]).await;
        for alias in &group[1..] {
            assert_eq!(hit(&f, alias).await, canonical, "{alias}");
        }
    }
    assert_eq!(hit(&f, &groups[0][0]).await["MovieCount"], 2);
    assert_eq!(hit(&f, &groups[1][0]).await["TotalRecordCount"], 2);
    assert_eq!(hit(&f, &groups[2][0]).await["Name"], "Film Noir");
    assert_eq!(hit(&f, &groups[3][0]).await["ItemId"], *id);
    assert_eq!(hit(&f, &groups[5][0]).await["Items"][0]["Id"], *id);

    // The same spellings also miss alike: one request to one backend. Counts
    // build the inventory instead.
    Mock::given(wiremock::matchers::any())
        .respond_with(document(json!({"MovieCount": 7})))
        .with_priority(9)
        .mount(&f.upstreams[0])
        .await;
    f.state.catalog_snapshots.invalidate_viewer(&f.user.id);
    for alias in groups[1..5].iter().flatten() {
        let (reply, requests) = send(&f, get(&f, alias)).await;
        assert_eq!(reply.json()["MovieCount"], 7, "{alias}");
        assert_eq!(requests.len(), 1, "{alias}: {requests:?}");
        assert!(requests[0].starts_with("0 GET /"), "{alias}: {requests:?}");
        f.state.catalog_snapshots.invalidate_viewer(&f.user.id);
    }
}

contract_test!(
    aliases_share_the_workflow_below_a_prefix,
    alias_contract,
    Some("proxy")
);
contract_test!(aliases_share_the_workflow_at_the_root, alias_contract, None);
contract_test!(
    aliases_share_the_workflow_below_a_prefix_named_like_a_route,
    alias_contract,
    Some("items")
);

// --- Conditional requests and other methods ---------------------------------

#[tokio::test]
async fn conditional_and_ranged_reads_bypass_the_index_and_keep_the_backend_response() {
    let f = movies().await;
    for server in 0..2 {
        mount(
            &f,
            server,
            "/Genres",
            list(if server == 0 {
                vec![json!({"Id": "drama", "Name": "Drama", "Type": "Genre"})]
            } else {
                vec![]
            }),
        )
        .await;
    }
    index(&f, INVENTORY).await;
    index(&f, "/Genres").await;
    let original = f.original(0).await;
    let partial = ResponseTemplate::new(206)
        .set_body_raw(r#"{"Partial":true}"#, "application/json")
        .insert_header("Content-Range", "bytes 0-15/64")
        .insert_header("Accept-Ranges", "bytes");
    for (name, value, status, response) in [
        ("If-None-Match", "\"v1\"", 304, ResponseTemplate::new(304)),
        (
            "If-Modified-Since",
            "Wed, 21 Oct 2026 07:28:00 GMT",
            304,
            ResponseTemplate::new(304),
        ),
        ("Range", "bytes=0-15", 206, partial),
        (
            "Cache-Control",
            "no-cache",
            200,
            document(json!({"Fresh": true})),
        ),
    ] {
        Mock::given(move |request: &wiremock::Request| {
            request
                .headers
                .get(name)
                .is_some_and(|sent| sent.to_str().unwrap() == value)
        })
        .respond_with(
            response
                .insert_header("ETag", "\"v1\"")
                .insert_header("Last-Modified", "Wed, 21 Oct 2026 07:28:00 GMT"),
        )
        .with_priority(1)
        .mount(&f.upstreams[0])
        .await;
        for (route, target) in [
            (
                "/Search/Hints?SearchTerm=sun&IncludeItemTypes=Movie".to_owned(),
                "/Search/Hints".to_owned(),
            ),
            ("/Genres/Drama".into(), "/Genres/Drama".into()),
            ("/Trailers".into(), "/Trailers".into()),
            ("/Shows/Upcoming".into(), "/Shows/Upcoming".into()),
            (
                format!("/UserItems/{}/UserData", f.items[0]),
                format!("/UserItems/{original}/UserData"),
            ),
            ("/ITEMS/COUNTS".into(), "/ITEMS/COUNTS".into()),
        ] {
            let context = format!("{route}, {name}");
            let local = hit(&f, &route).await;
            let (reply, requests) = send(&f, get(&f, &route).header(name, value)).await;
            assert_eq!(requests, [format!("0 GET {target}")], "{context}");
            assert_eq!(reply.status.as_u16(), status, "{context}");
            assert_eq!(reply.headers["etag"], "\"v1\"", "{context}");
            assert!(reply.headers.contains_key("last-modified"), "{context}");
            match status {
                304 => reply.assert_bodyless(&context),
                206 => {
                    assert_eq!(reply.headers["content-range"], "bytes 0-15/64");
                    assert_eq!(reply.headers["accept-ranges"], "bytes");
                    assert_eq!(reply.body, br#"{"Partial":true}"#);
                }
                _ => assert_eq!(reply.json(), json!({"Fresh": true})),
            }
            // The bypass neither replaces nor invalidates the local answer.
            assert_eq!(hit(&f, &route).await, local, "{context}");
        }
        // The item route bypasses the index too, but renders its own headers.
        let (reply, requests) = send(&f, get(&f, "/Items/Counts").header(name, value)).await;
        assert_eq!(requests, ["0 GET /Items/Counts"], "{name}");
        assert_eq!(reply.status == StatusCode::NOT_MODIFIED, status == 304);
    }
}

#[tokio::test]
async fn other_methods_on_locally_readable_paths_reach_the_backend_unchanged() {
    let f = movies().await;
    let original = f.original(0).await;
    let item = f.items[0].clone();
    for verb in ["POST", "DELETE", "HEAD"] {
        Mock::given(method(verb))
            .respond_with(
                ResponseTemplate::new(202)
                    .insert_header("X-Extension", verb)
                    .set_body_json(json!({"Accepted": true})),
            )
            .mount(&f.upstreams[0])
            .await;
    }
    let routes = [
        (
            "/Search/Hints?SearchTerm=sun&IncludeItemTypes=Movie".to_owned(),
            "/Search/Hints".to_owned(),
        ),
        ("/Genres/Drama".into(), "/Genres/Drama".into()),
        ("/Trailers".into(), "/Trailers".into()),
        ("/Shows/Upcoming".into(), "/Shows/Upcoming".into()),
        (
            format!("/UserItems/{item}/UserData"),
            format!("/UserItems/{original}/UserData"),
        ),
        ("/Items/Counts".into(), "/Items/Counts".into()),
        ("/items/counts".into(), "/items/counts".into()),
        (format!("/Items/{item}"), format!("/Items/{original}")),
    ];
    for (route, target) in &routes {
        for verb in [Method::HEAD, Method::POST, Method::DELETE] {
            let context = format!("{verb} {route}");
            index(&f, INVENTORY).await;
            let mut request = f.request(verb.clone(), route, &f.user, "tv");
            if verb == Method::POST {
                request = request.json(&json!({"Id": item, "Opaque": [1, 2]}));
            }
            let (reply, requests) = send_recorded(&f, request).await;
            let [(0, sent)] = requests.as_slice() else {
                panic!("{context}: {} requests", requests.len());
            };
            assert_eq!(sent.method.as_str(), verb.as_str(), "{context}");
            assert_eq!(sent.url.path(), target, "{context}");
            if verb == Method::POST {
                assert_eq!(
                    serde_json::from_slice::<Value>(&sent.body).unwrap(),
                    json!({"Id": original, "Opaque": [1, 2]}),
                    "{context}"
                );
            }
            if verb == Method::HEAD {
                reply.assert_bodyless(&context);
                // Item routes parse a document, which HEAD does not have. Only
                // the catch-all can preserve the backend's status today.
                if route.to_ascii_lowercase().starts_with("/items/") {
                    continue;
                }
            } else {
                assert_eq!(reply.body, br#"{"Accepted":true}"#, "{context}");
            }
            assert_eq!(reply.status, StatusCode::ACCEPTED, "{context}");
            assert_eq!(reply.headers["x-extension"], verb.as_str(), "{context}");
        }
    }
    // HEAD leaves the index usable; a write to the catalog discards it.
    index(&f, INVENTORY).await;
    send(&f, f.request(Method::HEAD, "/Trailers", &f.user, "tv")).await;
    hit(&f, "/Items/Counts").await;
    send(&f, f.request(Method::POST, "/Items/Counts", &f.user, "tv")).await;
    miss(&f, "/Items/Counts", &["0 GET /Items", "1 GET /Items"]).await;
}

#[tokio::test]
async fn unsupported_methods_on_local_routes_are_rejected_locally() {
    let f = movies().await;
    for (verb, route, allow) in [
        (Method::PUT, "/Items/Counts", "GET,HEAD,POST,DELETE"),
        (Method::PATCH, "/items/counts", "GET,HEAD,POST,DELETE"),
        (Method::POST, INVENTORY, "GET,HEAD"),
        (Method::DELETE, "/Genres", "GET,HEAD"),
        (Method::POST, "/Items/Filters", "GET,HEAD"),
        (Method::DELETE, "/UserViews", "GET,HEAD"),
    ] {
        let (reply, requests) = send(&f, f.request(verb.clone(), route, &f.user, "tv")).await;
        assert_eq!(
            reply.status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{verb} {route}"
        );
        assert_eq!(reply.headers["allow"], allow, "{verb} {route}");
        assert_eq!(requests, [""; 0], "{verb} {route}");
    }
}

// --- Response contracts -----------------------------------------------------

#[tokio::test]
async fn local_and_fetched_json_agree_on_ids_user_data_and_paging() {
    let f = fixture().await;
    let id = f.original(0).await;
    let rows = vec![movie(&id, "Sunrise"), movie("second", "Sunset")];
    mount_items(&f, 0, rows.clone()).await;
    mount_items(&f, 1, vec![]).await;
    let genre = json!({"Id": "drama", "Name": "Drama", "Type": "Genre"});
    mount(&f, 0, "/Genres", list(vec![genre.clone()])).await;
    mount(&f, 1, "/Genres", list(vec![])).await;
    mount(&f, 0, "/Genres/Drama", document(genre)).await;
    mount(
        &f,
        0,
        &format!("/UserItems/{id}/UserData"),
        document(rows[0]["UserData"].clone()),
    )
    .await;
    // Jellyfin pages hints itself and reports the total before paging.
    mount(
        &f,
        0,
        "/Search/Hints",
        document(
            json!({"SearchHints": [{"Id": "second", "ItemId": "second", "Name": "Sunset",
            "Type": "Movie", "MatchedTerm": "sun"}], "TotalRecordCount": 2}),
        ),
    )
    .await;
    let item = &f.items[0];
    let documents = [
        format!("/UserItems/{item}/UserData"),
        "/Genres/Drama".to_owned(),
        "/Search/Hints?SearchTerm=sun&IncludeItemTypes=Movie&StartIndex=1&Limit=1".into(),
        format!("/Items?Ids={item}"),
    ];
    let pages = [
        "/Items?Recursive=true&IncludeItemTypes=Movie&StartIndex=1&Limit=1".to_owned(),
        "/Items?Recursive=true&IncludeItemTypes=Movie&SearchTerm=sun&Limit=1".into(),
        "/Items?Recursive=true&IncludeItemTypes=Movie&StartIndex=5&Limit=1".into(),
    ];
    let mut fetched = Vec::new();
    for route in documents.iter().chain(&pages) {
        f.state.catalog_snapshots.expire();
        let (reply, requests) = send(&f, get(&f, route)).await;
        assert!(!requests.is_empty(), "{route}");
        fetched.push(reply.json());
    }
    f.state.catalog_snapshots.expire();
    index(&f, INVENTORY).await;
    index(&f, "/Genres").await;
    for (route, fetched) in documents.iter().chain(&pages).zip(fetched) {
        assert_eq!(hit(&f, route).await, fetched, "{route}");
    }
    let (reply, _) = send(&f, get(&f, &documents[0])).await;
    assert_eq!(reply.json()["ItemId"], *item);
    let page = hit(&f, &pages[0]).await;
    assert_eq!(page["TotalRecordCount"], 2);
    assert_eq!(page["StartIndex"], 1);
    assert_eq!(page["Items"].as_array().unwrap().len(), 1);
    assert_eq!(page["Items"][0]["UserData"]["PlaybackPositionTicks"], 5);
}

/// Responses with every hop-by-hop header, including nominated ones.
fn transport_headers(response: ResponseTemplate) -> ResponseTemplate {
    response
        .insert_header("Connection", "x-hop, x-second")
        .insert_header("X-Hop", "1")
        .insert_header("X-Second", "2")
        .insert_header("Keep-Alive", "timeout=5")
        .insert_header("Proxy-Authenticate", "Basic")
        .insert_header("Trailer", "x-checksum")
        .insert_header("Upgrade", "h2c")
        .insert_header("ETag", "\"v1\"")
        .insert_header("X-Extension", "retained")
}

#[tokio::test]
async fn forwarded_responses_keep_status_and_end_to_end_headers_only() {
    let f = fixture().await;
    let id = f.original(0).await;
    let status = Arc::new(AtomicUsize::new(200));
    let current = status.clone();
    Mock::given(path("/Plugin/Action"))
        .respond_with(move |_: &wiremock::Request| {
            let status = current.load(Ordering::SeqCst) as u16;
            transport_headers(match status {
                204 | 304 => ResponseTemplate::new(status),
                _ => ResponseTemplate::new(status).set_body_json(json!({"ItemId": id})),
            })
        })
        .mount(&f.upstreams[0])
        .await;
    for expected in [200, 201, 204, 304, 404, 409, 503] {
        status.store(expected, Ordering::SeqCst);
        for verb in [Method::GET, Method::HEAD, Method::POST, Method::DELETE] {
            let context = format!("{verb} {expected}");
            let request = f
                .request(verb.clone(), "/Plugin/Action", &f.user, "tv")
                .header("Connection", "x-client-hop")
                .header("X-Client-Hop", "1")
                .header("X-Extension", "client");
            let (reply, requests) = send_recorded(&f, request).await;
            assert_eq!(usize::from(reply.status.as_u16()), expected, "{context}");
            for name in [
                "connection",
                "x-hop",
                "x-second",
                "keep-alive",
                "proxy-authenticate",
                "trailer",
                "upgrade",
                "transfer-encoding",
            ] {
                assert!(!reply.headers.contains_key(name), "{context}: {name}");
            }
            assert_eq!(reply.headers["etag"], "\"v1\"", "{context}");
            assert_eq!(reply.headers["x-extension"], "retained", "{context}");
            if verb == Method::HEAD || matches!(expected, 204 | 304) {
                reply.assert_bodyless(&context);
            } else {
                // The translated body replaces the backend's length.
                assert_eq!(
                    serde_json::from_slice::<Value>(&reply.body).unwrap(),
                    json!({"ItemId": f.items[0]}),
                    "{context}"
                );
                assert_eq!(
                    reply.headers["content-length"],
                    reply.body.len().to_string(),
                    "{context}"
                );
            }
            let [(0, sent)] = requests.as_slice() else {
                panic!("{context}: {} requests", requests.len());
            };
            assert!(!sent.headers.contains_key("x-client-hop"), "{context}");
            assert_eq!(sent.headers["x-extension"], "client", "{context}");
        }
    }
}

#[tokio::test]
async fn status_only_actions_never_relay_a_body() {
    let f = fixture().await;
    let source =
        json!({"MediaSource": {"Id": "source", "LiveStreamId": "live", "MediaStreams": []}});
    let playback = json!({"PlaySessionId": "play", "MediaSources": [{"Id": "source"}]});
    let route = format!("/Items/{}/PlaybackInfo", f.original(0).await);
    mount(&f, 0, &route, document(playback)).await;
    let negotiate = format!("/Items/{}/PlaybackInfo", f.items[0]);
    let (negotiated, _) = send(
        &f,
        f.request(Method::POST, &negotiate, &f.user, "tv")
            .json(&json!({"DeviceProfile": {}})),
    )
    .await;
    assert_eq!(negotiated.json()["PlaySessionId"], "play");
    mount(&f, 0, "/LiveStreams/Open", document(source)).await;
    let (opened, _) = send(
        &f,
        f.request(
            Method::POST,
            &format!("/LiveStreams/Open?ItemId={}&PlaySessionId=play", f.items[0]),
            &f.user,
            "tv",
        )
        .json(&json!({"OpenToken": "opaque"})),
    )
    .await;
    let live = opened.json()["MediaSource"]["LiveStreamId"]
        .as_str()
        .unwrap()
        .to_owned();
    // The first failure keeps the stream open for the second attempt.
    for status in [503, 200] {
        Mock::given(path("/LiveStreams/Close"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("X-Internal", "1")
                    .set_body_json(json!({"Detail": "backend"})),
            )
            .up_to_n_times(1)
            .mount(&f.upstreams[0])
            .await;
        let close = format!("/LiveStreams/Close?LiveStreamId={live}");
        let (reply, requests) = send(&f, f.request(Method::POST, &close, &f.user, "tv")).await;
        assert_eq!(requests, ["0 POST /LiveStreams/Close"]);
        assert_eq!(reply.status.as_u16(), status);
        assert!(!reply.headers.contains_key("x-internal"));
        reply.assert_bodyless(&close);
    }
    // Handled by the proxy itself.
    let (reply, requests) = send(
        &f,
        f.request(Method::POST, "/Sessions/Capabilities/Full", &f.user, "tv")
            .json(&json!({"SupportsMediaControl": true})),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert_eq!(requests, [""; 0]);
    reply.assert_bodyless("capabilities");
}
