//! The indexer against a small Jellyfin that logs what it is asked.
use std::{
    collections::{BTreeSet, HashMap},
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{
        ws::{Message, WebSocketUpgrade},
        Request, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use tokio::{sync::mpsc, task::JoinSet};

use super::{socket::Event, Followed};
use crate::{
    auth::service::{AuthorizationSession, LocalUser},
    config::{AppConfig, CatalogCacheSettings},
    index::{self, as_json::get_catalog, snapshots::CatalogSnapshots},
    libraries::service::VirtualLibraryAccessScope,
    protocol::authorization::Authorization,
    request::{caller::RequestContext, ClientRequest},
    servers::Server,
    services::Services,
    test_support::{memory_pool, MediaFixture},
};

const MOVIES: u128 = 1;
const SHOWS: u128 = 2;

fn id(n: u128) -> String {
    format!("{n:032x}")
}

struct Item {
    json: Value,
    library: u128,
    saved: chrono::DateTime<chrono::Utc>,
}

#[derive(Default)]
struct Jellyfin {
    /// Policy by account. The name is also its ID and token.
    accounts: HashMap<String, Value>,
    items: Vec<Item>,
    watched: HashMap<(String, String), Value>,
    requests: Vec<String>,
    sockets: Vec<(String, mpsc::UnboundedSender<Message>)>,
    lists_accounts: bool,
    version: &'static str,
    fail_delta: bool,
    fail_users: bool,
    /// Never tell what an account watched.
    hang_watched: bool,
}

type Shared = Arc<Mutex<Jellyfin>>;

impl Jellyfin {
    fn save(&mut self, library: u128, n: u128, kind: &str, name: &str, more: Value) {
        self.items.retain(|item| item.json["Id"] != id(n));
        let mut json = json!({"Id": id(n), "Type": kind, "Name": name, "SortName": name,
            "MediaType": if kind == "Series" { "Unknown" } else { "Video" },
            "ParentId": id(100 + library), "Tags": []});
        let more = more.as_object().unwrap().clone();
        json.as_object_mut().unwrap().extend(more);
        let saved = chrono::Utc::now();
        self.items.push(Item {
            json,
            library,
            saved,
        });
    }

    fn opens(&self, account: &str, library: u128) -> bool {
        let policy = &self.accounts[account];
        policy["EnableAllFolders"] == true
            || policy["EnabledFolders"]
                .as_array()
                .is_some_and(|folders| folders.contains(&json!(id(library))))
    }

    fn sees(&self, account: &str, item: &Item) -> bool {
        let blocked = self.accounts[account]["BlockedTags"].as_array();
        let tags = item.json["Tags"].as_array().unwrap();
        let owner = item.json["Owner"].as_str();
        self.opens(account, item.library)
            && owner.is_none_or(|owner| owner == account)
            && !blocked.is_some_and(|blocked| tags.iter().any(|tag| blocked.contains(tag)))
    }

    fn answer(&self, account: &str, path: &str, query: &HashMap<String, String>) -> Response {
        let library = |n, name: &str, kind: &str| json!({"Id": id(n), "Name": name, "Type": "CollectionFolder", "CollectionType": kind});
        match path {
            _ if self.fail_users && path.starts_with("/Users") => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
            "/Items" if self.fail_delta && query.contains_key("mindatelastsaved") => {
                return StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
            "/System/Info/Public" => {
                return Json(json!({"ServerName": "Test", "Version": self.version})).into_response()
            }
            "/GetUtcTime" => {
                let now = chrono::Utc::now();
                let time = json!({"RequestReceptionTime": now, "ResponseTransmissionTime": now});
                return Json(time).into_response();
            }
            "/Users" if self.lists_accounts => {
                let user = |(name, policy)| json!({"Id": name, "Name": name, "Policy": policy});
                let users: Vec<_> = self.accounts.iter().map(user).collect();
                return Json(users).into_response();
            }
            "/Users" => return StatusCode::FORBIDDEN.into_response(),
            _ if path == format!("/Users/{account}") => {
                let policy = &self.accounts[account];
                let user = json!({"Id": account, "Name": account, "Policy": policy});
                return Json(user).into_response();
            }
            "/UserViews" => {
                let views = [
                    (MOVIES, library(MOVIES, "Movies", "movies")),
                    (SHOWS, library(SHOWS, "Shows", "tvshows")),
                ];
                let open = views.into_iter().filter(|(n, _)| self.opens(account, *n));
                return page(open.map(|(_, view)| view).collect(), query);
            }
            "/Items" => {}
            _ => return page(Vec::new(), query),
        }
        let parent = query.get("parentid");
        for library in [MOVIES, SHOWS] {
            if parent == Some(&id(library)) && !self.opens(account, library) {
                return StatusCode::UNAUTHORIZED.into_response();
            }
        }
        let since = query.get("mindatelastsaved").map(|since| {
            let since = chrono::DateTime::parse_from_rfc3339(since);
            since.expect("a valid date")
        });
        let filters = query.get("filters").map(String::as_str).unwrap_or_default();
        let kinds = query.get("includeitemtypes");
        let items = self.items.iter().filter(|item| {
            let key = (account.to_owned(), item.json["Id"].as_str().unwrap().into());
            let state = self.watched.get(&key);
            let has = |name: &str| state.is_some_and(|state| state[name] == true);
            self.sees(account, item)
                && parent.is_none_or(|parent| *parent == id(item.library))
                && since.is_none_or(|since| item.saved >= since)
                && kinds.is_none_or(|kinds| {
                    let mut kinds = kinds.split(',');
                    kinds.any(|kind| item.json["Type"] == kind)
                })
                && (!filters.contains("IsPlayed") || has("Played"))
                && (!filters.contains("IsFavorite") || has("IsFavorite"))
                && (filters != "Likes" || has("Likes"))
                && !filters.contains("IsResumable")
                && query.get("ids").is_none_or(|ids| ids.contains(&key.1))
        });
        let items = items.map(|item| {
            let mut json = item.json.clone();
            json["UserData"] = self.state(account, json["Id"].as_str().unwrap());
            if json["Type"] == "Series" {
                json["UserData"]["UnplayedItemCount"] = self.unplayed(account, &json["Id"]).into();
            }
            json
        });
        page(items.collect(), query)
    }

    fn state(&self, account: &str, item: &str) -> Value {
        let watched = self.watched.get(&(account.to_owned(), item.to_owned()));
        let blank = json!({"Key": item, "ItemId": item, "PlaybackPositionTicks": 0,
            "PlayCount": 0, "IsFavorite": false, "Played": false});
        watched.cloned().unwrap_or(blank)
    }

    fn unplayed(&self, account: &str, show: &Value) -> usize {
        let episodes = self.items.iter().map(|item| &item.json);
        let episodes = episodes.filter(|episode| episode["SeriesId"] == *show);
        let states = episodes.map(|episode| self.state(account, episode["Id"].as_str().unwrap()));
        states.filter(|state| state["Played"] != true).count()
    }

    fn announce(&self, to: &str, kind: &str, data: Value) {
        let message = json!({"MessageType": kind, "Data": data}).to_string();
        for (_, socket) in self.sockets.iter().filter(|(name, _)| name == to) {
            let _ = socket.send(Message::text(message.clone()));
        }
    }

    fn announce_library(&self, data: &Value) {
        for account in self.accounts.keys() {
            self.announce(account, "LibraryChanged", data.clone());
        }
    }
}

fn page(items: Vec<Value>, query: &HashMap<String, String>) -> Response {
    let number = |name: &str| query.get(name).map(|value| value.parse::<usize>().unwrap());
    let (total, start) = (items.len(), number("startindex").unwrap_or(0));
    let limit = number("limit").unwrap_or(usize::MAX);
    let items: Vec<_> = items.into_iter().skip(start).take(limit).collect();
    Json(json!({"Items": items, "TotalRecordCount": total, "StartIndex": start})).into_response()
}

fn account(request: &Request) -> String {
    let header = request.headers().get("authorization");
    let header = header.and_then(|value| value.to_str().ok()).unwrap_or("");
    let token = header.split("Token=\"").nth(1).unwrap_or_default();
    token.split('"').next().unwrap_or_default().to_owned()
}

/// The password does not matter, and the token is the name.
async fn authenticate(State(jellyfin): State<Shared>, Json(login): Json<Value>) -> Response {
    let name = login["Username"].as_str().unwrap();
    let mut jellyfin = jellyfin.lock().unwrap();
    jellyfin.requests.push(format!("{name} signs in"));
    let policy = json!({"IsAdministrator": false, "SyncPlayAccess": "None"});
    let user = json!({"Id": name, "Name": name, "ServerId": "test", "Policy": policy});
    let session = json!({"Id": "session", "UserId": name, "UserName": name, "ServerId": "test"});
    let login =
        json!({"User": user, "SessionInfo": session, "AccessToken": name, "ServerId": "test"});
    Json(login).into_response()
}

async fn answer(State(jellyfin): State<Shared>, request: Request) -> Response {
    let answer = answer_now(&mut jellyfin.lock().unwrap(), &request);
    // The request itself cannot be kept while this waits.
    drop(request);
    match answer {
        Some(answer) => answer,
        None => std::future::pending().await,
    }
}

fn answer_now(jellyfin: &mut Jellyfin, request: &Request) -> Option<Response> {
    let (url, account) = (request.uri(), account(request));
    let query = url::form_urlencoded::parse(url.query().unwrap_or_default().as_bytes());
    let query = query.map(|(key, value)| (key.to_lowercase(), value.into_owned()));
    let query: HashMap<_, _> = query.collect();
    let public = url.path() == "/System/Info/Public";
    if !public {
        jellyfin.requests.push(format!("{account} {url}"));
    }
    if !public && !jellyfin.accounts.contains_key(&account) {
        return Some(StatusCode::UNAUTHORIZED.into_response());
    }
    let hangs = jellyfin.hang_watched && query.contains_key("filters");
    (!hangs).then(|| jellyfin.answer(&account, url.path(), &query))
}

async fn connect(
    State(jellyfin): State<Shared>,
    upgrade: WebSocketUpgrade,
    request: Request,
) -> Response {
    let account = account(&request);
    upgrade.on_upgrade(move |mut socket| async move {
        let (sender, mut messages) = mpsc::unbounded_channel();
        jellyfin.lock().unwrap().sockets.push((account, sender));
        while let Some(message) = messages.recv().await {
            if socket.send(message).await.is_err() {
                break;
            }
        }
    })
}

struct Viewer {
    user: LocalUser,
    session: AuthorizationSession,
    server: Server,
}

impl Viewer {
    async fn sign_in(state: &Services, user: LocalUser, server: &Server, name: &str) -> Self {
        let auth = &state.user_authorization;
        let device = Authorization {
            client: "Test".into(),
            device: "Test".into(),
            device_id: name.into(),
            version: "1".into(),
            token: None,
        };
        let (token, original) = (name.to_owned(), name.to_owned());
        let login = auth.bind_fixture_login(&user.id, server, &device, token, original, None);
        login.await.unwrap();
        let sessions = auth.sessions(&user.id, None).await.unwrap();
        let (session, server) = sessions.into_iter().next().unwrap();
        Self {
            user,
            session,
            server,
        }
    }
}

struct World {
    pool: sqlx::SqlitePool,
    state: MediaFixture,
    jellyfin: Shared,
    viewers: HashMap<&'static str, Viewer>,
    /// Where the proxy keeps its copies.
    dir: tempfile::TempDir,
    settings: CatalogCacheSettings,
    proxy: JoinSet<()>,
    _backend: JoinSet<()>,
}

/// `accounts` with their policies, each used by one viewer of the same name,
/// but not lately if it is `idle`, and not yet if it is `new`. There are two
/// films, one of them with the tag `secret`, and a show.
async fn world(accounts: &[(&'static str, Value)]) -> World {
    let settings = CatalogCacheSettings::default();
    world_with(accounts, settings, |_| {}).await
}

async fn world_with(
    accounts: &[(&'static str, Value)],
    settings: CatalogCacheSettings,
    arrange: impl FnOnce(&mut Jellyfin),
) -> World {
    let mut jellyfin = Jellyfin {
        lists_accounts: true,
        version: "12.4.0",
        ..Jellyfin::default()
    };
    for (name, policy) in accounts {
        jellyfin.accounts.insert((*name).into(), policy.clone());
    }
    jellyfin.save(MOVIES, 10, "Movie", "Film", json!({}));
    let secret = json!({"Tags": ["secret"]});
    jellyfin.save(MOVIES, 11, "Movie", "Hidden film", secret);
    jellyfin.save(SHOWS, 20, "Series", "Show", json!({}));
    for n in [21, 22] {
        let episode = json!({"SeriesId": id(20), "IndexNumber": n - 20, "ParentIndexNumber": 1});
        jellyfin.save(SHOWS, n, "Episode", &format!("Show {}", n - 20), episode);
    }
    arrange(&mut jellyfin);
    let jellyfin = Arc::new(Mutex::new(jellyfin));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/socket", get(connect))
        .route("/Users/AuthenticateByName", post(authenticate))
        .fallback(answer)
        .with_state(Arc::clone(&jellyfin));
    let mut backend = JoinSet::new();
    backend.spawn(async move { axum::serve(listener, app).await.unwrap() });

    let config = AppConfig {
        include_server_name_in_media: false,
        ..AppConfig::default()
    };
    let pool = memory_pool().await;
    let state = proxy(&pool, config, settings);
    let server = state.add_server("Test", &url, 100).await;
    let mut viewers = HashMap::new();
    for (name, _) in accounts {
        let auth = &state.user_authorization;
        let password = "pw".into();
        let user = auth.fixture_user(name, &password).await.unwrap();
        let mapping = auth.add_server_mapping(&user.id, &server, name, &password);
        mapping.await.unwrap();
        if *name == "new" {
            continue;
        }
        let viewer = Viewer::sign_in(&state, user, &server, name).await;
        if *name == "idle" {
            let used = "UPDATE client_logins SET last_used_at = last_used_at - 7200 WHERE id IN
                (SELECT login_id FROM login_sessions WHERE user_id = ?)";
            let used = sqlx::query(used).bind(&viewer.user.id).execute(&pool);
            assert_eq!(used.await.unwrap().rows_affected(), 1);
        }
        viewers.insert(*name, viewer);
    }
    let mut world = World {
        pool,
        state,
        jellyfin,
        viewers,
        dir: tempfile::tempdir().unwrap(),
        settings,
        proxy: JoinSet::new(),
        _backend: backend,
    };
    world.run().await;
    world
}

/// The proxy as it comes up on what is in `pool`.
fn proxy(
    pool: &sqlx::SqlitePool,
    config: AppConfig,
    settings: CatalogCacheSettings,
) -> MediaFixture {
    let mut state = MediaFixture::new(pool.clone(), config);
    let snapshots = Arc::new(CatalogSnapshots::new(settings));
    let indexer = super::Indexer::new(Arc::clone(&snapshots.store), settings);
    state.services.catalog_snapshots = snapshots;
    state.services.indexer = Arc::new(indexer);
    state
}

impl World {
    async fn run(&mut self) {
        let services = &self.state.services;
        services.server_storage.check_servers_health().await;
        let dir = self.dir.path().to_owned();
        self.proxy.spawn(super::run(services.clone(), dir));
        self.proxy.spawn(index::prepare::run(services.clone()));
    }

    /// Stop the proxy, let something happen, and start it again.
    async fn restart(&mut self, meanwhile: impl AsyncFnOnce(&Self)) {
        self.proxy.shutdown().await;
        self.take_requests();
        self.jellyfin().sockets.clear();
        meanwhile(self).await;
        let config = self.state.config.read().await.clone();
        self.state = proxy(&self.pool, config, self.settings);
        self.run().await;
    }

    /// The names of the files that the proxy keeps.
    fn files(&self) -> BTreeSet<String> {
        let files = std::fs::read_dir(self.dir.path()).unwrap();
        files
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Wait until `count` copies are on disk, and nothing else.
    async fn saved(&self, count: usize) {
        eventually("files", || {
            let files = self.files();
            files.len() == count && files.iter().all(|file| file.ends_with(".copy"))
        })
        .await;
    }

    fn jellyfin(&self) -> std::sync::MutexGuard<'_, Jellyfin> {
        self.jellyfin.lock().unwrap()
    }

    fn account(&self, viewer: &str) -> Option<Followed> {
        let Viewer {
            session, server, ..
        } = &self.viewers[viewer];
        self.state.indexer.account(session, server, true)
    }

    /// Wait until the index has everything for all viewers.
    async fn indexed(&self) {
        eventually("an index", || {
            let mut accounts = self.viewers.keys().map(|name| self.account(name));
            accounts.all(|account| {
                account.is_some_and(|account| account.has_items() && account.hears_changes())
            })
        })
        .await;
        self.settled().await;
    }

    /// Wait until the backend is not asked for anything any more.
    async fn settled(&self) {
        let mut last = (usize::MAX, Instant::now());
        while last.1.elapsed() < Duration::from_millis(250) {
            let requests = self.jellyfin().requests.len();
            if requests != last.0 {
                last = (requests, Instant::now());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut self.jellyfin().requests)
    }

    async fn get(&self, viewer: &str, path: &str) -> Value {
        let Viewer {
            user,
            session,
            server,
        } = &self.viewers[viewer];
        let url = format!("http://localhost/{path}").parse().unwrap();
        let request = reqwest::Request::new(reqwest::Method::GET, url);
        let context = RequestContext::new(
            &request,
            Some(crate::protocol::caller::JellyfinAuthorization::XEmbyToken(
                user.fixture_token.clone(),
            )),
            Some(user.clone()),
            Some(vec![(session.clone(), server.clone())]),
            Some(VirtualLibraryAccessScope::new(&user.id, [server.id])),
        );
        let request = ClientRequest::new(request, context);
        get_catalog(&self.state, request).await.unwrap()
    }

    async fn films_and_shows(&self, viewer: &str) -> Vec<String> {
        let path = "Items?Recursive=true&IncludeItemTypes=Movie,Series&SortBy=SortName";
        names(&self.get(viewer, path).await)
    }

    async fn sees(&self, viewer: &str, expected: &[&str]) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let names = self.films_and_shows(viewer).await;
            if names == expected {
                return;
            }
            assert!(
                Instant::now() < end,
                "{viewer} sees {names:?}, not {expected:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn names(page: &Value) -> Vec<String> {
    let items = page["Items"].as_array().unwrap().iter();
    items
        .map(|item| item["Name"].as_str().unwrap().to_owned())
        .collect()
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "still waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The accounts that read a library from start to end.
fn scans(requests: &[String], library: u128) -> Vec<&str> {
    let parent = format!("ParentId={}", id(library));
    let scans = requests.iter().filter(|request| {
        request.contains(" /Items?")
            && request.contains(&parent)
            && !request.contains("MinDateLastSaved")
            && !request.contains("Limit=1&")
    });
    scans
        .map(|request| request.split(' ').next().unwrap())
        .collect()
}

/// What a client asks for, other than who may see what and watched states.
fn item_requests(requests: &[String]) -> Vec<&String> {
    let items = requests.iter().filter(|r| r.contains(" /Items?"));
    items.filter(|r| !r.contains("Filters=")).collect()
}

fn everything() -> Value {
    json!({"EnableAllFolders": true, "MaxActiveSessions": 0})
}

fn only_movies() -> Value {
    json!({"EnableAllFolders": false, "EnabledFolders": [id(MOVIES)]})
}

/// Without items that have the tag `secret`.
fn blocked() -> Value {
    json!({"EnableAllFolders": true, "BlockedTags": ["secret"]})
}

const ALL: &[&str] = &["Film", "Hidden film", "Show"];

#[tokio::test]
async fn one_account_reads_each_library_for_all_who_may_open_it() {
    let mut other_settings = everything();
    other_settings["MaxActiveSessions"] = 5.into();
    let world = world(&[
        ("alice", everything()),
        ("bob", other_settings),
        ("carol", only_movies()),
    ])
    .await;
    world.indexed().await;
    for (viewer, expected) in [("alice", ALL), ("bob", ALL), ("carol", &ALL[..2])] {
        assert_eq!(world.films_and_shows(viewer).await, expected, "{viewer}");
    }
    let requests = world.take_requests();
    assert_eq!(scans(&requests, MOVIES).len(), 1, "{requests:#?}");
    assert_eq!(scans(&requests, SHOWS).len(), 1, "{requests:#?}");
    let everything = |request: &&String| {
        request.contains(" /Items?")
            && !request.contains("ParentId")
            && !request.contains("Filters=")
    };
    let whole: Vec<_> = requests.iter().filter(everything).collect();
    // Only playlists and channels, which belong to each account.
    assert!(
        whole
            .iter()
            .all(|request| request.contains("Playlist%2CTvChannel")),
        "{whole:#?}"
    );
}

#[tokio::test]
async fn hidden_items_stay_hidden_until_the_account_may_see_them() {
    let restricted = blocked();
    let world = world(&[("alice", everything()), ("dave", restricted)]).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    assert_eq!(world.films_and_shows("dave").await, ["Film", "Show"]);
    let requests = world.take_requests();
    let mut readers = scans(&requests, MOVIES);
    readers.sort_unstable();
    assert_eq!(readers, ["alice", "dave"]);

    world
        .jellyfin()
        .accounts
        .insert("dave".into(), everything());
    world.jellyfin().announce("dave", "UserUpdated", json!({}));
    world.sees("dave", ALL).await;
    let path = "Items?Recursive=true&SortBy=SortName";
    assert_eq!(names(&world.get("dave", path).await).len(), 5);
    // Alice's copies show the same.
    assert!(scans(&world.take_requests(), MOVIES).is_empty());

    world
        .jellyfin()
        .accounts
        .insert("dave".into(), only_movies());
    world.jellyfin().announce("dave", "UserUpdated", json!({}));
    // From when the change is known, nothing older is shown.
    let known = || {
        let view = world.account("dave").unwrap().account.view();
        view.is_some_and(|view| !view.is_library(super::ItemId::from(SHOWS)))
    };
    eventually("the new access", known).await;
    assert_eq!(
        names(&world.get("dave", path).await),
        ["Film", "Hidden film"]
    );
    world.sees("dave", &["Film", "Hidden film"]).await;
    world.settled().await;
    let requests = world.take_requests();
    assert!(item_requests(&requests).is_empty(), "{requests:#?}");
}

#[tokio::test]
async fn an_announced_change_reads_only_what_changed() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    let ungrouped = "Items?Recursive=true&CollapseBoxSetItems=false&IncludeItemTypes=Movie";
    let films = names(&world.get("alice", ungrouped).await).len();
    assert_eq!(films, 2);
    world.settled().await;
    world.take_requests();

    let changes = |requests: &[String]| {
        assert!(scans(requests, MOVIES).is_empty(), "{requests:#?}");
        assert!(scans(requests, SHOWS).is_empty(), "{requests:#?}");
        let requests = item_requests(requests);
        // What was saved, and how many there are now.
        assert_eq!(requests.len(), 2, "{requests:#?}");
        assert!(requests.iter().all(|r| r.contains(&id(MOVIES))));
        assert!(requests[0].contains("MinDateLastSaved"));
    };
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.save(MOVIES, 12, "Movie", "Another film", json!({}));
        let added = json!({"ItemsAdded": [id(12)], "FoldersAddedTo": [id(100 + MOVIES)]});
        jellyfin.announce_library(&added);
    }
    let with_another = ["Another film", "Film", "Hidden film", "Show"];
    world.sees("alice", &with_another).await;
    world.sees("bob", &with_another).await;
    // Whatever was built from the index follows it.
    let films = names(&world.get("alice", ungrouped).await).len();
    assert_eq!(films, 3);
    world.settled().await;
    changes(&world.take_requests());

    {
        let mut jellyfin = world.jellyfin();
        jellyfin.save(MOVIES, 12, "Movie", "New name", json!({}));
        jellyfin.announce_library(&json!({"ItemsUpdated": [id(12)]}));
    }
    let renamed = ["Film", "Hidden film", "New name", "Show"];
    world.sees("alice", &renamed).await;
    world.settled().await;
    changes(&world.take_requests());

    {
        let mut jellyfin = world.jellyfin();
        jellyfin.items.retain(|item| item.json["Id"] != id(12));
        jellyfin.announce_library(&json!({"ItemsRemoved": [id(12)]}));
    }
    world.sees("alice", ALL).await;
    world.settled().await;
    changes(&world.take_requests());
}

#[tokio::test]
async fn a_change_without_a_trace_is_found_by_counting() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.items.retain(|item| item.json["Id"] != id(11));
        // It only names something else.
        jellyfin.announce_library(&json!({"ItemsUpdated": [id(10)]}));
    }
    world.sees("alice", &["Film", "Show"]).await;
    let requests = world.take_requests();
    assert_eq!(scans(&requests, SHOWS).len(), 1);
    assert_eq!(scans(&requests, MOVIES).len(), 2);
}

#[tokio::test]
async fn watched_states_belong_to_one_account_and_come_from_its_announcements() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    let played = |page: Value| {
        let items = page["Items"].as_array().unwrap().iter();
        let played = items.map(|item| {
            let state = &item["UserData"];
            (state["Played"] == true, state["UnplayedItemCount"].as_i64())
        });
        played.collect::<Vec<_>>()
    };
    // Without a limit, the page is not refreshed item by item.
    let path = "Items?Recursive=true&IncludeItemTypes=Movie,Series,Episode&SortBy=SortName";
    let none = [
        (false, None),
        (false, None),
        (false, Some(2)),
        (false, None),
        (false, None),
    ];
    for viewer in ["alice", "bob"] {
        assert_eq!(played(world.get(viewer, path).await), none);
    }
    world.settled().await;
    world.take_requests();
    {
        let mut jellyfin = world.jellyfin();
        let mut states = Vec::new();
        for n in [10, 21] {
            let mut state = jellyfin.state("alice", &id(n));
            state["Played"] = true.into();
            jellyfin
                .watched
                .insert(("alice".into(), id(n)), state.clone());
            states.push(state);
        }
        let change = json!({"UserId": "alice", "UserDataList": states});
        jellyfin.announce("alice", "UserDataChanged", change);
    }
    let expected = [
        (true, None),
        (false, None),
        (false, Some(1)),
        (true, None),
        (false, None),
    ];
    let end = Instant::now() + Duration::from_secs(10);
    while played(world.get("alice", path).await) != expected {
        assert!(Instant::now() < end, "the change does not arrive");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(played(world.get("bob", path).await), none);
    world.settled().await;
    assert_eq!(world.take_requests(), Vec::<String>::new());
}

#[tokio::test]
async fn viewers_with_the_same_access_share_each_listing_but_not_what_they_did() {
    let accounts = [
        ("alice", everything()),
        ("bob", everything()),
        ("kid", blocked()),
    ];
    let playlist = |jellyfin: &mut Jellyfin| {
        let own = json!({"Owner": "bob"});
        jellyfin.save(MOVIES, 30, "Playlist", "Bob's favorites", own);
        let played = json!({"Key": "10", "ItemId": id(10), "PlaybackPositionTicks": 0,
            "PlayCount": 1, "IsFavorite": true, "Played": true});
        jellyfin.watched.insert(("bob".into(), id(10)), played);
    };
    let world = world_with(&accounts, CatalogCacheSettings::default(), playlist).await;
    world.indexed().await;
    let snapshots = &world.state.catalog_snapshots;
    let count = |viewers| {
        let mut listings = snapshots.viewers_by_listing();
        listings.retain(|count| *count == viewers);
        listings.len()
    };
    // Six directories and two libraries. Bob's playlist is in two more.
    eventually("the listings", || (count(2), count(1)) == (8, 14)).await;

    let films = "Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&Limit=20";
    let playlists = "Items?Recursive=true&IncludeItemTypes=Playlist&SortBy=SortName";
    for (viewer, played, own) in [("alice", false, 0), ("bob", true, 1), ("kid", false, 0)] {
        let film = &world.get(viewer, films).await["Items"][0];
        assert_eq!(film["Name"], "Film");
        assert_eq!(film["UserData"]["ItemId"], id(10));
        assert_eq!(film["UserData"]["Played"], played, "{viewer}");
        assert_eq!(film["UserData"]["IsFavorite"], played, "{viewer}");
        assert_eq!(names(&world.get(viewer, playlists).await).len(), own);
    }

    world.settled().await;
    world.take_requests();
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.save(MOVIES, 12, "Movie", "Zoo", json!({}));
        jellyfin.announce_library(&json!({"ItemsAdded": [id(12)]}));
    }
    world
        .sees("bob", &["Film", "Hidden film", "Show", "Zoo"])
        .await;
    world.sees("kid", &["Film", "Show", "Zoo"]).await;
    let films = world.get("bob", films).await;
    assert_eq!(films["Items"][0]["UserData"]["Played"], true);
    // Alice, who was not here since, is ready for it, too.
    eventually("the listings", || count(2) == 8).await;
    // What they did did not have to be loaded again.
    let requests = world.take_requests();
    assert!(!requests.iter().any(|request| request.contains("Filters=")));
}

#[tokio::test]
async fn a_new_watched_state_needs_no_new_listing() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    let films = "Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&Limit=20";
    let played = async || world.get("alice", films).await["Items"][0]["UserData"]["Played"] == true;
    assert!(!played().await);
    world.settled().await;
    let snapshots = &world.state.catalog_snapshots;
    let listings = snapshots.viewers_by_listing().len();
    world.take_requests();
    let account = world.account("alice").unwrap().account;
    let state = {
        let mut jellyfin = world.jellyfin();
        let mut state = jellyfin.state("alice", &id(10));
        state["Played"] = true.into();
        jellyfin
            .watched
            .insert(("alice".into(), id(10)), state.clone());
        serde_json::from_value(state).unwrap()
    };
    account.hear(&Event::UserData(vec![state]));
    assert!(played().await);
    assert_eq!(world.take_requests(), Vec::<String>::new());

    // Once alice is gone for a while, it is loaded again when they come back.
    account.forget_watched();
    assert!(played().await);
    let requests = world.take_requests();
    assert_eq!(requests.len(), 5, "{requests:#?}");
    assert!(item_requests(&requests).is_empty(), "{requests:#?}");
    assert_eq!(snapshots.viewers_by_listing().len(), listings);
}

#[tokio::test]
async fn no_page_waits_long_for_a_backend_that_hangs() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    {
        let mut jellyfin = world.jellyfin();
        let mut state = jellyfin.state("alice", &id(10));
        state["Played"] = true.into();
        jellyfin.watched.insert(("alice".into(), id(10)), state);
        jellyfin.hang_watched = true;
    }
    world.take_requests();
    let films = "Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&Limit=20";
    let began = Instant::now();
    let pages = (0..8).map(|_| world.get("alice", films));
    for page in futures_util::future::join_all(pages).await {
        assert_eq!(names(&page), ["Film", "Hidden film"]);
        // It asked for the items of the page alone.
        assert_eq!(page["Items"][0]["UserData"]["Played"], true);
    }
    assert!(began.elapsed() < Duration::from_secs(8), "{began:?}");
    let requests = world.take_requests();
    let loads = requests.iter().filter(|r| r.contains("Filters="));
    assert_eq!(loads.count(), 5, "{requests:#?}");
}

#[tokio::test]
async fn whoever_changes_the_library_sees_it_at_once() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    let Viewer {
        user,
        session,
        server,
    } = &world.viewers["alice"];
    world
        .jellyfin()
        .items
        .retain(|item| item.json["Id"] != id(10));
    let removed = [id(10)];
    world
        .state
        .indexer
        .library_written(session, server, &removed);
    world.state.catalog_snapshots.invalidate_viewer(&user.id);
    let names = world.films_and_shows("alice").await;
    assert_eq!(names, ["Hidden film", "Show"]);
    world.settled().await;
    assert_eq!(scans(&world.take_requests(), MOVIES).len(), 1);

    // Then Jellyfin announces what is known already.
    let announced = json!({"ItemsRemoved": [id(10)]});
    world.jellyfin().announce_library(&announced);
    world.settled().await;
    assert_eq!(world.take_requests(), Vec::<String>::new());
}

#[tokio::test]
async fn a_lost_connection_is_made_up_for() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.take_requests();
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.sockets.clear();
        jellyfin.save(MOVIES, 12, "Movie", "Zoo", json!({}));
    }
    world
        .sees("alice", &["Film", "Hidden film", "Show", "Zoo"])
        .await;
    world.settled().await;
    let requests = world.take_requests();
    assert!(scans(&requests, MOVIES).is_empty(), "{requests:#?}");
    assert_eq!(world.jellyfin().sockets.len(), 1);
}

