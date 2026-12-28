//! Password changes from Jellyfin clients, applied to every mapped server.
use super::*;
use crate::{
    auth::service::{LocalUser, MappingAuth, ServerMapping},
    domain::security::Password,
};
use std::{collections::HashSet, sync::Mutex, time::Duration};
use wiremock::{matchers::path, Mock, MockServer, Request, ResponseTemplate};

/// How a backend answers a password change with the right current password.
#[derive(Clone, Copy)]
struct Answer {
    status: u16,
    applies: bool,
    delay: Duration,
}

const ACCEPT: Answer = Answer {
    status: 204,
    applies: true,
    delay: Duration::ZERO,
};
const REFUSE: Answer = Answer {
    status: 403,
    applies: false,
    ..ACCEPT
};
const SLOW: &[Answer] = &[Answer {
    delay: Duration::from_millis(300),
    ..ACCEPT
}];
const DOWN: Answer = Answer {
    status: 503,
    applies: false,
    ..ACCEPT
};
/// The backend changed it, but the proxy does not get to know.
const LOST: Answer = Answer {
    status: 500,
    ..ACCEPT
};

/// A backend with one account, "alice".
struct Account {
    password: String,
    /// Sessions that did not end.
    tokens: HashSet<String>,
    logout_status: u16,
}

type Backend = Arc<Mutex<Account>>;

/// Only the current password is right, and a change ends all other sessions,
/// like with Jellyfin. Changes get the `answers` in turn and then succeed.
async fn serve(upstream: &MockServer, answers: &'static [Answer]) -> Backend {
    let account = Arc::new(Mutex::new(Account {
        password: "password".into(),
        tokens: HashSet::new(),
        logout_status: 204,
    }));
    let token = |request: &Request| {
        let header = request.headers["authorization"].to_str().unwrap();
        Authorization::parse(header).unwrap().token
    };
    let state = account.clone();
    Mock::given(path("/Users/AuthenticateByName"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            let mut account = state.lock().unwrap();
            if body["Pw"] != account.password {
                return ResponseTemplate::new(401);
            }
            let token = uuid::Uuid::new_v4().to_string();
            account.tokens.insert(token.clone());
            ResponseTemplate::new(200).set_body_json(json!({
                "User":{"Id":"remote","Name":"alice","ServerId":"backend","Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"}},
                "AccessToken":token,"ServerId":"backend",
                "SessionInfo":{"UserId":"remote","UserName":"alice","ServerId":"backend"}
            }))
        })
        .mount(upstream)
        .await;
    let state = account.clone();
    Mock::given(path("/Sessions/Logout"))
        .respond_with(move |request: &Request| {
            let mut account = state.lock().unwrap();
            if account.logout_status == 204 && !account.tokens.remove(&token(request).unwrap()) {
                return ResponseTemplate::new(401);
            }
            ResponseTemplate::new(account.logout_status)
        })
        .mount(upstream)
        .await;
    let state = account.clone();
    let answers = Mutex::new(answers.iter());
    Mock::given(path("/Users/Password"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            let token = token(request).unwrap();
            let mut account = state.lock().unwrap();
            if !account.tokens.contains(&token) {
                return ResponseTemplate::new(401);
            }
            if body["CurrentPw"] != account.password {
                return ResponseTemplate::new(403);
            }
            let answer = answers.lock().unwrap().next().unwrap_or(&ACCEPT);
            if answer.applies {
                account.password = body["NewPw"].as_str().unwrap().to_owned();
                account.tokens = HashSet::from([token]);
            }
            ResponseTemplate::new(answer.status).set_delay(answer.delay)
        })
        .mount(upstream)
        .await;
    account
}

fn passwords(backends: &[Backend; 2]) -> [String; 2] {
    [0, 1].map(|index: usize| backends[index].lock().unwrap().password.clone())
}

fn change(f: &Fixture, user: &LocalUser, path: &str, current: &str) -> reqwest::RequestBuilder {
    f.request(reqwest::Method::POST, path, user, "tv")
        .json(&json!({"CurrentPw":current,"NewPw":"new"}))
}

async fn status(request: reqwest::RequestBuilder) -> StatusCode {
    request.send().await.unwrap().status()
}

/// Sign in on another device. The returned user carries the new token.
async fn sign_in(f: &Fixture, user: &LocalUser, password: &str) -> Result<LocalUser, StatusCode> {
    let request = f.request(
        reqwest::Method::POST,
        "/Users/AuthenticateByName",
        user,
        "phone",
    );
    let body = json!({"Username":user.original_username,"Pw":password});
    let response = request.json(&body).send().await.unwrap();
    if response.status() != StatusCode::OK {
        return Err(response.status());
    }
    let body: Value = response.json().await.unwrap();
    let mut user = user.clone();
    user.fixture_token = body["AccessToken"].as_str().unwrap().to_owned();
    Ok(user)
}

