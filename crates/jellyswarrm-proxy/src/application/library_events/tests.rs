//! A backend WebSocket that sends `LibraryChanged`, a user with one connected client
//! session: the client receives the change with virtual ids.
#![allow(
    clippy::result_large_err,
    reason = "tungstenite's handshake callback type"
)]
use super::*;
use crate::{
    auth::service::LocalUser,
    config::AppConfig,
    persistence::MIGRATOR,
    protocol::{authorization::Authorization, device::Device},
    test_support::MediaFixture,
};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

struct Setup {
    fixture: MediaFixture,
    user: LocalUser,
    server: Server,
    backend_messages: mpsc::Sender<String>,
    backend_auth: mpsc::Receiver<String>,
    backend_closed: mpsc::Receiver<()>,
}

/// A fake Jellyfin: accepts one socket at a time, reports the Authorization header it
/// got, sends whatever the test queues, reports when the proxy closes the socket.
async fn backend() -> (
    String,
    mpsc::Sender<String>,
    mpsc::Receiver<String>,
    mpsc::Receiver<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (to_backend, mut queued) = mpsc::channel::<String>(8);
    let (auth_tx, auth_rx) = mpsc::channel(8);
    let (closed_tx, closed_rx) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let auth_tx = auth_tx.clone();
            let socket = tokio_tungstenite::accept_hdr_async(
                stream,
                move |request: &Request, response: Response| {
                    let header = request
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let _ = auth_tx.try_send(format!("{}|{header}", request.uri()));
                    Ok(response)
                },
            )
            .await
            .unwrap();
            let (mut outgoing, mut incoming) = socket.split();
            loop {
                tokio::select! {
                    text = queued.recv() => {
                        let Some(text) = text else { return; };
                        outgoing.send(Message::Text(text.into())).await.unwrap();
                    }
                    message = incoming.next() => {
                        if !matches!(message, Some(Ok(_))) { let _ = closed_tx.send(()).await; break; }
                    }
                }
            }
        }
    });
    (url, to_backend, auth_rx, closed_rx)
}

async fn setup() -> Setup {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    MIGRATOR.run(&pool).await.unwrap();
    let fixture = MediaFixture::new(pool, AppConfig::default());
    let user = fixture
        .user_authorization
        .create_user("alice", &"password".into())
        .await
        .unwrap();
    let (url, backend_messages, backend_auth, backend_closed) = backend().await;
    let id = fixture
        .server_storage
        .add_server("Morlupo", &url, 100)
        .await
        .unwrap();
    let server = fixture
        .server_storage
        .get_server_by_id(id)
        .await
        .unwrap()
        .unwrap();
    fixture
        .user_authorization
        .add_server_mapping(&user.id, &server, "alice", &"password".into(), None)
        .await
        .unwrap();
    fixture
        .user_authorization
        .store_authorization_session(
            &user.id,
            &server,
            &Authorization {
                client: "Test".into(),
                device: "Device tv".into(),
                device_id: "tv".into(),
                version: "1".into(),
                token: None,
            },
            "backend-token".into(),
            "backend-user".into(),
            None,
        )
        .await
        .unwrap();
    Setup {
        fixture,
        user,
        server,
        backend_messages,
        backend_auth,
        backend_closed,
    }
}

fn events(fixture: &MediaFixture) -> LibraryEvents {
    LibraryEvents::new(
        fixture.user_authorization.clone(),
        fixture.media_storage.clone(),
        fixture.virtual_library_service.clone(),
        fixture.client_sessions.clone(),
    )
    .with_linger(Duration::from_millis(100))
}

/// A connected client session of the user; returns what its socket would receive.
async fn client(fixture: &MediaFixture, user: &LocalUser) -> mpsc::Receiver<String> {
    let device = Device {
        client: "Jellyfin Web".into(),
        device: "TV".into(),
        device_id: "tv".into(),
        version: "1".into(),
    };
    let id = fixture
        .client_sessions
        .ensure(user, "client-token", Some(&device))
        .await;
    let (tx, rx) = mpsc::channel(8);
    fixture.client_sessions.connections.register(id, tx);
    rx
}