#[tokio::test]
async fn clients_of_an_active_viewer_find_everything_prepared() {
    let accounts = [("alice", everything())];
    let folder = |jellyfin: &mut Jellyfin| {
        jellyfin.save(MOVIES, 100 + MOVIES, "Folder", "Folder", json!({}));
        for (n, item) in jellyfin.items.iter_mut().enumerate() {
            item.json["DateCreated"] = json!(format!("2026-01-0{}T00:00:00Z", n + 1));
        }
    };
    let world = world_with(&accounts, CatalogCacheSettings::default(), folder).await;
    world.indexed().await;
    let views = world.get("alice", "UserViews").await;
    assert_eq!(names(&views), ["Movies", "Shows"]);
    let library = |n: usize| views["Items"][n]["Id"].as_str().unwrap().to_owned();
    // Nobody asked for these listings yet.
    eventually("the listings", || {
        let rows = world.state.catalog_snapshots.cached_rows();
        // All, the films with their folder, and the show with its episodes.
        rows.contains(&6) && rows.iter().filter(|rows| **rows == 3).count() == 2
    })
    .await;
    world.settled().await;
    let is_watched = |request: &String| request.contains("Filters=");
    let prepared = world.take_requests();
    assert!(!prepared.iter().any(is_watched), "{prepared:#?}");
    // Only what alice did is loaded now that she looks.
    let show = names(
        &world
            .get("alice", "Items?Recursive=true&SearchTerm=show")
            .await,
    );
    let requests = world.take_requests();
    assert_eq!(show.len(), 3, "{requests:#?}");
    assert_eq!(requests.len(), 5, "{requests:#?}");
    assert!(requests.iter().all(is_watched), "{requests:#?}");
    for (path, expected) in [
        (
            format!(
                "Items?ParentId={}&Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&Limit=1&StartIndex=1",
                library(0)
            ),
            "Hidden film",
        ),
        (
            format!(
                "Items?ParentId={}&Recursive=true&IncludeItemTypes=Series&SortBy=SortName&Limit=1",
                library(1)
            ),
            "Show",
        ),
        ("Shows/NextUp?EnableTotalRecordCount=false&Limit=5&EnableResumable=false".into(), ""),
    ] {
        let page = world.get("alice", &path).await;
        assert_eq!(names(&page).join(","), expected, "{path}");
    }
    for (library, expected) in [(library(0), "Hidden film,Film"), (library(1), "Show")] {
        let path = format!("Items/Latest?ParentId={library}&Limit=5&Fields=Path");
        let latest = json!({"Items": world.get("alice", &path).await});
        assert_eq!(names(&latest).join(","), expected);
    }
    assert_eq!(world.take_requests(), Vec::<String>::new());
}

