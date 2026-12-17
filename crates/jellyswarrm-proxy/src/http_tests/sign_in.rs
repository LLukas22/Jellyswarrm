//! Password sign-ins while a mapped server is offline, slow or failing.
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
        .sessions_for_credential(&user.id, credential)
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

/// Browse like a client would until the login can use both backends.
async fn browse_until_both_bound(f: &Fixture, user: &LocalUser) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            request_library(f, user).await;
            if bound(f, user).await == [0, 1] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the second server was never bound");
}

/// Pause automatic sign-in on the second server, as after a rejected password.
async fn pause_second_mapping(f: &Fixture) {
    let _changed = crate::auth::service::AuthChange;
    let updated = sqlx::query(
        "UPDATE server_mappings SET key_password_rejected=TRUE WHERE user_id=? AND server_url=?",
    )
    .bind(&f.user.id)
    .bind(f.upstreams[1].uri())
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
}

async fn second_mapping_paused(f: &Fixture) -> bool {
    sqlx::query_scalar(
        "SELECT key_password_rejected FROM server_mappings WHERE user_id=? AND server_url=?",
    )
    .bind(&f.user.id)
    .bind(f.upstreams[1].uri())
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn offline_server_is_not_contacted() {
    let f = Fixture::new().await;
    check_health(&f, [true, false]).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let offline = answer_logins(&f.upstreams[1], |_| (200, HANGING)).await;

    let (user, elapsed) = sign_in(&f, "new-tv").await;
    assert!(elapsed < HANGING, "waited {elapsed:?}");
    assert_eq!(offline.count(), 0);
    assert_eq!(bound(&f, &user).await, [0]);
}

#[tokio::test]
async fn hanging_server_delays_only_by_the_grace_period_and_its_late_token_is_retired() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    answer_logins(&f.upstreams[1], |_| (200, HANGING)).await;

    let (user, elapsed) = sign_in(&f, "new-tv").await;
    assert!(elapsed < HANGING, "waited {elapsed:?}");
    assert_eq!(bound(&f, &user).await, [0]);

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            f.state.mapping_authenticator.drain_logouts().await.unwrap();
            let requests = f.upstreams[1].received_requests().await.unwrap();
            if requests.iter().any(|request| {
                request.url.path() == "/Sessions/Logout"
                    && request.headers["authorization"]
                        .to_str()
                        .unwrap()
                        .contains("token-0")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the late token was never logged out");
}

/// Without the mapping lock, the first library request would start a second
/// login inside the same stall, and its failure would block the server for ten
/// minutes.
#[tokio::test]
async fn automatic_login_waits_for_a_late_attempt_instead_of_failing_in_the_same_stall() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let start = Instant::now();
    let stalled = answer_logins(&f.upstreams[1], move |_| {
        if start.elapsed() < SLOW {
            (503, HANGING)
        } else {
            (200, NOW)
        }
    })
    .await;

    let (user, elapsed) = sign_in(&f, "new-tv").await;
    assert!(elapsed < HANGING, "waited {elapsed:?}");
    browse_until_both_bound(&f, &user).await;
    let arrivals = stalled.arrivals();
    assert_eq!(arrivals.len(), 2);
    assert!(arrivals[1] - arrivals[0] >= HANGING);
}

#[tokio::test]
async fn sign_in_does_not_wait_for_another_login_on_the_same_mapping() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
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

#[tokio::test]
async fn paused_mapping_resumes_after_a_slow_answer() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    pause_second_mapping(&f).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    answer_logins(&f.upstreams[1], |attempt| {
        (200, if attempt == 0 { HANGING } else { NOW })
    })
    .await;

    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [0]);
    browse_until_both_bound(&f, &user).await;
}

#[tokio::test]
async fn paused_mapping_resumes_after_its_server_was_marked_offline() {
    let f = Fixture::new().await;
    check_health(&f, [true, false]).await;
    pause_second_mapping(&f).await;
    for backend in &f.upstreams {
        answer_logins(backend, |_| (200, NOW)).await;
    }

    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [0]);
    check_health(&f, [true, true]).await;
    browse_until_both_bound(&f, &user).await;
}

#[tokio::test]
async fn paused_mapping_resumes_after_a_server_error() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    pause_second_mapping(&f).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    answer_logins(&f.upstreams[1], |attempt| {
        (if attempt == 0 { 503 } else { 200 }, NOW)
    })
    .await;

    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [0]);
    browse_until_both_bound(&f, &user).await;
}