async fn next(rx: &mut mpsc::Receiver<String>) -> Value {
    let text = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn backend_library_changes_reach_the_users_clients_with_virtual_ids() {
    let mut s = setup().await;
    let removed = s
        .fixture
        .media_storage
        .get_or_create_media_mapping(&"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), &s.server)
        .await
        .unwrap();
    let library = s
        .fixture
        .media_storage
        .get_or_create_media_mapping(&"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(), &s.server)
        .await
        .unwrap();
    let mut received = client(&s.fixture, &s.user).await;
    let events = events(&s.fixture);
    let _guard = events.watch(s.user.id.as_str()).await;

    // the socket uses the session's token and the device it was issued to (the proxy's own id): nothing new
    let auth = tokio::time::timeout(Duration::from_secs(5), s.backend_auth.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        auth.starts_with("/socket|"),
        "no token in the address: {auth}"
    );
    assert!(auth.contains("Token=\"backend-token\""), "{auth}");
    let token_device =
        crate::auth::mapping_authentication::backend_device_id(&s.server, "alice", "tv");
    assert!(
        auth.contains(&format!("DeviceId=\"{token_device}\"")),
        "the device the token was issued to: {auth}"
    );

    s.backend_messages
        .send(json!({"MessageType": "Sessions", "Data": []}).to_string())
        .await
        .unwrap();
    s.backend_messages
        .send(
            json!({"MessageType": "LibraryChanged", "Data": {
                "ItemsRemoved": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "cccccccccccccccccccccccccccccccc"],
                "ItemsAdded": [], "ItemsUpdated": [],
                "FoldersRemovedFrom": ["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"],
                "FoldersAddedTo": [],
                "CollectionFolders": ["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"],
                "IsEmpty": false
            }})
            .to_string(),
        )
        .await
        .unwrap();

    // only LibraryChanged is forwarded ("Sessions" from the backend is not)
    let message = next(&mut received).await;
    assert_eq!(message["MessageType"], "LibraryChanged");
    let data = &message["Data"];
    // the never-mapped removed item ("ccc…") was never shown to a client: dropped
    assert_eq!(
        data["ItemsRemoved"],
        json!([removed.virtual_media_id.as_str()])
    );
    assert_eq!(
        data["FoldersRemovedFrom"],
        json!([library.virtual_media_id.as_str()])
    );
    assert_eq!(
        data["CollectionFolders"],
        json!([library.virtual_media_id.as_str()])
    );
    assert_eq!(data["IsEmpty"], json!(false));
    assert!(
        !data.to_string().contains("aaaaaaaa"),
        "no backend id leaks: {data}"
    );
}

#[tokio::test]
async fn added_items_get_a_virtual_id_and_folder_only_changes_are_not_sent() {
    let s = setup().await;
    let events = events(&s.fixture);
    let added = events
        .translate(
            s.user.id.as_str(),
            &s.server,
            &json!({"ItemsAdded": ["dddddddddddddddddddddddddddddddd"], "CollectionFolders": []}),
        )
        .await
        .unwrap();
    let virtual_id = added["ItemsAdded"][0].as_str().unwrap();
    let mapping = s
        .fixture
        .media_storage
        .get_media_mapping_by_virtual(&virtual_id.into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        mapping.original_media_id.as_str(),
        "dddddddddddddddddddddddddddddddd"
    );
    // nothing a list shows changed: no message
    assert!(events
        .translate(
            s.user.id.as_str(),
            &s.server,
            &json!({"ItemsRemoved": ["eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"], "CollectionFolders": ["ffffffffffffffffffffffffffffffff"]}),
        )
        .await
        .is_none());
}

#[tokio::test]
async fn backend_socket_closes_after_the_users_last_client_socket() {
    let mut s = setup().await;
    let events = events(&s.fixture);
    let first = events.watch(s.user.id.as_str()).await;
    let second = events.watch(s.user.id.as_str()).await;
    tokio::time::timeout(Duration::from_secs(5), s.backend_auth.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        events.relay_count(s.user.id.as_str()),
        1,
        "one backend socket per server"
    );
    drop(first);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        events.relay_count(s.user.id.as_str()),
        1,
        "another client socket is open"
    );
    drop(second);
    tokio::time::timeout(Duration::from_secs(5), s.backend_closed.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(events.relay_count(s.user.id.as_str()), 0);
}

#[tokio::test]
async fn a_backend_library_is_also_named_as_the_virtual_library_that_contains_it() {
    let s = setup().await;
    let group = s
        .fixture
        .virtual_library_service
        .create_group("Film")
        .await
        .unwrap();
    s.fixture
        .virtual_library_service
        .add_member(
            &group.virtual_id,
            s.server.id,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "Film",
            "movies",
        )
        .await
        .unwrap();
    let data = events(&s.fixture)
        .translate(
            s.user.id.as_str(),
            &s.server,
            &json!({"ItemsAdded": ["dddddddddddddddddddddddddddddddd"], "CollectionFolders": ["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]}),
        )
        .await
        .unwrap();
    let folders: Vec<&str> = data["CollectionFolders"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(folders.contains(&group.virtual_id.as_str()), "{folders:?}");
    assert_eq!(
        folders.len(),
        2,
        "the group and the library's own virtual id: {folders:?}"
    );
}

#[tokio::test]
async fn user_data_changes_reach_the_clients_as_the_proxy_user() {
    let mut s = setup().await;
    let watched = s
        .fixture
        .media_storage
        .get_or_create_media_mapping(&"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), &s.server)
        .await
        .unwrap();
    let mut received = client(&s.fixture, &s.user).await;
    let events = events(&s.fixture);
    let _guard = events.watch(s.user.id.as_str()).await;
    tokio::time::timeout(Duration::from_secs(5), s.backend_auth.recv())
        .await
        .unwrap()
        .unwrap();
    s.backend_messages
        .send(
            json!({"MessageType": "UserDataChanged", "Data": {
                "UserId": "backend-user",
                "UserDataList": [
                    {"ItemId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "Played": true, "PlaybackPositionTicks": 0, "IsFavorite": false, "Key": "tt123"},
                    {"ItemId": "cccccccccccccccccccccccccccccccc", "Played": true}
                ]
            }})
            .to_string(),
        )
        .await
        .unwrap();
    let message = next(&mut received).await;
    assert_eq!(message["MessageType"], "UserDataChanged");
    assert_eq!(message["Data"]["UserId"], json!(s.user.id.as_str()));
    let list = message["Data"]["UserDataList"].as_array().unwrap();
    assert_eq!(list.len(), 1, "the never-mapped item is dropped: {list:?}");
    assert_eq!(list[0]["ItemId"], json!(watched.virtual_media_id.as_str()));
    assert_eq!(list[0]["Played"], json!(true));
    assert!(!message.to_string().contains("backend-user"));
}
