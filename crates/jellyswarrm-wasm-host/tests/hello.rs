//! The `hello` reference plugin (plugins/hello) through the host, via the
//! test harness. Build it first with `just plugins`.
use std::time::{Duration, Instant};

use hyper::body::Bytes;
use jellyswarrm_plugin_api::{testing::TestHost, Caller, CredentialKind};
use jellyswarrm_wasm_host::{testing::Harness, Policy};
use serde_json::json;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

fn user(name: &str) -> Caller {
    Caller {
        user_id: format!("{name}-id"),
        user_name: name.into(),
        credential: CredentialKind::Login,
    }
}

/// alice signs in with `alice-token`, bob with `bob-token`.
fn test_host() -> TestHost {
    TestHost::new()
        .with_server_name("Swarm")
        .with_url_prefix("jellyfin")
        .with_user("alice-token", user("alice"))
        .with_user("bob-token", user("bob"))
}

async fn hello() -> Harness {
    Harness::load("hello", test_host(), Policy::default()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_manifest_is_read_at_load_and_can_depend_on_settings() {
    let harness = hello().await;
    assert_eq!(harness.plugin.manifest().id, "hello");
    assert_eq!(harness.plugin.manifest().handles, ["/Hello"]);
    assert!(harness.plugin.serves_http());

    for settings in [json!({ "disabled": true }), json!({ "misspelled": 1 })] {
        let harness = Harness::load(
            "hello",
            test_host().with_settings(settings.clone()),
            Policy::default(),
        )
        .await;
        assert!(!harness.plugin.serves_http(), "{settings}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn serves_axum_routes_in_both_spellings() {
    let harness = hello().await;
    assert_eq!(
        harness.get("/Hello", None).await,
        (200, "hello from wasm".into())
    );
    assert_eq!(
        harness.get("/Hello/Server", None).await.1,
        "Swarm Some(\"jellyfin\")"
    );
    assert_eq!(harness.get("/Hello/server", None).await.0, 200);
    assert_eq!(harness.get("/Hello/Missing", None).await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_caller_is_resolved_by_the_host() {
    let harness = hello().await;
    assert_eq!(
        harness.get("/Hello/Me", Some("alice-token")).await,
        (200, "alice".into())
    );
    assert_eq!(harness.get("/Hello/Me", Some("wrong")).await.0, 401);
    assert_eq!(harness.get("/Hello/Me", None).await.0, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_values_are_per_user_and_updated_conditionally() {
    let harness = hello().await;
    for expected in ["1", "2", "3"] {
        assert_eq!(
            harness.get("/Hello/Counter", Some("alice-token")).await.1,
            expected
        );
    }
    assert_eq!(
        harness.get("/Hello/Counter", Some("bob-token")).await.1,
        "1"
    );
    assert_eq!(
        harness.host.secret(&user("alice"), "counter").as_deref(),
        Some("3")
    );
    assert_eq!(harness.get("/Hello/Counter", None).await.0, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn jellyswarrm_credentials_never_reach_the_plugin() {
    let harness = hello().await;
    let request = Harness::request(
        "GET",
        "/Hello/Request?api_key=secret&q=1&ApiKey=secret",
        Some("alice-token"),
    )
    .header("X-Emby-Token", "alice-token")
    .header("X-MediaBrowser-Token", "alice-token")
    .header("Cookie", "session=1")
    .body(Bytes::new())
    .unwrap();
    assert_eq!(
        harness.send(request).await.unwrap().text(),
        "headers= query=q=1"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn outgoing_requests_reach_only_allowed_hosts() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(200).set_body_string("from upstream"))
        .mount(&upstream)
        .await;
    let fetch = format!("/Hello/Fetch?url={}/data", upstream.uri());
    let authority = upstream.uri().trim_start_matches("http://").to_owned();

    let allowed = Harness::load(
        "hello",
        test_host(),
        Policy {
            allowed_hosts: vec![authority],
            ..Policy::default()
        },
    )
    .await;
    assert_eq!(allowed.get(&fetch, None).await.1, "200 OK from upstream");

    let (_, body) = hello().await.get(&fetch, None).await;
    assert!(body.starts_with("refused"), "{body}");
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
}

async fn assert_stopped(harness: &Harness, uri: &str) {
    let started = Instant::now();
    let request = Harness::request("GET", uri, None)
        .body(Bytes::new())
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), harness.send(request)).await;
    assert!(
        matches!(outcome, Ok(Err(_))),
        "the host must end the request itself"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

fn short_deadline(allowed_hosts: Vec<String>) -> Policy {
    Policy {
        allowed_hosts,
        timeout: Duration::from_millis(500),
        ..Policy::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_loop_is_stopped_at_its_deadline() {
    let harness = Harness::load("hello", test_host(), short_deadline(vec![])).await;
    assert_stopped(&harness, "/Hello/Spin").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hung_outgoing_request_is_stopped_at_its_deadline() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&upstream)
        .await;
    let authority = upstream.uri().trim_start_matches("http://").to_owned();
    let harness = Harness::load("hello", test_host(), short_deadline(vec![authority])).await;
    assert_stopped(
        &harness,
        &format!("/Hello/Fetch?url={}/slow", upstream.uri()),
    )
    .await;
}

/// `cargo test --release -p jellyswarrm-wasm-host --test hello -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement, not a check"]
async fn measure_load_and_request_cost() {
    let started = Instant::now();
    let harness = hello().await;
    println!("read + compile + link + describe: {:?}", started.elapsed());
    harness.get("/Hello", None).await;
    let requests = 1000;
    let started = Instant::now();
    for _ in 0..requests {
        assert_eq!(harness.get("/Hello/Me", Some("alice-token")).await.0, 200);
    }
    println!(
        "per request (with a host call): {:?}",
        started.elapsed() / requests
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plugins_are_checked_against_this_hosts_interface_before_install() {
    use jellyswarrm_wasm_host::{testing::component, Runtime, INTERFACE_VERSION};
    let runtime = Runtime::new().unwrap();
    let wasm = std::fs::read(component("hello")).unwrap();
    let inspect = |wasm: Vec<u8>| {
        let runtime = runtime.clone();
        async move {
            runtime
                .inspect(&wasm, std::sync::Arc::new(test_host()), Policy::default())
                .await
                .map_err(|cause| format!("{cause:#}"))
        }
    };

    // The ID comes from the manifest.
    assert_eq!(inspect(wasm.clone()).await.unwrap().id, "hello");

    // Built for another interface version: same length, so the file stays valid.
    let (major, minor, _) = {
        let mut parts = INTERFACE_VERSION
            .split('.')
            .map(|part| part.parse::<u64>().unwrap());
        (
            parts.next().unwrap(),
            parts.next().unwrap(),
            parts.next().unwrap(),
        )
    };
    let ours = format!("@{INTERFACE_VERSION}");
    let theirs = format!("@{major}.{}.0", minor + 1);
    assert_eq!(ours.len(), theirs.len());
    let newer = replace_all(&wasm, ours.as_bytes(), theirs.as_bytes());
    let error = inspect(newer).await.unwrap_err();
    assert!(error.contains("update Jellyswarrm"), "{error}");

    let mut core_module = b"\0asm\x01\0\0\0".to_vec();
    core_module.extend_from_slice(&[0; 8]);
    assert!(inspect(core_module)
        .await
        .unwrap_err()
        .contains("wasm32-wasip2"));
    assert!(inspect(b"<html>".to_vec())
        .await
        .unwrap_err()
        .contains("not a WebAssembly"));
}

fn replace_all(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = haystack.to_vec();
    let mut at = 0;
    while let Some(found) = out[at..]
        .windows(from.len())
        .position(|window| window == from)
    {
        let start = at + found;
        out[start..start + from.len()].copy_from_slice(to);
        at = start + from.len();
    }
    out
}
