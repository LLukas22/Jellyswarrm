//! Management pages through the production router: mounting and account linking.
use super::{
    bandwidth::{admin_client, ui_client},
    *,
};
use wiremock::{
    matchers::{header_regex, method, path, query_param},
    Mock, MockServer, ResponseTemplate,
};

/// Answer Quick Connect polls as pending once, then approved.
async fn quick_connect_backend(backend: &MockServer, device_id: &str) {
    let device = || header_regex("authorization", &format!("DeviceId=\\\"{device_id}\\\""));
    Mock::given(path("/QuickConnect/Enabled"))
        .respond_with(ResponseTemplate::new(200).set_body_json(true))
        .mount(backend)
        .await;
    Mock::given(method("POST"))
        .and(path("/QuickConnect/Initiate"))
        .and(device())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Authenticated": false, "Secret": "backend-secret", "Code": "123456"
        })))
        .mount(backend)
        .await;
    for (authenticated, times) in [(false, 1), (true, u64::MAX)] {
        Mock::given(path("/QuickConnect/Connect"))
            .and(query_param("Secret", "backend-secret"))
            .and(device())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Authenticated": authenticated, "Secret": "backend-secret", "Code": "123456"
            })))
            .up_to_n_times(times)
            .mount(backend)
            .await;
    }
}

async fn redemption(backend: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/Users/AuthenticateWithQuickConnect"))
        .respond_with(response)
        .expect(1)
        .mount(backend)
        .await;
}

async fn post(client: &reqwest::Client, url: &str) -> (StatusCode, Value) {
    let response = client.post(url).send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or_default())
}

#[tokio::test]
async fn quick_connect_links_a_backend_account_exactly_once() {
    let f = Fixture::new().await;
    let servers = f.state.server_storage.list_servers().await.unwrap();
    let (server, other) = (&servers[0], &servers[1]);
    let backend = f
        .upstreams
        .iter()
        .find(|upstream| server.url.as_str().starts_with(&upstream.uri()))
        .unwrap();
    let device = format!("jellyswarrm-{}-{}", server.id, f.other.id);
    quick_connect_backend(backend, &device).await;
    redemption(
        backend,
        ResponseTemplate::new(200).set_body_json(json!({
            "User": {"Id": "remote-bob", "Name": "Remote bob"},
            "AccessToken": "linked-token", "ServerId": "backend"
        })),
    )
    .await;
    let start = format!("{}/ui/user/servers/{}/quick-connect", f.url, server.id);
    let bob = ui_client(&f, "bob", "password").await;
    let (status, started) = post(&bob, &start).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (&started["status"], &started["code"]),
        (&json!("pending"), &json!("123456"))
    );
    let request = started["request_id"].as_str().unwrap();
    let finish = format!("{start}/{request}");

    // The request belongs to one user and one server.
    let alice = ui_client(&f, "alice", "password").await;
    assert_eq!(post(&alice, &finish).await.0, StatusCode::NOT_FOUND);
    let elsewhere = format!(
        "{}/ui/user/servers/{}/quick-connect/{request}",
        f.url, other.id
    );
    assert_eq!(post(&bob, &elsewhere).await.0, StatusCode::NOT_FOUND);

    let pending = json!({"status": "pending", "code": null, "request_id": null});
    assert_eq!(post(&bob, &finish).await, (StatusCode::OK, pending));
    let connected = json!({"status": "connected", "code": null, "request_id": null});
    let (a, b) = tokio::join!(post(&bob, &finish), post(&bob, &finish));
    let (won, lost) = if a.0 == StatusCode::OK {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(won, (StatusCode::OK, connected));
    assert_eq!(lost.0, StatusCode::NOT_FOUND);

    let mapping = f
        .state
        .user_authorization
        .get_server_mapping(&f.other.id, server.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mapping.auth.username(), "Remote bob");
}

#[tokio::test]
async fn quick_connect_linking_reports_why_it_cannot_continue() {
    let f = Fixture::new().await;
    let servers = f.state.server_storage.list_servers().await.unwrap();
    let start = |id: String| format!("{}/ui/user/servers/{id}/quick-connect", f.url);
    let backend = |index: usize| {
        f.upstreams
            .iter()
            .find(|upstream| servers[index].url.as_str().starts_with(&upstream.uri()))
            .unwrap()
    };
    let bob = ui_client(&f, "bob", "password").await;

    // The administrator has no local account to link.
    let admin = admin_client(&f).await;
    let url = start(servers[0].id.to_string());
    assert_eq!(post(&admin, &url).await.0, StatusCode::FORBIDDEN);
    f.no_upstream_requests().await;
    assert_eq!(
        post(&bob, &start("999".into())).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(post(&bob, &url).await.0, StatusCode::BAD_GATEWAY);
    Mock::given(path("/QuickConnect/Enabled"))
        .respond_with(ResponseTemplate::new(200).set_body_json(false))
        .mount(backend(0))
        .await;
    assert_eq!(post(&bob, &url).await.0, StatusCode::CONFLICT);

    // A failed redemption uses up the request.
    let device = format!("jellyswarrm-{}-{}", servers[1].id, f.other.id);
    quick_connect_backend(backend(1), &device).await;
    redemption(backend(1), ResponseTemplate::new(500)).await;
    let url = start(servers[1].id.to_string());
    let (_, started) = post(&bob, &url).await;
    let finish = format!("{url}/{}", started["request_id"].as_str().unwrap());
    assert_eq!(post(&bob, &finish).await.1["status"], "pending");
    assert_eq!(post(&bob, &finish).await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(post(&bob, &finish).await.0, StatusCode::NOT_FOUND);
    assert!(f
        .state
        .user_authorization
        .list_server_mappings(&f.other.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn management_pages_follow_the_configured_route_and_prefix() {
    use reqwest::header::{COOKIE, LOCATION, SET_COOKIE};
    let f = Fixture::with_config(crate::config::AppConfig {
        ui_route: "manage".into(),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let ui = format!("{}/manage", f.url);
    let anonymous = client.get(&ui).send().await.unwrap();
    assert!(anonymous.status().is_redirection());
    for (username, password, administers) in
        [("admin", "jellyswarrm", true), ("alice", "password", false)]
    {
        let login = client
            .post(format!("{ui}/login"))
            .form(&[("username", username), ("password", password)])
            .send()
            .await
            .unwrap();
        assert_eq!(login.headers()[LOCATION], "/proxy/manage");
        let cookie = login.headers()[SET_COOKIE].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap();
        let get = |url: String| client.get(url).header(COOKIE, cookie).send();
        let home = get(ui.clone()).await.unwrap();
        assert_eq!(home.status(), StatusCode::OK);
        let home = home.text().await.unwrap();
        assert!(home.contains("/proxy/manage/") && home.contains("Jellyfin Web UI"));
        assert_eq!(home.contains("/proxy/manage/settings"), administers);
        let settings = get(format!("{ui}/settings")).await.unwrap();
        let expected = if administers {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(settings.status(), expected);
    }
}
