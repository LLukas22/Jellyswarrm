//! Negative and transport variants shared by the library/streaming contracts.
use super::*;
use wiremock::{
    matchers::{method, path, query_param},
    Mock, ResponseTemplate,
};

/// Give the second viewer an account on the first server only.
pub(super) async fn map_other_viewer(f: &Fixture) {
    let allowed = f
        .state
        .media_storage
        .item(&f.items[0].as_str().into())
        .await
        .unwrap()
        .unwrap()
        .server;
    f.state
        .user_authorization
        .add_server_mapping(&f.other.id, &allowed, "bob", &"password".into())
        .await
        .unwrap();
    f.state
        .user_authorization
        .bind_fixture_login(
            &f.other.id,
            &allowed,
            &Authorization::parse(&auth(&f.other, "tv")).unwrap(),
            "bob-token-0".into(),
            "bob-user-0".into(),
            None,
        )
        .await
        .unwrap();
}

/// Save a listing for the first viewer that holds both items, then forget the
/// requests that built it. A denied caller must not see "Secret film".
pub(super) async fn saved_listing(f: &Fixture) {
    for (index, upstream) in f.upstreams.iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": f.original(index).await, "Type": "Movie", "Name": "Secret film"}],
                "TotalRecordCount": 1, "StartIndex": 0,
            })))
            .mount(upstream)
            .await;
    }
    for route in [
        "/Items?Recursive=true",
        "/Search/Hints?SearchTerm=secret&IncludeItemTypes=Movie",
    ] {
        let response = f
            .request(reqwest::Method::GET, route, &f.user, "tv")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        assert!(response.text().await.unwrap().contains("Secret film"));
        for upstream in &f.upstreams {
            upstream.reset().await;
        }
    }
}

/// Take servers offline as a health check would and leave no recorded requests.
pub(super) async fn take_offline(f: &Fixture, offline: &[usize]) {
    for (index, upstream) in f.upstreams.iter().enumerate() {
        if !offline.contains(&index) {
            Mock::given(path("/System/Info/Public"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"ServerName":"Backend"})),
                )
                .mount(upstream)
                .await;
        }
    }
    f.state.server_storage.check_servers_health().await;
    for upstream in &f.upstreams {
        upstream.reset().await;
    }
}

/// Every place a client can name an item outside the listing query parameters.
/// `also` is a second item in the same request.
fn item_selections(id: &str, also: &str) -> Vec<(reqwest::Method, String, Value)> {
    use reqwest::Method;
    let get = |route: String| (Method::GET, route, Value::Null);
    vec![
        get(format!("/PlayingItems/{id}")),
        get(format!("/playingitems/{id}")),
        get(format!("/Videos/{id}/Trickplay/320/0.jpg")),
        get(format!("/Plugin/Config?ItemId={id}")),
        get(format!("/Plugin/Config?itemid={id}")),
        get(format!("/Plugin/Config?ItemId={also}&MediaSourceId={id}")),
        get(format!("/Plugin/Config?Ids={also},{id}")),
        get(format!("/Search/Hints?SearchTerm=secret&ParentId={id}")),
        get(format!("/Items/Counts?ParentId={id}")),
        (Method::DELETE, format!("/Items/{id}"), Value::Null),
        (Method::POST, "/BodyLookup".into(), json!({"ItemId": id})),
        (
            Method::POST,
            "/BodyLookup".into(),
            json!({"Ids": [also, id]}),
        ),
        (
            Method::POST,
            "/BodyLookup".into(),
            json!({"Nested": [{"ItemId": id}]}),
        ),
    ]
}

async fn send(
    f: &Fixture,
    user: &crate::auth::service::LocalUser,
    (verb, route, body): &(reqwest::Method, String, Value),
) -> reqwest::Response {
    let mut request = f.request(verb.clone(), route, user, "tv");
    if !body.is_null() {
        request = request.json(body);
    }
    request.send().await.unwrap()
}