/// Browse until this login has a session on each of `expected` that the backend
/// still accepts, and none on others.
async fn assert_usable(f: &Fixture, backends: &[Backend; 2], user: &LocalUser, expected: &[usize]) {
    let service = &f.state.user_authorization;
    let mut usable = Vec::new();
    for _ in 0..50 {
        f.request(reqwest::Method::GET, "/UserViews", user, "tv")
            .send()
            .await
            .unwrap();
        let known = service.resolve_credential(&user.fixture_token).await;
        let (_, credential) = known.unwrap().expect("the login ended");
        let sessions = service.sessions(&user.id, Some(credential.login_id()));
        let sessions = sessions.await.unwrap();
        usable = (0..backends.len())
            .filter(|&index| {
                let account = backends[index].lock().unwrap();
                let url = f.upstreams[index].uri();
                sessions.iter().any(|(session, server)| {
                    server.url.as_str() == url && account.tokens.contains(&session.jellyfin_token)
                })
            })
            .collect();
        if usable == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("usable: {usable:?}, expected: {expected:?}");
}

async fn change_requests(upstream: &MockServer) -> usize {
    let requests = upstream.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|request| request.url.path() == "/Users/Password")
        .count()
}

/// Servers are changed in the order of their URLs.
fn first_changed(f: &Fixture) -> usize {
    usize::from(f.upstreams[1].uri() < f.upstreams[0].uri())
}

async fn server(f: &Fixture, index: usize) -> crate::servers::Server {
    let servers = f.state.server_storage.list_servers().await.unwrap();
    let mut servers = servers.into_iter();
    servers
        .find(|server| server.url.as_str() == f.upstreams[index].uri())
        .unwrap()
}

async fn mapping(f: &Fixture, user: &LocalUser, index: usize) -> ServerMapping {
    let service = &f.state.user_authorization;
    let mapping = service.get_server_mapping(&user.id, server(f, index).await.id);
    mapping.await.unwrap().unwrap()
}

#[tokio::test]
async fn password_changes_on_every_server_and_locally() {
    for legacy_path in [false, true] {
        let f = Fixture::new().await;
        f.healthy().await;
        let backends = [
            serve(&f.upstreams[0], &[]).await,
            serve(&f.upstreams[1], &[]).await,
        ];
        let id = uuid::Uuid::parse_str(&f.user.id).unwrap();
        let path = if legacy_path {
            format!("/Users/{id}/Password")
        } else {
            format!("/Users/Password?userId={id}")
        };
        let response = status(change(&f, &f.user, &path, "password")).await;
        assert_eq!(response, StatusCode::NO_CONTENT);
        assert_eq!(passwords(&backends), ["new", "new"]);

        // The backends accept only the new password, so both the caller's
        // login and a new one need the updated mappings.
        assert_usable(&f, &backends, &f.user, &[0, 1]).await;
        let old = sign_in(&f, &f.user, "password").await;
        assert_eq!(old.unwrap_err(), StatusCode::UNAUTHORIZED);
        let phone = sign_in(&f, &f.user, "new").await.unwrap();
        assert_usable(&f, &backends, &phone, &[0, 1]).await;
    }
}

