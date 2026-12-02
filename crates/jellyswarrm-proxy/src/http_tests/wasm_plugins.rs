//! WebAssembly plugins on the production router, with the `hello` test plugin
//! (plugins/hello). Build it first with `just plugins`.
use super::*;
use crate::config::AppConfig;

fn built_plugins() -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/target/wasm32-wasip2/release");
    assert!(
        dir.join("hello.wasm").exists(),
        "{} is missing hello.wasm: run `just plugins`",
        dir.display()
    );
    dir
}

async fn with_hello(table: Option<toml::Table>) -> Fixture {
    let mut config = AppConfig {
        plugin_dirs: vec![built_plugins()],
        ..AppConfig::default()
    };
    if let Some(table) = table {
        config.plugins.insert("hello".into(), table);
    }
    let f = Fixture::with_config(config).await;
    f.healthy().await;
    f
}

async fn get(f: &Fixture, path: &str) -> (StatusCode, String) {
    let response = f
        .request(reqwest::Method::GET, path, &f.user, "web")
        .send()
        .await
        .unwrap();
    (response.status(), response.text().await.unwrap())
}

#[tokio::test]
async fn a_loaded_plugin_answers_under_its_prefix_without_backends() {
    let f = with_hello(None).await;
    assert_eq!(get(&f, "/Hello/me").await, (StatusCode::OK, "alice".into()));
    assert_eq!(get(&f, "/hello/me").await.0, StatusCode::OK);
    // The plugin sees the URL prefix the proxy is mounted under.
    assert_eq!(
        get(&f, "/Hello/server").await.1,
        format!("{} Some(\"proxy\")", AppConfig::default().server_name)
    );

    let anonymous = reqwest::Client::new()
        .get(format!("{}/Hello/me", f.url))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    f.no_upstream_requests().await;
}

#[tokio::test]
async fn stored_values_are_encrypted_per_user_in_the_proxy_database() {
    let f = with_hello(None).await;
    assert_eq!(get(&f, "/Hello/counter").await.1, "1");
    assert_eq!(get(&f, "/Hello/counter").await.1, "2");
    let other = f
        .request(reqwest::Method::GET, "/Hello/counter", &f.other, "web")
        .send()
        .await
        .unwrap();
    assert_eq!(other.text().await.unwrap(), "1");

    let stored: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT plugin_id, user_id, value FROM plugin_user_secrets ORDER BY user_id",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(stored.len(), 2);
    assert!(stored
        .iter()
        .all(|(plugin, _, value)| plugin == "hello" && value != "2"));
}

#[tokio::test]
async fn jellyswarrm_credentials_never_reach_a_plugin() {
    let f = with_hello(None).await;
    let token = &f.user.fixture_token;
    let response = reqwest::Client::new()
        .get(format!("{}/Hello/request?api_key={token}&q=1", f.url))
        .header("X-Emby-Token", token)
        .header("Cookie", "session=1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "headers= query=q=1");
}

#[tokio::test]
async fn paths_outside_a_plugin_prefix_take_normal_routing() {
    let f = with_hello(None).await;
    let (status, _) = get(&f, "/HelloWorld").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let mut forwarded = Vec::new();
    for upstream in &f.upstreams {
        for request in upstream.received_requests().await.unwrap() {
            forwarded.push(request.url.path().to_owned());
        }
    }
    assert_eq!(forwarded, ["/HelloWorld"]);
}

#[tokio::test]
async fn read_only_api_keys_are_limited_before_the_plugin_runs() {
    let f = with_hello(None).await;
    let (key, _) = f
        .state
        .user_authorization
        .create_api_key(&f.user, "reader")
        .await
        .unwrap();
    let response = reqwest::Client::new()
        .post(format!("{}/Hello/counter", f.url))
        .header("X-Emby-Token", &key.access_token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM plugin_user_secrets")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn host_keys_configure_jellyswarrm_and_stay_hidden_from_the_plugin() {
    let mut table = toml::Table::new();
    table.insert("greeting".into(), "hi".into());
    table.insert(
        "allowed_hosts".into(),
        toml::Value::Array(vec!["example.com".into()]),
    );
    let f = with_hello(Some(table)).await;
    // hello's settings type denies unknown keys, so a leaked host key would
    // fail the request.
    assert_eq!(
        get(&f, "/Hello/Settings").await,
        (StatusCode::OK, "hi".into())
    );

    let mut table = toml::Table::new();
    table.insert("enabled".into(), false.into());
    let f = with_hello(Some(table)).await;
    assert_eq!(get(&f, "/Hello/me").await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        f.upstreams[0].received_requests().await.unwrap().len()
            + f.upstreams[1].received_requests().await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn a_file_whose_name_differs_from_its_manifest_id_is_not_loaded() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        built_plugins().join("hello.wasm"),
        dir.path().join("renamed.wasm"),
    )
    .unwrap();
    let f = Fixture::with_config(AppConfig {
        plugin_dirs: vec![dir.path().to_owned()],
        ..AppConfig::default()
    })
    .await;
    f.healthy().await;
    assert_eq!(get(&f, "/Hello/me").await.0, StatusCode::NOT_FOUND);
}

/// Sign in to the admin UI; returns the session cookie.
async fn admin_session(f: &Fixture) -> (reqwest::Client, String) {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = client
        .post(format!("{}/ui/login", f.url))
        .form(&[("username", "admin"), ("password", "jellyswarrm")])
        .send()
        .await
        .unwrap();
    assert!(response.status().is_redirection(), "{}", response.status());
    let cookie = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next())
        .collect::<Vec<_>>()
        .join("; ");
    assert!(!cookie.is_empty());
    (client, cookie)
}

#[tokio::test]
async fn admins_see_the_loaded_plugins_and_toggle_them_for_the_next_start() {
    let f = with_hello(None).await;
    let (client, cookie) = admin_session(&f).await;
    let list = |client: &reqwest::Client| {
        client
            .get(format!("{}/ui/plugins/list", f.url))
            .header(reqwest::header::COOKIE, &cookie)
            .send()
    };

    let html = list(&client).await.unwrap().text().await.unwrap();
    assert!(html.contains("<h2>Hello</h2>"), "{html}");
    assert!(html.contains("badge success"));
    assert!(html.contains(">/Hello</code>"));
    assert!(!html.contains(".wasm"));
    assert!(!html.contains("Restart to apply"));

    let toggled = client
        .post(format!("{}/ui/plugins/hello/enabled", f.url))
        .header(reqwest::header::COOKIE, &cookie)
        .form::<[(&str, &str); 0]>(&[])
        .send()
        .await
        .unwrap();
    assert_eq!(toggled.status(), StatusCode::OK);
    let html = toggled.text().await.unwrap();
    assert!(html.contains("Restart to apply"), "{html}");
    // Still serving until the restart.
    assert_eq!(get(&f, "/Hello/me").await.0, StatusCode::OK);

    let unknown = client
        .post(format!("{}/ui/plugins/nothing/enabled", f.url))
        .header(reqwest::header::COOKIE, &cookie)
        .form(&[("enabled", "true")])
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    // Users who aren't admins don't get the page.
    let anonymous = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(format!("{}/ui/plugins/list", f.url))
        .send()
        .await
        .unwrap();
    assert!(!anonymous.status().is_success());
}
