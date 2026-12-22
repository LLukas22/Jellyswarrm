//! Prepare the same viewer-scoped snapshots used by ordinary catalog requests.
//! Keep only temporary backend credentials here. The catalog owns all item data.
use super::{get_catalog, snapshots::SHARED_TOKEN};
use crate::application::{media_services::MediaServices, request::input::OperationRequest};
use crate::{
    application::{details::get_item_detail, request::context::RequestContext},
    auth::{
        mapping_authentication::UncommittedLogin,
        service::{AuthorizationSession, LocalUser, MappingAuth},
    },
    libraries::service::VirtualLibraryAccessScope,
    protocol::caller::JellyfinAuthorization,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

struct Login {
    auth: MappingAuth,
    url: String,
    session: AuthorizationSession,
    _retirement: Option<UncommittedLogin>,
    started: Instant,
}

#[derive(Default)]
struct Indexer {
    logins: HashMap<i64, Login>,
}

pub(crate) async fn run(state: MediaServices) {
    if !state.catalog_snapshots.caching_enabled() {
        return;
    }
    let mut indexer = Indexer::default();
    let mut changes = state.user_authorization.library_changes.subscribe();
    // Check cheap local signals frequently. Avoid cycling large evicted
    // listings through the cache on every tick.
    let mut previous = Vec::new();
    let mut due = Instant::now();
    loop {
        let mut sources = Vec::new();
        if let Ok(servers) = state.server_storage.list_servers().await {
            for server in servers {
                if state
                    .server_storage
                    .server_status(server.id)
                    .await
                    .is_healthy()
                {
                    sources.push((
                        server.id,
                        state.catalog_snapshots.library_revision(server.id),
                    ));
                }
            }
        }
        if sources != previous || Instant::now() >= due {
            previous = sources;
            if let Err(error) = indexer.pass(&state).await {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Could not enumerate catalog viewers"
                );
            }
            due = Instant::now() + state.catalog_snapshots.preload_interval();
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            _ = changes.recv() => {
                while changes.try_recv().is_ok() {}
                due = Instant::now();
            }
        }
    }
}

