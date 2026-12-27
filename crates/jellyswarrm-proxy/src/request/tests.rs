//! Incoming request identity, body translation, authorization, and playback-report regressions.
use axum::{
    extract::{OriginalUri, Request},
    http,
};
use http_body_util::BodyExt;
use wiremock::{
    matchers::{header, method, path, query_param},
    Mock, MockServer, ResponseTemplate,
};

use crate::{
    auth::service::LocalUser,
    protocol::{
        authorization::Authorization,
        caller::JellyfinAuthorization,
        url::{contains_id, matches_case_insensitive, MEDIA_ID_PATH_TAGS, MEDIA_ID_QUERY_TAGS},
    },
    request::*,
    test_support::MediaFixture,
};

async fn incoming(request: &Request, state: &Services) -> Result<Incoming, ApplicationError> {
    let (method, uri, headers) = (request.method(), request.uri(), request.headers());
    Incoming::of(method, uri, headers, &state.user_authorization).await
}

/// What the router and a handler's `ClientRequest` argument do together.
async fn collect(request: Request, state: &Services) -> Result<ClientRequest, ApplicationError> {
    let analyzed = incoming(&request, state).await?;
    ClientRequest::collect(request, analyzed, state).await
}

async fn identify(headers: &http::HeaderMap, uri: &http::Uri, state: &Services) -> Caller {
    Caller::identify(headers, uri, &state.user_authorization)
        .await
        .unwrap()
}

#[test]
fn media_id_tags_cover_audio_paths_and_item_id_queries() {
    let audio_id = "11111111111111111111111111111111";
    let audio_url = url::Url::parse(&format!(
        "http://localhost/Audio/{audio_id}/universal?ItemId=22222222222222222222222222222222"
    ))
    .unwrap();

    let matched_path_id = MEDIA_ID_PATH_TAGS
        .iter()
        .find_map(|path_segment| contains_id(&audio_url, path_segment));

    assert_eq!(matched_path_id.as_deref(), Some(audio_id));
    assert!(matches_case_insensitive("ItemId", MEDIA_ID_QUERY_TAGS));
    assert!(matches_case_insensitive("AlbumId", MEDIA_ID_QUERY_TAGS));
    assert!(matches_case_insensitive("AlbumIds", MEDIA_ID_QUERY_TAGS));
    assert!(matches_case_insensitive("ArtistIds", MEDIA_ID_QUERY_TAGS));
    assert!(matches_case_insensitive(
        "ContributingArtistIds",
        MEDIA_ID_QUERY_TAGS
    ));
    assert!(matches_case_insensitive(
        "AlbumArtistIds",
        MEDIA_ID_QUERY_TAGS
    ));
    assert!(matches_case_insensitive(
        "ExcludeArtistIds",
        MEDIA_ID_QUERY_TAGS
    ));
}

#[tokio::test]
async fn abbreviated_seasons_headers_dispatch_with_stored_credentials() {
    let state = media_fixture().await;
    let caller = test_user(&state, "streamyfin").await;
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/System/Info/Public"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&upstream)
        .await;
    let id = state
        .server_storage
        .add_server(
            "Seasons",
            &upstream.uri(),
            100,
            crate::config::MediaStreamingMode::Redirect,
        )
        .await
        .unwrap();
    let server = state
        .server_storage
        .get_server_by_id(id)
        .await
        .unwrap()
        .unwrap();
    let stored = Authorization {
        client: "Streamyfin".into(),
        device: "iPhone".into(),
        device_id: "streamyfin-device".into(),
        version: "0.55.2".into(),
        token: Some("upstream-token".into()),
    };
    state
        .user_authorization
        .add_server_mapping(&caller.id, &server, "upstream-user", &"password".into())
        .await
        .unwrap();
    state
        .user_authorization
        .bind_fixture_login(
            &caller.id,
            &server,
            &stored,
            "upstream-token".into(),
            "upstream-user".into(),
            None,
        )
        .await
        .unwrap();
    state.server_storage.check_servers_health().await;
    assert!(state.server_storage.is_online(id).await);
    let show = state
        .media_storage
        .get_or_create_media_mapping(&"upstream-show".into(), &server)
        .await
        .unwrap();
    let expected_auth = stored.to_header_value();
    Mock::given(method("GET"))
        .and(path("/Shows/upstream-show/Seasons"))
        .and(move |request: &wiremock::Request| {
            request
                .headers
                .get("authorization")
                .is_some_and(|value| value == expected_auth.as_str())
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"Items": []})))
        .expect(3)
        .mount(&upstream)
        .await;
    let full = Authorization {
        token: Some(caller.fixture_token.clone()),
        ..stored.clone()
    };
    for (name, value) in [
        ("authorization", full.to_header_value()),
        (
            "authorization",
            format!(
                r#"MediaBrowser DeviceId="streamyfin-device", Token="{}""#,
                caller.fixture_token
            ),
        ),
        (
            "x-emby-authorization",
            format!(
                r#"MediaBrowser DeviceId="streamyfin-device", Token="{}""#,
                caller.fixture_token
            ),
        ),
    ] {
        let uri: http::Uri = format!("/Shows/{}/Seasons", show.virtual_media_id.as_str())
            .parse()
            .unwrap();
        let request = Request::builder()
            .uri(uri.clone())
            .extension(OriginalUri(uri))
            .header(name, value)
            .body(axum::body::Body::empty())
            .unwrap();
        let analyzed = incoming(&request, &state).await.unwrap();
        let response = crate::handlers::forward::forward(
            axum::extract::State(state.clone()),
            analyzed,
            request,
        )
        .await
        .unwrap();
        assert_eq!(
            response.status(),
            200,
            "upstream requests: {:?}",
            upstream.received_requests().await.unwrap()
        );
        // Consume the streaming response; the mock verifies the rewritten URL and stored credentials.
        response.into_body().collect().await.unwrap();
    }
    let local = state.client_sessions.for_user(&caller.id).await;
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].device.client, stored.client);
    assert_eq!(local[0].device.device, stored.device);
    assert_eq!(local[0].device.version, stored.version);
}