#[tokio::test]
async fn mapping_stays_paused_when_the_sign_in_is_rejected_again() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    pause_second_mapping(&f).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let rejecting = answer_logins(&f.upstreams[1], |_| (401, NOW)).await;

    let (user, _) = sign_in(&f, "new-tv").await;
    assert!(second_mapping_paused(&f).await);
    request_library(&f, &user).await;
    assert_eq!(rejecting.count(), 1);
    assert_eq!(bound(&f, &user).await, [0]);
}

#[tokio::test]
async fn skipped_server_with_a_wrong_saved_password_gets_one_new_attempt() {
    let f = Fixture::new().await;
    check_health(&f, [true, false]).await;
    pause_second_mapping(&f).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let rejecting = answer_logins(&f.upstreams[1], |_| (401, NOW)).await;

    let (user, _) = sign_in(&f, "new-tv").await;
    assert!(!second_mapping_paused(&f).await);
    check_health(&f, [true, true]).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !second_mapping_paused(&f).await {
            request_library(&f, &user).await;
        }
    })
    .await
    .expect("the rejection was never recorded");
    request_library(&f, &user).await;
    assert_eq!(rejecting.count(), 1);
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
    check_health(&f, [true, true]).await;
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
    check_health(&f, [true, true]).await;
    answer_logins(&f.upstreams[0], |_| (401, NOW)).await;
    answer_logins(&f.upstreams[1], |_| (200, SLOW)).await;
    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [1]);
}

#[tokio::test]
async fn server_marked_offline_is_tried_when_no_healthy_server_accepts() {
    let f = Fixture::new().await;
    check_health(&f, [true, false]).await;
    answer_logins(&f.upstreams[0], |_| (401, NOW)).await;
    answer_logins(&f.upstreams[1], |_| (200, NOW)).await;
    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [1]);
}

#[tokio::test]
async fn every_server_is_tried_before_the_first_health_check() {
    let f = Fixture::new().await;
    for backend in &f.upstreams {
        answer_logins(backend, |_| (200, NOW)).await;
    }
    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [0, 1]);
}

#[tokio::test]
async fn rejected_sign_in_fails_after_trying_every_server() {
    let f = Fixture::new().await;
    check_health(&f, [true, false]).await;
    let mut logins = Vec::new();
    for backend in &f.upstreams {
        logins.push(answer_logins(backend, |_| (401, NOW)).await);
    }
    let (response, _) = try_sign_in(&f, "alice", "new-tv").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(logins.iter().all(|logins| logins.count() == 1));
}

/// Mappings are only created here, so a new user waits for every server.
#[tokio::test]
async fn first_sign_in_maps_a_slow_server() {
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    answer_logins(&f.upstreams[1], |_| (200, SLOW)).await;
    let (response, _) = try_sign_in(&f, "carol", "new-tv").await;
    assert_eq!(response.status(), StatusCode::OK);
    let service = &f.state.user_authorization;
    let carol = service
        .get_user_by_username("carol")
        .await
        .unwrap()
        .unwrap();
    let mappings = service.list_server_mappings(&carol.id).await.unwrap();
    assert_eq!(mappings.len(), 2);
}

#[tokio::test]
async fn failed_server_is_bound_by_the_next_library_request() {
    check_failed_server_is_bound_later(false).await;
}

#[tokio::test]
async fn failed_server_with_a_legacy_mapping_is_bound_by_the_next_library_request() {
    check_failed_server_is_bound_later(true).await;
}

async fn check_failed_server_is_bound_later(legacy: bool) {
    use crate::domain::security::{encrypt_password, HashedPassword};
    let f = Fixture::new().await;
    check_health(&f, [true, true]).await;
    if legacy {
        // Historic mappings used the raw local password as key material.
        let _changed = crate::auth::service::AuthChange;
        let encrypted = encrypt_password(
            &"password".into(),
            &HashedPassword::from_hashed("password".into()),
        )
        .unwrap();
        sqlx::query(
            "UPDATE server_mappings SET mapped_password=?, credential_format='legacy'
             WHERE user_id=? AND server_url=?",
        )
        .bind(encrypted.as_str())
        .bind(&f.user.id)
        .bind(f.upstreams[1].uri())
        .execute(&f.pool)
        .await
        .unwrap();
    }
    answer_logins(&f.upstreams[0], |_| (200, NOW)).await;
    let failing = answer_logins(&f.upstreams[1], |attempt| {
        (if attempt == 0 { 503 } else { 200 }, NOW)
    })
    .await;
    let (user, _) = sign_in(&f, "new-tv").await;
    assert_eq!(bound(&f, &user).await, [0]);
    browse_until_both_bound(&f, &user).await;
    assert_eq!(failing.count(), 2);
}
