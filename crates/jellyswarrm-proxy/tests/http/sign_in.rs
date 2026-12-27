//! Password sign-ins while a mapped server is slow or failing.
use super::*;
use crate::{
    auth::service::{CallerCredential, LocalUser},
    config::AppConfig,
};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};

/// Longer than the grace period for slow servers (3 s).
const SLOW: Duration = Duration::from_secs(5);
/// Long enough to tell a sign-in that waited for the server from one that did not.
const HANGING: Duration = Duration::from_secs(8);
const NOW: Duration = Duration::ZERO;

/// Arrival times of a backend's sign-in requests.
#[derive(Clone, Default)]
struct Logins(Arc<Mutex<Vec<Instant>>>);
impl Logins {
    fn arrivals(&self) -> Vec<Instant> {
        self.0.lock().unwrap().clone()
    }
    fn count(&self) -> usize {
        self.arrivals().len()
    }
}

/// Answer sign-ins with the status and delay chosen for each attempt, counted
/// from zero. Successful attempts issue `token-<attempt>`.
async fn answer_logins(
    backend: &MockServer,
    answer: impl Fn(usize) -> (u16, Duration) + Send + Sync + 'static,
) -> Logins {
    let logins = Logins::default();
    let seen = logins.clone();
    Mock::given(path("/Users/AuthenticateByName"))
        .respond_with(move |_: &wiremock::Request| {
            let attempt = {
                let mut arrivals = seen.0.lock().unwrap();
                arrivals.push(Instant::now());
                arrivals.len() - 1
            };
            let (status, delay) = answer(attempt);
            let response = ResponseTemplate::new(status).set_delay(delay);
            if status != 200 {
                return response;
            }
            response.set_body_json(json!({
                "User":{"Id":"remote","Name":"alice","ServerId":"backend","Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"}},
                "AccessToken":format!("token-{attempt}"),"ServerId":"backend",
                "SessionInfo":{"UserId":"remote","UserName":"alice","ServerId":"backend"}
            }))
        })
        .mount(backend)
        .await;
    logins
}

/// Run the health check with exactly these backends answering it.
async fn check_health(f: &Fixture, healthy: [bool; 2]) {
    let mut guards = Vec::new();
    for (backend, healthy) in f.upstreams.iter().zip(healthy) {
        if healthy {
            guards.push(
                Mock::given(path("/System/Info/Public"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(json!({"ServerName":"Backend"})),
                    )
                    .mount_as_scoped(backend)
                    .await,
            );
        }
    }
    f.state.server_storage.check_servers_health().await;
}

async fn try_sign_in(f: &Fixture, name: &str, device: &str) -> (reqwest::Response, Duration) {
    let start = Instant::now();
    let response = f
        .request(
            reqwest::Method::POST,
            "/Users/AuthenticateByName",
            &f.user,
            device,
        )
        .json(&json!({"Username":name,"Pw":"password"}))
        .send()
        .await
        .unwrap();
    (response, start.elapsed())
}

/// Sign in as alice. The returned user carries the new token.
async fn sign_in(f: &Fixture, device: &str) -> (LocalUser, Duration) {
    let (response, elapsed) = try_sign_in(f, "alice", device).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let mut user = f.user.clone();
    user.fixture_token = body["AccessToken"].as_str().unwrap().to_owned();
    (user, elapsed)
}

/// Indexes of the backends this login can use.
async fn bound(f: &Fixture, user: &LocalUser) -> Vec<usize> {
    let service = &f.state.user_authorization;
    let (_, credential) = service
        .resolve_credential(&user.fixture_token)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(credential, CallerCredential::Login(_)));
    let sessions = service
        .sessions(&user.id, Some(credential.login_id()))
        .await
        .unwrap();
    (0..f.upstreams.len())
        .filter(|index| {
            sessions
                .iter()
                .any(|(_, server)| server.url.as_str() == f.upstreams[*index].uri())
        })
        .collect()
}

async fn request_library(f: &Fixture, user: &LocalUser) {
    f.request(reqwest::Method::GET, "/UserViews", user, "new-tv")
        .send()
        .await
        .unwrap();
}

/// Wait until the login can use both backends, browsing like a client if asked.
async fn until_both_bound(f: &Fixture, user: &LocalUser, browse: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if browse {
                request_library(f, user).await;
            }
            if bound(f, user).await == [0, 1] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the second server was never bound");
}

