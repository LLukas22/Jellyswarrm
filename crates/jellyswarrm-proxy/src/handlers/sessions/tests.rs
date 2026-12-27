//! Session operations on real services, without a router.
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::{
    auth::models::LocalUser,
    client_sessions::SessionCaller,
    config::AppConfig,
    error::ApplicationError,
    handlers::sessions::operations::*,
    persistence::MIGRATOR,
    protocol::{caller::Device, models::Capabilities},
    request::caller::Caller,
    test_support::MediaFixture,
};

struct Fixture {
    pool: sqlx::SqlitePool,
    state: MediaFixture,
}

impl Fixture {
    async fn new() -> Self {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let state = MediaFixture::new(pool.clone(), AppConfig::default());
        Self { pool, state }
    }

    async fn user(&self) -> LocalUser {
        self.state
            .user_authorization
            .fixture_user("Alice", &"".into())
            .await
            .unwrap()
    }

    async fn connect(
        &self,
        user: LocalUser,
        token: &str,
    ) -> (SessionCaller, mpsc::Receiver<String>) {
        let id = self.state.client_sessions.ensure(&user, token, None).await;
        let context = SessionCaller {
            login_token: None,
            user,
            session_id: id,
        };
        self.state
            .client_sessions
            .capabilities(&context.session_id, capabilities())
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        self.state
            .syncplay
            .register_websocket(context.session_id.clone(), tx)
            .await;
        rx.recv().await.unwrap(); // ForceKeepAlive is the connection handshake.
        (context, rx)
    }
}

fn capabilities() -> Capabilities {
    Capabilities {
        supports_media_control: true,
        supported_commands: vec!["SetVolume".into(), "SetRepeatMode".into()],
        ..Default::default()
    }
}

fn hint() -> Device {
    Device {
        client: "Browser".into(),
        device: "TV".into(),
        device_id: "cookie-device".into(),
        version: "1".into(),
    }
}

#[tokio::test]
async fn a_device_hint_names_the_session_but_is_never_a_credential() {
    let f = Fixture::new().await;
    let user = f.user().await;
    let caller = |query: String| {
        let uri = format!("/socket?{query}").parse().unwrap();
        let authorization = f.state.user_authorization.clone();
        async move {
            Caller::identify(&http::HeaderMap::new(), &uri, &authorization)
                .await
                .unwrap()
        }
    };
    assert!(matches!(
        session_caller(&f.state, caller(String::new()).await, Some(hint())).await,
        Err(ApplicationError::Unauthenticated(_))
    ));
    let token = &user.fixture_token;
    for (query, device) in [
        (format!("api_key={token}"), "cookie-device"),
        (format!("api_key={token}&deviceId=explicit"), "explicit"),
    ] {
        let context = session_caller(&f.state, caller(query).await, Some(hint()))
            .await
            .unwrap();
        let session = f
            .state
            .client_sessions
            .get(&context.session_id)
            .await
            .unwrap();
        assert_eq!(session.device.device_id, device);
    }

    let (key, _) = f
        .state
        .user_authorization
        .create_api_key(&user, "reader")
        .await
        .unwrap();
    let reader = caller(format!("api_key={}", key.access_token)).await;
    assert!(reader.is_read_only());
    assert!(session_caller(&f.state, reader, None).await.is_ok());
}

#[tokio::test]
async fn discovery_removes_invalid_credentials_and_their_group_membership() {
    let f = Fixture::new().await;
    let user = f.user().await;
    let (revoked, mut rx) = f.connect(user.clone(), &user.fixture_token).await;
    f.state
        .user_authorization
        .revoke_login(&user.fixture_token)
        .await
        .unwrap();
    assert!(f
        .state
        .syncplay
        .create_group(&revoked, "Group".into())
        .await
        .is_some());
    assert!(f.state.syncplay.is_group_member(&revoked.session_id).await);
    let snapshots = snapshots(&f.state, &user.id).await.unwrap();
    assert!(snapshots.is_empty());
    assert!(f
        .state
        .client_sessions
        .get(&revoked.session_id)
        .await
        .is_none());
    assert!(!f.state.syncplay.is_group_member(&revoked.session_id).await);
    while rx.recv().await.is_some() {}
    assert!(!f
        .state
        .client_sessions
        .connections
        .is_connected(&revoked.session_id));
}

#[tokio::test]
async fn command_commit_rechecks_capabilities_and_group_membership_without_an_http_adapter() {
    let f = Fixture::new().await;
    let user = f.user().await;
    let (caller, mut rx) = f.connect(user.clone(), &user.fixture_token).await;
    assert!(target(&f.state, &caller, &caller.session_id).await.is_ok());
    f.state
        .client_sessions
        .capabilities(&caller.session_id, Capabilities::default())
        .await
        .unwrap();
    assert!(matches!(
        send(
            &f.state,
            &caller,
            &caller.session_id,
            "Playstate",
            &json!({"Command":"Pause"})
        )
        .await,
        Err(ApplicationError::Conflict(_))
    ));
    assert!(rx.try_recv().is_err());
    f.state
        .client_sessions
        .capabilities(&caller.session_id, capabilities())
        .await
        .unwrap();
    f.state
        .syncplay
        .create_group(&caller, "Group".into())
        .await
        .unwrap();
    while rx.try_recv().is_ok() {}
    for (message_type, data) in [
        ("Playstate", json!({"Command":"Pause"})),
        ("GeneralCommand", json!({"Name":"SetRepeatMode"})),
    ] {
        assert!(matches!(
            send(&f.state, &caller, &caller.session_id, message_type, &data).await,
            Err(ApplicationError::Conflict(_))
        ));
    }
    assert!(rx.try_recv().is_err());
    send(
        &f.state,
        &caller,
        &caller.session_id,
        "GeneralCommand",
        &json!({"Name":"SetVolume"}),
    )
    .await
    .unwrap();
    let message: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
    assert_eq!(message["Data"]["Name"], "SetVolume");
    logout(&f.state, &caller).await.unwrap();
    assert!(!f.state.syncplay.is_group_member(&caller.session_id).await);
    assert!(f
        .state
        .client_sessions
        .get(&caller.session_id)
        .await
        .is_none());
}

#[tokio::test]
async fn credential_lookup_failures_keep_storage_causes() {
    let f = Fixture::new().await;
    let user = f.user().await;
    let (caller, _rx) = f.connect(user.clone(), &user.fixture_token).await;
    f.pool.close().await;
    let error = match target(&f.state, &caller, &caller.session_id).await {
        Ok(_) => panic!("closed credential storage must fail"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        ApplicationError::Storage(sqlx::Error::PoolClosed)
    ));
    assert!(std::error::Error::source(&error)
        .unwrap()
        .is::<sqlx::Error>());
}