#[tokio::test]
async fn source_owned_requests_reject_foreign_viewers_before_upstream() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    for (verb, route, body) in [
        (
            reqwest::Method::GET,
            format!("/Items/{}", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Videos/{}/stream.mp4", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Items/{}?Fields=Overview", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Items/{}/Ancestors", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/UserItems/{}/UserData", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Items/{}/Images/Primary", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::POST,
            format!("/Items/{}/PlaybackInfo", f.items[1]),
            json!({"DeviceProfile":{}}),
        ),
        (
            reqwest::Method::DELETE,
            format!("/UserPlayedItems/{}?UserId={}", f.items[1], f.other.id),
            Value::Null,
        ),
        (
            reqwest::Method::POST,
            format!("/Playlists/{}/Items?Ids={}", f.items[1], f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Videos/{}/AdditionalParts", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::POST,
            format!("/Items/{}", f.items[1]),
            json!({"Id":f.items[1],"Name":"Edit"}),
        ),
        (
            reqwest::Method::POST,
            format!("/Items/RemoteSearch/Apply/{}", f.items[1]),
            json!({"Name":"Edit"}),
        ),
        (
            reqwest::Method::GET,
            format!("/LiveTv/Timers/Defaults?ProgramId={}", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::POST,
            "/LiveTv/Timers".into(),
            json!({"ProgramId":f.items[1],"Name":"Recording"}),
        ),
        (
            reqwest::Method::POST,
            "/LiveTv/SeriesTimers".into(),
            json!({"ProgramId":f.items[1],"Name":"Series"}),
        ),
    ] {
        let mut request = f.request(verb, &route, &f.other, "tv");
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "foreign request: {route}"
        );
    }
    f.no_upstream_requests().await;
}

#[tokio::test]
async fn partially_mapped_user_cannot_access_another_backend() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    map_other_viewer(&f).await;
    let original = f.original(0).await;
    Mock::given(method("GET"))
        .and(path(format!("/Items/{original}")))
        .respond_with(move |request: &wiremock::Request| {
            assert!(request
                .headers
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("bob-token-0"));
            ResponseTemplate::new(200)
                .set_body_json(json!({"Id":original,"Type":"Movie","Name":"Allowed"}))
        })
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let response = f
        .request(
            reqwest::Method::GET,
            &format!("/Items/{}", f.items[0]),
            &f.other,
            "tv",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap()["Id"], f.items[0]);
    let before = f.upstreams[0].received_requests().await.unwrap().len();
    for (verb, route, body) in [
        (
            reqwest::Method::GET,
            format!("/Items/{}", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Items/{}?MediaSourceId={}", f.items[0], f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Items/{}?MediaSourceId={}", f.items[1], f.items[0]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Videos/{}/stream.mp4", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!(
                "/Videos/{}/master.m3u8?ApiKey={}&DeviceId=tv",
                f.items[1], f.other.fixture_token
            ),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Items/{}/Images/Primary", f.items[1]),
            Value::Null,
        ),
        (
            reqwest::Method::POST,
            format!("/Items/{}/PlaybackInfo", f.items[1]),
            json!({"DeviceProfile":{}}),
        ),
        (
            reqwest::Method::POST,
            "/LiveTv/Timers".into(),
            json!({"ProgramId":f.items[1]}),
        ),
        (
            reqwest::Method::POST,
            "/LiveTv/SeriesTimers".into(),
            json!({"ProgramId":f.items[1]}),
        ),
    ] {
        let request = if route.contains("ApiKey=") {
            reqwest::Client::new().request(verb, format!("{}{route}", f.url))
        } else {
            f.request(verb, &route, &f.other, "tv")
        };
        let response = request.json(&body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{route}");
    }
    assert_eq!(
        f.upstreams[0].received_requests().await.unwrap().len(),
        before
    );
    assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn source_owned_read_propagates_upstream_errors_without_other_backend_fallback() {
    for status in [401, 403, 404, 500, 503] {
        let f = Fixture::for_scenario(Scenario::NormalServers).await;
        f.healthy().await;
        let original = f.original(1).await;
        Mock::given(method("GET"))
            .and(path(format!("/Items/{original}")))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&f.upstreams[1])
            .await;
        let response = f
            .request(
                reqwest::Method::GET,
                &format!("/Items/{}", f.items[1]),
                &f.user,
                "tv",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert!(f.upstreams[0].received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn header_and_query_authentication_translate_to_the_same_backend_identity() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(1).await;
    Mock::given(method("GET"))
        .and(path(format!("/Videos/{original}/stream.mp4")))
        .and(query_param("Static", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"media"))
        .expect(3)
        .mount(&f.upstreams[1])
        .await;
    for mode in ["Authorization", "X-MediaBrowser-Token", "ApiKey"] {
        let mut request = reqwest::Client::new().get(format!(
            "{}/Videos/{}/stream.mp4?Static=true&DeviceId=tv",
            f.url, f.items[1]
        ));
        request = match mode {
            "Authorization" => request.header(mode, auth(&f.user, "tv")),
            "ApiKey" => request.query(&[(mode, &f.user.fixture_token)]),
            _ => request.header(mode, &f.user.fixture_token),
        };
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{mode}");
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"media");
    }
    let requests = f.upstreams[1].received_requests().await.unwrap();
    for request in requests {
        let identity = format!("{:?} {}", request.headers, request.url);
        assert!(identity.contains("backend-token-1"));
        assert!(!identity.contains(&f.user.fixture_token));
    }
    assert!(f.upstreams[0].received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn normalized_uuid_and_lowercase_route_have_the_same_owner() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(1).await;
    let id = uuid::Uuid::parse_str(&f.items[1])
        .unwrap()
        .hyphenated()
        .to_string()
        .to_uppercase();
    for (prefix, item) in [("Items", f.items[1].as_str()), ("items", id.as_str())] {
        Mock::given(method("GET"))
            .and(path(format!("/{prefix}/{original}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"Id":original,"Type":"Movie","Name":"Movie"})),
            )
            .expect(1)
            .mount(&f.upstreams[1])
            .await;
        let response = f
            .request(
                reqwest::Method::GET,
                &format!("/{prefix}/{item}?userid={}", f.user.id),
                &f.user,
                "tv",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().await.unwrap()["Id"], f.items[1]);
    }
    assert!(f.upstreams[0].received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn head_on_image_resource_preserves_metadata_without_response_bytes() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(1).await;
    Mock::given(method("HEAD"))
        .and(path(format!("/Items/{original}/Images/Primary")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "image/jpeg")
                .insert_header("ETag", "image-tag"),
        )
        .expect(1)
        .mount(&f.upstreams[1])
        .await;
    let response = f
        .request(
            reqwest::Method::HEAD,
            &format!("/Items/{}/Images/Primary", f.items[1]),
            &f.user,
            "tv",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["ETag"], "image-tag");
    assert!(response.bytes().await.unwrap().is_empty());
    assert!(f.upstreams[0].received_requests().await.unwrap().is_empty());
}

scenario_test!(
    catalog_answers_unauthorized_only_when_every_server_rejects_the_login,
    unauthorized_only_when_every_server_rejects
);
async fn unauthorized_only_when_every_server_rejects(scenario: Scenario) {
    for (a, b, expected) in [
        (401, 401, StatusCode::UNAUTHORIZED),
        (401, 503, StatusCode::SERVICE_UNAVAILABLE),
        (503, 503, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let f = Fixture::for_scenario(scenario).await;
        f.healthy().await;
        for (upstream, status) in f.upstreams.iter().zip([a, b]) {
            upstream.reset().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({})))
                .mount(upstream)
                .await;
        }
        for route in [
            "/UserViews",
            "/Items?Recursive=true",
            "/Items?Recursive=true&SearchTerm=film",
            "/Items/Latest",
            "/UserItems/Resume",
            "/Shows/NextUp",
            "/Items/Filters",
            "/Library/MediaFolders",
            &format!("/Items?Ids={}", f.items.join(",")),
        ] {
            let response = f
                .request(reqwest::Method::GET, route, &f.user, "tv")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{route}: A={a}, B={b}");
        }
    }
}

#[tokio::test]
async fn foreign_ids_are_denied_wherever_the_client_supplies_them() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    saved_listing(&f).await;
    map_other_viewer(&f).await;
    let (own, foreign) = (f.items[0].as_str(), f.items[1].as_str());

    let mut denied = item_selections(foreign, own);
    denied.extend(
        [
            format!("/Items?ParentId={foreign}"),
            format!("/Items?SeriesId={foreign}"),
            format!("/Items?GenreIds={own},{foreign}"),
            format!("/Users/{}/Items?ParentId={foreign}", f.other.id),
            format!("/Shows/{foreign}/Episodes"),
        ]
        .map(|route| (reqwest::Method::GET, route, Value::Null)),
    );
    for request in &denied {
        let response = send(&f, &f.other, request).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{request:?}");
        assert_eq!(response.text().await.unwrap(), "", "{request:?}");
    }
    // A batch lookup omits the foreign item instead of failing.
    let batch = (
        reqwest::Method::GET,
        format!("/Items?Ids={foreign}"),
        Value::Null,
    );
    let response = send(&f, &f.other, &batch).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap()["Items"], json!([]));
    f.no_upstream_requests().await;

    // The same requests reach the server this viewer does have an account on.
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&f.upstreams[0])
        .await;
    let allowed = item_selections(own, own);
    for request in &allowed {
        let response = send(&f, &f.other, request).await;
        assert_eq!(response.status(), StatusCode::OK, "{request:?}");
    }
    let requests = f.upstreams[0].received_requests().await.unwrap();
    assert_eq!(requests.len(), allowed.len());
    for request in requests {
        let sent = format!("{request:?}");
        assert!(sent.contains("bob-token-0"), "{sent}");
    }
    assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn viewer_without_servers_gets_neither_saved_listings_nor_backend_data() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    saved_listing(&f).await;
    for (route, expected) in [
        ("/Items?Recursive=true".into(), StatusCode::BAD_REQUEST),
        (
            format!("/Items?Recursive=true&UserId={}", f.user.id),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/Users/{}/Items?Recursive=true", f.user.id),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/Items?Ids={}", f.items[0]),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/Search/Hints?SearchTerm=secret&IncludeItemTypes=Movie".into(),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "/SomePlugin/Configuration".into(),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let request = (reqwest::Method::GET, route, Value::Null);
        let response = send(&f, &f.other, &request).await;
        assert_eq!(response.status(), expected, "{request:?}");
        assert_eq!(response.text().await.unwrap(), "", "{request:?}");
    }
    f.no_upstream_requests().await;
}

#[tokio::test]
async fn supplied_user_ids_never_replace_the_callers_identity() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    saved_listing(&f).await;
    map_other_viewer(&f).await;
    Mock::given(path("/Users/bob-user-0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Id":"bob-user-0", "Name":"bob", "ServerId":"backend",
            "Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"},
        })))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items":[{"Id":"visible","Type":"Movie","Name":"Visible film"}],
            "TotalRecordCount":1, "StartIndex":0,
        })))
        .with_priority(10)
        .mount(&f.upstreams[0])
        .await;
    let claimed = &f.user.id;
    for request in [
        (
            reqwest::Method::GET,
            format!("/Items?Recursive=true&UserId={claimed}"),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/Users/{claimed}/Items?Recursive=true"),
            Value::Null,
        ),
        (
            reqwest::Method::GET,
            format!("/SomePlugin/Configuration?UserId={claimed}"),
            Value::Null,
        ),
        (
            reqwest::Method::POST,
            "/SomePlugin/Configuration".into(),
            json!({"UserId": claimed}),
        ),
    ] {
        let response = send(&f, &f.other, &request).await;
        assert_eq!(response.status(), StatusCode::OK, "{request:?}");
        let body = response.text().await.unwrap();
        assert!(body.contains("Visible film"), "{request:?}: {body}");
        assert!(!body.contains("Secret film"), "{request:?}: {body}");
    }
    // The user document is always the caller's own.
    let request = (
        reqwest::Method::GET,
        format!("/Users/{claimed}"),
        Value::Null,
    );
    let user: Value = send(&f, &f.other, &request).await.json().await.unwrap();
    assert_eq!(user["Id"], f.other.id.as_str());
    assert_eq!(user["Name"], "bob");

    for request in f.upstreams[0].received_requests().await.unwrap() {
        let sent = format!("{request:?}");
        assert!(sent.contains("bob-token-0"), "{sent}");
        assert!(!sent.contains("backend-token"), "{sent}");
    }
    f.upstreams[0].verify().await;
    assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn offline_owners_are_refused_without_asking_another_server() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    take_offline(&f, &[1]).await;
    let (online, offline) = (f.items[0].as_str(), f.items[1].as_str());
    for request in item_selections(offline, online) {
        let response = send(&f, &f.user, &request).await;
        let status = response.status();
        if request.2["Ids"].is_array() {
            // One ID per server is a tie, and either server may be picked. The
            // online one then rejects the mixed batch with 400.
            assert!(
                matches!(
                    status,
                    StatusCode::BAD_REQUEST | StatusCode::SERVICE_UNAVAILABLE
                ),
                "{request:?}: {status}"
            );
        } else {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{request:?}");
        }
    }
    f.no_upstream_requests().await;

    take_offline(&f, &[0, 1]).await;
    for request in item_selections(offline, online) {
        let response = send(&f, &f.user, &request).await;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{request:?}"
        );
    }
    f.no_upstream_requests().await;
}

