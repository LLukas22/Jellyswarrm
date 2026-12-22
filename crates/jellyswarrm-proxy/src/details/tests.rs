//! HTTP item-handler regressions using the owning route module and shared fixtures.
use std::collections::BTreeSet;

use hyper::StatusCode;
use jellyswarrm_media::{MediaAlias, MediaKind, MediaObservation, MediaProvider};
use serde_json::json;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

use crate::{
    auth::service::AuthorizationSession,
    config::{AppConfig, MediaStreamingMode},
    details::*,
    libraries::service::VirtualLibraryAccessScope,
    media::storage::MediaCatalogSnapshot,
    persistence::MIGRATOR,
    protocol::caller::{Device, JellyfinAuthorization},
    request::{caller::RequestContext, ClientRequest},
    servers::storage::Server,
    test_support::MediaFixture,
};

#[tokio::test]
async fn selected_source_detail_fetches_owner_and_keeps_versions_across_equivalent_scopes() {
    check_selected_source_detail(&["automatic:library:viewer", "latest:viewer:"]).await;
}

#[tokio::test]
async fn search_only_selected_source_detail_keeps_all_versions() {
    check_selected_source_detail(&["search:viewer:"]).await;
}

async fn check_selected_source_detail(catalog_scopes: &[&str]) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    MIGRATOR.run(&pool).await.unwrap();
    let state = MediaFixture::new(
        pool,
        AppConfig {
            include_server_name_in_media: true,
            ..AppConfig::default()
        },
    );
    let mut upstreams = Vec::new();
    let mut sessions = Vec::new();
    let mut owners = Vec::new();
    let mut sources = Vec::new();
    let mut snapshots = Vec::new();
    for index in 0..2 {
        let owner_id = format!("{:032x}", 100 + index);
        let source_id = format!("{:032x}", 200 + index);
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/System/Info/Public"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ServerName": "Upstream"})),
            )
            .mount(&upstream)
            .await;
        // Only the owner endpoint exists. Fetching the source ID fails.
        Mock::given(method("GET"))
            .and(path(format!("/Items/{owner_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Id": owner_id, "Name": format!("Owner {index} [Server {index}]"),
                "UserData": {"ItemId":owner_id,"Key":"movie","Played":false,"PlayCount":0,"IsFavorite":false,"PlaybackPositionTicks":0},
                "Type": "Movie", "Overview": format!("Selected metadata {index}"),
                "MediaSources": [{"Id": source_id, "Name": "Movie (2026) - theatrical", "Type": "Default",
                    "Path": format!("/media/{index}/Movie (2026)/Movie (2026) - theatrical.mkv"), "SupportsDirectPlay": true,
                    "DefaultAudioStreamIndex": index,
                    "MediaStreams": [{"Type": "Audio", "Index": index, "Language": "deu"}]}]
            })))
            .expect(1)
            .mount(&upstream)
            .await;
        let server_id = state
            .server_storage
            .add_server(
                &format!("Server {index}"),
                &upstream.uri(),
                100,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let server = state
            .server_storage
            .get_server_by_id(server_id)
            .await
            .unwrap()
            .unwrap();
        let owner = state
            .media_storage
            .get_or_create_media_mapping(&owner_id.as_str().into(), &server)
            .await
            .unwrap();
        let source = state
            .media_storage
            .get_or_create_media_mapping(&source_id.as_str().into(), &server)
            .await
            .unwrap();
        snapshots.push(MediaCatalogSnapshot {
            as_of: None,
            source_key: upstream.uri(),
            server_id: server.id,
            complete: true,
            observations: vec![MediaObservation {
                virtual_media_id: owner.virtual_media_id.clone(),
                kind: MediaKind::Movie,
                aliases: BTreeSet::from([MediaAlias {
                    provider: MediaProvider::Tmdb,
                    kind: MediaKind::Movie,
                    provider_id: "42".into(),
                }]),
            }],
        });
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
        owners.push(owner);
        sources.push(source);
        upstreams.push(upstream);
    }
    state.server_storage.check_servers_health().await;
    let mut groups = Vec::new();
    for scope in catalog_scopes {
        let generation = state
            .media_storage
            .begin_media_reconciliation()
            .await
            .unwrap();
        let assignments = state
            .media_storage
            .reconcile_media_catalog(scope, generation, &snapshots, true)
            .await
            .unwrap();
        groups.push(
            assignments[&owners[0].virtual_media_id]
                .virtual_media_id
                .clone(),
        );
    }
    let scope =
        VirtualLibraryAccessScope::new("viewer", sessions.iter().map(|(_, server)| server.id));
    // Expose each scope, select the second source, then switch back to the first.
    let mut cases = groups
        .iter()
        .map(|group| ("aggregate", group, 0, group))
        .collect::<Vec<_>>();
    cases.extend([
        (
            "select second version",
            &sources[1].virtual_media_id,
            1,
            &owners[1].virtual_media_id,
        ),
        (
            "switch back to first",
            &sources[0].virtual_media_id,
            0,
            &owners[0].virtual_media_id,
        ),
    ]);
    for (case, requested_id, selected, expected_id) in cases {
        let original_request = reqwest::Request::new(
            reqwest::Method::GET,
            format!(
                "http://localhost/Items/{}?userId=viewer",
                requested_id.as_str()
            )
            .parse()
            .unwrap(),
        );
        let context = RequestContext::new(
            &original_request,
            None,
            None,
            Some(sessions.clone()),
            Some(scope.clone()),
        );
        let request = ClientRequest::new(original_request, context);
        let response = get_item_detail(&state, request, true)
            .await
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(response["Id"], expected_id.as_str(), "{case}");
        // This suffix is part of the upstream title, not proxy decoration.
        assert_eq!(
            response["Name"],
            format!("Owner {selected} [Server {selected}]"),
            "{case}"
        );
        assert_eq!(
            response["Overview"],
            format!("Selected metadata {selected}"),
            "{case}"
        );
        assert_eq!(response["MediaSourceCount"], 2, "{case}");
        let merged = response["MediaSources"].as_array().unwrap();
        assert_eq!(merged.len(), 2, "{case}");
        assert_eq!(
            merged[0]["Id"],
            sources[selected].virtual_media_id.as_str(),
            "{case}"
        );
        assert_eq!(merged[0]["Type"], "Default");
        assert_eq!(
            merged[0]["Name"],
            format!("[Server {selected}][theatrical]")
        );
        assert_eq!(
            merged[0]["Path"],
            format!("/media/{selected}/Movie (2026)/Movie (2026) - theatrical.mkv")
        );
        assert_eq!(merged[0]["DefaultAudioStreamIndex"], selected);
        assert_eq!(merged[0]["MediaStreams"][0]["Language"], "deu");
        assert_eq!(merged[0]["SupportsDirectPlay"], true);
        assert_eq!(
            merged[1]["Id"],
            sources[1 - selected].virtual_media_id.as_str(),
            "{case}"
        );
        assert_eq!(merged[1]["Type"], "Grouping");
        assert_eq!(
            merged[1]["Name"],
            format!("[Server {}][theatrical]", 1 - selected)
        );
    }
    for upstream in upstreams {
        upstream.verify().await;
    }
}

