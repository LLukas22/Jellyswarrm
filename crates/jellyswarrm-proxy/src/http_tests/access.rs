//! Negative and transport variants shared by the library/streaming contracts.
use super::*;
use crate::config::AppConfig;
use wiremock::{
    matchers::{method, path, query_param},
    Mock, ResponseTemplate,
};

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
    let (_, allowed) = f
        .state
        .media_storage
        .get_media_mapping_with_server(&f.items[0].as_str().into())
        .await
        .unwrap()
        .unwrap();
    f.state
        .user_authorization
        .add_server_mapping(&f.other.id, &allowed, "bob", &"password".into(), None)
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

/// Answer every GET of `upstream` with `status`.
async fn answer_all(upstream: &wiremock::MockServer, status: u16) {
    upstream.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(status).set_body_json(json!({})))
        .mount(upstream)
        .await;
}

async fn status(f: &Fixture, user: &crate::auth::service::LocalUser, route: &str) -> StatusCode {
    f.request(reqwest::Method::GET, route, user, "tv")
        .send()
        .await
        .unwrap()
        .status()
}

scenario_test!(
    catalog_answers_unauthorized_only_when_every_server_rejects_the_login,
    unauthorized_only_when_every_server_rejects
);
async fn unauthorized_only_when_every_server_rejects(scenario: Scenario) {
    // (status of A, status of B, B already marked offline, expected)
    for (a, b, b_offline, expected) in [
        (401, 401, false, StatusCode::UNAUTHORIZED),
        (401, 503, false, StatusCode::SERVICE_UNAVAILABLE),
        (503, 503, false, StatusCode::SERVICE_UNAVAILABLE),
        (401, 503, true, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let f = Fixture::for_scenario(scenario).await;
        f.healthy().await;
        for (upstream, status) in f.upstreams.iter().zip([a, b]) {
            answer_all(upstream, status).await;
        }
        if b_offline {
            Mock::given(path("/System/Info/Public"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"ServerName": "Backend"})),
                )
                .with_priority(1)
                .mount(&f.upstreams[0])
                .await;
            f.state.server_storage.check_servers_health().await;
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
            assert_eq!(
                status(&f, &f.user, route).await,
                expected,
                "{route}: A={a}, B={b}, offline={b_offline}"
            );
        }
        // The check sends the session's own token, also for a token in the URL.
        let url = format!("{}/UserViews?api_key={}", f.url, f.user.fixture_token);
        let response = reqwest::get(url).await.unwrap();
        assert_eq!(response.status(), expected, "token in the URL");
        for (index, upstream) in f.upstreams.iter().enumerate() {
            let token = format!("backend-token-{index}");
            let mut requests = upstream.received_requests().await.unwrap();
            requests.retain(|request| request.url.path() == "/Users/Me");
            for request in &requests {
                let sent = request.headers["authorization"].to_str().unwrap();
                assert!(sent.contains(&token), "wrong credentials for /Users/Me");
            }
            // An outage is not checked again; a rejection asks every server.
            if a == b {
                assert_eq!(requests.is_empty(), a == 503, "server {index}: {a}");
            }
        }
    }
}

#[tokio::test]
async fn one_mapped_server_decides_alone_whether_the_login_is_rejected() {
    for (answer, expected) in [(401, 401), (503, 503)] {
        let f = Fixture::for_scenario(Scenario::MergedLibraries).await;
        f.healthy().await;
        let server = f
            .state
            .server_storage
            .list_servers()
            .await
            .unwrap()
            .into_iter()
            .find(|server| server.url.as_str().trim_end_matches('/') == f.upstreams[0].uri())
            .unwrap();
        f.state
            .user_authorization
            .add_server_mapping(&f.other.id, &server, "bob", &"password".into(), None)
            .await
            .unwrap();
        f.state
            .user_authorization
            .bind_fixture_login(
                &f.other.id,
                &server,
                &Authorization::parse(&auth(&f.other, "tv")).unwrap(),
                "bob-token".into(),
                "bob-upstream".into(),
                None,
            )
            .await
            .unwrap();
        answer_all(&f.upstreams[0], answer).await;
        for route in ["/UserViews", "/Items?Recursive=true", "/Items/Filters"] {
            assert_eq!(
                status(&f, &f.other, route).await.as_u16(),
                expected,
                "{route}: {answer}"
            );
        }
        let unmapped = f.upstreams[1].received_requests().await.unwrap();
        assert!(unmapped.is_empty(), "never ask a server without a mapping");
    }
}

#[tokio::test]
async fn opening_one_library_reports_the_rejection_of_every_server() {
    for (scenario, cache) in [
        (Scenario::NormalServers, true),
        (Scenario::MergedLibraries, true),
        (Scenario::NormalServers, false),
        (Scenario::MergedLibraries, false),
    ] {
        // A rejects the login like B, or still works.
        for (a, expected) in [(401, 401), (200, 503)] {
            let mut config = AppConfig {
                merge_libraries: scenario.merged(),
                deduplicate_media: scenario.merged(),
                ..Default::default()
            };
            if !cache {
                config.catalog_cache_size_mb = 0;
            }
            let f = Fixture::with_config(config).await;
            f.healthy().await;
            for (upstream, own) in f.upstreams.iter().zip(["Only on A", "Only on B"]) {
                let libraries = [("Films", "movies"), (own, "tvshows")].map(|(name, kind)| {
                    json!({"Id": uuid::Uuid::new_v4().simple().to_string(), "Name": name,
                        "Type": "CollectionFolder", "CollectionType": kind})
                });
                Mock::given(method("GET"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "Items": libraries, "TotalRecordCount": 2, "StartIndex": 0
                    })))
                    .mount(upstream)
                    .await;
            }
            let views: Value = f
                .request(reqwest::Method::GET, "/UserViews", &f.user, "tv")
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let libraries = |name: &str| {
                views["Items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|view| view["Name"].as_str().unwrap().starts_with(name))
                    .map(|view| view["Id"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            };
            for (upstream, status) in f.upstreams.iter().zip([a, 401]) {
                answer_all(upstream, status).await;
            }
            let on_b = &libraries("Only on B")[0];
            let mut routes = vec![
                // Without the cache this request is forwarded to its owner,
                // whose 401 is passed through even while A works.
                (format!("/Items?ParentId={on_b}"), !cache),
                (format!("/Items/Filters?ParentId={on_b}"), false),
                (format!("/Items?Ids={}", f.items[1]), false),
            ];
            if scenario.merged() && a == 401 {
                let films = libraries("Films");
                assert_eq!(films.len(), 1, "both servers share this library");
                routes.push((format!("/Items?ParentId={}", films[0]), false));
                routes.push((format!("/Items/Filters?ParentId={}", films[0]), false));
            }
            for (route, owner_passthrough) in routes {
                assert_eq!(
                    status(&f, &f.user, &route).await.as_u16(),
                    if owner_passthrough { 401 } else { expected },
                    "{scenario:?} cache={cache} {route}: A={a}"
                );
            }
        }
    }
}