impl Indexer {
    async fn pass(&mut self, state: &MediaServices) -> Result<(), sqlx::Error> {
        let users = state.user_authorization.list_users().await?;
        let mut previous = std::mem::take(&mut self.logins);
        // One viewer at a time. The normal scanner handles parallel backends,
        // per-server page limits and coalescing with foreground requests.
        for user in users {
            if let Err(error) = self.viewer(state, user, &mut previous).await {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Could not prepare viewer catalog"
                );
            }
        }
        Ok(())
    }

    async fn viewer(
        &mut self,
        state: &MediaServices,
        user: LocalUser,
        previous: &mut HashMap<i64, Login>,
    ) -> Result<(), sqlx::Error> {
        let auth = &state.user_authorization;
        let servers = auth.get_mapped_servers(&user.id).await?;
        if servers.is_empty() {
            return Ok(());
        }
        let scope = VirtualLibraryAccessScope::new(&user.id, servers.iter().map(|s| s.id));
        let active = auth.get_user_sessions(&user.id).await?;
        let mappings = if servers.iter().all(|server| {
            active
                .iter()
                .any(|(_, s)| s.id == server.id && s.url == server.url)
        }) {
            Vec::new()
        } else {
            auth.list_server_mappings(&user.id).await?
        };
        let mut sessions = Vec::new();
        for server in servers {
            if !state
                .server_storage
                .server_status(server.id)
                .await
                .is_healthy()
            {
                continue;
            }
            if let Some((session, _)) = active
                .iter()
                .find(|(_, s)| s.id == server.id && s.url == server.url)
            {
                sessions.push((session.clone(), server));
                continue;
            }
            let Some(mapping) = mappings.iter().find(|m| m.server_id == server.id) else {
                continue;
            };
            // Password logins have a durable one-hour retirement deadline.
            let login = match previous.remove(&mapping.id).filter(|l| {
                l.auth == mapping.auth
                    && l.session.user_id == user.id
                    && l.url == server.url.as_str()
                    && l.started.elapsed() < Duration::from_secs(50 * 60)
            }) {
                Some(login) => login,
                None => {
                    let Some((session, guard)) = state
                        .mapping_authenticator
                        .index_login(&user, &server, mapping)
                        .await?
                    else {
                        continue;
                    };
                    Login {
                        auth: mapping.auth.clone(),
                        url: server.url.as_str().to_owned(),
                        session,
                        _retirement: guard,
                        started: Instant::now(),
                    }
                }
            };
            sessions.push((login.session.clone(), server));
            self.logins.insert(mapping.id, login);
        }
        if sessions.is_empty() {
            return Ok(());
        }
        Self::warm(state, &user, scope, sessions).await
    }

    async fn warm(
        state: &MediaServices,
        user: &LocalUser,
        scope: VirtualLibraryAccessScope,
        sessions: Vec<(AuthorizationSession, crate::servers::Server)>,
    ) -> Result<(), sqlx::Error> {
        let prefix = state
            .url_prefix()
            .map(|p| format!("/{p}"))
            .unwrap_or_default();
        let base = format!("http://localhost{prefix}");
        let request = |path: &str| {
            let original_request = reqwest::Request::new(
                reqwest::Method::GET,
                format!("{base}/{path}")
                    .parse()
                    .expect("internal catalog URL"),
            );
            let context = RequestContext::new(
                &original_request,
                Some(JellyfinAuthorization::XEmbyToken(SHARED_TOKEN.into())),
                Some(user.clone()),
                Some(sessions.clone()),
                Some(scope.clone()),
            );
            OperationRequest {
                original_request,
                context,
                body_analysis: None,
            }
        };
        let views = get_catalog(state, request(&format!("UserViews?userId={}", user.id)))
            .await
            .and_then(|r| r.into_json());
        // Request a single rendered result. The ordinary counted query builds
        // the complete inventory and title index independently of page size.
        // Match Jellyfin Web's search projections. Directories need their own
        // IDs and visibility rules, which cannot be inferred from cast credits.
        for path in [
            "Items?Recursive=true",
            "Items?Recursive=true&MediaTypes=Video&ExcludeItemTypes=Movie,Episode,TvChannel",
            "Persons?ExcludePersonTypes=Artist,AlbumArtist",
            "Artists?",
            "Artists/AlbumArtists?",
            "Genres?",
            "Years?",
            "Studios?",
        ] {
            let options = if path.starts_with("Items?") {
                "DateCreated,Genres,Tags,PrimaryImageAspectRatio,CanDelete,MediaSourceCount,ItemCounts,ParentId,Path"
            } else {
                "PrimaryImageAspectRatio,CanDelete,MediaSourceCount"
            };
            let inventory = request(&format!(
                "{path}&userId={}&Fields={options}&Limit=1",
                user.id
            ));
            let query = inventory.catalog_query();
            if let Err(error) =
                super::read::get_listing(state, inventory, query, path.starts_with("Items?")).await
            {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    path,
                    "Could not preload media inventory"
                );
            }
        }
        let views = match views {
            Ok(views) => views,
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Could not preload library views"
                );
                return Ok(());
            }
        };
        for folder in views["Items"].as_array().into_iter().flatten() {
            let Some(id) = folder["Id"].as_str() else {
                continue;
            };
            let kind = match folder["CollectionType"].as_str() {
                Some("movies") => "Movie",
                Some("tvshows") => "Series",
                Some("music") => "MusicAlbum",
                Some("musicvideos") => "MusicVideo",
                Some("boxsets") => "BoxSet",
                Some("books") => "Book,AudioBook",
                Some("photos") => "PhotoAlbum,Photo",
                Some("homevideos") => "Video",
                Some("trailers") => "Trailer",
                _ => continue,
            };
            let search_types = match kind {
                "Series" => "Series,Season,Episode",
                "MusicAlbum" => "Playlist,MusicAlbum,Audio",
                _ => kind,
            };
            let extra = if kind == "Series" { ",Overview" } else { "" };
            let params = format!("userId={}&parentId={id}&includeItemTypes={kind}", user.id);
            for path in [
                format!("Items?userId={}&parentId={id}&includeItemTypes={search_types}&recursive=true&fields=PrimaryImageAspectRatio,CanDelete,MediaSourceCount,Genres,Tags,DateCreated,ItemCounts,ParentId,Path{extra}&limit=1",user.id),
                format!("Studios?{params}&fields=DateCreated&fields=PrimaryImageAspectRatio&enableImageTypes=Thumb&enableTotalRecordCount=false"),
            ] {
                if let Err(error) = get_catalog(state, request(&path)).await {
                    tracing::warn!(error = &error as &dyn std::error::Error, kind, "Could not preload merged library");
                }
            }
            let folder = request(&format!("Items/{id}?userId={}", user.id));
            if let Err(error) = get_item_detail(state, folder, true).await {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    kind,
                    "Could not preload library details"
                );
            }
            for endpoint in ["Filters", "Filters2"] {
                let input = request(&format!("Items/{endpoint}?{params}"));
                if let Err(error) = super::get_filters(state, input).await {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        kind,
                        endpoint,
                        "Could not preload library filters"
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{matchers::path, Mock, ResponseTemplate};

    #[tokio::test]
    async fn a_refreshed_root_warms_new_folders_in_the_same_pass() {
        let (state, _, mut sessions, servers) = crate::test_support::catalog::setup().await;
        sessions.truncate(1);
        let user = state
            .user_authorization
            .create_user("viewer", &"pw".into())
            .await
            .unwrap();
        sessions[0].0.user_id = user.id.clone();
        let scope = VirtualLibraryAccessScope::new(&user.id, [sessions[0].1.id]);
        let backend = &servers[0];
        let folder = "11111111111111111111111111111111";
        let empty = ResponseTemplate::new(200)
            .set_body_json(json!({"Items":[],"TotalRecordCount":0,"StartIndex":0}));
        Mock::given(path("/UserViews"))
            .respond_with(empty.clone())
            .up_to_n_times(1)
            .expect(1)
            .mount(backend)
            .await;
        Mock::given(path("/UserViews")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Items":[{"Id":folder,"Name":"Clips","Type":"CollectionFolder","CollectionType":"musicvideos"}],
            "TotalRecordCount":1,"StartIndex":0
        }))).expect(1).mount(backend).await;
        Mock::given(path("/Items"))
            .and(wiremock::matchers::query_param("parentId", folder))
            .respond_with(empty.clone())
            .expect(1)
            .mount(backend)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(empty)
            .mount(backend)
            .await;
        Indexer::warm(&state, &user, scope.clone(), sessions.clone())
            .await
            .unwrap();
        state.catalog_snapshots.age();
        Indexer::warm(&state, &user, scope, sessions).await.unwrap();
        state.catalog_snapshots.settle().await;
        backend.verify().await;
    }

    #[tokio::test]
    async fn saved_mappings_prime_local_search_without_a_client_login() {
        let (state, pool, servers, upstreams) = crate::test_support::catalog::setup().await;
        // The global search projection is deduplicated even when the viewer
        // keeps individual libraries separate.
        state.config.write().await.merge_libraries = false;
        let auth = &state.user_authorization;
        let user = auth.create_user("viewer", &"pw".into()).await.unwrap();
        for ((_, server), backend) in servers.iter().zip(&upstreams) {
            auth.add_server_mapping(&user.id, server, "alice", &"pw".into(), None)
                .await
                .unwrap();
            Mock::given(path("/System/Info/Public"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"ServerName":"Test"})),
                )
                .mount(backend)
                .await;
            Mock::given(path("/Users/AuthenticateByName")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "User":{"Id":"remote","Name":"alice","ServerId":"test","Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"}},
                "SessionInfo":{"Id":"session","UserId":"remote","UserName":"alice","ServerId":"test"},
                "AccessToken":"upstream","ServerId":"test"
            }))).expect(1).mount(backend).await;
            // Jellyfin's /Years total counts media items, not years, so its
            // scan ends on an empty page: page through it like Jellyfin does.
            Mock::given(path("/Years"))
                .respond_with(|request: &wiremock::Request| {
                    let start = request
                        .url
                        .query_pairs()
                        .find(|(k, _)| k.eq_ignore_ascii_case("StartIndex"))
                        .and_then(|(_, v)| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    let items = if start == 0 {
                        json!([{"Id":"12345678901234567890123456789013","Type":"Year","Name":"Before login"}])
                    } else {
                        json!([])
                    };
                    ResponseTemplate::new(200).set_body_json(
                        json!({"Items":items,"TotalRecordCount":7,"StartIndex":start}),
                    )
                })
                .expect(2)
                .mount(backend)
                .await;
            for (route, kind) in [
                ("/Artists", "MusicArtist"),
                ("/Artists/AlbumArtists", "MusicArtist"),
                ("/Genres", "Genre"),
                ("/Persons", "Person"),
                ("/Studios", "Studio"),
            ] {
                Mock::given(path(route)).respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "Items":[{"Id":"12345678901234567890123456789013","Type":kind,"Name":"Before login"}],
                    "TotalRecordCount":1,"StartIndex":0
                }))).expect(1).mount(backend).await;
            }
            Mock::given(path("/UserViews"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"Items":[],"TotalRecordCount":0,"StartIndex":0})),
                )
                .mount(backend)
                .await;
            Mock::given(path("/Items")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items":[{"Id":"12345678901234567890123456789012","Type":"Movie","Name":"Before login","ProviderIds":{"Tmdb":"123"}}],
                "TotalRecordCount":1,"StartIndex":0
            }))).expect(2).mount(backend).await;
        }
        state.server_storage.check_servers_health().await;
        let mut indexer = Indexer::default();
        indexer.pass(&state).await.unwrap();
        assert_eq!(indexer.logins.len(), 2);
        for backend in &upstreams {
            let requests = backend.received_requests().await.unwrap();
            let library = requests.iter().find(|request| {
                let query = request.url.query().unwrap_or_default();
                request.url.path() == "/Items" && !query.contains("MediaTypes")
            });
            // Movies must not hide behind their collections.
            let query = library.unwrap().url.query().unwrap();
            assert!(query.contains("CollapseBoxSetItems=false"), "{query}");
        }
        // The same pass feeds the admin statistics. The listing merges both
        // copies, but each host keeps its own.
        let statistics = state.statistics.current().await.unwrap();
        let [title] = statistics.titles.as_slice() else {
            panic!("one title")
        };
        assert_eq!(
            (title.name.as_str(), title.hosts.len()),
            ("Before login", 2)
        );
        indexer.pass(&state).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM client_logins")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
        let sessions: Vec<_> = servers
            .iter()
            .map(|(_, server)| {
                let mut session = indexer
                    .logins
                    .values()
                    .find(|l| l.url == server.url.as_str())
                    .unwrap()
                    .session
                    .clone();
                session.jellyfin_token = "another-session".into();
                (session, server.clone())
            })
            .collect();
        let scope = VirtualLibraryAccessScope::new(&user.id, servers.iter().map(|(_, s)| s.id));
        for path in [
            "Items?recursive=true&includeItemTypes=Movie&includeItemTypes=Series&includeItemTypes=BoxSet&isMissing=false",
            "Items?recursive=true&includeItemTypes=LiveTvProgram",
            "Items?recursive=true&mediaTypes=Video&excludeItemTypes=Movie&excludeItemTypes=Episode&excludeItemTypes=TvChannel",
            "Persons?excludePersonTypes=Artist&excludePersonTypes=AlbumArtist",
            "Artists?",
            "Artists/AlbumArtists?",
            "Genres?",
            "Years?",
            "Studios?",
        ] {
            let url = format!("/{path}&userId={}&fields=PrimaryImageAspectRatio&fields=CanDelete&fields=MediaSourceCount&imageTypeLimit=1&enableTotalRecordCount=false&limit=1&searchTerm=before",user.id);
            let input = client_request(&url, &user, &sessions, &scope);
            let result = super::super::as_json::get_catalog(&state, input).await.unwrap();
            let expected = usize::from(!path.contains("LiveTvProgram"));
            assert_eq!(result["Items"].as_array().unwrap().len(),expected,"{path}");
        }
        for backend in upstreams {
            backend.verify().await;
        }
    }

    fn client_request(
        path: &str,
        user: &LocalUser,
        sessions: &[(AuthorizationSession, crate::servers::Server)],
        scope: &VirtualLibraryAccessScope,
    ) -> OperationRequest {
        let mut input = crate::test_support::catalog::request(path, sessions);
        input.context = RequestContext::new(
            &input.original_request,
            Some(JellyfinAuthorization::XEmbyToken("client".into())),
            Some(user.clone()),
            Some(sessions.to_vec()),
            Some(scope.clone()),
        );
        input
    }

    /// Paths requested per pass and server. The optional clock measures only
    /// warm preload work, excluding fixture setup and foreground assertions.
    async fn idle_passes(
        sockets: &[bool],
        offline_sibling: bool,
        due: bool,
        person_count: usize,
        clock: Option<fn() -> Duration>,
    ) -> Vec<Vec<Vec<String>>> {
        use axum::{extract::ws::WebSocketUpgrade, http::StatusCode, routing::get, Json, Router};
        use std::sync::{Arc, Mutex};
        let (mut state, _, mut sessions, _mocks) = crate::test_support::catalog::setup().await;
        state.services.catalog_snapshots =
            Arc::new(super::super::snapshots::CatalogSnapshots::default().with_change_tracking());
        state.config.write().await.include_server_name_in_media = true;
        let auth = &state.user_authorization;
        let user = auth.create_user("viewer", &"pw".into()).await.unwrap();
        let mapped = sockets.len() + usize::from(offline_sibling);
        let scope =
            VirtualLibraryAccessScope::new(&user.id, sessions[..mapped].iter().map(|s| s.1.id));
        sessions.truncate(sockets.len());

        let mut requests = Vec::new();
        let (live, mut connected) = tokio::sync::mpsc::unbounded_channel();
        for ((session, server), works) in sessions.iter_mut().zip(sockets.iter().copied()) {
            session.user_id = user.id.clone();
            let paths = Arc::new(Mutex::new(Vec::new()));
            requests.push(paths.clone());
            let live = live.clone();
            let socket = move |ws: WebSocketUpgrade| async move {
                if !works {
                    return axum::response::IntoResponse::into_response(StatusCode::NOT_FOUND);
                }
                ws.on_upgrade(move |mut socket| async move {
                    // The first heartbeat follows the recorded connection.
                    if let Some(Ok(_)) = socket.recv().await {
                        let _ = live.send(());
                    }
                    while let Some(Ok(_)) = socket.recv().await {}
                })
            };
            let app =
                Router::new().route("/socket", get(socket)).fallback(
                    move |uri: axum::http::Uri| {
                        paths.lock().unwrap().push(uri.path().to_owned());
                        let items = match uri.path() {
                            "/Persons" => serde_json::Value::Array((0..person_count).map(|id| json!({"Id":format!("person{id}"),"Type":"Person","Name":format!("Ann {id}")})).collect()),
                            _ => json!([]),
                        };
                        let total = items.as_array().unwrap().len();
                        async move {
                            Json(json!({"Items":items,"TotalRecordCount":total,"StartIndex":0}))
                        }
                    },
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            server.url = crate::servers::url::ServerUrl::parse(&url).unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        }

        let mut passes = Vec::new();
        let mut people = None;
        let mut cpu = Duration::ZERO;
        // Two passes establish the socket and a baseline under that socket.
        for pass in 0..if clock.is_some() { 6 } else { 3 } {
            if pass > 0 && due {
                state
                    .catalog_snapshots
                    .age_sources(Duration::from_secs(300));
            }
            for paths in &requests {
                paths.lock().unwrap().clear();
            }
            let start = clock.map(|now| now());
            Indexer::warm(&state, &user, scope.clone(), sessions.clone())
                .await
                .unwrap();
            state.catalog_snapshots.settle().await;
            if let (Some(now), Some(start)) = (clock, start) {
                if pass >= 2 {
                    cpu += now() - start;
                }
            }
            passes.push(
                requests
                    .iter()
                    .map(|paths| paths.lock().unwrap().clone())
                    .collect(),
            );
            if clock.is_some() && pass > 0 {
                continue;
            }
            // Reused sources keep their names, labelled once.
            let path = format!("/Persons?ExcludePersonTypes=Artist,AlbumArtist&userId={}&Fields=PrimaryImageAspectRatio,CanDelete,MediaSourceCount", user.id);
            let input = client_request(&path, &user, &sessions, &scope);
            let page = super::super::as_json::get_catalog(&state, input)
                .await
                .unwrap();
            let items = page["Items"].as_array().unwrap();
            assert_eq!(items.len(), sockets.len() * person_count);
            let names: Vec<_> = items.iter().map(|item| item["Name"].clone()).collect();
            assert_eq!(people.get_or_insert(names.clone()), &names);
            if pass == 0 {
                for _ in sockets.iter().filter(|works| **works) {
                    connected.recv().await.unwrap();
                }
            }
        }
        if clock.is_some() {
            eprintln!(
                "sockets={sockets:?}, {person_count} people per server, CPU per warm pass: {:?}",
                cpu / 4
            );
        }
        passes
    }

    #[tokio::test]
    async fn an_offline_server_does_not_make_every_pass_rescan_the_others() {
        let passes = idle_passes(&[true], true, false, 1, None).await;
        assert!(!passes[0][0].is_empty());
        assert!(
            passes[1..].iter().all(|pass| pass[0].is_empty()),
            "{passes:?}"
        );
    }

    #[tokio::test]
    async fn a_due_pass_rescans_only_servers_without_an_event_stream() {
        // At five minutes the two-minute UserViews check is due even with
        // working sockets. The thirty-minute directory check is not.
        let healthy = idle_passes(&[true, true], false, true, 1, None).await;
        for paths in &healthy[2] {
            assert_eq!(paths, &["/UserViews"]);
        }
        let mixed = idle_passes(&[true, false], false, true, 1, None).await;
        assert_eq!(mixed[2][0], ["/UserViews"]);
        assert!(mixed[2][1].iter().any(|path| path == "/Persons"));
        let outage = idle_passes(&[true], true, true, 1, None).await;
        assert_eq!(outage[2][0], ["/UserViews"]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "process CPU benchmark, run alone with --ignored --nocapture"]
    async fn idle_preload_cpu() {
        fn cpu() -> Duration {
            use rustix::time::{clock_gettime, ClockId};
            clock_gettime(ClockId::ProcessCPUTime).try_into().unwrap()
        }
        for connected in [false, true] {
            let passes = idle_passes(&[connected; 2], false, true, 400, Some(cpu)).await;
            for paths in passes[2..].iter().flatten() {
                assert_eq!(paths.iter().any(|path| path == "/Persons"), !connected);
            }
        }
    }
}