const LIBRARY: &str = "11111111111111111111111111111111";

struct Fixture {
    state: MediaFixture,
    upstreams: Vec<MockServer>,
    sessions: Vec<(AuthorizationSession, Server)>,
    library_id: String,
}

impl Fixture {
    async fn new(statuses: [u16; 3]) -> Self {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let state = MediaFixture::new(pool, AppConfig::default());
        let mut upstreams = Vec::new();
        let mut sessions = Vec::new();
        for (index, status) in statuses.into_iter().enumerate() {
            let upstream = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/System/Info/Public"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "ServerName": "Backend"
                })))
                .expect(1)
                .mount(&upstream)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/Items/{LIBRARY}")))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "Id": LIBRARY,
                    "Type": "CollectionFolder",
                    "CollectionType": "movies",
                    "Name": "Backend Movies",
                    "Overview": "third member detail"
                })))
                .expect(1)
                .mount(&upstream)
                .await;
            // Distinct priorities determine both the initial representative and
            // fallback order, independently of SQL row order and random ports.
            let id = state
                .server_storage
                .add_server(
                    &format!("Backend {index}"),
                    &upstream.uri(),
                    300 - index as i32 * 100,
                    MediaStreamingMode::Redirect,
                )
                .await
                .unwrap();
            let server = state
                .server_storage
                .get_server_by_id(id)
                .await
                .unwrap()
                .unwrap();
            sessions.push((
                AuthorizationSession {
                    user_id: "viewer".into(),
                    device: Device {
                        client: "test".into(),
                        device: "test".into(),
                        device_id: "device".into(),
                        version: "1".into(),
                    },
                    upstream_device_id: None,
                    jellyfin_token: format!("backend-token-{index}"),
                    original_user_id: format!("backend-viewer-{index}"),
                },
                server,
            ));
            upstreams.push(upstream);
        }
        state.server_storage.check_servers_health().await;
        let group = state
            .virtual_library_service
            .create_group("My Movies")
            .await
            .unwrap();
        // Deliberately do not insert members in representative/fallback order.
        for (_, server) in sessions.iter().rev() {
            state
                .virtual_library_service
                .add_member(&group.virtual_id, server.id, LIBRARY, "Movies", "movies")
                .await
                .unwrap();
        }
        Self {
            state,
            upstreams,
            sessions,
            library_id: group.virtual_id,
        }
    }

    fn operation(&self) -> ClientRequest {
        // Keep the configured virtual ID raw: production must choose and
        // translate the representative, then normalize each fallback member.
        let original_request = reqwest::Request::new(
            reqwest::Method::GET,
            format!("http://proxy/Items/{}", self.library_id)
                .parse()
                .unwrap(),
        );
        let context = RequestContext::new(
            &original_request,
            Some(JellyfinAuthorization::XEmbyToken("proxy-token".into())),
            None,
            Some(self.sessions.clone()),
            Some(VirtualLibraryAccessScope::new(
                "viewer",
                self.sessions.iter().map(|(_, server)| server.id),
            )),
        );
        ClientRequest::new(original_request, context)
    }

    async fn assert_each_member_attempted_once_without_discovery(&self) {
        for (index, upstream) in self.upstreams.iter().enumerate() {
            let requests = upstream.received_requests().await.unwrap();
            let paths: Vec<_> = requests.iter().map(|request| request.url.path()).collect();
            assert_eq!(
                paths,
                ["/System/Info/Public", &format!("/Items/{LIBRARY}")],
                "backend {index}: exactly one health check and one detail attempt; no discovery"
            );
            upstream.verify().await;
        }
    }
}