#[tokio::test]
async fn foreign_ids_stay_denied_while_the_viewers_own_server_is_offline() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    saved_listing(&f).await;
    map_other_viewer(&f).await;
    // The foreign owner stays online, so a missed check would reach it.
    take_offline(&f, &[0]).await;
    let (own, foreign) = (f.items[0].as_str(), f.items[1].as_str());
    for route in [
        format!("/Items?ParentId={foreign}"),
        format!("/Items?SeriesId={foreign}"),
        format!("/Items?GenreIds={foreign}"),
        format!("/Shows/{foreign}/Episodes"),
    ] {
        let request = (reqwest::Method::GET, route, Value::Null);
        let response = send(&f, &f.other, &request).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{request:?}");
    }
    // Other routes notice the missing session first and answer 503 today. Only
    // the refusal is the contract, so checking access first may make it 403.
    let mut requests = item_selections(foreign, own);
    requests.push((
        reqwest::Method::GET,
        format!("/Items/{foreign}"),
        Value::Null,
    ));
    for request in requests {
        let response = send(&f, &f.other, &request).await;
        assert!(
            matches!(
                response.status(),
                StatusCode::FORBIDDEN | StatusCode::SERVICE_UNAVAILABLE
            ),
            "{request:?}: {}",
            response.status()
        );
        assert_eq!(response.text().await.unwrap(), "", "{request:?}");
    }
    f.no_upstream_requests().await;
}