#[tokio::test]
async fn an_idle_account_costs_nothing_but_shares_its_view() {
    let world = world(&[("alice", everything()), ("idle", everything())]).await;
    eventually("an index", || {
        let account = world.account("alice");
        account.is_some_and(|account| account.has_items())
    })
    .await;
    world.settled().await;
    let requests = world.take_requests();
    let as_idle = requests.iter().filter(|r| r.starts_with("idle "));
    assert_eq!(as_idle.count(), 0, "{requests:#?}");
    assert_eq!(world.jellyfin().sockets.len(), 1);
    // The first request finds the libraries read.
    assert_eq!(world.films_and_shows("idle").await, ALL);
    let requests = world.take_requests();
    assert!(scans(&requests, MOVIES).is_empty(), "{requests:#?}");
}

#[tokio::test]
async fn libraries_are_read_before_anybody_signs_in() {
    let mut world = world(&[("new", everything())]).await;
    let indexer = Arc::clone(&world.state.indexer);
    eventually("two libraries and six directories", || {
        indexer.copies().len() == COPIES
    })
    .await;
    world.settled().await;
    let requests = world.take_requests();
    assert_eq!(requests[0], "new signs in");
    assert_eq!(scans(&requests, MOVIES), ["new"]);
    assert_eq!(scans(&requests, SHOWS), ["new"]);

    let auth = &world.state.user_authorization;
    let user = auth.get_user_by_username("new").await.unwrap().unwrap();
    let servers = world.state.server_storage.list_servers().await.unwrap();
    let viewer = Viewer::sign_in(&world.state, user, &servers[0], "new").await;
    world.viewers.insert("new", viewer);
    world.indexed().await;
    assert_eq!(world.films_and_shows("new").await, ALL);
    let requests = world.take_requests();
    assert!(scans(&requests, MOVIES).is_empty(), "{requests:#?}");
}

