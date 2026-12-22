//! Real SQLite identity/session state, real production media routes, and two
//! independently observable backends. Unmatched upstream requests return 404.
use crate::{
    auth::service::LocalUser,
    config::{AppConfig, MediaStreamingMode},
    persistence::MIGRATOR,
    protocol::authorization::Authorization,
    protocol::device::Device,
    test_support::{adapters::AdapterFixture, MediaFixture},
};
use axum::http::StatusCode;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_tungstenite::connect_async;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scenario {
    /// Connected servers retain separate library and item identities.
    NormalServers,
    /// Automatic library grouping plus selectable provider-matched versions.
    MergedLibraries,
}

impl Scenario {
    pub(super) fn merged(self) -> bool {
        self == Self::MergedLibraries
    }
}

pub(crate) struct Fixture {
    pub(crate) pool: sqlx::SqlitePool,
    pub(crate) state: AdapterFixture,
    pub(crate) user: LocalUser,
    pub(crate) other: LocalUser,
    pub(crate) upstreams: Vec<wiremock::MockServer>,
    pub(crate) items: Vec<String>,
    pub(crate) url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
pub(crate) fn device(id: &str) -> Device {
    Device {
        client: "Test".into(),
        device: format!("Device {id}"),
        device_id: id.into(),
        version: "1".into(),
    }
}
pub(crate) fn auth(user: &LocalUser, id: &str) -> String {
    Authorization {
        client: "Test".into(),
        device: format!("Device {id}"),
        device_id: id.into(),
        version: "1".into(),
        token: Some(user.fixture_token.clone()),
    }
    .to_header_value()
}
impl Fixture {
    pub(crate) async fn new() -> Self {
        // Existing focused regressions may override individual settings themselves.
        Self::with_config(AppConfig::default()).await
    }

    pub(super) async fn for_scenario(scenario: Scenario) -> Self {
        Self::with_config(AppConfig {
            merge_libraries: scenario.merged(),
            deduplicate_media: scenario.merged(),
            ..Default::default()
        })
        .await
    }

    pub(super) async fn with_config(config: AppConfig) -> Self {
        Self::with_prefix(config, Some("proxy")).await
    }

    /// `None` serves the API from the root, like an installation without a prefix.
    pub(super) async fn with_prefix(config: AppConfig, prefix: Option<&str>) -> Self {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let authorization =
            crate::auth::UserAuthorizationService::from_config(pool.clone(), &config)
                .await
                .unwrap();
        let state = AdapterFixture::from_media(MediaFixture::with_authorization(
            pool.clone(),
            AppConfig {
                url_prefix: prefix.map(Into::into),
                ..config
            },
            authorization,
        ))
        .await;
        let user = state
            .user_authorization
            .fixture_user("alice", &"password".into())
            .await
            .unwrap();
        let other = state
            .user_authorization
            .fixture_user("bob", &"password".into())
            .await
            .unwrap();
        let mut upstreams = Vec::new();
        let mut items = Vec::new();
        for i in 0..2 {
            let upstream = wiremock::MockServer::start().await;
            let id = state
                .server_storage
                .add_server(
                    &format!("Server {i}"),
                    &upstream.uri(),
                    100,
                    MediaStreamingMode::Proxy,
                )
                .await
                .unwrap();
            let server = state
                .server_storage
                .get_server_by_id(id)
                .await
                .unwrap()
                .unwrap();
            state
                .user_authorization
                .add_server_mapping(&user.id, &server, "alice", &"password".into(), None)
                .await
                .unwrap();
            let authorization = Authorization {
                client: "Test".into(),
                device: "Device tv".into(),
                device_id: "tv".into(),
                version: "1".into(),
                token: None,
            };
            state
                .user_authorization
                .bind_fixture_login(
                    &user.id,
                    &server,
                    &authorization,
                    format!("backend-token-{i}"),
                    format!("backend-user-{i}"),
                    None,
                )
                .await
                .unwrap();
            let mapping = state
                .media_storage
                .get_or_create_media_mapping(
                    &uuid::Uuid::new_v4().simple().to_string().as_str().into(),
                    &server,
                )
                .await
                .unwrap();
            items.push(mapping.virtual_media_id.into_string());
            upstreams.push(upstream);
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = prefix.map_or_else(
            || format!("http://{addr}"),
            |prefix| format!("http://{addr}/{prefix}"),
        );
        let session_store = tower_sessions_sqlx_store::SqliteStore::new(pool.clone());
        session_store.migrate().await.unwrap();
        let startup = state.config.read().await.startup_config();
        let app = crate::http::router::build_router(
            state.app.clone(),
            crate::ui::router(state.management.clone(), &startup, session_store),
            &startup,
            pool.clone(),
            addr,
        );
        // Like production (`startup::bootstrap`).
        let listener = axum::serve::ListenerExt::tap_io(listener, |stream| {
            let _ = stream.set_nodelay(true);
        });
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            pool,
            state,
            user,
            other,
            upstreams,
            items,
            url,
            task,
        }
    }
    pub(crate) fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        user: &LocalUser,
        device: &str,
    ) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("{}{path}", self.url))
            .header("Authorization", auth(user, device))
    }
    pub(crate) async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.request(reqwest::Method::POST, path, &self.user, "web")
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    pub(crate) async fn capabilities(&self) {
        let response = self.request(reqwest::Method::POST, "/Sessions/Capabilities/Full", &self.user, "tv").json(&json!({"SupportsMediaControl":true,"PlayableMediaTypes":["Video","Audio"],"SupportedCommands":["DisplayMessage","DisplayContent","SetVolume","SetRepeatMode"]})).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    pub(crate) async fn list(&self) -> Vec<Value> {
        self.request(
            reqwest::Method::GET,
            &format!("/Sessions?ControllableByUserId={}", self.user.id),
            &self.user,
            "web",
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
    }
    pub(crate) async fn no_upstream_requests(&self) {
        for upstream in &self.upstreams {
            assert!(upstream.received_requests().await.unwrap().is_empty());
        }
    }
    pub(crate) async fn socket(
        &self,
        device: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let url = format!(
            "{}/socket?api_key={}&deviceId={device}",
            self.url.replacen("http", "ws", 1),
            self.user.fixture_token
        );
        let (mut ws, _) = connect_async(url).await.unwrap();
        let first: Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(first["MessageType"], "ForceKeepAlive");
        ws
    }

    pub(super) async fn healthy(&self) {
        for upstream in &self.upstreams {
            wiremock::Mock::given(wiremock::matchers::path("/System/Info/Public"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(json!({"ServerName":"Backend"})),
                )
                .mount(upstream)
                .await;
        }
        self.state.server_storage.check_servers_health().await;
        for upstream in &self.upstreams {
            upstream.reset().await;
        }
    }

    pub(super) async fn set_streaming_mode(&self, owner: usize, mode: MediaStreamingMode) {
        let (_, server) = self
            .state
            .media_storage
            .get_media_mapping_with_server(&self.items[owner].as_str().into())
            .await
            .unwrap()
            .unwrap();
        self.state
            .server_storage
            .update_server_media_streaming_mode(server.id, mode)
            .await
            .unwrap();
    }

    pub(super) async fn original(&self, index: usize) -> String {
        self.state
            .media_storage
            .get_media_mapping_by_virtual(&self.items[index].as_str().into())
            .await
            .unwrap()
            .unwrap()
            .original_media_id
            .into_string()
    }
}