async fn media_fixture() -> Services {
    MediaFixture::in_memory().await.services
}

async fn preprocessed_image_request(state: &Services, upstream: &MockServer) -> reqwest::Request {
    let server_id = state
        .server_storage
        .add_server(
            "Images",
            &format!("{}/jellyfin", upstream.uri()),
            100,
            crate::config::MediaStreamingMode::Redirect,
        )
        .await
        .unwrap();
    let server = state
        .server_storage
        .get_server_by_id(server_id)
        .await
        .unwrap()
        .unwrap();
    let request = reqwest::Client::new()
        .get("http://localhost/Items/poster/Images/Primary?fillWidth=292&tag=image-tag")
        .header(reqwest::header::HOST, "jellyswarrm.example.com")
        .build()
        .unwrap();
    let auth = Some(JellyfinAuthorization::Authorization(Authorization {
        client: "Test".into(),
        device: "Test".into(),
        device_id: "test-device".into(),
        version: "1.0.0".into(),
        token: Some("upstream-token".into()),
    }));

    let target = AuthorizedTarget::new(server, None, auth, None).unwrap();
    let request = state.translation.to_backend(&target, &request).await;
    let request = request.unwrap();

    assert!(!request.headers().contains_key(reqwest::header::HOST));
    assert_eq!(
        request.url().as_str(),
        format!(
            "{}/jellyfin/Items/poster/Images/Primary?fillWidth=292&tag=image-tag",
            upstream.uri()
        )
    );
    request
}

#[tokio::test]
async fn image_request_uses_upstream_host_and_non_default_port() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jellyfin/Items/poster/Images/Primary"))
        .and(header("host", upstream.address().to_string()))
        .and(query_param("fillWidth", "292"))
        .and(query_param("tag", "image-tag"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"poster"))
        .expect(1)
        .mount(&upstream)
        .await;
    let state = media_fixture().await;
    let request = preprocessed_image_request(&state, &upstream).await;

    let response = state.reqwest_client.execute(request).await.unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"poster");
}

#[tokio::test]
async fn image_request_follows_cross_origin_redirects_with_destination_host() {
    let upstream = MockServer::start().await;
    let images = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jellyfin/Items/poster/Images/Primary"))
        .and(header("host", upstream.address().to_string()))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/poster.png", images.uri())),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/poster.png"))
        .and(header("host", images.address().to_string()))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/original.png"))
        .expect(1)
        .mount(&images)
        .await;
    Mock::given(method("GET"))
        .and(path("/original.png"))
        .and(header("host", images.address().to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"poster"))
        .expect(1)
        .mount(&images)
        .await;
    let state = media_fixture().await;
    let request = preprocessed_image_request(&state, &upstream).await;

    let response = state.reqwest_client.execute(request).await.unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.url().as_str(),
        format!("{}/original.png", images.uri())
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"poster");
}

#[tokio::test]
async fn image_request_follows_same_origin_redirects_preserving_authorization() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/jellyfin/Items/poster/Images/Primary"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/poster.png"))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/poster.png"))
        .and(header("host", upstream.address().to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"poster"))
        .expect(1)
        .mount(&upstream)
        .await;
    let state = media_fixture().await;
    let request = preprocessed_image_request(&state, &upstream).await;
    let authorization = request.headers()[reqwest::header::AUTHORIZATION].clone();

    let response = state.reqwest_client.execute(request).await.unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"poster");
    let requests = upstream.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(
            request.headers[reqwest::header::AUTHORIZATION],
            authorization
        );
    }
}

