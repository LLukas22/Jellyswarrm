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

use super::{socket::Event, Announcements, CopyState, Followed, Topic, TICK};
use crate::{
    auth::service::{AuthorizationSession, LocalUser},
    config::{AppConfig, CatalogCacheSettings},
    index::{
        self,
        as_json::{get_catalog, get_show_children},
        snapshots::CatalogSnapshots,
    },
    libraries::{models::LibraryLimits, service::VirtualLibraryAccessScope},
    protocol::{authorization::Authorization, caller::JellyfinAuthorization},
    request::{caller::RequestContext, route::IndexRead, ClientRequest},
    servers::Server,
    services::Services,
    test_support::{memory_pool, MediaFixture},
};
use jellyswarrm_index::access::{Source, DIRECTORIES};

const MOVIES: u128 = 1;
const SHOWS: u128 = 2;
/// The folder that holds the libraries.
const ROOT: u128 = 98;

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
    /// Libraries that are gone, with all that was in them.
    deleted: Vec<u128>,
    requests: Vec<String>,
    sockets: Vec<(String, mpsc::UnboundedSender<Message>)>,
    lists_accounts: bool,
    /// Something in between does not know WebSockets.
    blocks_sockets: bool,
    version: &'static str,
    /// Tokens of logins that have ended.
    ended: Vec<String>,
    fail_delta: bool,
    fail_users: bool,
    /// Drop the connection of whoever signs in.
    fail_logins: bool,
    /// Never tell what an account watched.
    hang_watched: bool,
    /// Do not tell what is in this library yet.
    held: Option<u128>,
    /// How long it takes to list the years.
    years_take: Duration,
    /// How long it takes to tell what is in the shows.
    shows_take: Duration,
    /// Never answer a listing.
    hang_listings: bool,
    fail_directories: bool,
    /// Never tell which playlists an account has.
    hang_own: bool,
    /// How long it takes to tell who may see what.
    users_take: Duration,
    /// End the login that asks for a second page.
    ends_on_second_page: bool,
    /// Lists of people, genres and so on that are being read, and the most so far.
    directories: (usize, usize),
    /// Whether everybody wants Latest without what they played.
    hides_played: bool,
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

    fn knows(&self, request: &Request) -> bool {
        self.accounts.contains_key(&account(request)) && !self.ended.contains(&token(request))
    }

    fn opens(&self, account: &str, library: u128) -> bool {
        let policy = &self.accounts[account];
        !self.deleted.contains(&library) && policy["EnableAllFolders"] == true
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
        let library = |n, name: &str, kind: &str| json!({"Id": id(n), "Name": name, "Type": "CollectionFolder", "CollectionType": kind, "ParentId": id(ROOT)});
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
                let user = |(name, policy)| {
                    json!({"Id": name, "Name": name, "Policy": policy,
                    "Configuration": {"HidePlayedInLatest": self.hides_played}})
                };
                let users: Vec<_> = self.accounts.iter().map(user).collect();
                return Json(users).into_response();
            }
            "/Users" => return StatusCode::FORBIDDEN.into_response(),
            _ if path.replace("%20", " ") == format!("/Users/{account}") => {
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
            "/Items/Latest" => return Json(json!([])).into_response(),
            _ if path.ends_with("/Similar") => {
                let items = self.items.iter().map(|item| item.json.clone());
                let shows = items.filter(|item| item["Type"] == "Series");
                let shows = shows.map(|mut show| {
                    show["UserData"] = self.state(account, show["Id"].as_str().unwrap());
                    show["UserData"]["UnplayedItemCount"] = 1.into();
                    show
                });
                return page(shows.collect(), query);
            }
            _ if path.ends_with("/Seasons") => {
                let show = path.split('/').nth(2).unwrap();
                let items = self.items.iter().map(|item| &item.json);
                let seasons =
                    items.filter(|item| item["Type"] == "Season" && item["SeriesId"] == show);
                return page(seasons.cloned().collect(), query);
            }
            // The total is that of the items from these years.
            "/Years" => {
                let year = |n| json!({"Id": id(n), "Name": n.to_string(), "Type": "Year"});
                let years = json!({"Items": [year(2024), year(2025)], "TotalRecordCount": 40, "StartIndex": 0});
                return Json(years).into_response();
            }
            "/Items" => {}
            _ => return page(Vec::new(), query),
        }
        let parent = query.get("parentid");
        for library in [MOVIES, SHOWS] {
            if parent == Some(&id(library)) && self.deleted.contains(&library) {
                return StatusCode::NOT_FOUND.into_response();
            }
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
        let excluded = query.get("excludeitemtypes");
        let items = self.items.iter().filter(|item| {
            let key = (account.to_owned(), item.json["Id"].as_str().unwrap().into());
            let state = self.watched.get(&key);
            let has = |name: &str| state.is_some_and(|state| state[name] == true);
            self.sees(account, item)
                && parent.is_none_or(|parent| {
                    *parent == id(item.library) || item.json["SeriesId"] == *parent
                })
                && since.is_none_or(|since| item.saved >= since)
                && !excluded
                    .is_some_and(|kinds| kinds.split(',').any(|kind| item.json["Type"] == kind))
                && kinds.is_none_or(|kinds| {
                    let mut kinds = kinds.split(',');
                    kinds.any(|kind| item.json["Type"] == kind)
                })
                && (!filters.contains("IsPlayed") || has("Played"))
                && (!filters.contains("IsUnplayed") || !has("Played"))
                && (!filters.contains("IsFavorite") || has("IsFavorite"))
                && (filters != "Likes" || has("Likes"))
                && !filters.contains("IsResumable")
                && query.get("ids").is_none_or(|ids| ids.contains(&key.1))
        });
        let items = items.map(|item| {
            let mut json = item.json.clone();
            json["UserData"] = self.state(account, json["Id"].as_str().unwrap());
            if json["Type"] == "Series" || json["Type"] == "Season" {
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

    fn unplayed(&self, account: &str, folder: &Value) -> usize {
        let episodes = self.items.iter().map(|item| &item.json);
        let episodes = episodes.filter(|item| {
            let parents = [&item["SeriesId"], &item["SeasonId"]];
            item["Type"] == "Episode" && parents.contains(&folder)
        });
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

/// An account's name is the token of its first login. Those of others follow
/// after a `#`.
fn account(request: &Request) -> String {
    let token = token(request);
    token.split('#').next().unwrap_or_default().to_owned()
}

fn token(request: &Request) -> String {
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
    if jellyfin.fail_logins {
        let lost = std::io::Error::other("the connection is lost");
        let body = futures_util::stream::once(async { Err::<String, _>(lost) });
        return axum::body::Body::from_stream(body).into_response();
    }
    let policy = json!({"IsAdministrator": false, "SyncPlayAccess": "None"});
    let user = json!({"Id": name, "Name": name, "ServerId": "test", "Policy": policy});
    let session = json!({"Id": "session", "UserId": name, "UserName": name, "ServerId": "test"});
    let login =
        json!({"User": user, "SessionInfo": session, "AccessToken": name, "ServerId": "test"});
    Json(login).into_response()
}

async fn answer(State(jellyfin): State<Shared>, request: Request) -> Response {
    let url = request.uri().to_string();
    let is_held = |library| url.contains(&format!("ParentId={}", id(library)));
    while jellyfin.lock().unwrap().held.is_some_and(is_held) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let path = request.uri().path().trim_start_matches('/');
    let is_directory = DIRECTORIES.iter().any(|(name, _)| *name == path);
    let mut takes = Duration::ZERO;
    {
        let mut jellyfin = jellyfin.lock().unwrap();
        if is_directory {
            let (now, most) = jellyfin.directories;
            jellyfin.directories = (now + 1, most.max(now + 1));
            takes = Duration::from_millis(if jellyfin.fail_directories { 400 } else { 5 });
        }
        if path == "Users" || path == "UserViews" {
            takes += jellyfin.users_take;
        }
        if path == "Years" {
            takes += jellyfin.years_take;
        }
        if url.contains(&format!("ParentId={}", id(SHOWS))) {
            takes += jellyfin.shows_take;
        }
    }
    tokio::time::sleep(takes).await;
    let answer = {
        let mut jellyfin = jellyfin.lock().unwrap();
        jellyfin.directories.0 -= usize::from(is_directory);
        answer_now(&mut jellyfin, &request)
    };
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
    let is_directory = |(name, _): &(&str, _)| url.path()[1..] == **name;
    let is_directory = DIRECTORIES.iter().any(is_directory);
    if query.get("startindex").is_some_and(|start| start != "0") && jellyfin.ends_on_second_page {
        jellyfin.ends_on_second_page = false;
        jellyfin.ended.push(token(request));
    }
    if !public {
        jellyfin.requests.push(format!("{account} {url}"));
    }
    if !public && !jellyfin.knows(request) {
        return Some(StatusCode::UNAUTHORIZED.into_response());
    }
    if is_directory && jellyfin.fail_directories {
        return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    let hangs = jellyfin.hang_watched && query.contains_key("filters")
        || jellyfin.hang_own
            && url
                .query()
                .is_some_and(|q| q.contains("IncludeItemTypes=Playlist"))
        || jellyfin.hang_listings && (is_directory || url.path() == "/Items");
    (!hangs).then(|| jellyfin.answer(&account, url.path(), &query))
}

async fn connect(
    State(jellyfin): State<Shared>,
    upgrade: WebSocketUpgrade,
    request: Request,
) -> Response {
    if jellyfin.lock().unwrap().blocks_sockets {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !jellyfin.lock().unwrap().knows(&request) {
        return StatusCode::FORBIDDEN.into_response();
    }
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
        let original = name.split('#').next().unwrap().to_owned();
        let token = name.to_owned();
        let login = auth.bind_fixture_login(&user.id, server, &device, token, original, None);
        login.await.unwrap();
        let mut sessions = auth.sessions(&user.id, None).await.unwrap();
        sessions.retain(|(_, on)| on.id == server.id);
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
    /// What the proxy limits every viewer to.
    limits: Arc<LibraryLimits>,
    /// The sessions of all viewers on further servers.
    also: Vec<(AuthorizationSession, Server)>,
    /// Where the proxy keeps its copies.
    dir: tempfile::TempDir,
    settings: CatalogCacheSettings,
    proxy: JoinSet<()>,
    _backend: JoinSet<()>,
}

/// `accounts` with their policies. A viewer of the same name is signed in to each,
/// unless it is `new` in any way. There are two films, one of them with the tag
/// `secret`, and a show.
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
        hides_played: true,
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
        let episode = json!({"SeriesId": id(20), "SeasonId": id(19),
            "IndexNumber": n - 20, "ParentIndexNumber": 1});
        jellyfin.save(SHOWS, n, "Episode", &format!("Show {}", n - 20), episode);
    }
    arrange(&mut jellyfin);
    let jellyfin = Arc::new(Mutex::new(jellyfin));
    let mut backend = JoinSet::new();
    let url = serve(&jellyfin, &mut backend).await;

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
        if name.starts_with("new") {
            continue;
        }
        let viewer = Viewer::sign_in(&state, user, &server, name).await;
        viewers.insert(*name, viewer);
    }
    let mut world = World {
        pool,
        state,
        jellyfin,
        viewers,
        limits: Arc::default(),
        also: Vec::new(),
        dir: tempfile::tempdir().unwrap(),
        settings,
        proxy: JoinSet::new(),
        _backend: backend,
    };
    world.run().await;
    world
}

/// Returns where it listens.
async fn serve(jellyfin: &Shared, backend: &mut JoinSet<()>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/socket", get(connect))
        .route("/Users/AuthenticateByName", post(authenticate))
        .fallback(answer)
        .with_state(Arc::clone(jellyfin));
    backend.spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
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
        services.indexer.start();
        let dir = self.dir.path().to_owned();
        self.proxy.spawn(super::run(services.clone(), dir));
        self.proxy.spawn(index::inventory::run(services.clone()));
    }

    /// Sign `viewer` in on another device as well, with `token`.
    async fn also_signs_in(&self, viewer: &str, token: &str) {
        // Fixtures would replace the login of the user.
        let keep = "UPDATE client_logins SET token_hash = randomblob(32) WHERE user_id = ?";
        let Viewer { user, server, .. } = &self.viewers[viewer];
        let keep = sqlx::query(keep).bind(&user.id).execute(&self.pool);
        keep.await.unwrap();
        Viewer::sign_in(&self.state, user.clone(), server, token).await;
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

    fn request(&self, viewer: &str, path: &str) -> ClientRequest {
        let Viewer {
            user,
            session,
            server,
        } = &self.viewers[viewer];
        let url = format!("http://localhost/{path}").parse().unwrap();
        let request = reqwest::Request::new(reqwest::Method::GET, url);
        let mut sessions = vec![(session.clone(), server.clone())];
        sessions.extend(self.also.iter().cloned());
        let servers: Vec<_> = sessions.iter().map(|(_, server)| server.id).collect();
        let context = RequestContext::new(
            &request,
            Some(JellyfinAuthorization::XEmbyToken(
                user.fixture_token.clone(),
            )),
            Some(user.clone()),
            Some(sessions),
            Some(VirtualLibraryAccessScope::new(&user.id, servers).limited_to(self.limits.clone())),
        );
        ClientRequest::new(request, context)
    }

    async fn get(&self, viewer: &str, path: &str) -> Value {
        get_catalog(&self.state, self.request(viewer, path))
            .await
            .unwrap()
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

/// Whether a listing of `viewer` includes the libraries of their server.
async fn serves(indexer: &crate::indexer::Indexer, viewer: &Viewer) -> bool {
    let session = (viewer.session.clone(), viewer.server.clone());
    indexer.admit(vec![session], true).await.is_some()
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
async fn a_limited_viewer_gets_the_other_libraries_nowhere() {
    let mut world = world(&[("ann", everything())]).await;
    world.indexed().await;
    let limit = |world: &mut World, libraries: &[(u128, &str)]| {
        let libraries = libraries.iter().map(|(n, kind)| (id(*n), kind.to_string()));
        let server = world.viewers["ann"].server.id;
        world.limits = Arc::new([(server, libraries.collect())].into());
    };
    let paths = [
        "Items?Recursive=true&SortBy=SortName",
        "Items?Recursive=true&SearchTerm=show",
        "Items?Recursive=true&IncludeItemTypes=Movie,Series,Episode&SortBy=SortName&Limit=9",
    ];
    // Everything is known, which must not answer for somebody who may see less.
    for path in paths {
        assert!(
            names(&world.get("ann", path).await).contains(&"Show".into()),
            "{path}"
        );
    }

    limit(&mut world, &[(MOVIES, "movies")]);
    world.take_requests();
    assert_eq!(
        names(&world.get("ann", paths[0]).await),
        ["Film", "Hidden film"]
    );
    assert!(names(&world.get("ann", paths[1]).await).is_empty());
    assert_eq!(
        names(&world.get("ann", paths[2]).await),
        ["Film", "Hidden film"]
    );
    let views = world.get("ann", "UserViews").await;
    assert_eq!(names(&views), ["Movies"]);
    let requests = item_requests(&world.take_requests()).len();
    assert_eq!(requests, 0, "the index answers limited viewers as well");

    // Without the index, only the libraries that may be seen are asked.
    let detailed = "Items?Recursive=true&Fields=MediaSources";
    world.get("ann", detailed).await;
    let requests = world.take_requests();
    let asked = item_requests(&requests);
    assert!(!asked.is_empty());
    let movies = format!("ParentId={}", id(MOVIES));
    assert!(asked.iter().all(|url| url.contains(&movies)), "{asked:?}");

    // People and suggestions cannot be limited, so there are none.
    for path in ["Persons", "Items/Suggestions?Limit=5"] {
        world.get("ann", path).await;
    }
    assert!(world.take_requests().is_empty());
    // The server is asked for them, but its shows stay hidden.
    let similar = |world: &World| {
        let film = world.request("ann", &format!("Items/{}/Similar", id(10)));
        let state = world.state.services.clone();
        async move { crate::details::get_item_list(&state, film).await.unwrap() }
    };
    let list = similar(&world).await;
    assert_eq!(list["Items"], json!([]));
    assert_eq!(list["TotalRecordCount"], 0);

    // Jellyfin has collections in a library of their own, whatever library is named.
    let collections = format!("Items?ParentId={}&IncludeItemTypes=BoxSet", id(MOVIES));
    world.take_requests();
    assert!(names(&world.get("ann", &collections).await).is_empty());
    assert!(world.take_requests().is_empty());

    limit(&mut world, &[]);
    assert!(names(&world.get("ann", paths[0]).await).is_empty());
    assert!(world
        .get("ann", "Items/Latest")
        .await
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn an_item_in_two_allowed_libraries_is_listed_once() {
    let settings = CatalogCacheSettings::default();
    let mut world = world_with(&[("ann", everything())], settings, |jellyfin| {
        let json = jellyfin.items[0].json.clone();
        let saved = chrono::Utc::now();
        jellyfin.items.push(Item {
            json,
            library: SHOWS,
            saved,
        });
    })
    .await;
    world.indexed().await;
    let libraries = [(MOVIES, "movies"), (SHOWS, "tvshows")];
    let libraries = libraries.map(|(n, kind)| (id(n), kind.to_owned()));
    let server = world.viewers["ann"].server.id;
    world.limits = Arc::new([(server, libraries.into())].into());
    // From the index, and from the server.
    for more in ["", "&Fields=MediaSources"] {
        let path = format!("Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName{more}");
        for merge in [true, false] {
            world.state.config.write().await.merge_libraries = merge;
            let films = world.get("ann", &path).await;
            assert_eq!(names(&films), ["Film", "Hidden film"], "{path} {merge}");
            assert_eq!(films["TotalRecordCount"], 2);
        }
    }
}

/// They are worked out from the index, like what Jellyfin Web asks for.
#[tokio::test]
async fn recommendations_follow_what_was_watched_and_liked() {
    let movie = |genres: &[&str], director: &str, actor: &str| {
        let person = |name: &str, kind: &str| {
            let id = format!("{name} ID");
            json!({"Name": name, "Id": id, "Type": kind, "Role": "Role"})
        };
        json!({"Genres": genres,
            "People": [person(actor, "Actor"), person(director, "Director")]})
    };
    let settings = CatalogCacheSettings::default();
    let mut world = world_with(&[("ann", everything())], settings, |jellyfin| {
        jellyfin.items.clear();
        for (n, library, name, more) in [
            (
                40,
                MOVIES,
                "Seen",
                movie(&["Crime", "Drama"], "Dora", "Abe"),
            ),
            (41, MOVIES, "Liked", movie(&["Comedy"], "Mia", "Max")),
            (42, MOVIES, "Drama", movie(&["Drama"], "Kim", "Lou")),
            (
                43,
                MOVIES,
                "Crime drama",
                movie(&["Drama", "Crime"], "Kim", "Lou"),
            ),
            (44, MOVIES, "Comedy", movie(&["Comedy"], "Kim", "Lou")),
            (45, MOVIES, "Western", movie(&["Western"], "Kim", "Lou")),
            (47, MOVIES, "By Dora", movie(&["Family"], "Dora", "Eve")),
            (48, MOVIES, "With Abe", movie(&["Family"], "Eve", "Abe")),
            (
                46,
                SHOWS,
                "Hidden crime",
                json!({"Genres": ["Crime", "Drama"]}),
            ),
        ] {
            jellyfin.save(library, n, "Movie", name, more);
        }
        for (n, key) in [(40, "Played"), (41, "IsFavorite")] {
            let mut state = jellyfin.state("ann", &id(n));
            state[key] = true.into();
            jellyfin.watched.insert(("ann".into(), id(n)), state);
        }
    })
    .await;
    world.indexed().await;
    // Shows have too many episodes to ask for everybody in them.
    let requests = world.take_requests();
    let mut asked = requests.iter().filter(|url| url.contains("People"));
    assert!(asked.clone().next().is_some());
    assert!(asked.all(|url| url.contains(&id(MOVIES))), "{requests:#?}");

    let get = async |world: &World, query: &str| {
        let path = format!("Movies/Recommendations?CategoryLimit=6&{query}");
        let request = world.request("ann", &path);
        let read = index::try_index(&world.state, &request, &IndexRead::Recommendations);
        let found = read.await.unwrap().expect("the index answers");
        assert!(!found.to_string().contains("Credits"));
        let found = found.as_array().unwrap().iter().map(|found| {
            let of = |key: &str| found[key].as_str().unwrap().to_owned();
            assert_eq!(of("CategoryId").len(), 32);
            let kind = of("RecommendationType");
            (kind, of("BaselineItemName"), names(found))
        });
        found.collect::<Vec<_>>()
    };
    let category = |kind: &str, name: &str, movies: &[&str]| {
        let movies = movies.iter().map(|name| name.to_string());
        (kind.to_owned(), name.to_owned(), movies.collect::<Vec<_>>())
    };
    let seen = |movies: &[&str]| category("SimilarToRecentlyPlayed", "Seen", movies);
    let others = [
        category("SimilarToLikedItem", "Liked", &["Comedy"]),
        category("HasDirectorFromRecentlyPlayed", "Dora", &["By Dora"]),
        category("HasActorFromRecentlyPlayed", "Abe", &["With Abe"]),
    ];
    let fields = "ItemLimit=8&Fields=PrimaryImageAspectRatio,MediaSourceCount";
    let all = get(&world, fields).await;
    // Who made it counts more than its genres.
    let like_seen = [
        "By Dora",
        "Crime drama",
        "Hidden crime",
        "With Abe",
        "Drama",
    ];
    assert_eq!(all[0], seen(&like_seen));
    assert_eq!(all[1..], others);

    let server = world.viewers["ann"].server.id;
    world.limits = Arc::new([(server, [(id(MOVIES), "movies".into())].into())].into());
    let limited = get(&world, fields).await;
    let like_seen = ["By Dora", "Crime drama", "With Abe", "Drama"];
    assert_eq!(limited[0], seen(&like_seen));
    assert_eq!(limited[1..], others);
    assert_eq!(get(&world, "ItemLimit=1").await[0], seen(&["By Dora"]));
    // Nobody gets the names that are only kept for this.
    for fields in ["", "&Fields=Path,Overview", "&Fields=Genres"] {
        let path = format!("Items?Recursive=true&IncludeItemTypes=Movie{fields}");
        let movies = world.get("ann", &path).await.to_string();
        assert!(movies.contains("With Abe") && !movies.contains("Credits"));
    }
    let requests = world.take_requests();
    assert!(item_requests(&requests).is_empty(), "{requests:?}");
}

/// What a limited server cannot answer is empty, also while another is offline.
#[tokio::test]
async fn a_limited_server_has_no_people_while_another_is_offline() {
    let mut world = show_on_two_servers().await;
    both_indexed(&world).await;
    let server = world.viewers["alice"].server.id;
    world.limits = Arc::new([(server, [(id(MOVIES), "movies".into())].into())].into());
    let ClientRequest { http, context, .. } = world.request("alice", "Persons");
    let viewer = &world.viewers["alice"];
    let context = RequestContext::new(
        &http,
        context
            .token()
            .map(|token| JellyfinAuthorization::XEmbyToken(token.to_owned())),
        Some(viewer.user.clone()),
        Some(vec![(viewer.session.clone(), viewer.server.clone())]),
        context.access_scope().cloned(),
    );
    let people = get_catalog(&world.state, ClientRequest::new(http, context)).await;
    let people = serde_json::to_value(people.unwrap()).unwrap();
    assert!(names(&people).is_empty());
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

    {
        let mut jellyfin = world.jellyfin();
        // Nobody knows the folder, but Jellyfin names the library.
        jellyfin.save(MOVIES, 13, "Movie", "New film", json!({}));
        let added = json!({"ItemsAdded": [id(13)], "FoldersAddedTo": [id(99)],
            "CollectionFolders": [id(MOVIES)]});
        jellyfin.announce_library(&added);
    }
    world
        .sees("alice", &["Film", "Hidden film", "New film", "Show"])
        .await;
    world.settled().await;
    let requests = world.take_requests();
    changes(&requests);
    let asks_for_libraries = |request: &String| request.contains("/UserViews");
    assert!(!requests.iter().any(asks_for_libraries), "{requests:#?}");

    {
        let mut jellyfin = world.jellyfin();
        // The copies already lack what a client removed through the proxy.
        let removed = json!({"ItemsRemoved": [id(12)], "CollectionFolders": [id(MOVIES)]});
        jellyfin.announce_library(&removed);
        jellyfin.save(SHOWS, 20, "Series", "New show", json!({}));
        jellyfin.announce_library(&json!({"ItemsUpdated": [id(20)]}));
    }
    world
        .sees("alice", &["Film", "Hidden film", "New film", "New show"])
        .await;
    world.settled().await;
    let requests = world.take_requests();
    let asks_for_films = |request: &&String| request.contains(&id(MOVIES));
    assert!(
        !item_requests(&requests).iter().any(asks_for_films),
        "{requests:#?}"
    );
}

#[tokio::test]
async fn a_deleted_library_leaves_no_items_behind() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    {
        // The library that stays is the last one that changed.
        let mut jellyfin = world.jellyfin();
        jellyfin.save(SHOWS, 20, "Series", "New show", json!({}));
        jellyfin.announce_library(&json!({"ItemsUpdated": [id(20)]}));
    }
    // Bob keeps the old listing around.
    for viewer in ["alice", "bob"] {
        let before = ["Film", "Hidden film", "New show"];
        world.sees(viewer, &before).await;
    }
    for (library, left) in [(MOVIES, &["New show"][..]), (SHOWS, &[])] {
        {
            let mut jellyfin = world.jellyfin();
            jellyfin.deleted.push(library);
            // Jellyfin names what was in it and the folder it was in.
            let items = jellyfin.items.iter().filter(|item| item.library == library);
            let items: Vec<_> = items.map(|item| item.json["Id"].clone()).collect();
            let root = [id(ROOT)];
            jellyfin.announce_library(&json!({"ItemsRemoved": items, "ItemsUpdated": root,
                "FoldersRemovedFrom": root}));
        }
        world.sees("alice", left).await;
    }
}

/// Alice has an account on two servers. Both have the season of a show, but only
/// one episode of it is on both.
async fn show_on_two_servers() -> World {
    let show = |jellyfin: &mut Jellyfin, episodes: std::ops::Range<u128>| {
        jellyfin.items.clear();
        let count = json!(episodes.end - episodes.start);
        let ids = json!({"Tvdb": "1"});
        let held = json!({"ProviderIds": ids, "ChildCount": 1, "RecursiveItemCount": count});
        jellyfin.save(SHOWS, 20, "Series", "Show", held);
        let held = json!({"SeriesId": id(20), "SeriesName": "Show", "IndexNumber": 1,
            "ChildCount": count, "RecursiveItemCount": count,
            "UserData": {"Key": "season", "UnplayedItemCount": count, "PlayCount": 0,
                "PlaybackPositionTicks": 0, "IsFavorite": false, "Played": false}});
        jellyfin.save(SHOWS, 19, "Season", "Season 1", held);
        for n in episodes {
            let episode = json!({"SeriesId": id(20), "SeasonId": id(19), "SeriesName": "Show",
                "IndexNumber": n, "ParentIndexNumber": 1});
            jellyfin.save(SHOWS, 20 + n, "Episode", &format!("Show {n}"), episode);
        }
    };
    let accounts = [("alice", everything())];
    let first = |jellyfin: &mut Jellyfin| show(jellyfin, 1..4);
    let mut world = world_with(&accounts, CatalogCacheSettings::default(), first).await;
    let mut other = Jellyfin {
        lists_accounts: true,
        version: "12.4.0",
        accounts: HashMap::from([("alice".to_owned(), everything())]),
        ..Jellyfin::default()
    };
    show(&mut other, 3..5);
    let other = Arc::new(Mutex::new(other));
    let url = serve(&other, &mut world._backend).await;
    let server = world.state.add_server("Other", &url, 50).await;
    world.state.server_storage.check_servers_health().await;
    let user = world.viewers["alice"].user.clone();
    let auth = &world.state.user_authorization;
    auth.add_server_mapping(&user.id, &server, "alice", &"pw".into())
        .await
        .unwrap();
    let viewer = Viewer::sign_in(&world.state, user, &server, "alice").await;
    world.also.push((viewer.session, server));
    world
}

/// Wait until the index knows both servers of [`show_on_two_servers`].
async fn both_indexed(world: &World) {
    world.indexed().await;
    let (session, server) = &world.also[0];
    eventually("the other index", || {
        let account = world.state.indexer.account(session, server, true);
        account.is_some_and(|account| account.has_items() && account.hears_changes())
    })
    .await;
}

#[tokio::test]
async fn seasons_are_merged_even_if_nobody_listed_their_shows() {
    let world = show_on_two_servers().await;
    both_indexed(&world).await;
    // Nothing that is known of the seasons themselves says that they are the same.
    let seasons = "Items?Recursive=true&IncludeItemTypes=Season";
    assert_eq!(names(&world.get("alice", seasons).await).len(), 1);
}

#[tokio::test]
async fn next_up_of_several_servers_is_the_first_episode_after_the_last_played() {
    // The first server has episodes 1 to 3, the other one 3 and 4.
    let world = show_on_two_servers().await;
    let played = json!({"Key": "22", "ItemId": id(22), "PlaybackPositionTicks": 0, "PlayCount": 1,
        "IsFavorite": false, "Played": true, "LastPlayedDate": "2026-01-01T00:00:00Z"});
    world
        .jellyfin()
        .watched
        .insert(("alice".into(), id(22)), played);
    both_indexed(&world).await;
    world
        .get("alice", "Items?Recursive=true&IncludeItemTypes=Episode")
        .await;
    world.settled().await;
    for options in [
        "",
        "&DisableFirstEpisode=false",
        "&Fields=MediaSources,Path",
    ] {
        world.take_requests();
        let next = world
            .get("alice", &format!("Shows/NextUp?Limit=5{options}"))
            .await;
        assert_eq!(names(&next), ["Show 3"], "{options}");
        assert_eq!(next["TotalRecordCount"], 1);
        let requests = world.take_requests();
        assert!(
            !requests.iter().any(|r| r.contains("NextUp")),
            "{requests:#?}"
        );
    }
}

#[tokio::test]
async fn a_merged_show_and_its_seasons_count_the_episodes_of_all_servers() {
    let world = show_on_two_servers().await;
    // Only the copy of the first server.
    let mut favorite = world.jellyfin().state("alice", &id(20));
    favorite["IsFavorite"] = true.into();
    let favorite = (("alice".into(), id(20)), favorite);
    world.jellyfin().watched.extend([favorite]);
    both_indexed(&world).await;

    let library = world.request("alice", "Items/Counts");
    let library = index::get_item_counts(&world.state, library).await.unwrap();
    let kinds = ["SeriesCount", "EpisodeCount", "ItemCount"];
    assert_eq!(
        kinds.map(|kind| library[kind].as_i64()),
        [1, 4, 6].map(Some)
    );

    let counts = |page: &Value| {
        let items = page["Items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{page:#}");
        let count = |value: &Value| value.as_i64().unwrap();
        let item = &items[0];
        (
            item["Id"].as_str().unwrap().to_owned(),
            count(&item["ChildCount"]),
            count(&item["RecursiveItemCount"]),
            count(&item["UserData"]["UnplayedItemCount"]),
        )
    };
    let fields = "Fields=ChildCount,RecursiveItemCount";
    let shows = format!("Items?Recursive=true&IncludeItemTypes=Series&{fields}");
    let (show, seasons, episodes, unplayed) = counts(&world.get("alice", &shows).await);
    assert_eq!((seasons, episodes, unplayed), (1, 4, 4));
    let path = format!("Shows/{show}/Seasons?{fields}");
    let (season, children, episodes, unplayed) = counts(
        &get_show_children(&world.state, world.request("alice", &path))
            .await
            .unwrap(),
    );
    assert_eq!((children, episodes, unplayed), (4, 4, 4));
    let listed = [
        // The index has no people, so the servers are asked.
        (
            "Recursive=true&IncludeItemTypes=Series&Fields=People".into(),
            1,
        ),
        (
            "Recursive=true&IncludeItemTypes=Season&Fields=People".into(),
            4,
        ),
        (format!("Ids={show}"), 1),
        (format!("Ids={season}"), 4),
        (format!("ParentId={show}&IncludeItemTypes=Season"), 4),
    ];
    for (filter, children) in listed {
        let path = format!("Items?{filter}&{fields}");
        let (_, found, episodes, unplayed) = counts(&world.get("alice", &path).await);
        assert_eq!((found, episodes, unplayed), (children, 4, 4));
    }
    // Lists that one server fills lead to the merged show, too.
    let row = "Filters=IsFavorite&Limit=9&EnableTotalRecordCount=false&Fields=People";
    let favorites = format!("Items?Recursive=true&IncludeItemTypes=Series&{row}&{fields}");
    let favorites = world.get("alice", &favorites).await;
    let similar = world.request("alice", &format!("Items/{show}/Similar?{fields}"));
    let similar = crate::details::get_item_list(&world.state, similar).await;
    for list in [favorites, similar.unwrap()] {
        let (id, seasons, episodes, unplayed) = counts(&list);
        assert_eq!((seasons, episodes, unplayed), (1, 4, 4));
        // It has another ID in its library, which may not be listed yet.
        let id = id.into();
        let copies = world.state.media_storage.copies(&id, None).await;
        assert_eq!(copies.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn latest_leaves_out_what_was_played_if_the_account_wants_that() {
    for hides_played in [true, false] {
        let settings = CatalogCacheSettings::default();
        let world = world_with(&[("alice", everything())], settings, |jellyfin| {
            jellyfin.hides_played = hides_played;
            for (n, item) in jellyfin.items.iter_mut().enumerate() {
                item.json["DateCreated"] = json!(format!("2026-01-0{}T00:00:00Z", n + 1));
            }
            for n in [10, 22] {
                let mut state = jellyfin.state("alice", &id(n));
                state["Played"] = true.into();
                jellyfin.watched.insert(("alice".into(), id(n)), state);
            }
        })
        .await;
        world.indexed().await;
        let views = world.get("alice", "UserViews").await;
        let (mut latest, mut series) = (Vec::new(), Vec::new());
        for library in views["Items"].as_array().unwrap() {
            let id = library["Id"].as_str().unwrap();
            let all = format!("Items?ParentId={id}&Recursive=true&Fields=DateCreated");
            world.get("alice", &all).await;
            let path = format!("Items/Latest?ParentId={id}&Limit=5");
            latest.push(names(&json!({"Items": world.get("alice", &path).await})));
            let path = format!("{path}&GroupItems=false");
            latest.push(names(&json!({"Items": world.get("alice", &path).await})));
            let path = format!("{path}&IncludeItemTypes=Series");
            series.push(names(&json!({"Items": world.get("alice", &path).await})));
        }
        // Folders are only listed for who asks for them.
        assert_eq!(series, [&[][..], &["Show"]]);
        let films: &[&str] = match hides_played {
            true => &["Hidden film"],
            false => &["Hidden film", "Film"],
        };
        let (show, episodes): (&[&str], &[&str]) = match hides_played {
            true => (&["Show 1"], &["Show 1"]),
            false => (&["Show"], &["Show 2", "Show 1"]),
        };
        assert_eq!(latest, [films, films, show, episodes]);
    }
}

/// Like `GetLatestItemList` of Jellyfin.
#[tokio::test]
async fn latest_names_what_new_episodes_tracks_and_photos_belong_to() {
    let settings = CatalogCacheSettings::default();
    let world = world_with(&[("alice", everything())], settings, |jellyfin| {
        jellyfin.items.clear();
        // By show, the season and the day of each of its episodes.
        let shows: [&[(u128, u32)]; 4] = [
            &[(1, 1), (2, 9), (2, 9)],
            &[(1, 8), (1, 8)],
            &[(1, 7), (2, 7)],
            &[(1, 1), (1, 6)],
        ];
        for (show, episodes) in (1..).zip(shows) {
            let (series, name) = (show * 1000, format!("Show {show}"));
            jellyfin.save(SHOWS, series, "Series", &name, json!({}));
            for (n, &(season, day)) in (1..).zip(episodes) {
                let link = json!({"SeriesId": id(series), "IndexNumber": season});
                let title = format!("{name}, season {season}");
                jellyfin.save(SHOWS, series + season, "Season", &title, link);
                let episode = json!({"SeriesId": id(series), "SeasonId": id(series + season),
                    "ParentIndexNumber": season, "IndexNumber": n,
                    "DateCreated": format!("2026-01-0{day}T00:00:00Z")});
                let title = format!("{name}, episode {n}");
                jellyfin.save(SHOWS, series + 100 + n, "Episode", &title, episode);
            }
        }
        let day = |day| json!({"DateCreated": format!("2026-01-0{day}T00:00:00Z")});
        jellyfin.save(SHOWS, 901, "MusicAlbum", "Album", day(5));
        let mut track = day(4);
        track["AlbumId"] = id(901).into();
        jellyfin.save(SHOWS, 902, "Audio", "Track", track);
        let mut heard = jellyfin.state("alice", &id(902));
        heard["Played"] = true.into();
        jellyfin.watched.insert(("alice".into(), id(902)), heard);
        for (album, name) in [(910, "Trip"), (920, "Walk")] {
            jellyfin.save(SHOWS, album, "PhotoAlbum", name, json!({}));
        }
        for (photo, album, taken) in [(911, 910, 3), (912, 910, 2), (921, 920, 1)] {
            let mut json = day(taken);
            json["AlbumId"] = id(album).into();
            jellyfin.save(SHOWS, photo, "Photo", &format!("Photo {photo}"), json);
        }
    })
    .await;
    world.indexed().await;
    let views = world.get("alice", "UserViews").await;
    let library = views["Items"][1]["Id"].as_str().unwrap();
    let all = format!("Items?ParentId={library}&Recursive=true&Fields=DateCreated");
    world.get("alice", &all).await;
    let latest = format!("Items/Latest?ParentId={library}&Limit=9");
    let latest = names(&json!({"Items": world.get("alice", &latest).await}));
    let expected = [
        "Show 1, season 2",
        "Show 2",
        "Show 3",
        "Show 4, episode 2",
        "Album",
        "Trip",
        "Photo 921",
    ];
    assert_eq!(latest, expected);
}

#[tokio::test]
async fn next_up_offers_a_show_that_was_only_looked_into() {
    let settings = CatalogCacheSettings::default();
    let world = world_with(&[("alice", everything())], settings, |jellyfin| {
        let mut state = jellyfin.state("alice", &id(22));
        state["PlayCount"] = 1.into();
        state["LastPlayedDate"] = "2026-01-05T00:00:00Z".into();
        jellyfin.watched.insert(("alice".into(), id(22)), state);
    })
    .await;
    world.indexed().await;
    let all = "Items?Recursive=true&SortBy=SortName&IncludeItemTypes=Episode";
    world.get("alice", all).await;
    world.take_requests();
    let next_up = async |since: &str| {
        let query = format!("Shows/NextUp?Limit=5&EnableResumable=false&NextUpDateCutoff={since}");
        names(&world.get("alice", &query).await)
    };
    assert_eq!(next_up("2026-01-05").await, ["Show 1"]);
    assert_eq!(next_up("2026-01-06").await, Vec::<String>::new());
    // Now once more, too briefly to count.
    let state = json!({"ItemId": id(22), "Key": "22", "PlaybackPositionTicks": 0, "PlayCount": 0,
        "IsFavorite": false, "Played": false, "LastPlayedDate": "2026-01-07T00:00:00Z"});
    let change = json!({"UserId": "alice", "UserDataList": [state]});
    world
        .jellyfin()
        .announce("alice", "UserDataChanged", change);
    world.settled().await;
    assert_eq!(next_up("2026-01-06").await, ["Show 1"]);
    let requests = world.take_requests();
    assert!(!requests.iter().any(|request| request.contains("NextUp")));
}

#[tokio::test]
async fn a_position_moves_along_with_the_reports_of_a_client() {
    let settings = CatalogCacheSettings::default();
    let world = world_with(&[("alice", everything())], settings, |jellyfin| {
        let mut state = jellyfin.state("alice", &id(10));
        state["PlaybackPositionTicks"] = 200.into();
        state["PlayedPercentage"] = 20.0.into();
        state["IsFavorite"] = true.into();
        jellyfin.watched.insert(("alice".into(), id(10)), state);
    })
    .await;
    world.indexed().await;
    let film = "Items?Recursive=true&SearchTerm=Film&SortBy=SortName";
    let position = async || {
        let film = &world.get("alice", film).await["Items"][0]["UserData"];
        let ticks = film["PlaybackPositionTicks"].as_i64().unwrap();
        (ticks, film["PlayedPercentage"].as_f64())
    };
    assert_eq!(position().await, (200, Some(20.0)));
    world.take_requests();
    let Viewer {
        session, server, ..
    } = &world.viewers["alice"];
    let indexer = &world.state.indexer;
    for (item, ticks) in [(id(10), 500), (id(11), 300)] {
        indexer.progress_reported(session, server, &item, ticks);
    }
    assert_eq!(position().await, (500, Some(50.0)));
    // Whether a new position is kept is up to Jellyfin.
    let account = world.account("alice").unwrap();
    assert_eq!(
        account.watched(&world.state).await.unwrap().iter().count(),
        1
    );
    assert_eq!(world.take_requests(), Vec::<String>::new());
}

#[tokio::test]
async fn what_the_libraries_do_not_hold_is_left_to_the_backend() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    let views = world.get("alice", "UserViews").await;
    let library = views["Items"][0]["Id"].as_str().unwrap();
    let films = format!("Items?ParentId={library}&Recursive=true&SortBy=SortName");
    assert_eq!(names(&world.get("alice", &films).await).len(), 2);
    world.settled().await;
    for path in [
        // Without collections in the library, Jellyfin lists those of all.
        format!("{films}&IncludeItemTypes=BoxSet"),
        // It decides whose library an account may read.
        "Items?UserId=bob&Recursive=true&IncludeItemTypes=Movie".into(),
    ] {
        world.take_requests();
        world.get("alice", &path).await;
        assert_eq!(item_requests(&world.take_requests()).len(), 1, "{path}");
    }
}

#[tokio::test]
async fn an_account_without_libraries_is_known_to_have_nothing() {
    let nothing = json!({"EnableAllFolders": false, "EnabledFolders": []});
    let world = world(&[("alice", everything()), ("bob", nothing)]).await;
    world.indexed().await;
    world.take_requests();
    let all = world.get("bob", "Items?Recursive=true").await;
    assert_eq!(all["TotalRecordCount"], 0);
    let requests = world.take_requests();
    assert!(
        !requests.iter().any(|request| request.contains("Items")),
        "{requests:#?}"
    );
}

#[tokio::test]
async fn an_account_that_can_be_locked_out_gets_nothing_from_the_index() {
    let evenings = json!([{"DayOfWeek": "Everyday", "StartHour": 18, "EndHour": 20}]);
    let disabled = ("IsDisabled", json!(true));
    let scheduled = ("AccessSchedules", evenings);
    let cases = [
        (disabled, true),
        (scheduled.clone(), true),
        (scheduled, false),
    ];
    for ((setting, value), lists_accounts) in cases {
        let accounts = [("alice", everything()), ("bob", everything())];
        let arrange = |jellyfin: &mut Jellyfin| jellyfin.lists_accounts = lists_accounts;
        let world = world_with(&accounts, CatalogCacheSettings::default(), arrange).await;
        world.indexed().await;
        assert_eq!(world.films_and_shows("bob").await, ALL);
        {
            let mut jellyfin = world.jellyfin();
            jellyfin.accounts.get_mut("bob").unwrap()[setting] = value;
            jellyfin.announce("bob", "UserUpdated", json!({}));
        }
        eventually("the end of access", || {
            !world
                .account("bob")
                .is_some_and(|account| account.has_items())
        })
        .await;
        assert!(world.account("alice").unwrap().has_items());
    }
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
        // Whichever account scans the library has a private playlist in it.
        jellyfin.save(
            MOVIES,
            31,
            "Playlist",
            "Alice's favorites",
            json!({"Owner": "alice"}),
        );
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
    for viewer in ["alice", "bob", "kid"] {
        for library in world.get(viewer, "UserViews").await["Items"]
            .as_array()
            .unwrap()
        {
            let library = library["Id"].as_str().unwrap();
            let listing = format!("Items?ParentId={library}&Recursive=true&Limit=1");
            world.get(viewer, &listing).await;
        }
    }
    // Alice and Bob share both libraries. The kid sees less of them.
    assert_eq!((count(2), count(1)), (2, 2));

    let films = "Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&Limit=20";
    let playlists = "Items?Recursive=true&IncludeItemTypes=Playlist&SortBy=SortName";
    for (viewer, played, own) in [
        ("alice", false, Some("Alice's favorites")),
        ("bob", true, Some("Bob's favorites")),
        ("kid", false, None),
    ] {
        let film = &world.get(viewer, films).await["Items"][0];
        assert_eq!(film["Name"], "Film");
        assert_eq!(film["UserData"]["ItemId"], id(10));
        assert_eq!(film["UserData"]["Played"], played, "{viewer}");
        assert_eq!(film["UserData"]["IsFavorite"], played, "{viewer}");
        assert_eq!(names(&world.get(viewer, playlists).await), own.as_slice());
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
    world
        .sees("alice", &["Film", "Hidden film", "Show", "Zoo"])
        .await;
    // What they did did not have to be loaded again.
    let requests = world.take_requests();
    assert!(!requests.iter().any(|request| request.contains("Filters=")));
}

#[tokio::test]
async fn page_reads_share_blanks_and_history_filters_require_complete_coverage() {
    let world = world_with(
        &[("alice", everything())],
        CatalogCacheSettings::default(),
        |server| {
            let mut data = server.state("alice", &id(11));
            data["IsFavorite"] = true.into();
            server.watched.insert(("alice".into(), id(11)), data);
        },
    )
    .await;
    world.indexed().await;
    world.settled().await;
    world.take_requests();
    let movies = "Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName";
    let browse = async |query: &str| world.get("alice", &format!("{movies}&{query}")).await;
    assert_eq!(names(&browse("Limit=1").await), ["Film"]);
    let calls = world.take_requests();
    assert_eq!(calls.len(), 1, "{calls:#?}");
    assert!(
        calls[0].contains(&id(10)) && !calls[0].contains(&id(11)),
        "{calls:#?}"
    );
    let more = browse("Limit=2").await;
    assert_eq!(more["Items"][1]["UserData"]["IsFavorite"], true);
    let calls = world.take_requests();
    assert_eq!(calls.len(), 1, "{calls:#?}");
    assert!(
        calls[0].contains(&id(11)) && !calls[0].contains(&id(10)),
        "{calls:#?}"
    );
    assert_eq!(
        names(&browse("Limit=1&StartIndex=1").await),
        ["Hidden film"]
    );
    assert!(world.take_requests().is_empty());
    assert_eq!(
        names(&browse("Limit=1&IsFavorite=true").await),
        ["Hidden film"]
    );
    let calls = world.take_requests();
    assert_eq!(
        calls.iter().filter(|r| r.contains("Filters=")).count(),
        6,
        "{calls:#?}"
    );
    assert_eq!(names(&browse("Limit=1").await), ["Film"]);
    assert!(world.take_requests().is_empty());
}

#[tokio::test]
async fn a_page_uses_backend_counts_until_the_viewers_history_is_complete() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.settled().await;
    world.take_requests();
    let series = "Items?Recursive=true&IncludeItemTypes=Series&SortBy=SortName&Limit=1";
    let count = async || {
        world.get("alice", series).await["Items"][0]["UserData"]["UnplayedItemCount"].clone()
    };
    assert_eq!(count().await, 2);
    let account = world.account("alice").unwrap().account;
    let change = {
        let mut jellyfin = world.jellyfin();
        let mut data = jellyfin.state("alice", &id(21));
        data["Played"] = true.into();
        jellyfin
            .watched
            .insert(("alice".into(), id(21)), data.clone());
        serde_json::from_value(data).unwrap()
    };
    account.hear(&Event::UserData(vec![change]));
    assert_eq!(count().await, 1);
    let calls = world.take_requests();
    assert_eq!(calls.len(), 2, "{calls:#?}");
    assert!(calls
        .iter()
        .all(|r| r.contains("Ids=") && r.contains(&id(20)) && !r.contains(&id(21))));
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
    assert_eq!(requests.len(), 1, "{requests:#?}");
    assert!(requests[0].contains("Ids="), "{requests:#?}");
    assert_eq!(snapshots.viewers_by_listing().len(), listings);
}

#[tokio::test]
async fn concurrent_pages_share_one_batch_even_when_history_hangs() {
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
    assert_eq!(loads.count(), 0, "{requests:#?}");
    assert_eq!(
        requests.iter().filter(|r| r.contains("Ids=")).count(),
        1,
        "{requests:#?}"
    );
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
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.sockets.clear();
        jellyfin.deleted.push(MOVIES);
    }
    world.sees("alice", &["Show"]).await;
}

#[tokio::test]
async fn whoever_reads_the_libraries_can_lose_their_session() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    let requests = world.take_requests();
    let reader = scans(&requests, MOVIES)[0];
    let other = if reader == "alice" { "bob" } else { "alice" };
    let save = |jellyfin: &mut Jellyfin, n: u128| {
        jellyfin.save(MOVIES, n, "Movie", &format!("Zoo {n}"), json!({}));
        jellyfin.announce_library(&json!({"ItemsAdded": [id(n)]}));
    };
    {
        // Nothing but the closed connection tells of it.
        let mut jellyfin = world.jellyfin();
        jellyfin.ended.push(reader.into());
        jellyfin.sockets.retain(|(name, _)| name != reader);
        save(&mut jellyfin, 12);
    }
    let mut films = ALL.to_vec();
    films.push("Zoo 12");
    eventually("the end of access", || {
        !world.account(reader).unwrap().has_items()
    })
    .await;
    world.sees(other, &films).await;
    save(&mut world.jellyfin(), 13);
    films.push("Zoo 13");
    world.sees(other, &films).await;
}

#[tokio::test]
async fn another_login_of_an_account_takes_over_from_one_that_ended() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.also_signs_in("alice", "alice#2").await;
    world.settled().await;
    assert_eq!(
        world.account("alice").unwrap().session().jellyfin_token,
        "alice"
    );
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.ended.push("alice".into());
        jellyfin.sockets.clear();
        jellyfin.save(MOVIES, 12, "Movie", "Zoo", json!({}));
    }
    eventually("the other login", || {
        let account = world.account("alice").unwrap();
        account.session().jellyfin_token == "alice#2" && account.has_items()
    })
    .await;
    let films = ["Film", "Hidden film", "Show", "Zoo"];
    world.sees("alice", &films).await;
    assert_eq!(world.jellyfin().sockets.len(), 1);
}

#[tokio::test]
async fn logins_that_ended_are_each_tried_once() {
    let world = world(&[("alice", everything()), ("bob", everything())]).await;
    world.indexed().await;
    for login in ["alice#2", "alice#3"] {
        world.also_signs_in("alice", login).await;
    }
    world.settled().await;
    let end = |logins: &[&str]| {
        let mut jellyfin = world.jellyfin();
        jellyfin
            .ended
            .extend(logins.iter().map(|&login| login.into()));
        let ended = |name: &String| name == "alice";
        jellyfin.sockets.retain(|(name, _)| !ended(name));
    };
    // The one in use and the latest, which is tried first.
    end(&["alice", "alice#3"]);
    eventually("the login in between", || {
        let account = world.account("alice").unwrap();
        account.session().jellyfin_token == "alice#2"
            && account.has_items()
            && account.hears_changes()
    })
    .await;
    end(&["alice#2"]);
    eventually("the end of access", || {
        !world.account("alice").unwrap().has_items()
    })
    .await;
    // Another account still shows the index. Nobody asks as alice any more.
    world.settled().await;
    world.take_requests();
    tokio::time::sleep(TICK * 5).await;
    assert_eq!(world.take_requests(), Vec::<String>::new());
    assert!(world.account("bob").unwrap().has_items());
    // Nor is there anybody left to connect.
    let announcements = world
        .state
        .indexer
        .announcements(world.viewers["bob"].server.id);
    assert_eq!(announcements, Some(Announcements::Heard));
}

#[tokio::test]
async fn the_start_waits_for_another_login_if_the_one_that_reads_ends() {
    let accounts = [("alice", everything()), ("bob", everything())];
    let hold = |jellyfin: &mut Jellyfin| jellyfin.held = Some(SHOWS);
    let world = world_with(&accounts, CatalogCacheSettings::default(), hold).await;
    let indexer = &world.state.indexer;
    eventually("the films", || !indexer.copies().is_empty()).await;
    let requests = world.take_requests();
    let reader = scans(&requests, MOVIES)[0].to_owned();
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.ended.push(reader.clone());
        jellyfin.held = None;
    }
    let end = Instant::now() + Duration::from_secs(10);
    while !indexer.is_ready() {
        assert!(Instant::now() < end, "still waiting for the index");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(indexer.copies().len(), COPIES);
    let requests = world.take_requests();
    assert!(scans(&requests, SHOWS).iter().any(|by| *by != reader));
}

#[tokio::test]
async fn another_login_takes_over_from_one_that_ends_between_two_pages() {
    let accounts = [("alice", everything()), ("bob", everything())];
    let arrange = |jellyfin: &mut Jellyfin| {
        for n in 3000..3600 {
            jellyfin.save(MOVIES, n, "Movie", &format!("Film {n}"), json!({}));
        }
        jellyfin.ends_on_second_page = true;
    };
    let world = world_with(&accounts, CatalogCacheSettings::default(), arrange).await;
    let indexer = &world.state.indexer;
    eventually("the server", || world.account("alice").is_some()).await;
    let backend = world.account("alice").unwrap().backend;
    let end = Instant::now() + Duration::from_secs(10);
    while !indexer.is_ready() {
        assert!(Instant::now() < end, "still waiting for the index");
        let gave_up = |copy: &CopyState| matches!(copy, CopyState::Failed);
        assert!(!backend.copies().values().any(gave_up));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let copies = indexer.copies();
    assert_eq!(copies.len(), COPIES);
    assert!(copies.iter().any(|copy| copy.data.len() == 602));
}

#[tokio::test]
async fn a_server_that_hangs_does_not_hold_up_the_start_for_each_list() {
    let accounts = [("alice", everything())];
    let mut world = world(&accounts).await;
    world.indexed().await;
    world.state.config.write().await.timeout = 1;
    world.dir = tempfile::tempdir().unwrap();
    let restart = world.restart(async |world| world.jellyfin().hang_listings = true);
    restart.await;
    let lists = || {
        let jellyfin = world.jellyfin();
        let requests = jellyfin.requests.iter();
        requests.filter(|r| r.contains("Fields=")).count()
    };
    eventually("the first library", || lists() > 0).await;
    let first = Instant::now();
    eventually("the second library", || lists() > 1).await;
    // It gives up after three seconds, and lets the server rest for more than one.
    assert!(first.elapsed() > Duration::from_secs(4));
    eventually("the end of the start", || world.state.indexer.is_ready()).await;
    let asked = world.take_requests();
    let lists = asked.iter().filter(|r| r.contains("Fields="));
    // The next one may be on its way already.
    assert!(lists.count() <= 3, "{asked:#?}");
}

#[tokio::test]
async fn playlists_that_hang_do_not_make_the_start_give_up_on_the_libraries() {
    let accounts = [("alice", everything()), ("bob", everything())];
    let mut world = world(&accounts).await;
    world.indexed().await;
    world.state.config.write().await.timeout = 1;
    world.dir = tempfile::tempdir().unwrap();
    let restart = world.restart(async |world| {
        let mut jellyfin = world.jellyfin();
        jellyfin.hang_own = true;
        // It is still being read when both accounts' playlists took too long.
        jellyfin.shows_take = Duration::from_millis(1800);
    });
    restart.await;
    let in_use = || {
        accounts
            .iter()
            .all(|(name, _)| world.account(name).is_some())
    };
    eventually("both accounts", in_use).await;
    eventually("the end of the start", || world.state.indexer.is_ready()).await;
    assert_eq!(world.state.indexer.copies().len(), COPIES);
}

#[tokio::test]
async fn a_server_without_a_login_is_left_alone() {
    let world = world(&[]).await;
    eventually("the end of the start", || world.state.indexer.is_ready()).await;
    let servers = world.state.server_storage.list_servers().await.unwrap();
    let backend = world.state.indexer.known(&servers[0]).unwrap();
    let mut progress = backend.progress.subscribe();
    let end = tokio::time::Instant::now() + Duration::from_millis(300);
    let mut changes = 0;
    while let Ok(Ok(())) = tokio::time::timeout_at(end, progress.changed()).await {
        changes += 1;
    }
    assert!(changes < 5, "{changes} changes of nothing");
}

#[tokio::test]
async fn nobody_waits_long_for_a_library_that_is_being_read() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("alice").await, ALL);
    {
        let mut jellyfin = world.jellyfin();
        // Another access has other copies.
        jellyfin.accounts.insert("alice".into(), blocked());
        jellyfin.held = Some(MOVIES);
        jellyfin.announce("alice", "UserUpdated", json!({}));
    }
    let is_reading = || {
        let followed = world.account("alice").unwrap();
        let copies = followed.backend.copies();
        let mut states = copies.values();
        states.any(|state| matches!(state, CopyState::Reading))
    };
    eventually("another plan", is_reading).await;
    let answer = world.films_and_shows("alice");
    let answer = tokio::time::timeout(Duration::from_secs(8), answer).await;
    assert_eq!(answer.expect("an answer of the server"), ["Film", "Show"]);
}

#[tokio::test]
async fn a_server_may_take_long_to_tell_who_sees_what() {
    let mut world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.state.config.write().await.timeout = 1;
    let users_take = Duration::from_millis(1500);
    let restart = world.restart(async |world| world.jellyfin().users_take = users_take);
    restart.await;
    eventually("the end of the start", || world.state.indexer.is_ready()).await;
    assert_eq!(world.state.indexer.copies().len(), COPIES);
}

#[tokio::test]
async fn every_list_gets_its_turn_before_one_that_failed_is_tried_again() {
    let accounts = [("alice", everything())];
    let fail = |jellyfin: &mut Jellyfin| jellyfin.fail_directories = true;
    let world = world_with(&accounts, CatalogCacheSettings::default(), fail).await;
    eventually("the end of the start", || world.state.indexer.is_ready()).await;
    let requests = world.take_requests();
    let mut asked: Vec<_> = requests
        .iter()
        .filter_map(|request| {
            let path = request.split_once(" /")?.1.split('?').next();
            path.filter(|path| DIRECTORIES.iter().any(|(name, _)| name == path))
        })
        .take(DIRECTORIES.len())
        .collect();
    asked.sort_unstable();
    asked.dedup();
    assert_eq!(asked.len(), DIRECTORIES.len(), "{requests:#?}");
}

#[tokio::test]
async fn nobody_asks_with_a_login_that_ended_while_there_is_no_other_plan() {
    let accounts = [("kid", blocked()), ("alice", everything())];
    let hold = |jellyfin: &mut Jellyfin| jellyfin.held = Some(SHOWS);
    let world = world_with(&accounts, CatalogCacheSettings::default(), hold).await;
    eventually("the films", || !world.state.indexer.copies().is_empty()).await;
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.ended.push("kid".into());
        jellyfin.fail_users = true;
        jellyfin.held = None;
    }
    world.take_requests();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let requests = world.take_requests();
    let kid = requests.iter().filter(|r| r.starts_with("kid "));
    assert!(kid.count() <= 4, "{requests:#?}");
}

#[tokio::test]
async fn the_start_does_not_wait_if_no_login_is_left() {
    let hold = |jellyfin: &mut Jellyfin| jellyfin.held = Some(SHOWS);
    let accounts = [("alice", everything())];
    let world = world_with(&accounts, CatalogCacheSettings::default(), hold).await;
    let indexer = &world.state.indexer;
    eventually("the films", || !indexer.copies().is_empty()).await;
    assert!(!indexer.is_ready());
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.ended.push("alice".into());
        jellyfin.held = None;
    }
    eventually("the end of the start", || indexer.is_ready()).await;
    world.settled().await;
    world.take_requests();
    tokio::time::sleep(TICK * 5).await;
    assert_eq!(world.take_requests(), Vec::<String>::new());
}

#[tokio::test]
async fn logins_that_ended_before_the_start_do_not_open_it() {
    // The link signs in anew where the saved login is refused.
    let accounts = [("alice", everything()), ("bob", everything())];
    let mut world = world(&accounts).await;
    world.indexed().await;
    world.proxy.shutdown().await;
    let dir = std::mem::replace(&mut world.dir, tempfile::tempdir().unwrap());
    drop(dir);
    let restart = world.restart(async |world| {
        world.also_signs_in("alice", "alice#2").await;
        world.also_signs_in("bob", "bob#2").await;
        let ended = ["alice#2", "bob#2"].map(String::from);
        world.jellyfin().ended.extend(ended);
    });
    restart.await;
    let indexer = &world.state.indexer;
    let end = Instant::now() + Duration::from_secs(10);
    while !indexer.is_ready() {
        assert!(Instant::now() < end, "still waiting for the index");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(indexer.copies().len(), COPIES);
    world.settled().await;
    let requests = world.take_requests();
    assert_eq!(scans(&requests, MOVIES).len(), 1, "{requests:#?}");
    assert_eq!(scans(&requests, SHOWS).len(), 1, "{requests:#?}");
}

#[tokio::test]
async fn a_slow_library_is_read_once_and_directories_follow_one_by_one() {
    let mut world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.state.config.write().await.timeout = 1;
    world.dir = tempfile::tempdir().unwrap();
    let restart = world.restart(async |world| {
        let mut jellyfin = world.jellyfin();
        jellyfin.shows_take = Duration::from_millis(1500);
        jellyfin.directories = (0, 0);
    });
    restart.await;
    eventually("the index", || world.state.indexer.is_ready()).await;
    assert_eq!(world.state.indexer.copies().len(), COPIES);
    let requests = world.take_requests();
    assert_eq!(scans(&requests, SHOWS), ["alice"], "{requests:#?}");
    assert_eq!(world.jellyfin().directories, (0, 1));
    let first = |path: &str| requests.iter().position(|r| r.contains(path)).unwrap();
    let last_library = requests.iter().rposition(|r| r.contains("ParentId="));
    assert!(last_library.unwrap() < first(" /Persons?"), "{requests:#?}");
}

#[tokio::test]
async fn a_library_is_browsed_without_asking_the_backend() {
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
    world.settled().await;
    let is_watched = |request: &String| request.contains("Filters=");
    let before = world.take_requests();
    assert!(!before.iter().any(is_watched), "{before:#?}");
    // Only what alice did is loaded when she looks.
    let show = names(
        &world
            .get("alice", "Items?Recursive=true&SearchTerm=show")
            .await,
    );
    let requests = world.take_requests();
    assert_eq!(show.len(), 3, "{requests:#?}");
    assert_eq!(requests.len(), 6, "{requests:#?}");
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
async fn whoever_comes_back_does_not_wait_for_a_websocket() {
    let world = world(&[("alice", everything()), ("idle", everything())]).await;
    eventually("an index", || {
        let account = world.account("alice");
        account.is_some_and(|account| account.has_items())
    })
    .await;
    world.settled().await;
    let server = world.viewers["idle"].server.id;
    let announcements = || world.state.indexer.announcements(server);
    assert_eq!(announcements(), Some(Announcements::Heard));

    {
        let mut jellyfin = world.jellyfin();
        jellyfin.blocks_sockets = true;
        jellyfin.sockets.clear();
    }
    eventually("the reason", || match announcements() {
        Some(Announcements::Polled { reason, .. }) => reason.contains("404 Not Found"),
        _ => false,
    })
    .await;
    let began = Instant::now();
    // Everything, so also their playlists.
    let everything = world.get("idle", "Items?Recursive=true").await;
    assert!(names(&everything).contains(&"Film".to_owned()));
    assert!(began.elapsed() < Duration::from_secs(2));

    world.jellyfin().blocks_sockets = false;
    eventually("a connection", || {
        announcements() == Some(Announcements::Heard)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hundred_saved_logins_only_load_personal_data_for_actual_readers() {
    let accounts: Vec<(&'static str, Value)> = (0..100)
        .map(|n| (&*format!("user{n}").leak(), everything()))
        .collect();
    // Exercise the expensive fallback where each account must ask for its
    // own policy.
    let world = world_with(&accounts, CatalogCacheSettings::default(), |server| {
        server.lists_accounts = false;
    })
    .await;
    eventually("the shared scan", || {
        world.state.indexer.copies().len() == COPIES
    })
    .await;
    world.settled().await;
    let startup = world.take_requests();
    let readers = scans(&startup, MOVIES);
    assert_eq!(readers.len(), 1);
    let reader = readers[0];
    let others = startup.iter().filter(|request| {
        let (account, path) = request.split_once(' ').unwrap();
        account != reader && !path.starts_with(&format!("/Users/{account}?"))
    });
    assert_eq!(others.collect::<Vec<_>>(), Vec::<&String>::new());
    assert!(startup.len() < 2 * accounts.len(), "{startup:#?}");
    assert!(!startup.iter().any(|r| r.contains("Filters=")
        || r.contains("IncludeItemTypes=Playlist")
        || r.contains("/Latest")));
    assert_eq!(world.jellyfin().sockets.len(), 1);

    let active: Vec<_> = std::iter::once(reader)
        .chain(
            accounts
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| *name != reader),
        )
        .take(5)
        .collect();
    let views = active.iter().map(|name| world.get(name, "UserViews"));
    for view in futures_util::future::join_all(views).await {
        assert_eq!(names(&view), ["Movies", "Shows"]);
    }
    eventually("five viewers", || {
        world.state.indexer.copies().len() == COPIES + active.len()
    })
    .await;
    world.settled().await;
    let opened = world.take_requests();
    assert!(
        opened
            .iter()
            .all(|r| active.contains(&r.split_once(' ').unwrap().0)),
        "{opened:#?}"
    );
    assert_eq!(world.jellyfin().sockets.len(), 5);
    assert!(scans(&opened, MOVIES).is_empty());
    assert!(
        !opened
            .iter()
            .any(|r| r.contains("Filters=") || r.contains("/Latest")),
        "{opened:#?}"
    );

    // Only two viewers open a personal listing. Several devices do so at once.
    let pages = active[..2]
        .iter()
        .cycle()
        .take(8)
        .map(|name| world.films_and_shows(name));
    for page in futures_util::future::join_all(pages).await {
        assert_eq!(page, ALL);
    }
    world.settled().await;
    let reads = world.take_requests();
    for (index, viewer) in active.iter().enumerate() {
        let own = reads
            .iter()
            .filter(|r| r.starts_with(&format!("{viewer} ")) && r.contains("Filters="));
        assert_eq!(own.count(), if index < 2 { 6 } else { 0 }, "{reads:#?}");
    }
    assert!(
        reads
            .iter()
            .all(|r| active[..2].contains(&r.split_once(' ').unwrap().0)),
        "{reads:#?}"
    );

    {
        let mut jellyfin = world.jellyfin();
        jellyfin.save(MOVIES, 10, "Movie", "Updated", json!({}));
        jellyfin.announce_library(&json!({"ItemsUpdated": [id(10)]}));
    }
    world
        .sees(reader, &["Hidden film", "Show", "Updated"])
        .await;
    world.settled().await;
    let refreshed = world.take_requests();
    assert!(
        refreshed
            .iter()
            .all(|r| active.contains(&r.split_once(' ').unwrap().0)
                && !r.contains("Filters=")
                && !r.contains("/Latest")),
        "{refreshed:#?}"
    );

    // A review drops the other accounts after an hour without requests.
    let idle: Vec<_> = active[1..]
        .iter()
        .map(|name| world.account(name).unwrap())
        .collect();
    for followed in &idle {
        followed.account.go_idle();
    }
    world.jellyfin().announce(reader, "UserUpdated", json!({}));
    eventually("idle connections to close", || {
        idle.iter().all(|followed| !followed.account.is_connected())
            && world.state.indexer.copies().len() == COPIES + 1
    })
    .await;
    world.settled().await;
    let reviewed = world.take_requests();
    assert!(
        reviewed
            .iter()
            .all(|r| r.starts_with(&format!("{reader} "))),
        "{reviewed:#?}"
    );

    // Progress changed while the viewer was away, without an announcement.
    let returning = active[1];
    {
        let mut jellyfin = world.jellyfin();
        let mut state = jellyfin.state(returning, &id(10));
        state["Played"] = true.into();
        jellyfin.watched.insert((returning.into(), id(10)), state);
    }
    let page = world
        .get(
            returning,
            "Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName",
        )
        .await;
    assert_eq!(names(&page), ["Hidden film", "Updated"]);
    assert_eq!(page["Items"][1]["UserData"]["Played"], true);
    let returned = world.take_requests();
    assert_eq!(
        returned.iter().filter(|r| r.contains("Filters=")).count(),
        6,
        "{returned:#?}"
    );
}

#[tokio::test]
async fn home_rows_ask_the_backend_until_the_history_is_loaded_behind_them() {
    let world = world(&[("alice", everything()), ("idle", everything())]).await;
    eventually("the shared scan", || {
        world.state.indexer.copies().len() == COPIES
    })
    .await;
    // Only its playlists are read once it is in use.
    world.account("idle");
    eventually("the playlists", || {
        world.state.indexer.copies().len() == COPIES + 1
    })
    .await;
    world.settled().await;
    let requests = world.take_requests();
    assert_eq!(scans(&requests, MOVIES).len(), 1, "{requests:#?}");

    for viewer in ["idle", "alice"] {
        let views = world.get(viewer, "UserViews").await;
        // Cached answers do not outlive the arrival of its playlists.
        eventually("its playlists", || {
            world.account(viewer).unwrap().has_items()
        })
        .await;
        let library = views["Items"][1]["Id"].as_str().unwrap();
        let latest = format!("Items/Latest?ParentId={library}&Limit=2");
        let rows = [
            latest.as_str(),
            "UserItems/Resume?Limit=2",
            "Shows/NextUp?Limit=2&EnableTotalRecordCount=false",
            "Items?Recursive=true&Filters=IsResumable&Limit=2&EnableTotalRecordCount=false",
        ];
        world.get(viewer, rows[0]).await;
        let is_live = |request: &String| request.contains("/Items/Latest?");
        let is_history =
            |request: &&String| request.contains(" /Items?") && request.contains("&Filters=");
        eventually("the history", || {
            world.jellyfin().requests.iter().filter(is_history).count() == 6
        })
        .await;
        // The load has to take in the last answer as well.
        let account = world.account(viewer).unwrap();
        account.watched(&world.state).await.unwrap();
        world.settled().await;
        let requests = world.take_requests();
        assert_eq!(requests.iter().filter(is_history).count(), 6);
        assert_eq!(requests.iter().filter(|r| is_live(r)).count(), 1);
        assert!(scans(&requests, MOVIES).is_empty(), "{requests:#?}");
        for path in rows {
            world.get(viewer, path).await;
        }
        assert_eq!(world.take_requests(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn metadata_reads_wait_to_load_history_until_a_personal_filter_needs_it() {
    let world = world_with(
        &[("alice", everything())],
        CatalogCacheSettings::default(),
        |server| {
            let mut favorite = server.state("alice", &id(10));
            favorite["IsFavorite"] = true.into();
            server.watched.insert(("alice".into(), id(10)), favorite);
        },
    )
    .await;
    world.indexed().await;
    let items = world
        .get(
            "alice",
            "Items?Recursive=true&EnableUserData=false&SortBy=SortName",
        )
        .await;
    assert_eq!(items["TotalRecordCount"], 5);
    assert!(items["Items"][0].get("UserData").is_none());
    let counts = index::get_item_counts(&world.state, world.request("alice", "Items/Counts"))
        .await
        .unwrap();
    assert_eq!(counts["MovieCount"], 2);
    let requests = world.take_requests();
    assert!(
        !requests
            .iter()
            .any(|r| r.contains("Filters=") || r.contains("/Items/Counts")),
        "{requests:#?}"
    );
    let favorites = index::get_item_counts(
        &world.state,
        world.request("alice", "Items/Counts?IsFavorite=true"),
    )
    .await
    .unwrap();
    assert_eq!(favorites["MovieCount"], 1);
    assert_eq!(world.films_and_shows("alice").await, ALL);
    let requests = world.take_requests();
    assert_eq!(
        requests.iter().filter(|r| r.contains("Filters=")).count(),
        6,
        "{requests:#?}"
    );
}

#[tokio::test]
async fn every_access_is_read_once_before_anybody_signs_in() {
    let accounts = [
        ("new", everything()),
        ("new too", everything()),
        ("new kid", blocked()),
        ("new guest", only_movies()),
    ];
    let world = world(&accounts).await;
    let indexer = &world.state.indexer;
    eventually("the index", || indexer.is_ready()).await;
    world.settled().await;
    let requests = world.take_requests();
    // A guest gets the same films as those who see everything.
    assert_eq!(scans(&requests, MOVIES).len(), 2, "{requests:#?}");
    assert_eq!(scans(&requests, SHOWS).len(), 2, "{requests:#?}");
    let logins = requests.iter().filter(|r| r.ends_with(" signs in"));
    assert_eq!(logins.count(), 3, "{requests:#?}");
}

#[tokio::test]
async fn nobody_is_served_before_the_servers_that_are_online_were_read() {
    let hold = |jellyfin: &mut Jellyfin| jellyfin.held = Some(SHOWS);
    let settings = CatalogCacheSettings::default();
    let mut world = world_with(&[("alice", everything())], settings, hold).await;
    let gone = world.state.add_server("Gone", "http://127.0.0.1:9", 50);
    let gone = gone.await;
    world.state.server_storage.check_servers_health().await;
    eventually("the films", || !world.state.indexer.copies().is_empty()).await;
    world.settled().await;
    let indexer = Arc::clone(&world.state.indexer);
    assert!(!indexer.is_ready());
    world.jellyfin().held = None;
    eventually("the index", || indexer.is_ready()).await;

    // A server that is added later is left out until it was read.
    assert!(!world.state.server_storage.is_online(gone.id).await);
    let alice = &world.viewers["alice"];
    assert!(serves(&indexer, alice).await);
    let accounts = ["alice", "carol"].map(|name| (name.to_owned(), everything()));
    let other = Jellyfin {
        lists_accounts: true,
        version: "12.4.0",
        accounts: HashMap::from(accounts),
        held: Some(MOVIES),
        ..Jellyfin::default()
    };
    let other = Arc::new(Mutex::new(other));
    let url = serve(&other, &mut world._backend).await;
    let added = world.state.add_server("Other", &url, 50).await;
    let auth = &world.state.user_authorization;
    let password = "pw".into();
    let mapping = auth.add_server_mapping(&alice.user.id, &added, "alice", &password);
    mapping.await.unwrap();
    let new = Viewer::sign_in(&world.state, alice.user.clone(), &added, "alice").await;
    world.state.server_storage.check_servers_health().await;
    let asked = || other.lock().unwrap().requests.len();
    eventually("the other server", || asked() > 0).await;
    let end = Instant::now() + Duration::from_millis(300);
    while Instant::now() < end {
        assert!(!serves(&indexer, &new).await);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(indexer.is_ready());
    let sessions = |viewers: [&Viewer; 2]| {
        let session = |viewer: &Viewer| (viewer.session.clone(), viewer.server.clone());
        viewers.map(session).to_vec()
    };
    let served = indexer.admit(sessions([alice, &new]), true).await;
    assert_eq!(served.unwrap().len(), 1);

    // A new user would get the libraries of one server, and keep them.
    let policy = everything();
    world.jellyfin().accounts.insert("carol".into(), policy);
    let carol = auth.fixture_user("carol", &password).await.unwrap();
    for server in [&alice.server, &added] {
        let mapping = auth.add_server_mapping(&carol.id, server, "carol", &password);
        mapping.await.unwrap();
    }
    let first = Viewer::sign_in(&world.state, carol.clone(), &alice.server, "carol").await;
    let second = Viewer::sign_in(&world.state, carol, &added, "carol").await;
    let carol = [&first, &second];
    let end = Instant::now() + Duration::from_secs(10);
    // Anything but a listing only needs the server that it is about.
    while indexer.admit(sessions(carol), false).await.is_none() {
        assert!(Instant::now() < end, "no server lets carol in");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(indexer.admit(sessions(carol), true).await.is_none());

    other.lock().unwrap().held = None;
    let end = Instant::now() + Duration::from_secs(10);
    while !serves(&indexer, &new).await {
        assert!(Instant::now() < end, "the other server is still left out");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for viewers in [[alice, &new], carol] {
        let served = indexer.admit(sessions(viewers), true).await;
        assert_eq!(served.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn looking_at_playlists_that_did_not_change_changes_nothing() {
    let settings = CatalogCacheSettings {
        fresh_for: Duration::from_millis(300),
        ..CatalogCacheSettings::default()
    };
    let playlist = |jellyfin: &mut Jellyfin| {
        jellyfin.blocks_sockets = true;
        jellyfin.save(MOVIES, 30, "Playlist", "Old", json!({"Owner": "alice"}));
    };
    let world = world_with(&[("alice", everything())], settings, playlist).await;
    let playlists = "Items?Recursive=true&IncludeItemTypes=Playlist&SortBy=SortName";
    eventually("an index", || {
        let account = world.account("alice");
        account.is_some_and(|account| account.has_items())
    })
    .await;
    assert_eq!(names(&world.get("alice", playlists).await), ["Old"]);

    let account = world.account("alice").unwrap();
    let looks = || {
        let requests = &world.jellyfin().requests;
        let own = requests
            .iter()
            .filter(|r| r.contains("=Playlist%2CTvChannel&F"));
        own.count()
    };
    let (before, looked) = (account.revision(Topic::Items), looks());
    eventually("more looks", || looks() >= looked + 3).await;
    assert_eq!(account.revision(Topic::Items), before);

    let new = json!({"Owner": "alice"});
    world.jellyfin().save(MOVIES, 31, "Playlist", "New", new);
    eventually("a change", || account.revision(Topic::Items) > before).await;
    assert_eq!(names(&world.get("alice", playlists).await), ["New", "Old"]);
}

#[tokio::test]
async fn years_that_did_not_change_are_not_written_to_disk_again() {
    let mut world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.saved(COPIES).await;
    let written = |world: &World| {
        let files = std::fs::read_dir(world.dir.path()).unwrap();
        let files = files.map(|file| file.unwrap());
        files
            .map(|file| {
                (
                    file.file_name(),
                    file.metadata().unwrap().modified().unwrap(),
                )
            })
            .collect::<HashMap<_, _>>()
    };
    let before = written(&world);
    world.restart(async |_| {}).await;
    world.indexed().await;
    eventually("the years", || {
        let requests = &world.jellyfin().requests;
        requests.iter().any(|request| request.contains(" /Years?"))
    })
    .await;
    world.settled().await;
    assert_eq!(written(&world), before);
}

#[tokio::test]
async fn rows_of_the_web_client_that_name_their_grouping_come_from_the_index() {
    let world = world(&[("alice", everything())]).await;
    let favorite = json!({"Key": "10", "ItemId": id(10), "PlaybackPositionTicks": 0,
        "PlayCount": 0, "IsFavorite": true, "Played": false});
    let film = ("alice".into(), id(10));
    world.jellyfin().watched.insert(film, favorite);
    world.indexed().await;
    let account = world.account("alice").unwrap();
    account.watched(&world.state).await.unwrap();
    world.settled().await;
    world.take_requests();
    let row = "Items?Recursive=true&IncludeItemTypes=Movie&Fields=PrimaryImageAspectRatio\
        &CollapseBoxSetItems=false&EnableTotalRecordCount=false";
    for (more, expected) in [
        ("&SortBy=SeriesSortName,SortName&Filters=IsFavorite&ExcludeLocationTypes=Virtual&Limit=20", &["Film"][..]),
        ("&SortBy=DatePlayed&SortOrder=Descending&Filters=IsResumable&Limit=5", &[]),
        ("&SortBy=SortName", &["Film", "Hidden film"]),
    ] {
        let page = world.get("alice", &format!("{row}{more}")).await;
        assert_eq!(names(&page), expected, "{more}");
        assert_eq!(world.take_requests(), Vec::<String>::new(), "{more}");
    }
}

#[tokio::test]
async fn years_are_read_with_one_request_that_may_take_long() {
    let settings = CatalogCacheSettings::default();
    let mut world = world_with(&[("alice", everything())], settings, |_| {}).await;
    world.indexed().await;
    world.state.config.write().await.timeout = 1;
    let years_take = Duration::from_millis(1500);
    let restart = world.restart(async |world| world.jellyfin().years_take = years_take);
    restart.await;
    let has_years = || {
        let Some(on) = world.account("alice") else {
            return false;
        };
        let copies = on.backend.copies();
        let mut years = copies
            .iter()
            .filter(|(key, _)| key.source == Source::Directory("Years"));
        years.any(|(_, copy)| copy.ready().is_some_and(|copy| copy.data.len() == 2))
    };
    eventually("the years", has_years).await;
    world.settled().await;
    let requests = world.take_requests();
    let years = requests.iter().filter(|r| r.contains(" /Years?"));
    let years: Vec<_> = years.collect();
    assert_eq!(years.len(), 1, "{requests:#?}");
    assert!(!years[0].contains("Limit="), "{years:#?}");
    let directories = requests.iter().filter(|r| !r.contains(" /Items?"));
    let counting: Vec<_> = directories.filter(|r| r.contains("ItemCounts")).collect();
    assert!(counting.is_empty(), "{counting:#?}");
}

#[tokio::test]
async fn an_index_that_broke_down_does_not_hold_up_the_start() {
    let hold = |jellyfin: &mut Jellyfin| jellyfin.held = Some(SHOWS);
    let settings = CatalogCacheSettings::default();
    let world = world_with(&[("alice", everything())], settings, hold).await;
    eventually("the server", || world.account("alice").is_some()).await;
    let backend = world.account("alice").unwrap().backend;
    assert!(!world.state.indexer.is_ready());
    backend.retire();
    eventually("the end of the start", || world.state.indexer.is_ready()).await;
    world.jellyfin().held = None;
    // The server answers itself.
    let alice = &world.viewers["alice"];
    assert!(serves(&world.state.indexer, alice).await);
    assert_eq!(world.films_and_shows("alice").await, ALL);
}

#[tokio::test]
async fn nobody_waits_for_an_account_that_is_gone() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    let Followed { backend, account } = world.account("alice").unwrap();
    account.await_plan();
    let leaves = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        backend.accounts.write().unwrap().remove("alice");
        backend.progress.send_replace(());
    };
    let reads = tokio::time::timeout(Duration::from_secs(10), world.films_and_shows("alice"));
    let (films, ()) = tokio::join!(reads, leaves);
    assert_eq!(films.unwrap(), ALL);
}

#[tokio::test]
async fn a_library_that_is_planned_again_is_read_again() {
    let world = world(&[("alice", everything())]).await;
    world.indexed().await;
    world.take_requests();
    let backend = world.account("alice").unwrap().backend;
    let copies = || backend.copies.write().unwrap();
    for (key, copy) in copies().iter_mut() {
        if matches!(key.source, Source::Library(_)) {
            *copy = CopyState::Reading;
        }
    }
    let read = || copies().values().all(|copy| copy.ready().is_some());
    eventually("the libraries", read).await;
    assert_eq!(scans(&world.take_requests(), MOVIES).len(), 1);
}

#[tokio::test]
async fn a_new_library_shows_up_once_it_was_read() {
    let hide = |jellyfin: &mut Jellyfin| jellyfin.deleted = vec![SHOWS];
    let settings = CatalogCacheSettings::default();
    let world = world_with(&[("alice", everything())], settings, hide).await;
    world.sees("alice", &["Film", "Hidden film"]).await;
    world.indexed().await;
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.deleted.clear();
        jellyfin.held = Some(SHOWS);
        jellyfin
            .announce_library(&json!({"ItemsAdded": [id(SHOWS)], "FoldersAddedTo": [id(ROOT)]}));
    }
    world.settled().await;
    world.take_requests();
    assert_eq!(
        world.films_and_shows("alice").await,
        ["Film", "Hidden film"]
    );
    assert!(item_requests(&world.take_requests()).is_empty());
    world.jellyfin().held = None;
    world.sees("alice", ALL).await;
    assert_eq!(scans(&world.take_requests(), SHOWS).len(), 1);
}

#[tokio::test]
async fn clients_look_again_once_a_new_server_was_read() {
    let hold = |jellyfin: &mut Jellyfin| jellyfin.held = Some(SHOWS);
    let settings = CatalogCacheSettings::default();
    let world = world_with(&[("alice", everything())], settings, hold).await;
    let auth = &world.state.user_authorization;
    let mut changes = auth.library_changes.subscribe();
    eventually("the server", || world.account("alice").is_some()).await;
    world.settled().await;
    let alice = &world.viewers["alice"];
    assert!(!serves(&world.state.indexer, alice).await);
    assert!(changes.try_recv().is_err());

    world.jellyfin().held = None;
    let told = tokio::time::timeout(Duration::from_secs(10), changes.recv());
    assert_eq!(
        told.await.unwrap().unwrap(),
        (alice.user.id.to_string(), None)
    );
    assert!(serves(&world.state.indexer, alice).await);
    world.settled().await;
    assert!(changes.try_recv().is_err());
}

#[tokio::test]
async fn a_server_that_answers_no_login_is_not_tried_with_all_of_them() {
    let accounts = ["new", "new too", "new kid"].map(|name| (name, everything()));
    let fail = |jellyfin: &mut Jellyfin| jellyfin.fail_logins = true;
    let world = world_with(&accounts, CatalogCacheSettings::default(), fail).await;
    eventually("the end of the start", || world.state.indexer.is_ready()).await;
    let requests = world.take_requests();
    let logins = requests.iter().filter(|r| r.ends_with(" signs in"));
    assert_eq!(logins.count(), 1, "{requests:#?}");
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

    // What is gone is never served.
    world.saved(COPIES).await;
    world
        .restart(async |world| {
            let mut jellyfin = world.jellyfin();
            jellyfin.items.retain(|item| item.json["Id"] != id(10));
            jellyfin.save(MOVIES, 13, "Movie", "Newer film", json!({}));
        })
        .await;
    eventually("the index", || world.state.indexer.is_ready()).await;
    let left = ["Hidden film", "New film", "Newer film", "Show"];
    assert_eq!(world.films_and_shows("bob").await, left);
    world.settled().await;
    assert_eq!(scans(&world.take_requests(), MOVIES).len(), 1);

    // Nor does it come back from the file.
    world.restart(async |_| {}).await;
    world.indexed().await;
    assert_eq!(world.films_and_shows("bob").await, left);
    assert!(scans(&world.take_requests(), MOVIES).is_empty());
}

#[tokio::test]
async fn a_change_does_not_write_the_library_to_disk_again() {
    let many = |jellyfin: &mut Jellyfin| {
        for n in 1000..1100 {
            jellyfin.save(MOVIES, n, "Movie", &format!("Film {n}"), json!({}));
        }
    };
    let accounts = [("alice", everything())];
    let mut world = world_with(&accounts, CatalogCacheSettings::default(), many).await;
    world.indexed().await;
    world.saved(COPIES).await;
    let size = |file: &String| {
        let file = world.dir.path().join(file);
        std::fs::metadata(file).unwrap().len()
    };
    let films = world.files().into_iter().max_by_key(size).unwrap();
    let mut names = world.films_and_shows("alice").await;
    for n in [1100, 1101] {
        {
            let mut jellyfin = world.jellyfin();
            jellyfin.save(MOVIES, n, "Movie", &format!("Film {n}"), json!({}));
            jellyfin.announce_library(&json!({"ItemsAdded": [id(n)]}));
        }
        let last = names.iter().rposition(|name| name.starts_with("Film "));
        names.insert(last.unwrap() + 1, format!("Film {n}"));
        let shown: Vec<_> = names.iter().map(String::as_str).collect();
        world.sees("alice", &shown).await;
        world.settled().await;
        // A new file would have the number of the newest item in its name.
        assert!(world.files().contains(&films), "{:?}", world.files());

        world.restart(async |_| {}).await;
        world.indexed().await;
        assert_eq!(world.films_and_shows("alice").await, names);
        assert!(scans(&world.take_requests(), MOVIES).is_empty());
    }
}

#[tokio::test]
async fn the_new_ids_of_several_pages_are_written_together() {
    let many = |jellyfin: &mut Jellyfin| {
        // The years have IDs as well.
        for n in 3000..4200 {
            jellyfin.save(MOVIES, n, "Movie", &format!("Film {n}"), json!({}));
        }
    };
    let accounts = [("alice", everything())];
    let world = world_with(&accounts, CatalogCacheSettings::default(), many).await;
    world.indexed().await;
    let films = "Items?Recursive=true&IncludeItemTypes=Movie&Limit=1";
    assert_eq!(world.get("alice", films).await["TotalRecordCount"], 1202);
    let writes = "SELECT COUNT(*), COUNT(DISTINCT created_at) FROM media_mappings
        WHERE original_media_id BETWEEN ? AND ?";
    let writes = sqlx::query_as::<_, (i64, i64)>(writes);
    let writes = writes.bind(id(3000)).bind(id(4199)).fetch_one(&world.pool);
    assert_eq!(writes.await.unwrap(), (1200, 1));
}

#[tokio::test]
async fn statistics_count_all_libraries_once_they_were_read() {
    let hold = |jellyfin: &mut Jellyfin| jellyfin.held = Some(SHOWS);
    let settings = CatalogCacheSettings::default();
    let world = world_with(&[("alice", everything())], settings, hold).await;
    let server = world.viewers["alice"].server.id;
    let index = || world.state.indexer.libraries().index(server).unwrap();
    let films = || {
        world
            .state
            .indexer
            .copies()
            .iter()
            .any(|copy| copy.data.len() == 2)
    };
    eventually("the films", films).await;
    assert!(index().is_none());

    world.jellyfin().held = None;
    world.indexed().await;
    let held = |ids: &[u128]| ids.iter().map(|n| id(*n)).collect::<BTreeSet<_>>();
    let counted = || index().unwrap().into_keys().collect::<BTreeSet<_>>();
    assert_eq!(counted(), held(&[10, 11, 20, 21, 22]));
    let versions = world.state.indexer.libraries().versions();
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.items.retain(|item| item.json["Id"] != id(10));
        jellyfin.announce_library(&json!({"ItemsRemoved": [id(10)]}));
    }
    world.sees("alice", &["Hidden film", "Show"]).await;
    assert_eq!(counted(), held(&[11, 20, 21, 22]));
    assert_ne!(world.state.indexer.libraries().versions(), versions);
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
async fn libraries_are_held_even_if_no_listing_of_them_is_kept() {
    let accounts = [("alice", everything())];
    let settings = CatalogCacheSettings {
        max_bytes: 1,
        ..CatalogCacheSettings::default()
    };
    let world = world_with(&accounts, settings, |_| {}).await;
    world.indexed().await;
    world.take_requests();
    assert_eq!(world.films_and_shows("alice").await, ALL);
    assert!(item_requests(&world.take_requests()).is_empty());
    assert!(world.state.catalog_snapshots.cached_rows().is_empty());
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
    let load = account.watched_for(&world.state, server, fresh_for, None);
    load.await.unwrap();
    account.mark_stale();
    let played = |n: u128| {
        let mut state = world.jellyfin().state("alice", &id(n));
        state["Played"] = true.into();
        Event::UserData(vec![serde_json::from_value(state).unwrap()])
    };
    let news = [played(10), played(11)];
    let load = account.watched_for(&world.state, server, fresh_for, None);
    let mut load = std::pin::pin!(load);
    // It asked the backend, and has no answer yet.
    assert!(futures_util::poll!(&mut load).is_pending());
    assert!(account.hear(&news[0]));
    let watched = load.await.unwrap();
    // The answer is from before the announcement.
    assert!(has_played(&watched, 10));
    assert!(account.hear(&news[1]));
    world.take_requests();
    let watched = account.watched_for(&world.state, server, fresh_for, None);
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
    assert_eq!(backend.participants().len(), accounts.len());
    for account in &accounts {
        account.touch();
    }
    let ranked = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut accounts = accounts.iter().cycle().step_by(17);
            while !ranked.load(Ordering::Relaxed) {
                accounts.next().unwrap().touch();
            }
        });
        let ranks = (0..500).map(|_| backend.participants().len());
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
async fn an_idle_reader_that_may_open_more_does_not_open_it_for_others() {
    // Nobody but the account itself tells what it may see.
    let hide = |jellyfin: &mut Jellyfin| jellyfin.lists_accounts = false;
    let accounts = [
        ("alice", only_movies()),
        ("bob", only_movies()),
        ("carol", everything()),
    ];
    let world = world_with(&accounts, CatalogCacheSettings::default(), hide).await;
    world.indexed().await;
    let backend = world.account("carol").unwrap().backend;
    let plan = backend.plan();
    let mut readers = plan.iter().map(|planned| planned.reader.id.as_str());
    let reader = readers.find(|reader| *reader != "carol").unwrap();
    let other = if reader == "alice" { "bob" } else { "alice" };
    backend.accounts.read().unwrap()[reader].go_idle();
    {
        let mut jellyfin = world.jellyfin();
        jellyfin.accounts.insert(reader.into(), everything());
        jellyfin.requests.clear();
        let news = json!({"ItemsAdded": [id(SHOWS)], "FoldersAddedTo": [id(ROOT)]});
        jellyfin.announce_library(&news);
    }
    let listed = |request: &String| request.contains("UserViews");
    eventually("a plan", || world.jellyfin().requests.iter().any(listed)).await;
    world.settled().await;
    assert_eq!(world.films_and_shows(other).await, &ALL[..2]);
    world.sees(reader, ALL).await;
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
    let watched = || account.watched_for(&world.state, server, Duration::from_secs(300), None);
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
    assert_eq!(requests.len(), 6, "{requests:#?}");
}

/// Run alone because the allocator measures the whole process.
#[tokio::test]
#[ignore = "personal hydration benchmark with a local Jellyfin fixture"]
async fn benchmark_viewer_hydration() {
    use crate::test_support::alloc::live_bytes;
    let world = world_with(
        &[("alice", everything())],
        CatalogCacheSettings::default(),
        |server| {
            for n in 1000..3000 {
                server.save(MOVIES, n, "Movie", &format!("Title {n}"), json!({}));
                if n % 4 == 0 {
                    let mut data = server.state("alice", &id(n));
                    data["Played"] = true.into();
                    data["PlayCount"] = 1.into();
                    data["IsFavorite"] = (n % 20 == 0).into();
                    server.watched.insert(("alice".into(), id(n)), data);
                }
            }
        },
    )
    .await;
    world.indexed().await;
    world.take_requests();

    let read = async |offset: usize| {
        let path = format!("Items?Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&Limit=20&StartIndex={offset}");
        let result = world.get("alice", &path).await;
        let items = result["Items"].as_array().unwrap();
        assert_eq!(items.len(), 20);
        assert_eq!(
            items
                .iter()
                .filter(|item| item["UserData"]["Played"] == true)
                .count(),
            6
        );
    };
    let before = live_bytes();
    let report = |stage: &str, began: Instant| {
        let elapsed = began.elapsed();
        let requests = world.take_requests();
        let total = requests.len();
        let filters = requests.iter().filter(|r| r.contains("Filters=")).count();
        drop(requests);
        eprintln!(
            "{stage} time_us={} requests={total} filters={filters} live_delta={}B",
            elapsed.as_micros(),
            live_bytes() - before
        );
    };
    let began = Instant::now();
    futures_util::future::join_all((0..8).map(|_| read(0))).await;
    report("cold_x8", began);
    let began = Instant::now();
    for _ in 0..50 {
        read(0).await;
    }
    report("repeat_x50", began);
    let began = Instant::now();
    for page in 1..=20 {
        read(page * 20).await;
    }
    report("deep_x20", began);
    let began = Instant::now();
    let favorites = world
        .get(
            "alice",
            "Items?Recursive=true&IncludeItemTypes=Movie&IsFavorite=true&SortBy=SortName&Limit=20",
        )
        .await;
    assert_eq!(favorites["TotalRecordCount"], 100);
    report("favorites", began);
}