/// Two libraries and six directories, whoever reads them.
const COPIES: usize = 8;

#[tokio::test]
async fn after_a_restart_only_changes_are_read() {
    let mut world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    world.saved(COPIES).await;
    let films = "Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName";
    let played = |page: &Value| {
        let items = page["Items"].as_array().unwrap().iter();
        let played = items.map(|item| item["UserData"]["Played"] == true);
        played.collect::<Vec<_>>()
    };
    let before = world.get("alice", films).await;
    assert_eq!(played(&before), [false, false]);

    world
        .restart(async |world| {
            let mut jellyfin = world.jellyfin();
            jellyfin.save(MOVIES, 12, "Movie", "New film", json!({}));
            let mut state = jellyfin.state("alice", &id(10));
            state["Played"] = true.into();
            jellyfin.watched.insert(("alice".into(), id(10)), state);
        })
        .await;
    world.indexed().await;
    let after = world.get("alice", films).await;
    assert_eq!(names(&after), ["Film", "Hidden film", "New film"]);
    assert_eq!(after["Items"][0]["Id"], before["Items"][0]["Id"]);
    assert_eq!(played(&after), [true, false, false]);
    assert_eq!(played(&world.get("bob", films).await), [false; 3]);
    let requests = world.take_requests();
    for library in [MOVIES, SHOWS] {
        assert!(scans(&requests, library).is_empty(), "{requests:#?}");
        let library = format!("ParentId={}", id(library));
        let asked = requests.iter().filter(|r| r.contains(&library));
        // What was saved, and how many there are now.
        assert_eq!(asked.count(), 2, "{requests:#?}");
    }

    // The new film is in the file, and what is gone is not served for long.
    world.saved(COPIES).await;
    world
        .restart(async |world| {
            let mut jellyfin = world.jellyfin();
            jellyfin.items.retain(|item| item.json["Id"] != id(10));
        })
        .await;
    world.indexed().await;
    world
        .sees("bob", &["Hidden film", "New film", "Show"])
        .await;
    assert_eq!(scans(&world.take_requests(), MOVIES).len(), 1);
}

