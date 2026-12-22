//! Password changes from Jellyfin clients, applied to every mapped server.
use super::*;
use crate::auth::service::LocalUser;
use std::{sync::Mutex, time::Duration};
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

/// A backend that accepts only its current password, like Jellyfin.
async fn serve(upstream: &MockServer, answer: Answer) -> Arc<Mutex<String>> {
    let password = Arc::new(Mutex::new("password".to_owned()));
    Mock::given(path("/System/Info/Public"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ServerName":"Backend"})))
        .mount(upstream)
        .await;
    Mock::given(path("/Sessions/Logout"))
        .respond_with(ResponseTemplate::new(204))
        .mount(upstream)
        .await;
    let current = password.clone();
    Mock::given(path("/Users/AuthenticateByName"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            if body["Pw"] != *current.lock().unwrap() {
                return ResponseTemplate::new(401);
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "User":{"Id":"remote","Name":"alice","ServerId":"backend","Policy":{"IsAdministrator":false,"SyncPlayAccess":"None"}},
                "AccessToken":uuid::Uuid::new_v4().to_string(),"ServerId":"backend",
                "SessionInfo":{"UserId":"remote","UserName":"alice","ServerId":"backend"}
            }))
        })
        .mount(upstream)
        .await;
    let current = password.clone();
    let failed = Mutex::new(false);
    Mock::given(path("/Users/Password"))
        .respond_with(move |request: &Request| {
            let body: Value = request.body_json().unwrap();
            let mut current = current.lock().unwrap();
            if body["CurrentPw"] != *current {
                return ResponseTemplate::new(403);
            }
            // Only the change itself fails, not the rollback after it.
            let fails =
                answer.status != 204 && !std::mem::replace(&mut *failed.lock().unwrap(), true);
            if !fails || answer.applies {
                *current = body["NewPw"].as_str().unwrap().to_owned();
            }
            ResponseTemplate::new(if fails { answer.status } else { 204 }).set_delay(answer.delay)
        })
        .mount(upstream)
        .await;
    password
}

fn change(f: &Fixture, user: &LocalUser, path: &str, current: &str) -> reqwest::RequestBuilder {
    f.request(reqwest::Method::POST, path, user, "tv")
        .json(&json!({"CurrentPw":current,"NewPw":"new"}))
}

async fn status(request: reqwest::RequestBuilder) -> StatusCode {
    request.send().await.unwrap().status()
}

async fn sign_in(f: &Fixture, password: &str) -> StatusCode {
    status(
        f.request(
            reqwest::Method::POST,
            "/Users/AuthenticateByName",
            &f.user,
            "phone",
        )
        .json(&json!({"Username":"alice","Pw":password})),
    )
    .await
}

async fn change_requests(upstream: &MockServer) -> usize {
    let requests = upstream.received_requests().await.unwrap();
    requests
        .iter()
        .filter(|request| request.url.path() == "/Users/Password")
        .count()
}

#[tokio::test]
async fn password_changes_on_every_server_and_locally() {
    for legacy_path in [false, true] {
        let f = Fixture::new().await;
        f.healthy().await;
        let passwords = [
            serve(&f.upstreams[0], ACCEPT).await,
            serve(&f.upstreams[1], ACCEPT).await,
        ];
        let id = uuid::Uuid::parse_str(&f.user.id).unwrap();
        let path = if legacy_path {
            format!("/Users/{id}/Password")
        } else {
            format!("/Users/Password?userId={id}")
        };
        let response = status(change(&f, &f.user, &path, "password")).await;
        assert_eq!(response, StatusCode::NO_CONTENT);
        for password in &passwords {
            assert_eq!(*password.lock().unwrap(), "new");
        }

        // The backends accept only the new password, so both the caller's
        // login and a new one need the updated mappings.
        f.request(reqwest::Method::GET, "/UserViews", &f.user, "tv")
            .send()
            .await
            .unwrap();
        let service = &f.state.user_authorization;
        let (user, credential) = service
            .resolve_credential(&f.user.fixture_token)
            .await
            .unwrap()
            .unwrap();
        let sessions = service.sessions_for_credential(&user.id, credential).await;
        assert_eq!(sessions.unwrap().len(), 2);
        assert_eq!(sign_in(&f, "password").await, StatusCode::UNAUTHORIZED);
        assert_eq!(sign_in(&f, "new").await, StatusCode::OK);
    }
}