#[tokio::test]
async fn failed_change_keeps_every_server_connected_and_can_be_repeated() {
    for fails_first in [true, false] {
        for refusal in [&[REFUSE] as &[Answer], &[DOWN]] {
            let f = Fixture::new().await;
            f.healthy().await;
            let first = first_changed(&f);
            let failing = if fails_first { first } else { 1 - first };
            let mut answers = [&[] as &[Answer]; 2];
            answers[failing] = refusal;
            let backends = [
                serve(&f.upstreams[0], answers[0]).await,
                serve(&f.upstreams[1], answers[1]).await,
            ];
            let changed = if fails_first { "password" } else { "new" };
            let service = &f.state.user_authorization;
            let shared = server(&f, first).await;
            service
                .add_server_mapping(&f.other.id, &shared, "alice", &"password".into())
                .await
                .unwrap();
            let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
            assert_eq!(response, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(backends[first].lock().unwrap().password, changed);
            assert_eq!(backends[1 - first].lock().unwrap().password, "password");

            // Nobody loses a server, and the Jellyswarrm password is still the old one.
            let new = sign_in(&f, &f.user, "new").await;
            assert_eq!(new.unwrap_err(), StatusCode::UNAUTHORIZED);
            let phone = sign_in(&f, &f.user, "password").await.unwrap();
            assert_usable(&f, &backends, &phone, &[0, 1]).await;
            let other = sign_in(&f, &f.other, "password").await.unwrap();
            assert_usable(&f, &backends, &other, &[first]).await;

            let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
            assert_eq!(response, StatusCode::NO_CONTENT);
            assert_eq!(passwords(&backends), ["new", "new"]);
            let phone = sign_in(&f, &f.user, "new").await.unwrap();
            assert_usable(&f, &backends, &phone, &[0, 1]).await;
        }
    }
}

#[tokio::test]
async fn change_whose_answer_was_lost_still_counts() {
    let f = Fixture::new().await;
    f.healthy().await;
    let backends = [
        serve(&f.upstreams[0], &[LOST]).await,
        serve(&f.upstreams[1], &[LOST]).await,
    ];
    let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
    assert_eq!(response, StatusCode::NO_CONTENT);
    assert_eq!(passwords(&backends), ["new", "new"]);
    assert_usable(&f, &backends, &f.user, &[0, 1]).await;
}

#[tokio::test]
async fn repeating_an_interrupted_change_reconnects_the_server() {
    for changed in [0, 1] {
        let f = Fixture::new().await;
        f.healthy().await;
        let backends = [
            serve(&f.upstreams[0], &[]).await,
            serve(&f.upstreams[1], &[]).await,
        ];
        // The proxy stopped before it could save what this server has now.
        backends[changed].lock().unwrap().password = "new".into();
        let phone = sign_in(&f, &f.user, "password").await.unwrap();
        assert_usable(&f, &backends, &phone, &[1 - changed]).await;

        let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
        assert_eq!(response, StatusCode::NO_CONTENT);
        assert_eq!(passwords(&backends), ["new", "new"]);
        assert_usable(&f, &backends, &phone, &[0, 1]).await;
    }
}

#[tokio::test]
async fn temporary_logins_end_even_if_a_server_is_down_at_first() {
    for answers in [&[] as &[Answer], &[REFUSE]] {
        let f = Fixture::new().await;
        f.healthy().await;
        let backends = [
            serve(&f.upstreams[0], &[]).await,
            serve(&f.upstreams[1], answers).await,
        ];
        for backend in &backends {
            backend.lock().unwrap().logout_status = 503;
        }
        status(change(&f, &f.user, "/Users/Password", "password")).await;
        // Only the temporary logins are left: the fixture's tokens are unknown.
        let left = || backends.each_ref().map(|b| b.lock().unwrap().tokens.len());
        assert_eq!(left(), [1, 1]);

        let authenticator = &f.state.mapping_authenticator;
        authenticator.drain_logouts().await.unwrap();
        assert_eq!(left(), [1, 1]);
        for backend in &backends {
            backend.lock().unwrap().logout_status = 204;
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while left() != [0, 0] {
                // The next attempt is due after a minute.
                sqlx::query(
                    "UPDATE pending_upstream_logouts SET next_attempt = 0 WHERE attempts > 0",
                )
                .execute(&f.pool)
                .await
                .unwrap();
                authenticator.drain_logouts().await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("a temporary login was left behind");
    }
}

#[tokio::test]
async fn other_users_of_the_same_backend_account_stay_connected() {
    let f = Fixture::new().await;
    f.healthy().await;
    let backends = [
        serve(&f.upstreams[0], &[]).await,
        serve(&f.upstreams[1], &[]).await,
    ];
    let service = &f.state.user_authorization;
    let carol = service.fixture_user("carol", &"password".into()).await;
    let carol = carol.unwrap();
    let shared = [server(&f, 0).await, server(&f, 1).await];
    let link = async |user: &LocalUser, index: usize, name: &str, password: &str| {
        let password = password.into();
        let id = service.add_server_mapping(&user.id, &shared[index], name, &password);
        id.await.unwrap()
    };
    link(&f.other, 0, "ALICE", "password").await;
    link(&f.other, 1, "alice", "outdated").await;
    // An old installation saved this one unencrypted.
    let id = link(&carol, 0, "alice", "password").await;
    service.make_legacy(id, "password").await;
    link(&carol, 1, "carol", "password").await;
    let untouched = [mapping(&f, &f.other, 1).await, mapping(&f, &carol, 1).await];

    let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
    assert_eq!(response, StatusCode::NO_CONTENT);
    for user in [&f.other, &carol] {
        let renamed = sign_in(&f, user, "new").await;
        assert_eq!(renamed.unwrap_err(), StatusCode::UNAUTHORIZED);
        let user = sign_in(&f, user, "password").await.unwrap();
        assert_usable(&f, &backends, &user, &[0]).await;
    }
    let after = [mapping(&f, &f.other, 1).await, mapping(&f, &carol, 1).await];
    for (before, after) in untouched.iter().zip(&after) {
        assert!(before.auth == after.auth);
    }
}

#[tokio::test]
async fn users_who_share_an_account_can_change_it_at_the_same_time() {
    let f = Fixture::new().await;
    f.healthy().await;
    let backends = [
        serve(&f.upstreams[0], SLOW).await,
        serve(&f.upstreams[1], SLOW).await,
    ];
    let mut shared = Vec::new();
    for index in 0..2 {
        let server = server(&f, index).await;
        let password = "password".into();
        let service = &f.state.user_authorization;
        let id = service.add_server_mapping(&f.other.id, &server, "alice", &password);
        shared.push(id.await.unwrap());
    }
    // Hold a lock until both wait, so that they would block each other if they
    // took the locks in different orders.
    let authenticator = &f.state.mapping_authenticator;
    let lock = authenticator.try_lock_mapping(shared[0]).await.unwrap();
    let release = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(lock);
    };
    let (current, new) = (Password::from("password"), Password::from("new"));
    let servers = &f.state.server_storage;
    let both = async {
        tokio::join!(
            authenticator.change_password(&f.user.id, servers, current.clone(), new.clone()),
            authenticator.change_password(&f.other.id, servers, current.clone(), new.clone()),
            release,
        )
    };
    let (first, second, ()) = tokio::time::timeout(Duration::from_secs(20), both)
        .await
        .expect("the changes wait for each other");
    // The later one finds the servers changed already.
    assert!(matches!((first, second), (Ok(true), Ok(true))));
    assert_eq!(passwords(&backends), ["new", "new"]);
    for user in [&f.user, &f.other] {
        let user = sign_in(&f, user, "new").await.unwrap();
        assert_usable(&f, &backends, &user, &[0, 1]).await;
    }
}

#[tokio::test]
async fn unavailable_server_stops_the_change_before_it_starts() {
    for available in [0, 1] {
        let f = Fixture::new().await;
        f.healthy().await;
        let backend = serve(&f.upstreams[available], &[]).await;
        let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
        assert_eq!(response, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(backend.lock().unwrap().password, "password");
        for upstream in &f.upstreams {
            assert_eq!(change_requests(upstream).await, 0);
        }
        assert!(sign_in(&f, &f.user, "password").await.is_ok());
    }
}

#[tokio::test]
async fn servers_with_their_own_credentials_stay_unchanged() {
    for quick_connect in [false, true] {
        let f = Fixture::new().await;
        f.healthy().await;
        let backend = serve(&f.upstreams[0], &[]).await;
        let service = &f.state.user_authorization;
        let own = server(&f, 1).await;
        if quick_connect {
            service
                .add_quick_connect_mapping(&f.user.id, &own, "alice", "remote", "token")
                .await
        } else {
            service
                .add_server_mapping(&f.user.id, &own, "alice", &"own".into())
                .await
        }
        .unwrap();
        let before = mapping(&f, &f.user, 1).await;
        let is_token = matches!(before.auth, MappingAuth::QuickConnect { .. });
        assert_eq!(is_token, quick_connect);

        let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
        assert_eq!(response, StatusCode::NO_CONTENT);
        assert_eq!(backend.lock().unwrap().password, "new");
        assert!(mapping(&f, &f.user, 1).await.auth == before.auth);
        assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn denied_changes_never_reach_a_server() {
    let f = Fixture::new().await;
    let service = &f.state.user_authorization;
    let (api_key, _) = service.create_api_key(&f.user, "app").await.unwrap();
    let mut key = f.user.clone();
    key.fixture_token = api_key.access_token;
    let other = format!("/Users/{}/Password", f.other.id);
    let other_query = format!("/Users/Password?userId={}", f.other.id);
    let reset = f
        .request(reqwest::Method::POST, "/Users/Password", &f.user, "tv")
        .json(&json!({"CurrentPw":"password","ResetPassword":true}));
    for request in [
        change(&f, &f.user, "/Users/Password", "wrong"),
        change(&f, &f.user, &other, "password"),
        change(&f, &f.user, &other_query, "password"),
        change(&f, &key, "/Users/Password", "password"),
        reset,
    ] {
        assert_eq!(status(request).await, StatusCode::FORBIDDEN);
    }
    // Not taken for a blank one.
    let missing = f
        .request(reqwest::Method::POST, "/Users/Password", &f.user, "tv")
        .json(&json!({"CurrentPw":"password"}));
    assert_eq!(status(missing).await, StatusCode::BAD_REQUEST);
    f.no_upstream_requests().await;
}

#[tokio::test]
async fn change_completes_after_the_client_disconnects() {
    let f = Fixture::new().await;
    f.healthy().await;
    serve(&f.upstreams[0], SLOW).await;
    serve(&f.upstreams[1], SLOW).await;
    let waiting = tokio::spawn(change(&f, &f.user, "/Users/Password", "password").send());
    tokio::time::timeout(Duration::from_secs(10), async {
        // Disconnect while the first server is still changing it.
        while change_requests(&f.upstreams[0]).await + change_requests(&f.upstreams[1]).await == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        waiting.abort();
        while sign_in(&f, &f.user, "new").await.is_err() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the change was abandoned");
}