async fn test_user(state: &Services, name: &str) -> LocalUser {
    state
        .user_authorization
        .fixture_user(name, &"password123".into())
        .await
        .unwrap()
}

fn json_post(path: &str, token: &str, body: serde_json::Value) -> Request {
    let uri: http::Uri = path.parse().unwrap();
    Request::builder()
        .method(http::Method::POST)
        .uri(uri.clone())
        .header(http::header::CONTENT_TYPE, "application/json")
        .header("X-MediaBrowser-Token", token)
        .extension(OriginalUri(uri))
        .body(axum::body::Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn resolve_identity_ignores_valid_userid_path_segment_without_auth() {
    let state = media_fixture().await;
    let victim = test_user(&state, "victim").await;

    let headers = http::HeaderMap::new();
    let uri: http::Uri = format!("/Users/{}", victim.id).parse().unwrap();

    let identity = identify(&headers, &uri, &state).await;

    assert!(identity.user.is_none());
}

#[tokio::test]
async fn resolve_identity_ignores_valid_userid_query_on_user_views_without_auth() {
    let state = media_fixture().await;
    let victim = test_user(&state, "victim").await;

    let headers = http::HeaderMap::new();
    let uri: http::Uri = format!("/UserViews?userId={}", victim.id).parse().unwrap();

    let identity = identify(&headers, &uri, &state).await;

    assert!(identity.user.is_none());
}

#[tokio::test]
async fn resolve_identity_ignores_valid_userid_query_on_user_items_resume_without_auth() {
    let state = media_fixture().await;
    let victim = test_user(&state, "victim").await;

    let headers = http::HeaderMap::new();
    let uri: http::Uri = format!("/UserItems/Resume?userId={}", victim.id)
        .parse()
        .unwrap();

    let identity = identify(&headers, &uri, &state).await;

    assert!(identity.user.is_none());
}

#[tokio::test]
async fn resolve_identity_treats_malformed_authorization_header_as_unauthenticated() {
    let state = media_fixture().await;
    let victim = test_user(&state, "victim").await;

    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_static("Bearer sometoken"),
    );
    let uri: http::Uri = format!("/UserViews?userId={}", victim.id).parse().unwrap();

    let identity = identify(&headers, &uri, &state).await;

    assert!(identity.auth.is_none());
    assert!(identity.user.is_none());
}

#[tokio::test]
async fn resolve_identity_resolves_authenticated_user_ignoring_different_userid_in_url() {
    let state = media_fixture().await;
    let caller = test_user(&state, "caller").await;
    let other = test_user(&state, "other").await;

    let auth_header = Authorization {
        client: "Test".to_string(),
        device: "Test".to_string(),
        device_id: "test-device".to_string(),
        version: "1.0.0".to_string(),
        token: Some(caller.fixture_token.clone()),
    }
    .to_header_value();

    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&auth_header).unwrap(),
    );
    let uri: http::Uri = format!("/UserViews?userId={}", other.id).parse().unwrap();

    let identity = identify(&headers, &uri, &state).await;

    assert_eq!(identity.user.unwrap().id, caller.id);
}

#[tokio::test]
async fn invalid_token_cannot_adopt_user_from_request_body() {
    let state = media_fixture().await;
    let victim = test_user(&state, "victim").await;
    let request = json_post(
        "/Sessions/Capabilities/Full",
        "invalid-token",
        serde_json::json!({ "UserId": victim.id }),
    );

    let request = collect(request, &state).await.unwrap();

    assert!(request.context.authorization().is_some());
    assert!(request.context.user().is_none());
    assert!(request.context.sessions().is_empty());
}

#[tokio::test]
async fn playback_reports_reject_missing_and_conflicting_fields() {
    let state = media_fixture().await;
    let caller = test_user(&state, "caller").await;
    for body in [
        serde_json::json!({"ItemId": "item", "itemId": "different"}),
        serde_json::json!({"ItemId": "item", "PlaySessionId": "one", "playSessionId": "two"}),
        serde_json::json!({"ItemId": "item", "MediaSourceId": "one", "mediaSourceId": "two"}),
        serde_json::json!({"NowPlayingQueue": [{"ItemId": "item"}]}),
        serde_json::json!({"ItemId": "", "PlaySessionId": ""}),
        serde_json::json!({"ItemId": "item", "PlaySessionId": 42}),
        serde_json::json!({"ItemId": "item", "MediaSourceId": false}),
    ] {
        let request = json_post("/Sessions/Playing/Progress", &caller.fixture_token, body);
        assert!(collect(request, &state).await.is_err());
    }
}