#[tokio::test]
async fn failed_change_restores_the_password_everywhere() {
    let refused = Answer {
        status: 403,
        applies: false,
        ..ACCEPT
    };
    // For example a lost answer: the backend changed it but reports a failure.
    let lost = Answer {
        status: 500,
        ..ACCEPT
    };
    for (fails_first, answer) in [
        (true, refused),
        (false, refused),
        (true, lost),
        (false, lost),
    ] {
        let f = Fixture::new().await;
        f.healthy().await;
        // Servers are changed in the order of their URLs.
        let first = usize::from(f.upstreams[1].uri() < f.upstreams[0].uri());
        let failing = if fails_first { first } else { 1 - first };
        let mut answers = [ACCEPT, ACCEPT];
        answers[failing] = answer;
        let passwords = [
            serve(&f.upstreams[0], answers[0]).await,
            serve(&f.upstreams[1], answers[1]).await,
        ];
        let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
        assert_eq!(response, StatusCode::SERVICE_UNAVAILABLE);
        for password in &passwords {
            assert_eq!(*password.lock().unwrap(), "password");
        }
        // Changed and restored, or never touched.
        let expected = if fails_first { 0 } else { 2 };
        assert_eq!(change_requests(&f.upstreams[1 - failing]).await, expected);
        assert_eq!(sign_in(&f, "new").await, StatusCode::UNAUTHORIZED);
        assert_eq!(sign_in(&f, "password").await, StatusCode::OK);
    }
}

#[tokio::test]
async fn unavailable_server_stops_the_change_before_it_starts() {
    for available in [0, 1] {
        let f = Fixture::new().await;
        f.healthy().await;
        let password = serve(&f.upstreams[available], ACCEPT).await;
        let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
        assert_eq!(response, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(*password.lock().unwrap(), "password");
        for upstream in &f.upstreams {
            assert_eq!(change_requests(upstream).await, 0);
        }
        assert_eq!(sign_in(&f, "password").await, StatusCode::OK);
    }
}

#[tokio::test]
async fn servers_with_their_own_credentials_stay_unchanged() {
    for quick_connect in [false, true] {
        let f = Fixture::new().await;
        f.healthy().await;
        let password = serve(&f.upstreams[0], ACCEPT).await;
        let service = &f.state.user_authorization;
        let servers = f.state.server_storage.list_servers().await.unwrap();
        let own = servers
            .iter()
            .find(|server| server.url.as_str() == f.upstreams[1].uri())
            .unwrap();
        if quick_connect {
            service
                .add_quick_connect_mapping(
                    &f.user.id,
                    own,
                    "alice",
                    "remote",
                    "token",
                    &crate::domain::security::HashedPassword::from_password("key"),
                )
                .await
        } else {
            service
                .add_server_mapping(&f.user.id, own, "alice", &"own".into(), None)
                .await
        }
        .unwrap();
        let saved = |mappings: Vec<crate::auth::service::ServerMapping>| {
            mappings
                .into_iter()
                .find(|m| m.server_id == own.id)
                .unwrap()
        };
        let before = saved(service.list_server_mappings(&f.user.id).await.unwrap());

        let response = status(change(&f, &f.user, "/Users/Password", "password")).await;
        assert_eq!(response, StatusCode::NO_CONTENT);
        assert_eq!(*password.lock().unwrap(), "new");
        let after = saved(service.list_server_mappings(&f.user.id).await.unwrap());
        assert!(before.auth == after.auth);
        assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn denied_changes_never_reach_a_server() {
    let f = Fixture::new().await;
    let (api_key, _) = f
        .state
        .user_authorization
        .create_api_key(&f.user, "app")
        .await
        .unwrap();
    let mut key = f.user.clone();
    key.fixture_token = api_key.access_token;
    let other = format!("/Users/{}/Password", f.other.id);
    let reset = f
        .request(reqwest::Method::POST, "/Users/Password", &f.user, "tv")
        .json(&json!({"ResetPassword":true}));
    for request in [
        change(&f, &f.user, "/Users/Password", "wrong"),
        change(&f, &f.user, &other, "password"),
        change(&f, &key, "/Users/Password", "password"),
        reset,
    ] {
        assert_eq!(status(request).await, StatusCode::FORBIDDEN);
    }
    f.no_upstream_requests().await;
}

#[tokio::test]
async fn change_completes_after_the_client_disconnects() {
    let f = Fixture::new().await;
    f.healthy().await;
    let slow = Answer {
        delay: Duration::from_millis(500),
        ..ACCEPT
    };
    serve(&f.upstreams[0], slow).await;
    serve(&f.upstreams[1], slow).await;
    let waiting = tokio::spawn(change(&f, &f.user, "/Users/Password", "password").send());
    tokio::time::timeout(Duration::from_secs(10), async {
        // Disconnect while the first server is still changing it.
        while change_requests(&f.upstreams[0]).await + change_requests(&f.upstreams[1]).await == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        waiting.abort();
        while sign_in(&f, "new").await != StatusCode::OK {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the change was abandoned");
}