#[tokio::test]
async fn saved_copies_are_only_for_who_may_see_the_same() {
    let mut world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.saved(COPIES).await;
    let before = world.files();
    world
        .restart(async |world| {
            let mut jellyfin = world.jellyfin();
            jellyfin.accounts.insert("alice".into(), blocked());
        })
        .await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ["Film", "Show"]);
    assert_eq!(scans(&world.take_requests(), MOVIES), ["alice"]);
    world.saved(COPIES).await;
    assert!(world.files().is_disjoint(&before));
}

#[tokio::test]
async fn files_that_do_not_fit_are_not_used() {
    let mut world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.saved(COPIES).await;
    let read_again = async |world: &World| {
        world.indexed().await;
        assert_eq!(world.films_and_shows("alice").await, ALL);
        assert_eq!(scans(&world.take_requests(), MOVIES), ["alice"]);
        world.saved(COPIES).await;
    };
    // The database is an older backup.
    world
        .restart(async |world| {
            let older = "UPDATE sqlite_sequence SET seq = 1 WHERE name = 'media_mappings'";
            sqlx::query(older).execute(&world.pool).await.unwrap();
        })
        .await;
    read_again(&world).await;

    // The files are damaged, or left over from a crash or an earlier release.
    world
        .restart(async |world| {
            for file in world.files() {
                let path = world.dir.path().join(file);
                let half = std::fs::read(&path).unwrap();
                std::fs::write(&path, &half[..half.len() / 2]).unwrap();
            }
            let viewer = world.dir.path().join("viewer");
            std::fs::create_dir(&viewer).unwrap();
            std::fs::write(viewer.join("listing.snap"), "listing").unwrap();
            std::fs::write(world.dir.path().join("1-1-1.0123"), "unfinished").unwrap();
        })
        .await;
    read_again(&world).await;
}