#[tokio::test]
async fn configured_library_detail_continues_past_rate_limited_candidate() {
    let fixture = Fixture::new([404, 429, 200]).await;

    let detail = get_item_detail(&fixture.state, fixture.operation(), false)
        .await
        .unwrap();

    assert_eq!(detail["Id"], fixture.library_id);
    assert_eq!(detail["DisplayPreferencesId"], fixture.library_id);
    assert_eq!(detail["Name"], "My Movies");
    assert_eq!(detail["Overview"], "third member detail");
    fixture
        .assert_each_member_attempted_once_without_discovery()
        .await;
}

#[tokio::test]
async fn configured_library_detail_preserves_initial_not_found_when_all_candidates_fail() {
    let fixture = Fixture::new([404, 429, 503]).await;

    let error = get_item_detail(&fixture.state, fixture.operation(), false)
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ApplicationError::UpstreamStatus(StatusCode::NOT_FOUND)
    ));
    fixture
        .assert_each_member_attempted_once_without_discovery()
        .await;
}

/// Jellyfin may omit these values; one missing link used to fail the whole page (#268).
#[tokio::test]
async fn series_detail_tolerates_incomplete_metadata() {
    const PERSON: &str = "22222222222222222222222222222222";
    let fixture = Fixture::new([404, 404, 404]).await;
    for upstream in &fixture.upstreams {
        upstream.reset().await;
    }
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Id": LIBRARY, "Type": "Series", "Name": "Show", "Status": "Ended",
            "ExternalUrls": [{"Name": "Plugin"}],
            "People": [{"Id": PERSON, "Role": "Lead"}],
            "ImageTags": {"Primary": null},
            "ImageBlurHashes": {"Primary": {"tag": null}},
            "UserData": {
                "PlaybackPositionTicks": 0, "PlayCount": 0, "IsFavorite": false, "Played": false,
                "UnplayedItemCount": 3
            }
        })))
        .expect(1)
        .mount(&fixture.upstreams[0])
        .await;
    let item_id = fixture
        .state
        .media_storage
        .get_or_create_media_mapping(&LIBRARY.into(), &fixture.sessions[0].1)
        .await
        .unwrap()
        .virtual_media_id
        .into_string();
    let mut operation = fixture.operation();
    operation
        .http
        .url_mut()
        .set_path(&format!("/Users/viewer/Items/{item_id}"));

    let detail = get_item_detail(&fixture.state, operation, true)
        .await
        .unwrap();

    assert_eq!(detail["Id"], item_id);
    assert_eq!(detail["Status"], "Ended");
    assert_eq!(detail["ExternalUrls"], json!([{"Name": "Plugin"}]));
    assert_eq!(detail["People"][0]["Role"], "Lead");
    assert_eq!(detail["UserData"]["UnplayedItemCount"], 3);
}