#[tokio::test]
async fn blank_session_alias_does_not_hide_the_play_session() {
    let state = media_fixture().await;
    let caller = test_user(&state, "caller").await;
    for (pascal, camel) in [("known-session", ""), ("", "known-session")] {
        let request = json_post(
            "/Sessions/Playing/Progress",
            &caller.fixture_token,
            serde_json::json!({
                "ItemId": "item", "PlaySessionId": pascal, "playSessionId": camel
            }),
        );
        let request = collect(request, &state).await.unwrap();
        let report = request.body.unwrap().report.unwrap();
        assert_eq!(report.play_session.unwrap().as_str(), "known-session");
    }
}

#[tokio::test]
async fn bodies_name_media_and_only_reports_keep_their_json() {
    let state = media_fixture().await;
    let caller = test_user(&state, "caller").await;
    let body = serde_json::json!({
        "ItemId": "item", "Ids": ["item", "unknown"], "NowPlayingQueue": [{"Id": "item"}]
    });
    for (path, is_report) in [("/Playlists", false), ("/Sessions/Playing/Progress", true)] {
        let request = json_post(path, &caller.fixture_token, body.clone());
        let claims = collect(request, &state).await.unwrap().body.unwrap();
        // Access validation still sees every claimed ID.
        assert_eq!(claims.media_ids.len(), 4, "{path}");
        let json = claims.report.map(|report| report.json);
        assert_eq!(json, is_report.then(|| body.clone()), "{path}");
    }
}

#[tokio::test]
async fn a_user_named_in_the_body_is_not_the_caller() {
    let state = media_fixture().await;
    let user = test_user(&state, "named").await;
    let body = serde_json::json!({"userid": user.id});
    let mut request = json_post("/ClientLog", "unused", body);
    request.headers_mut().remove("X-MediaBrowser-Token");

    let request = collect(request, &state).await.unwrap();

    assert!(request.context.user().is_none());
    assert!(request.context.authorization().is_none());
    assert!(request.context.access_scope().is_none());
    assert!(request.context.sessions().is_empty());
}

#[tokio::test]
async fn strangers_are_refused_by_whether_they_carry_a_token() {
    const LOGIN: &str = r#"MediaBrowser Client="x", Device="y", DeviceId="z", Version="1""#;
    let with_token = format!(r#"{LOGIN}, Token="abc""#);
    let state = media_fixture().await;
    for (uri, header, expected) in [
        (
            "/anything",
            Some(("Authorization", with_token.as_str())),
            401,
        ),
        (
            "/anything",
            Some(("X-Emby-Authorization", &with_token)),
            401,
        ),
        ("/anything", Some(("X-Emby-Token", "abc")), 401),
        ("/anything?api_key=abc", None, 401),
        ("/config.php", None, 404),
        (
            "/config.php",
            Some(("User-Agent", "Go-http-client/2.0")),
            404,
        ),
        // How clients log in; it is not a credential.
        ("/config.php", Some(("Authorization", LOGIN)), 404),
        ("/config.php", Some(("X-Emby-Token", "  ")), 404),
        ("/config.php?api_key=", None, 404),
    ] {
        let mut request = Request::builder().uri(uri);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        let request = request.body(axum::body::Body::empty()).unwrap();
        let analyzed = incoming(&request, &state).await.unwrap();
        let refusal = analyzed.refusal().map(|status| status.as_u16());
        assert_eq!(refusal, Some(expected), "{uri} {header:?}");
    }
}

#[test]
fn a_request_is_split_without_reading_its_body() {
    let original: http::Uri = "/Proxy/users/U/ITEMS?Ids=b&ids=a&Ids=b&SortBy=%C3%A4+x"
        .parse()
        .unwrap();
    let unread = Body::from_stream(futures_util::stream::poll_fn(
        |_| -> std::task::Poll<Option<Result<String, std::io::Error>>> {
            panic!("the body was read")
        },
    ));
    let request = Request::builder()
        .method("REPORT")
        // What `Router::nest` leaves of the original.
        .uri("/users/U/ITEMS?Ids=b&ids=a&Ids=b&SortBy=%C3%A4+x")
        .header("Range", "bytes=0-1")
        .header("If-None-Match", "\"one\"")
        .header("If-None-Match", "\"two\"")
        .extension(OriginalUri(original.clone()))
        .body(unread)
        .unwrap();

    let (request, _body) = split_body(request).unwrap();

    assert_eq!(request.method(), "REPORT");
    assert_eq!(
        &request.url()[url::Position::BeforePath..],
        original.to_string()
    );
    assert_eq!(request.headers()["range"], "bytes=0-1");
    let validators = request.headers().get_all("if-none-match");
    assert_eq!(
        validators.iter().collect::<Vec<_>>(),
        ["\"one\"", "\"two\""]
    );
}