#[tokio::test]
async fn nothing_is_saved_without_room_for_it() {
    for disk_bytes in [0, 1] {
        let settings = CatalogCacheSettings {
            disk_bytes,
            ..CatalogCacheSettings::default()
        };
        let world = world_with(&[("alice", everything())], settings, |_| {}).await;
        world.indexed().await;
        assert_eq!(world.films_and_shows("alice").await, ALL);
        world.saved(0).await;
    }
}

#[tokio::test]
async fn accounts_behind_a_hidden_list_are_asked_one_by_one() {
    let accounts = [("alice", everything()), ("carol", only_movies())];
    let settings = CatalogCacheSettings::default();
    let hide = |jellyfin: &mut Jellyfin| jellyfin.lists_accounts = false;
    let world = world_with(&accounts, settings, hide).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    assert_eq!(world.films_and_shows("carol").await, &ALL[..2]);
    let requests = world.take_requests();
    assert_eq!(scans(&requests, MOVIES).len(), 1);
    assert_eq!(scans(&requests, SHOWS), ["alice"]);

    {
        let mut jellyfin = world.jellyfin();
        jellyfin.accounts.insert("alice".into(), blocked());
        jellyfin.announce("alice", "UserUpdated", json!({}));
    }
    world.sees("alice", &["Film", "Show"]).await;
    assert_eq!(world.films_and_shows("carol").await, &ALL[..2]);
}

#[tokio::test]
async fn libraries_that_do_not_fit_are_read_once_and_then_by_whoever_asks() {
    let accounts = [("alice", everything())];
    let settings = CatalogCacheSettings {
        max_bytes: 1000,
        ..CatalogCacheSettings::default()
    };
    let world = world_with(&accounts, settings, |_| {}).await;
    eventually("a scan", || {
        world.account("alice");
        !scans(&world.jellyfin().requests, MOVIES).is_empty()
    })
    .await;
    world.settled().await;
    world.take_requests();
    assert!(!world.account("alice").unwrap().has_items());
    let changed = json!({"ItemsUpdated": [id(10)]});
    world.jellyfin().announce_library(&changed);
    world.settled().await;
    let requests = world.take_requests();
    let library = |request: &String| request.contains("ParentId=");
    assert!(!requests.iter().any(library), "{requests:#?}");
    assert_eq!(world.films_and_shows("alice").await, ALL);
    assert!(!item_requests(&world.take_requests()).is_empty());
}

#[tokio::test]
async fn accounts_with_the_same_access_share_one_list_of_a_library() {
    let all = json!({"EnableAllFolders": true});
    let accounts = [("anna", all.clone()), ("ben", all), ("kid", blocked())];
    let world = world(&accounts).await;
    world.indexed().await;
    world.sees("anna", &["Film", "Hidden film", "Show"]).await;
    world.sees("ben", &["Film", "Hidden film", "Show"]).await;
    world.sees("kid", &["Film", "Show"]).await;
    let count = async |what: &'static str| {
        let count = sqlx::query_scalar::<_, i64>(what);
        count.fetch_one(&world.pool).await.unwrap()
    };
    // The titles once, and what each access shows of them.
    let titles = "SELECT COUNT(*) FROM movie_version_members
        WHERE media_kind IN ('movie', 'series')";
    assert_eq!(count(titles).await, 3);
    let lists = "SELECT COUNT(*) FROM movie_catalog_sources";
    assert_eq!(count(lists).await, 2);
    let listed = "SELECT COUNT(*) FROM movie_version_members
        JOIN movie_catalog_sightings USING (media_mapping_id)
        WHERE media_kind IN ('movie', 'series')";
    assert_eq!(count(listed).await, 5);
}