#[tokio::test]
async fn read_only_keys_read_plugin_routes_but_cannot_write() {
    use reqwest::Method;
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let key = f
        .state
        .user_authorization
        .create_api_key(&f.user, "read-only")
        .await
        .unwrap()
        .0
        .access_token;
    let client = reqwest::Client::new();
    let item = format!("/Items/{}", f.items[0]);
    for (verb, route) in [
        (Method::POST, "/SomePlugin/Configuration"),
        (Method::PUT, "/SomePlugin/Configuration"),
        (Method::PATCH, "/SomePlugin/Configuration"),
        (Method::DELETE, "/SomePlugin/Configuration"),
        (Method::POST, item.as_str()),
        (Method::DELETE, item.as_str()),
        (Method::POST, "/Sessions/Playing"),
        (Method::POST, "/QuickConnect/Authorize"),
        (Method::POST, "/SyncPlay/New"),
        // Public routes do not exempt a key from the write check.
        (Method::POST, "/System/Ping"),
    ] {
        let url = format!("{}{route}", f.url);
        for request in [
            client.request(verb.clone(), &url).header("X-Emby-Token", &key),
            client.request(verb.clone(), &url).header(
                "Authorization",
                format!("MediaBrowser Client=\"Scan\", Device=\"Scan\", DeviceId=\"scan\", Version=\"1\", Token=\"{key}\""),
            ),
            client.request(verb.clone(), &url).query(&[("api_key", &key)]),
            client.request(verb.clone(), &url).query(&[("ApiKey", &key)]),
        ] {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{verb} {route}");
        }
    }
    f.no_upstream_requests().await;

    for upstream in &f.upstreams {
        Mock::given(method("POST")).and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "User":{"Id":"key-user","Name":"alice","ServerId":"backend","Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"}},
                "AccessToken":"key-login","ServerId":"backend","SessionInfo":{"UserId":"key-user","UserName":"alice","ServerId":"backend"}
            }))).mount(upstream).await;
        Mock::given(path("/SomePlugin/Configuration"))
            .respond_with(ResponseTemplate::new(200))
            .mount(upstream)
            .await;
    }
    for verb in [Method::GET, Method::HEAD] {
        let response = client
            .request(verb, format!("{}/SomePlugin/Configuration", f.url))
            .header("X-Emby-Token", &key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    // The key's owner may still write through the same route.
    let response = f.post("/SomePlugin/Configuration", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut sent = Vec::new();
    for upstream in &f.upstreams {
        for request in upstream.received_requests().await.unwrap() {
            if request.url.path() == "/SomePlugin/Configuration" {
                let text = format!("{request:?}");
                assert!(!text.contains(&key));
                sent.push((request.method.to_string(), text.contains("key-login")));
            }
        }
    }
    assert_eq!(
        sent,
        [
            ("GET".to_owned(), true),
            ("HEAD".to_owned(), true),
            ("POST".to_owned(), false)
        ]
    );
}

#[tokio::test]
async fn catch_all_accepts_every_credential_form_and_prefers_headers_over_the_query() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    map_other_viewer(&f).await;
    Mock::given(path("/SomePlugin/Configuration"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&f.upstreams[0])
        .await;
    let (alice, bob) = (
        f.user.fixture_token.as_str(),
        f.other.fixture_token.as_str(),
    );
    let header = |token: &str| {
        format!("MediaBrowser Client=\"Test\", Device=\"Device tv\", DeviceId=\"tv\", Version=\"1\"{token}")
    };
    let with_token = |token: &str| header(&format!(", Token=\"{token}\""));
    for (headers, query, expected) in [
        (
            vec![("Authorization", with_token(alice))],
            None,
            Some("backend-token-0"),
        ),
        (
            vec![("X-Emby-Authorization", with_token(alice))],
            None,
            Some("backend-token-0"),
        ),
        (
            vec![("X-Emby-Token", alice.to_owned())],
            None,
            Some("backend-token-0"),
        ),
        (
            vec![("X-MediaBrowser-Token", alice.to_owned())],
            None,
            Some("backend-token-0"),
        ),
        (vec![], Some(("api_key", alice)), Some("backend-token-0")),
        (vec![], Some(("ApiKey", alice)), Some("backend-token-0")),
        // Device details without a token leave the query credential in charge.
        (
            vec![("Authorization", header(""))],
            Some(("api_key", alice)),
            Some("backend-token-0"),
        ),
        // Two credentials: the header decides, whether or not it is valid.
        (
            vec![("Authorization", with_token(bob))],
            Some(("api_key", alice)),
            Some("bob-token-0"),
        ),
        (
            vec![("X-Emby-Token", bob.to_owned())],
            Some(("ApiKey", alice)),
            Some("bob-token-0"),
        ),
        (
            vec![("Authorization", with_token(alice))],
            Some(("api_key", "bogus")),
            Some("backend-token-0"),
        ),
        (
            vec![("Authorization", with_token("bogus"))],
            Some(("api_key", alice)),
            None,
        ),
        (
            vec![("X-Emby-Token", "bogus".to_owned())],
            Some(("api_key", alice)),
            None,
        ),
    ] {
        let before = f.upstreams[0].received_requests().await.unwrap().len();
        let mut request = reqwest::Client::new().get(format!("{}/SomePlugin/Configuration", f.url));
        for (name, value) in &headers {
            request = request.header(*name, value);
        }
        if let Some(query) = &query {
            request = request.query(&[query]);
        }
        let status = request.send().await.unwrap().status();
        let case = format!("{headers:?} {query:?}");
        let requests = f.upstreams[0].received_requests().await.unwrap();
        let Some(backend_token) = expected else {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}");
            assert_eq!(requests.len(), before, "{case}");
            continue;
        };
        assert_eq!(status, StatusCode::OK, "{case}");
        assert_eq!(requests.len(), before + 1, "{case}");
        let sent = format!("{:?}", requests.last().unwrap());
        assert!(sent.contains(backend_token), "{case}: {sent}");
        assert!(
            !sent.contains(alice) && !sent.contains(bob),
            "{case}: {sent}"
        );
    }
    assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
}

/// Lists of everything that one server has come from there if the index does not
/// know the answer. The server does not know what the proxy hides.
#[tokio::test]
async fn limited_viewers_get_no_server_wide_lists() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    for upstream in &f.upstreams {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": [{"Id": "secret", "Type": "Movie", "Name": "Secret film"}],
                "SearchHints": [{"Id": "secret", "Name": "Secret film"}],
                "TotalRecordCount": 1, "StartIndex": 0,
            })))
            .mount(upstream)
            .await;
    }
    let routes = [
        "/Search/Hints?SearchTerm=secret",
        "/Shows/Upcoming",
        "/Trailers",
        "/Movies/Recommendations",
        "/Items?Recursive=true",
        "/Items/Latest",
        "/Items/Suggestions",
        "/Users/me/Suggestions",
        "/Items/Counts",
        "/Items/Filters",
        "/Persons",
        "/Genres",
    ];
    let get = async |route: &str| {
        let response = f.request(reqwest::Method::GET, route, &f.user, "tv");
        let response = response.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        response.text().await.unwrap()
    };
    assert!(get(routes[0]).await.contains("Secret film"));

    let servers = f.state.server_storage.list_servers().await.unwrap();
    let nothing = servers.iter().map(|server| (server.id, Some([].into())));
    let libraries = &f.state.virtual_library_service;
    let nothing = nothing.collect();
    let limited = libraries.set_library_limits(&f.user.id, &nothing);
    limited.await.unwrap();
    for route in routes {
        let answer = get(route).await;
        assert!(!answer.contains("Secret film"), "{route}: {answer}");
    }

    // The server that is asked first is not limited, only another one.
    let one = servers.iter().enumerate();
    let one = one.map(|(n, server)| (server.id, (n > 0).then(|| [].into())));
    let one = one.collect();
    libraries
        .set_library_limits(&f.user.id, &one)
        .await
        .unwrap();
    assert!(get("/Movies/Recommendations").await.contains("Secret film"));

    let everything = servers.iter().map(|server| (server.id, None));
    let everything = everything.collect();
    let limited = libraries.set_library_limits(&f.user.id, &everything);
    limited.await.unwrap();
    assert!(get(routes[0]).await.contains("Secret film"));
}