#[tokio::test]
async fn slow_server_delays_sign_in_only_by_the_grace_period_and_joins_when_it_answers() {
    let f = Fixture::new().await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let slow = answer_logins(&f.upstreams[1], |_| (200, HANGING)).await;

    let (user, elapsed) = sign_in(&f, "new-tv").await;
    assert!(elapsed < HANGING, "waited {elapsed:?}");
    assert_eq!(bound(&f, &user).await, [0]);
    until_both_bound(&f, &user, false).await;
    assert_eq!(slow.count(), 1);
}

/// Without the mapping lock, the first library request would start a second
/// login on the slow server while the first one is still running.
#[tokio::test]
async fn library_request_waits_for_the_slow_login_instead_of_starting_another() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let slow = answer_logins(&f.upstreams[1], |attempt| {
        (200, if attempt == 0 { SLOW } else { NOW })
    })
    .await;

    let (user, _) = sign_in(&f, "new-tv").await;
    request_library(&f, &user).await;
    until_both_bound(&f, &user, false).await;
    request_library(&f, &user).await;
    assert_eq!(slow.count(), 1);
}

#[tokio::test]
async fn sign_in_does_not_wait_for_another_login_on_the_same_mapping() {
    let f = Fixture::new().await;
    for backend in &f.upstreams {
        answer_logins(backend, |_| (200, NOW)).await;
    }
    let mut locks = Vec::new();
    for mapping in f
        .state
        .user_authorization
        .list_server_mappings(&f.user.id)
        .await
        .unwrap()
    {
        let lock = f.state.mapping_authenticator.try_lock_mapping(mapping.id);
        locks.push(lock.await.unwrap());
    }
    let (user, _) = tokio::time::timeout(HANGING, sign_in(&f, "new-tv"))
        .await
        .expect("the sign-in waited for the mapping lock");
    assert_eq!(bound(&f, &user).await, [0, 1]);
}

/// Jellyfin replaces the token of a device that signs in again, so a late login
/// must not overtake a newer one from the same device.
#[tokio::test]
async fn preserved_device_signs_in_again_only_after_its_late_login_ended() {
    let f = Fixture::with_config(AppConfig {
        preserve_upstream_device_ids: true,
        ..Default::default()
    })
    .await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let slow = answer_logins(&f.upstreams[1], |attempt| {
        (200, if attempt == 0 { HANGING } else { NOW })
    })
    .await;

    let (_, elapsed) = sign_in(&f, "new-tv").await;
    assert!(elapsed < HANGING, "waited {elapsed:?}");
    let (user, _) = sign_in(&f, "new-tv").await;
    let arrivals = slow.arrivals();
    assert_eq!(arrivals.len(), 2);
    assert!(arrivals[1] - arrivals[0] >= HANGING);
    assert_eq!(bound(&f, &user).await, [0, 1]);
}

#[tokio::test]
async fn slow_server_gets_its_time_when_no_other_server_accepts() {
    let f = Fixture::new().await;
    answer_logins(&f.upstreams[0], |_| (401, NOW)).await;
    answer_logins(&f.upstreams[1], |_| (200, SLOW)).await;
    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [1]);
}

#[tokio::test]
async fn rejected_sign_in_fails_after_trying_every_server() {
    let f = Fixture::new().await;
    let mut logins = Vec::new();
    for backend in &f.upstreams {
        logins.push(answer_logins(backend, |_| (401, NOW)).await);
    }
    let (response, _) = try_sign_in(&f, "alice", "new-tv").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(logins.iter().all(|logins| logins.count() == 1));
}

#[tokio::test]
async fn a_wrong_local_password_never_reaches_a_server() {
    let f = Fixture::new().await;
    let logins = answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let users = &f.state.user_authorization;
    users.create_user("locked", &"other".into()).await.unwrap();
    users.create_user("open", &"".into()).await.unwrap();
    for name in ["locked", "open"] {
        let (response, _) = try_sign_in(&f, name, "new-tv").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{name}");
    }
    assert_eq!(logins.count(), 0);
}

#[tokio::test]
async fn first_sign_in_maps_a_slow_server_when_it_answers() {
    let f = Fixture::new().await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    answer_logins(&f.upstreams[1], |_| (200, HANGING)).await;
    let (response, elapsed) = try_sign_in(&f, "carol", "new-tv").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(elapsed < HANGING, "waited {elapsed:?}");
    let service = &f.state.user_authorization;
    let carol = service
        .get_user_by_username("carol")
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while service.list_server_mappings(&carol.id).await.unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the slow server was never mapped");
}

#[tokio::test]
async fn failed_server_is_bound_by_the_next_library_request() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let failing = answer_logins(&f.upstreams[1], |attempt| {
        (if attempt == 0 { 503 } else { 200 }, NOW)
    })
    .await;
    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [0]);
    until_both_bound(&f, &user, true).await;
    assert_eq!(failing.count(), 2);
}