#[tokio::test]
async fn new_permissions_count_even_if_nobody_announced_them() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    world.take_requests();
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.sockets.clear();
        jellyfin.accounts.insert("alice".into(), only_movies());
    }
    world.sees("alice", &ALL[..2]).await;
    world.settled().await;
    // Both connections came back. The backend is asked once, or twice if
    // they took long.
    let requests = world.take_requests();
    let asked = requests.iter().filter(|r| r.contains(" /Users?")).count();
    assert!((1..=2).contains(&asked), "{requests:#?}");
    assert!(scans(&requests, MOVIES).is_empty(), "{requests:#?}");
}

#[tokio::test]
async fn an_older_jellyfin_is_asked_for_permissions_while_it_is_in_use() {
    let settings = CatalogCacheSettings {
        fresh_for: Duration::from_millis(300),
        ..CatalogCacheSettings::default()
    };
    for (version, expected) in [
        ("10.11.11", &ALL[..2]),
        ("12.0.0", &ALL[..2]),
        ("12.1.0", ALL),
    ] {
        let arrange = |jellyfin: &mut Jellyfin| jellyfin.version = version;
        let world = world_with(&[("alice", everything())], settings, arrange).await;
        world.indexed().await;
        assert_eq!(world.films_and_shows("alice").await, ALL);
        let pause = Duration::from_millis(700);
        tokio::time::sleep(pause).await;
        world.take_requests();
        world
            .jellyfin()
            .accounts
            .insert("alice".into(), only_movies());
        // Nobody uses the server.
        tokio::time::sleep(pause).await;
        assert_eq!(world.take_requests(), Vec::<String>::new(), "{version}");

        world.account("alice");
        tokio::time::sleep(Duration::from_millis(200)).await;
        world.settled().await;
        assert_eq!(world.films_and_shows("alice").await, expected, "{version}");
        let requests = world.take_requests();
        let announces = expected == ALL;
        let asked = requests.iter().any(|r| r.contains(" /Users?"));
        assert_eq!(asked, !announces, "{version} {requests:#?}");
        assert!(scans(&requests, MOVIES).is_empty(), "{requests:#?}");
    }
}

#[tokio::test]
async fn whoever_changes_account_settings_sees_the_result_at_once() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    world.settled().await;
    world.take_requests();
    world
        .jellyfin()
        .accounts
        .insert("alice".into(), only_movies());
    let Viewer {
        user,
        session,
        server,
    } = &world.viewers["alice"];
    world.state.indexer.accounts_written(session, server);
    world.state.catalog_snapshots.invalidate_viewer(&user.id);
    assert_eq!(world.films_and_shows("alice").await, &ALL[..2]);
    world.settled().await;
    // The libraries are the same as before.
    let requests = world.take_requests();
    assert!(item_requests(&requests).is_empty(), "{requests:#?}");
}

#[tokio::test]
async fn lost_access_counts_even_if_the_new_permissions_are_unknown() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.fail_users = true;
        jellyfin.accounts.insert("alice".into(), only_movies());
        jellyfin.announce("alice", "UserUpdated", json!({}));
    }
    let heard = || !world.account("alice").unwrap().hears_changes();
    eventually("the announcement", heard).await;
    assert_eq!(world.films_and_shows("alice").await, &ALL[..2]);
    // Afterwards, the copies answer again.
    world.jellyfin().fail_users = false;
    world.indexed().await;
    world.take_requests();
    world.sees("alice", &ALL[..2]).await;
    let requests = world.take_requests();
    assert!(item_requests(&requests).is_empty(), "{requests:#?}");
}

#[tokio::test]
async fn a_client_sees_its_change_even_if_looking_at_it_failed() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    assert_eq!(world.films_and_shows("bob").await, ALL);
    world.settled().await;
    world.take_requests();
    let Viewer {
        user,
        session,
        server,
    } = &world.viewers["alice"];
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.fail_delta = true;
        jellyfin.items.retain(|item| item.json["Id"] != id(10));
    }
    let indexer = &world.state.indexer;
    indexer.library_written(session, server, &[id(10)]);
    world.state.catalog_snapshots.invalidate_viewer(&user.id);
    let remaining = ["Hidden film", "Show"];
    assert_eq!(world.films_and_shows("alice").await, remaining);
    // Whoever did not write anything goes on with what is known.
    assert!(world.account("bob").unwrap().has_items());
    assert!(!world.account("alice").unwrap().has_items());

    // The next look still knows what was removed.
    world.jellyfin().fail_delta = false;
    world.take_requests();
    world.sees("bob", &remaining).await;
    world.settled().await;
    let requests = world.take_requests();
    assert!(scans(&requests, MOVIES).is_empty(), "{requests:#?}");
    world.state.catalog_snapshots.invalidate_viewer(&user.id);
    assert_eq!(world.films_and_shows("alice").await, remaining);
    assert_eq!(world.take_requests(), Vec::<String>::new());
}

#[tokio::test]
async fn a_like_is_known_without_an_announcement() {
    let like = |jellyfin: &mut Jellyfin| {
        let mut state = jellyfin.state("alice", &id(10));
        state["Likes"] = true.into();
        jellyfin.watched.insert(("alice".into(), id(10)), state);
    };
    let accounts = [("alice", everything())];
    let world = world_with(&accounts, CatalogCacheSettings::default(), like).await;
    world.indexed().await;
    let path = "Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName";
    let page = world.get("alice", path).await;
    assert_eq!(page["Items"][0]["Name"], "Film");
    assert_eq!(page["Items"][0]["UserData"]["Likes"], true);
}

fn has_played(watched: &super::Watched, n: u128) -> bool {
    let mut items = watched.iter();
    items.any(|(id, data)| *id == n.into() && data.played)
}

