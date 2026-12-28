//! #224: the catch-all must not forward unauthenticated probes to a backend.
use hyper::StatusCode;
use wiremock::{matchers::any, Mock, ResponseTemplate};

async fn requests_to(fixture: &super::support::Fixture, path: &str) -> usize {
    let mut count = 0;
    for upstream in &fixture.upstreams {
        count += upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == path)
            .count();
    }
    count
}

#[tokio::test]
async fn unauthenticated_probes_are_answered_locally() {
    let fixture = super::support::Fixture::new().await;
    fixture.healthy().await;
    let client = reqwest::Client::new();
    for path in [
        "/config.php",
        "/secrets.json",
        "/.env",
        "/System/Logs",
        "/Branding/..%2F..%2Fconfig.php",
    ] {
        let response = client
            .get(format!("{}{path}", fixture.url))
            .header("User-Agent", "Go-http-client/2.0")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    fixture.no_upstream_requests().await;
}

#[tokio::test]
async fn unauthenticated_public_routes_are_still_forwarded() {
    let fixture = super::support::Fixture::new().await;
    fixture.healthy().await;
    for upstream in &fixture.upstreams {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(upstream)
            .await;
    }
    let response = reqwest::Client::new()
        .get(format!("{}/System/Ping", fixture.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(requests_to(&fixture, "/System/Ping").await, 1);
}

#[tokio::test]
async fn authenticated_unknown_routes_are_still_forwarded() {
    let fixture =
        super::support::Fixture::for_scenario(super::support::Scenario::NormalServers).await;
    fixture.healthy().await;
    for upstream in &fixture.upstreams {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(upstream)
            .await;
    }
    let response = fixture
        .request(
            reqwest::Method::GET,
            "/SomePlugin/Configuration",
            &fixture.user,
            "tv",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(requests_to(&fixture, "/SomePlugin/Configuration").await, 1);
}

#[tokio::test]
async fn unknown_tokens_are_rejected_locally() {
    let fixture = super::support::Fixture::new().await;
    fixture.healthy().await;
    let client = reqwest::Client::new();
    for (path, header, value) in [
        ("/config.php", "X-Emby-Token", "not-a-real-token"),
        (
            "/SomePlugin/Configuration",
            "X-MediaBrowser-Token",
            "deadbeef",
        ),
        (
            "/System/Logs",
            "Authorization",
            r#"MediaBrowser Client="x", Device="y", DeviceId="z", Version="1", Token="bogus""#,
        ),
    ] {
        let response = client
            .get(format!("{}{path}", fixture.url))
            .header(header, value)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    let response = client
        .get(format!("{}/config.php?api_key=bogus", fixture.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    fixture.no_upstream_requests().await;
}

/// The gate and the forwarded request read the same credential: a token that
/// only resolves after trimming is refused instead of forwarded anonymously.
#[tokio::test]
async fn padded_tokens_are_refused_rather_than_forwarded_without_a_login() {
    let fixture =
        super::support::Fixture::for_scenario(super::support::Scenario::NormalServers).await;
    fixture.healthy().await;
    let response = reqwest::Client::new()
        .get(format!("{}/SomePlugin/Configuration", fixture.url))
        .query(&[("api_key", format!(" {}", fixture.user.fixture_token))])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    fixture.no_upstream_requests().await;
}

/// Requests without a login the proxy issued, and whether they carry a token.
fn strangers(
    verb: reqwest::Method,
    url: &str,
) -> Vec<(&'static str, bool, reqwest::RequestBuilder)> {
    const DEVICE: &str = r#"MediaBrowser Client="x", Device="y", DeviceId="tv", Version="1""#;
    let client = reqwest::Client::new();
    let request = || client.request(verb.clone(), url);
    vec![
        ("no credential", false, request()),
        (
            "device without a token",
            false,
            request().header("Authorization", DEVICE),
        ),
        ("blank token", false, request().header("X-Emby-Token", "")),
        (
            "Authorization",
            true,
            request().header("Authorization", format!(r#"{DEVICE}, Token="bogus""#)),
        ),
        (
            "X-Emby-Authorization",
            true,
            request().header(
                "X-Emby-Authorization",
                format!(r#"{DEVICE}, Token="bogus""#),
            ),
        ),
        (
            "X-Emby-Token",
            true,
            request().header("X-Emby-Token", "bogus"),
        ),
        (
            "X-MediaBrowser-Token",
            true,
            request().header("X-MediaBrowser-Token", "bogus"),
        ),
        ("api_key", true, request().query(&[("api_key", "bogus")])),
        ("ApiKey", true, request().query(&[("ApiKey", "bogus")])),
    ]
}

#[tokio::test]
async fn protected_routes_answer_404_without_a_token_and_401_for_an_unknown_one() {
    use reqwest::Method;
    let fixture =
        super::support::Fixture::for_scenario(super::support::Scenario::NormalServers).await;
    fixture.healthy().await;
    super::access::saved_listing(&fixture).await;
    let (item, viewer) = (&fixture.items[0], &fixture.user.id);
    for (verb, path) in [
        (Method::GET, "/SomePlugin/Configuration".to_owned()),
        (Method::POST, "/SomePlugin/Configuration".to_owned()),
        // The saved listing could answer this one.
        (
            Method::GET,
            "/Search/Hints?SearchTerm=secret&IncludeItemTypes=Movie".to_owned(),
        ),
        (
            Method::GET,
            "/search/hints?searchterm=secret&includeitemtypes=Movie".to_owned(),
        ),
        (Method::GET, format!("/Items/{item}/Ancestors")),
        (Method::GET, format!("/SomePlugin?UserId={viewer}")),
        (Method::GET, format!("/Videos/{item}/Trickplay/320/0.jpg")),
        (
            Method::GET,
            format!("/Audio/{item}/hls/playlist/stream.mp3"),
        ),
        (
            Method::HEAD,
            format!("/Audio/{item}/hls/playlist/stream.aac"),
        ),
        (Method::DELETE, format!("/Items/{item}")),
        (Method::POST, "/Sessions/Playing".to_owned()),
    ] {
        for (caller, has_token, request) in
            strangers(verb.clone(), &format!("{}{path}", fixture.url))
        {
            let response = request.send().await.unwrap();
            let expected = if has_token {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(response.status(), expected, "{verb} {path}: {caller}");
            assert_eq!(
                response.text().await.unwrap(),
                "",
                "{verb} {path}: {caller}"
            );
        }
    }
    fixture.no_upstream_requests().await;
}

/// Routes with their own handler answer 401 whether the token is missing or unknown.
#[tokio::test]
async fn strangers_never_read_a_saved_listing_or_reach_a_backend() {
    let fixture =
        super::support::Fixture::for_scenario(super::support::Scenario::NormalServers).await;
    fixture.healthy().await;
    super::access::saved_listing(&fixture).await;
    let viewer = &fixture.user.id;
    for path in [
        "/Items?Recursive=true".to_owned(),
        "/items?recursive=true".to_owned(),
        format!("/Items?Recursive=true&UserId={viewer}"),
        format!("/Users/{viewer}/Items?Recursive=true"),
        format!("/Items?Ids={}", fixture.items.join(",")),
        "/UserViews".to_owned(),
        "/Library/MediaFolders".to_owned(),
        "/Items/Latest".to_owned(),
        "/UserItems/Resume".to_owned(),
        "/Shows/NextUp".to_owned(),
        "/Items/Filters".to_owned(),
        "/Persons".to_owned(),
        "/Users/Me".to_owned(),
        format!("/Users/{viewer}"),
        "/System/Info".to_owned(),
        "/Sessions".to_owned(),
        "/SyncPlay/List".to_owned(),
        "/Auth/Keys".to_owned(),
    ] {
        for (caller, _, request) in
            strangers(reqwest::Method::GET, &format!("{}{path}", fixture.url))
        {
            let response = request.send().await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{path}: {caller}"
            );
            assert_eq!(response.text().await.unwrap(), "", "{path}: {caller}");
        }
    }
    fixture.no_upstream_requests().await;
}

/// Some item routes leave the decision to the item's owner, as Jellyfin serves
/// streams without a login. The owner must see a request without credentials,
/// and nothing saved for a signed-in viewer may answer it.
#[tokio::test]
async fn strangers_get_only_what_the_owner_serves_without_credentials() {
    use serde_json::json;
    use wiremock::matchers::{header_exists, path_regex};
    let fixture =
        super::support::Fixture::for_scenario(super::support::Scenario::NormalServers).await;
    fixture.healthy().await;
    let owner = &fixture.upstreams[1];
    let original = fixture.original(1).await;
    Mock::given(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Id": original, "Type": "Movie", "Name": "Secret film", "MediaSources": [],
        })))
        .with_priority(1)
        .mount(owner)
        .await;
    Mock::given(path_regex(r"/stream\.mp4$|/Images/"))
        .respond_with(ResponseTemplate::new(200).set_body_string("anonymous"))
        .with_priority(2)
        .mount(owner)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(401))
        .with_priority(3)
        .mount(owner)
        .await;
    let item = &fixture.items[1];
    let detail = fixture
        .request(
            reqwest::Method::GET,
            &format!("/Items/{item}"),
            &fixture.user,
            "tv",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    assert!(detail.text().await.unwrap().contains("Secret film"));
    let signed_in = owner.received_requests().await.unwrap().len();

    for (path, expected) in [
        (format!("/Items/{item}"), StatusCode::UNAUTHORIZED),
        (format!("/Items/{item}/Similar"), StatusCode::UNAUTHORIZED),
        (format!("/Items?ParentId={item}"), StatusCode::UNAUTHORIZED),
        (format!("/Shows/{item}/Episodes"), StatusCode::UNAUTHORIZED),
        (
            format!("/Items/Counts?ParentId={item}"),
            StatusCode::UNAUTHORIZED,
        ),
        (format!("/Items/{item}/Images/Primary"), StatusCode::OK),
        (format!("/Videos/{item}/stream.mp4"), StatusCode::OK),
    ] {
        for (caller, _, request) in
            strangers(reqwest::Method::GET, &format!("{}{path}", fixture.url))
        {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), expected, "{path}: {caller}");
            let body = response.text().await.unwrap();
            assert!(!body.contains("Secret film"), "{path}: {caller}");
        }
    }
    for request in &owner.received_requests().await.unwrap()[signed_in..] {
        assert!(
            !request.headers.contains_key("authorization"),
            "{request:?}"
        );
        let sent = format!("{request:?}");
        assert!(!sent.contains("backend-token"), "{sent}");
    }
    assert!(fixture.upstreams[0]
        .received_requests()
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn anonymous_ping_needs_no_login_and_lends_no_credentials() {
    use reqwest::Method;
    let fixture = super::support::Fixture::new().await;
    fixture.healthy().await;
    for upstream in &fixture.upstreams {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string("Jellyfin Server"))
            .mount(upstream)
            .await;
    }
    let mut pings = 0;
    for verb in [Method::GET, Method::POST] {
        for path in ["/System/Ping", "/system/ping"] {
            for (caller, _, request) in strangers(verb.clone(), &format!("{}{path}", fixture.url)) {
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{verb} {path}: {caller}");
                assert_eq!(response.text().await.unwrap(), "Jellyfin Server");
                pings += 1;
            }
        }
    }
    let mut answered = 0;
    for upstream in &fixture.upstreams {
        for request in upstream.received_requests().await.unwrap() {
            assert!(request.url.path().eq_ignore_ascii_case("/System/Ping"));
            let sent = format!("{request:?}");
            assert!(!sent.contains("backend-token"), "{sent}");
            answered += 1;
        }
    }
    assert_eq!(answered, pings);
}

/// A body may name a user and that user's item. Neither proves who is calling,
/// so a backend never receives that user's login.
#[tokio::test]
async fn user_named_in_a_public_request_body_does_not_sign_the_caller_in() {
    let fixture =
        super::support::Fixture::for_scenario(super::support::Scenario::NormalServers).await;
    fixture.healthy().await;
    for upstream in &fixture.upstreams {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200))
            .mount(upstream)
            .await;
    }
    for body in [
        serde_json::json!({"UserId": fixture.user.id}),
        serde_json::json!({"UserId": fixture.user.id, "ItemId": fixture.items[1]}),
    ] {
        for (_, _, request) in strangers(
            reqwest::Method::POST,
            &format!("{}/System/Ping", fixture.url),
        ) {
            request.json(&body).send().await.unwrap();
        }
    }
    for upstream in &fixture.upstreams {
        for request in upstream.received_requests().await.unwrap() {
            let sent = format!("{request:?}");
            assert!(!sent.contains("backend-token"), "{sent}");
        }
    }
}

/// The announced body never arrives, so an answer proves nothing waited for it.
#[tokio::test]
async fn protected_requests_are_refused_before_their_body_arrives() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    const SPEED_TEST: &str = "Playback/BitrateTest";
    let fixture = super::support::Fixture::new().await;
    fixture.healthy().await;
    let key = fixture
        .state
        .user_authorization
        .create_api_key(&fixture.user, "read-only")
        .await
        .unwrap()
        .0
        .access_token;
    let address = fixture.url.strip_prefix("http://").unwrap();
    let (address, prefix) = address.split_once('/').unwrap();
    let unknown = "X-Emby-Token: bogus\r\n".to_owned();
    let plugin = "SomePlugin/Configuration";
    let mut cases = vec![
        (plugin, String::new(), StatusCode::NOT_FOUND),
        (plugin, unknown.clone(), StatusCode::UNAUTHORIZED),
        (
            plugin,
            format!("X-Emby-Token: {key}\r\n"),
            StatusCode::FORBIDDEN,
        ),
        (
            "Sessions/Playing/Progress",
            unknown.clone(),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "Auth/Keys?App=Scanner",
            String::new(),
            StatusCode::UNAUTHORIZED,
        ),
    ];
    for path in [
        "LiveStreams/Open",
        "LiveStreams/Close",
        "LiveStreams/MediaInfo",
        SPEED_TEST,
    ] {
        for credential in [String::new(), unknown.clone()] {
            cases.push((path, credential, StatusCode::UNAUTHORIZED));
        }
    }
    for (path, credential, expected) in cases {
        let verb = if path == SPEED_TEST { "GET" } else { "POST" };
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(
                format!(
                    "{verb} /{prefix}/{path} HTTP/1.1\r\nHost: {address}\r\n\
                     Content-Type: application/json\r\nContent-Length: 1000\r\n{credential}\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut status = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            BufReader::new(&mut stream).read_line(&mut status),
        )
        .await
        .expect("the refusal must not wait for the body")
        .unwrap();
        assert!(
            status.starts_with(&format!("HTTP/1.1 {}", expected.as_u16())),
            "{path}: {status}"
        );
    }
    fixture.no_upstream_requests().await;
}
