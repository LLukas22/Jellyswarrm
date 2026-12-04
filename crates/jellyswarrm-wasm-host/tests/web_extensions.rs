//! The web-extensions plugin (plugins/web-extensions) as a built component,
//! reading a mock backend's web client. Build it first with `just plugins`.
use jellyswarrm_plugin_api::{testing::TestHost, Behavior, Method};
use jellyswarrm_wasm_host::{testing::Harness, Manifest, Policy, WebInjection, WebLocation};
use serde_json::{json, Value};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

/// jellyfin-web's own page, as built (minified, abbreviated).
const STOCK_HEAD: &str = r#"<meta charset="utf-8"><link rel="manifest" href="manifest.json"><link rel="shortcut icon" href="favicon.bc8d51405ec040305a87.ico"><title>Jellyfin</title><style>.transparentDocument{background:0 0!important}.mainDrawerHandle{position:fixed}</style><script defer="defer" src="serviceworker.js?65efc9e3"></script><link href="main.jellyfin.d0fe7ebe.css?65efc9e3" rel="stylesheet">"#;
const STOCK_BODY: &str = r#"<div id="reactRoot"><div class="splashLogo"></div></div><script defer="defer" src="runtime.bundle.js?65efc9e3"></script><script defer="defer" src="/web/main.jellyfin.bundle.js?65efc9e3"></script>"#;

fn page(head: &str, body: &str) -> String {
    format!(
        "<!doctype html><html dir=\"ltr\"><head>{STOCK_HEAD}{head}</head><body dir=\"ltr\">{STOCK_BODY}{body}</body></html>"
    )
}

/// Load the plugin against a backend serving `index` under `base`.
async fn describe(index: Option<String>, base: &str, extra: Value) -> Manifest {
    let backend = MockServer::start().await;
    if let Some(index) = index {
        Mock::given(method("GET"))
            .and(path(format!("{base}/web/index.html")))
            .respond_with(ResponseTemplate::new(200).set_body_string(index))
            .mount(&backend)
            .await;
    }
    let mut settings = json!({ "source_url": format!("{}{base}", backend.uri()) });
    settings
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let policy = Policy {
        allowed_hosts: vec![backend.uri().trim_start_matches("http://").to_owned()],
        ..Policy::default()
    };
    let harness = Harness::load(
        "web-extensions",
        TestHost::new().with_settings(settings),
        policy,
    )
    .await;
    harness.plugin.manifest().clone()
}

fn injection(location: WebLocation, html: &str) -> WebInjection {
    WebInjection {
        location,
        html: html.into(),
    }
}

/// `root`'s routes: every method, public, forwarded.
fn forwards(manifest: &Manifest, root: &str) -> bool {
    let path = format!("/{root}/{{*path}}");
    let routes: Vec<_> = manifest
        .proxied_routes
        .iter()
        .filter(|route| route.path == path)
        .collect();
    routes.len() == 4
        && routes.iter().all(|route| {
            route.public && route.behavior == Behavior::Forward && route.nest.is_none()
        })
        && [Method::Get, Method::Post, Method::Put, Method::Delete]
            .iter()
            .all(|method| routes.iter().any(|route| route.method == *method))
}

#[tokio::test]
async fn media_bar_tags_are_added_and_its_root_forwarded() {
    let manifest = describe(
        Some(page(
            r#"<link rel="stylesheet" href="../MediaBarEnhanced/Resources/mediaBarEnhanced.css" />
"#,
            r#"<script src="../MediaBarEnhanced/Resources/mediaBarEnhanced.js" defer></script>
"#,
        )),
        "",
        json!({}),
    )
    .await;
    assert_eq!(
        manifest.web_injections,
        [
            injection(
                WebLocation::Head,
                r#"<link rel="stylesheet" href="../MediaBarEnhanced/Resources/mediaBarEnhanced.css" />"#
            ),
            injection(
                WebLocation::Body,
                r#"<script src="../MediaBarEnhanced/Resources/mediaBarEnhanced.js" defer></script>"#
            ),
        ]
    );
    assert!(forwards(&manifest, "MediaBarEnhanced"));
    assert_eq!(manifest.proxied_routes.len(), 4);
    assert!(manifest.handles.is_empty());
}

#[tokio::test]
async fn marked_blocks_inline_scripts_and_absolute_paths_under_a_base_url() {
    let injector = r#"<!-- BEGIN JavaScript Injector Plugin -->
        <script defer src="../JavaScriptInjector/public.js?v=1"></script>
        <script>ApiClient.fetch({ url: ApiClient.getUrl('JavaScriptInjector/private.js') });</script>
        <!-- END JavaScript Injector Plugin -->"#;
    let manifest = describe(
        Some(page(
            r#"<style>.skinHeader{opacity:.9}</style>"#,
            &format!(
                r#"{injector}<script src='/jellyfin/JellyfinEnhanced/script?v=2'></script><script src="https://cdn.example/lib.js"></script><script src="/jellyfin/Branding/x.js"></script>"#
            ),
        )),
        "/jellyfin",
        json!({}),
    )
    .await;
    assert_eq!(
        manifest.web_injections,
        [
            injection(WebLocation::Head, "<style>.skinHeader{opacity:.9}</style>"),
            injection(WebLocation::Body, injector),
            injection(
                WebLocation::Body,
                "<script src='../JellyfinEnhanced/script?v=2'></script>"
            ),
            injection(
                WebLocation::Body,
                r#"<script src="https://cdn.example/lib.js"></script>"#
            ),
            // Jellyfin's own roots load through normal routing.
            injection(
                WebLocation::Body,
                r#"<script src="../Branding/x.js"></script>"#
            ),
        ]
    );
    assert!(forwards(&manifest, "JavaScriptInjector"));
    assert!(forwards(&manifest, "JellyfinEnhanced"));
    assert_eq!(manifest.proxied_routes.len(), 8);
}

#[tokio::test]
async fn ignored_roots_are_left_out() {
    let manifest = describe(
        Some(page(
            "",
            r#"<script src="../MediaBarEnhanced/a.js"></script><script src="../JavaScriptInjector/public.js"></script>"#,
        )),
        "",
        json!({ "ignore": ["javascriptinjector"] }),
    )
    .await;
    assert_eq!(
        manifest.web_injections,
        [injection(
            WebLocation::Body,
            r#"<script src="../MediaBarEnhanced/a.js"></script>"#
        )]
    );
    assert!(forwards(&manifest, "MediaBarEnhanced"));
    assert_eq!(manifest.proxied_routes.len(), 4);
}

#[tokio::test]
async fn a_stock_web_client_or_an_unreachable_one_adds_nothing() {
    let stock = describe(Some(page("", "")), "", json!({})).await;
    assert!(stock.web_injections.is_empty());
    assert!(stock.proxied_routes.is_empty());

    let missing = describe(None, "", json!({})).await;
    assert!(missing.web_injections.is_empty());
    assert!(missing.proxied_routes.is_empty());
}

#[tokio::test]
async fn without_settings_it_adds_nothing() {
    let harness = Harness::load("web-extensions", TestHost::new(), Policy::default()).await;
    let manifest = harness.plugin.manifest();
    assert_eq!(manifest.name, "Web client extensions");
    assert!(manifest.web_injections.is_empty());
    assert!(manifest.proxied_routes.is_empty());
}