#[tokio::test]
async fn announcements_do_not_wait_for_a_slow_load() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    let account = world.account("alice").unwrap().account;
    let server = &world.viewers["alice"].server;
    let fresh_for = Duration::from_secs(300);
    let load = account.watched(&world.state, server, fresh_for);
    load.await.unwrap();
    account.mark_stale();
    let played = |n: u128| {
        let mut state = world.jellyfin().state("alice", &id(n));
        state["Played"] = true.into();
        Event::UserData(vec![serde_json::from_value(state).unwrap()])
    };
    let news = [played(10), played(11)];
    let load = account.watched(&world.state, server, fresh_for);
    let mut load = std::pin::pin!(load);
    // It asked the backend, and has no answer yet.
    assert!(futures_util::poll!(&mut load).is_pending());
    assert!(account.hear(&news[0]));
    let watched = load.await.unwrap();
    // The answer is from before the announcement.
    assert!(has_played(&watched, 10));
    assert!(account.hear(&news[1]));
    world.take_requests();
    let watched = account.watched(&world.state, server, fresh_for);
    assert_eq!(watched.await.unwrap().iter().count(), 2);
    assert_eq!(world.take_requests(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accounts_can_be_ranked_while_clients_use_them() {
    let world = world(&[("alice", everything())]).await;
    let viewer = &world.viewers["alice"];
    let backend = super::Backend::new(viewer.server.clone(), 0, Duration::from_secs(300));
    let accounts: Vec<_> = (0..64)
        .map(|n| {
            let mut session = viewer.session.clone();
            session.original_user_id = format!("account {n}");
            backend.account(&session)
        })
        .collect();
    let ranked = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut accounts = accounts.iter().cycle().step_by(17);
            while !ranked.load(Ordering::Relaxed) {
                accounts.next().unwrap().touch();
            }
        });
        let ranks = (0..500).map(|_| backend.usable_accounts().len());
        let complete = std::panic::catch_unwind(AssertUnwindSafe(|| {
            ranks.into_iter().all(|ranks| ranks == accounts.len())
        }));
        ranked.store(true, Ordering::Relaxed);
        assert!(complete.is_ok_and(|complete| complete));
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_accounts_get_only_what_they_may_see() {
    const TITLES: usize = 100;
    let accounts: Vec<(&'static str, Value)> = (0..24)
        .map(|n| {
            let access = [everything(), only_movies(), blocked()];
            (&*format!("user{n}").leak(), access[n % 3].clone())
        })
        .collect();
    let arrange = |jellyfin: &mut Jellyfin| {
        for n in 0..TITLES {
            let name = format!("Title {n}");
            jellyfin.save(MOVIES, 1000 + n as u128, "Movie", &name, json!({}));
        }
    };
    let world = world_with(&accounts, CatalogCacheSettings::default(), arrange).await;
    world.indexed().await;
    let path = "Items?Recursive=true&IncludeItemTypes=Movie,Series&SortBy=SortName";
    let pages = async || {
        let pages = accounts.iter().map(|(name, _)| world.get(name, path));
        futures_util::future::join_all(pages).await
    };
    for (n, page) in pages().await.iter().enumerate() {
        let names = names(page);
        let sees = |name: &str| names.iter().any(|seen| seen == name);
        assert_eq!(sees("Hidden film"), n % 3 != 2, "{n}");
        assert_eq!(sees("Show"), n % 3 != 1, "{n}");
        assert_eq!(names.len(), TITLES + if n % 3 == 0 { 3 } else { 2 }, "{n}");
    }
    world.settled().await;
    let requests = world.take_requests();
    // Once with the tag and once without.
    assert_eq!(scans(&requests, MOVIES).len(), 2);
    assert_eq!(scans(&requests, SHOWS).len(), 2);

    {
        let mut jellyfin = world.jellyfin();
        for (n, (name, _)) in accounts.iter().enumerate() {
            let mut state = jellyfin.state(name, &id(10));
            state["Played"] = (n % 2 == 0).into();
            let key = (name.to_string(), id(10));
            jellyfin.watched.insert(key, state.clone());
            let news = json!({"UserId": name, "UserDataList": [state]});
            jellyfin.announce(name, "UserDataChanged", news);
        }
        jellyfin.save(MOVIES, 10, "Movie", "Edited", json!({}));
        jellyfin.announce_library(&json!({"ItemsUpdated": [id(10)]}));
    }
    world.settled().await;
    for (n, page) in pages().await.iter().enumerate() {
        let film = &page["Items"][0];
        assert_eq!(film["Name"], "Edited", "{n}");
        assert_eq!(film["UserData"]["Played"], n % 2 == 0, "{n}");
    }
    // What changed, how many there are, and whether the reader may still
    // speak for the others.
    let requests = world.take_requests();
    assert_eq!(requests.len(), 2 * 3, "{requests:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_clients_delete_at_once_while_looking_fails() {
    let accounts: Vec<(&'static str, Value)> = (0..24)
        .map(|n| (&*format!("user{n}").leak(), everything()))
        .collect();
    let arrange = |jellyfin: &mut Jellyfin| {
        for n in 0..24 {
            jellyfin.save(MOVIES, 1000 + n, "Movie", "Deleted", json!({}));
        }
    };
    let world = world_with(&accounts, CatalogCacheSettings::default(), arrange).await;
    world.indexed().await;
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.fail_delta = true;
        jellyfin.items.retain(|item| item.json["Name"] != "Deleted");
    }
    let snapshots = &world.state.catalog_snapshots;
    for (n, (name, _)) in accounts.iter().enumerate() {
        let Viewer {
            user,
            session,
            server,
        } = &world.viewers[name];
        let deleted = [id(1000 + n as u128)];
        let indexer = &world.state.indexer;
        indexer.library_written(session, server, &deleted);
        snapshots.invalidate_viewer(&user.id);
    }
    let lists = accounts.iter().map(|(name, _)| world.films_and_shows(name));
    for films in futures_util::future::join_all(lists).await {
        assert_eq!(films, ALL);
    }
    // Later, the copies know it, too.
    world.jellyfin().fail_delta = false;
    world.indexed().await;
    world.take_requests();
    for (name, _) in &accounts {
        snapshots.invalidate_viewer(&world.viewers[name].user.id);
        assert_eq!(world.films_and_shows(name).await, ALL);
    }
    let requests = world.take_requests();
    assert!(item_requests(&requests).is_empty(), "{requests:#?}");
}

#[tokio::test]
async fn a_reader_that_may_see_more_does_not_show_it_to_others() {
    // This version does not announce permissions.
    let arrange = |jellyfin: &mut Jellyfin| jellyfin.version = "12.0.0";
    let accounts = [("alice", blocked()), ("bob", blocked())];
    let world = world_with(&accounts, CatalogCacheSettings::default(), arrange).await;
    world.indexed().await;
    let requests = world.take_requests();
    let (reader, other) = match scans(&requests, MOVIES)[..] {
        ["alice"] => ("alice", "bob"),
        _ => ("bob", "alice"),
    };
    assert_eq!(world.films_and_shows(other).await, ["Film", "Show"]);
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.accounts.insert(reader.into(), everything());
        jellyfin.save(MOVIES, 10, "Movie", "Edited", json!({}));
        let secret = json!({"Tags": ["secret"]});
        jellyfin.save(MOVIES, 11, "Movie", "Edited secret", secret);
        let both = json!({"ItemsUpdated": [id(10), id(11)]});
        jellyfin.announce(reader, "LibraryChanged", both);
        let edited = json!({"ItemsUpdated": [id(10)]});
        jellyfin.announce(other, "LibraryChanged", edited);
    }
    let looked = |request: &String| request.contains("MinDateLastSaved");
    eventually("a look", || world.jellyfin().requests.iter().any(looked)).await;
    world.settled().await;
    assert_eq!(world.films_and_shows(other).await, ["Edited", "Show"]);
    let all = ["Edited", "Edited secret", "Show"];
    world.sees(reader, &all).await;
}

#[tokio::test]
async fn permissions_count_only_once_confirmed_after_a_lost_connection() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    world.take_requests();
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.sockets.retain(|(name, _)| name != "alice");
        jellyfin.fail_users = true;
        jellyfin.accounts.insert("alice".into(), blocked());
    }
    let asked = |request: &String| request.contains(" /Users?");
    eventually("a question", || world.jellyfin().requests.iter().any(asked)).await;
    world.settled().await;
    assert_eq!(world.films_and_shows("alice").await, ["Film", "Show"]);
}

#[tokio::test]
async fn only_the_announcement_of_the_same_item_ends_the_wait_for_it() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    let account = world.account("alice").unwrap().account;
    let Viewer {
        session, server, ..
    } = &world.viewers["alice"];
    let watched = || account.watched(&world.state, server, Duration::from_secs(300));
    watched().await.unwrap();
    let other = {
        let mut jellyfin = world.jellyfin();
        for n in [10, 11] {
            let mut state = jellyfin.state("alice", &id(n));
            state["Played"] = true.into();
            jellyfin.watched.insert(("alice".into(), id(n)), state);
        }
        serde_json::from_value(jellyfin.state("alice", &id(11))).unwrap()
    };
    let indexer = &world.state.indexer;
    indexer.watched_state_written(session, server, Some(&id(10)));
    account.hear(&Event::UserData(vec![other]));
    world.take_requests();
    // Jellyfin never announces it. One load makes up for that, however many
    // ask.
    let readers = futures_util::future::join_all((0..12).map(|_| watched())).await;
    for watched in readers {
        assert!(has_played(&watched.unwrap(), 10));
    }
    let requests = world.take_requests();
    assert_eq!(requests.len(), 5, "{requests:#?}");
}
