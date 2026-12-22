//! Viewers with signed-in mock servers, shared by catalog, routing and HTTP tests.
use super::MediaFixture;
use crate::{
    application::request::input::OperationRequest, auth::service::AuthorizationSession,
    config::AppConfig, libraries::service::VirtualLibraryAccessScope, persistence::MIGRATOR,
    protocol::device::Device, servers::storage::Server,
};
use serde_json::{json, Value};
use wiremock::MockServer;

pub(crate) async fn setup() -> (
    MediaFixture,
    sqlx::SqlitePool,
    Vec<(AuthorizationSession, Server)>,
    Vec<MockServer>,
) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    setup_with_pool(pool).await
}

/// [`setup`] on a given, empty database.
pub(crate) async fn setup_with_pool(
    pool: sqlx::SqlitePool,
) -> (
    MediaFixture,
    sqlx::SqlitePool,
    Vec<(AuthorizationSession, Server)>,
    Vec<MockServer>,
) {
    setup_servers(pool, 2).await
}

pub(crate) async fn setup_servers(
    pool: sqlx::SqlitePool,
    count: usize,
) -> (
    MediaFixture,
    sqlx::SqlitePool,
    Vec<(AuthorizationSession, Server)>,
    Vec<MockServer>,
) {
    MIGRATOR.run(&pool).await.unwrap();
    let state = MediaFixture::new(
        pool.clone(),
        AppConfig {
            deduplicate_media: true,
            merge_libraries: false,
            ..AppConfig::default()
        },
    );
    let mut sessions = Vec::new();
    let mut upstreams = Vec::new();
    for index in 0..count {
        let upstream = MockServer::start().await;
        let row = sqlx::query("INSERT INTO servers (name, url, priority, created_at, updated_at) VALUES (?, ?, 100, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) RETURNING *")
            .bind(format!("Server {index}"))
            .bind(upstream.uri())
            .fetch_one(&pool).await.unwrap();
        let server = Server::from_row(row).unwrap();
        sessions.push((
            AuthorizationSession {
                user_id: "viewer".into(),
                device: Device {
                    client: "test".into(),
                    device: "test".into(),
                    device_id: "test".into(),
                    version: "1".into(),
                },
                upstream_device_id: None,
                jellyfin_token: "upstream-token".into(),
                original_user_id: "backend-user".into(),
            },
            server,
        ));
        upstreams.push(upstream);
    }
    (state, pool, sessions, upstreams)
}

pub(crate) async fn fixture_member_parent_ids(
    state: &MediaFixture,
    sessions: &[(AuthorizationSession, Server)],
    original_parent_id: &str,
) -> std::collections::HashMap<jellyswarrm_media::ServerId, String> {
    let mut ids = std::collections::HashMap::new();
    for (_, server) in sessions {
        let mapping = state
            .media_storage
            .get_or_create_media_mapping(&original_parent_id.into(), server)
            .await
            .unwrap();
        ids.insert(server.id, mapping.virtual_media_id.into_string());
    }
    ids
}

pub(crate) fn request(path: &str, sessions: &[(AuthorizationSession, Server)]) -> OperationRequest {
    outage_request(path, sessions, sessions.len())
}

pub(crate) fn outage_request(
    path: &str,
    sessions: &[(AuthorizationSession, Server)],
    usable: usize,
) -> OperationRequest {
    let original_request = reqwest::Request::new(
        reqwest::Method::GET,
        url::Url::parse(&format!("http://localhost{path}")).unwrap(),
    );
    let context = crate::application::request::context::RequestContext::new(
        &original_request,
        None,
        None,
        Some(sessions[..usable].to_vec()),
        Some(VirtualLibraryAccessScope::new(
            "viewer",
            sessions.iter().map(|(_, server)| server.id),
        )),
    );
    OperationRequest {
        original_request,
        context,
        body_analysis: None,
    }
}

pub(crate) fn library_items(count: usize) -> Vec<Value> {
    (0..count)
        .map(|index| {
            json!({
                "Id": format!("library-{index}"), "Name": format!("Library {index}"),
                "Type": "CollectionFolder", "CollectionType": "movies"
            })
        })
        .collect()
}
