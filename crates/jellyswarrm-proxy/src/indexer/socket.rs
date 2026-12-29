//! One WebSocket connection to a backend, as one of its accounts. Jellyfin
//! tells each account what changed for it.
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use http::StatusCode;
use jellyswarrm_media::UserData;
use serde::Deserialize;
use tokio::time::timeout;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Error, Message},
};

use crate::{auth::service::AuthorizationSession, servers::Server};

const PING: Duration = Duration::from_secs(30);
const CONNECT_WITHIN: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
pub(super) enum Event {
    Connected,
    /// Changes may have been missed from now on.
    Disconnected,
    /// Why there is no connection, for administrators.
    Failed(String),
    /// `None` if the message could not be read.
    Library(Option<LibraryChange>),
    /// What the account may see, or how it groups its libraries.
    Permissions,
    /// The complete new watched state of items. Empty if it is unknown which.
    UserData(Vec<UserData>),
}

/// The items a `LibraryChanged` message names, by backend ID. Jellyfin leaves
/// out additions and updates the account cannot see.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(super) struct LibraryChange {
    #[serde(rename = "ItemsAdded")]
    pub(super) added: Vec<String>,
    #[serde(rename = "ItemsUpdated")]
    pub(super) updated: Vec<String>,
    #[serde(rename = "ItemsRemoved")]
    pub(super) removed: Vec<String>,
    /// The folders, seasons or shows that `added` went into.
    #[serde(rename = "FoldersAddedTo")]
    pub(super) parents: Vec<String>,
    /// The folders that `removed` was in.
    #[serde(rename = "FoldersRemovedFrom")]
    pub(super) emptied: Vec<String>,
    /// The libraries that items were added to or removed from.
    #[serde(rename = "CollectionFolders")]
    pub(super) libraries: Vec<String>,
}

impl Event {
    fn parse(text: &str) -> Option<Self> {
        #[derive(Deserialize)]
        struct Kind<'a> {
            #[serde(rename = "MessageType")]
            kind: &'a str,
        }
        #[derive(Deserialize)]
        struct Data<T> {
            #[serde(rename = "Data")]
            data: T,
        }
        #[derive(Deserialize)]
        struct UserDataChange {
            #[serde(rename = "UserDataList")]
            items: Vec<UserData>,
        }
        Some(match serde_json::from_str::<Kind>(text).ok()?.kind {
            "LibraryChanged" => {
                let message = serde_json::from_str(text);
                Self::Library(message.ok().map(|message: Data<_>| message.data))
            }
            "UserUpdated" | "UserDeleted" => Self::Permissions,
            "UserDataChanged" => {
                let message = serde_json::from_str(text);
                Self::UserData(message.map_or_else(
                    |_| Vec::new(),
                    |message: Data<UserDataChange>| message.data.items,
                ))
            }
            _ => return None,
        })
    }
}

/// Why a connection ended, or was never there.
pub(super) struct Failure {
    pub(super) reason: String,
    /// The backend refused to open one, which can mean that the session has ended.
    pub(super) refused: bool,
}

impl Failure {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            refused: false,
        }
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        let Error::Http(answer) = error else {
            return Self::new(error.to_string());
        };
        let status = answer.status();
        let reason = match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                format!("The server refused the WebSocket connection ({status})")
            }
            _ => format!(
                "The server answered \"{status}\" instead of opening a WebSocket. \
                 Check its reverse proxy, if it has one"
            ),
        };
        Self {
            reason,
            refused: status.is_client_error(),
        }
    }
}

/// Report what the backend sends until the connection ends. Returns why it did.
pub(super) async fn listen(
    server: &Server,
    session: &AuthorizationSession,
    mut report: impl FnMut(Event),
) -> Failure {
    let base = server.url.as_str().trim_end_matches('/');
    let url = format!("{base}/socket").replacen("http", "ws", 1);
    let mut request = match url.into_client_request() {
        Ok(request) => request,
        Err(error) => return error.into(),
    };
    let Some(auth) = super::authorization(session) else {
        return Failure::new("The login cannot be sent to the server");
    };
    request
        .headers_mut()
        .insert(http::header::AUTHORIZATION, auth);
    let mut socket = match timeout(CONNECT_WITHIN, connect_async(request)).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(error)) => return error.into(),
        Err(_) => {
            let seconds = CONNECT_WITHIN.as_secs();
            return Failure::new(format!("No WebSocket connection within {seconds} seconds"));
        }
    };
    report(Event::Connected);
    let mut heartbeat = tokio::time::interval(PING);
    let mut pong = Instant::now();
    let failure = loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                // Jellyfin drops a connection without application KeepAlive
                // messages, even while WebSocket pings succeed.
                if pong.elapsed() > PING * 3 ||
                    !matches!(timeout(PING, socket.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) ||
                    !matches!(timeout(PING, socket.send(Message::text(KEEP_ALIVE))).await, Ok(Ok(()))) {
                    break Failure::new("The server stopped answering on the WebSocket");
                }
            }
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    if let Some(period) = keep_alive_period(&text) {
                        // Answer at once, then at half the server's timeout.
                        heartbeat = tokio::time::interval_at(tokio::time::Instant::now(), period);
                    } else if let Some(event) = Event::parse(&text) {
                        report(event);
                    }
                }
                Some(Ok(Message::Pong(_))) => pong = Instant::now(),
                Some(Err(error)) => break error.into(),
                Some(Ok(Message::Close(_))) | None => {
                    break Failure::new("The server closed the WebSocket");
                }
                _ => {}
            }
        }
    };
    report(Event::Disconnected);
    failure
}

const KEEP_ALIVE: &str = r#"{"MessageType":"KeepAlive"}"#;

/// `ForceKeepAlive` carries the server's inactivity timeout in seconds.
/// Like Jellyfin Web, send KeepAlive at half that interval.
fn keep_alive_period(text: &str) -> Option<Duration> {
    #[derive(Deserialize)]
    struct ForceKeepAlive<'a> {
        #[serde(rename = "MessageType")]
        kind: &'a str,
        #[serde(rename = "Data")]
        timeout: Option<u64>,
    }
    let message = serde_json::from_str::<ForceKeepAlive>(text).ok()?;
    (message.kind == "ForceKeepAlive").then(|| {
        message
            .timeout
            .map_or(PING, |seconds| {
                Duration::from_millis(seconds.saturating_mul(500))
            })
            .clamp(Duration::from_secs(1), PING)
    })
}

#[cfg(test)]
mod tests {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    use super::*;

    #[test]
    fn events_name_what_changed() {
        let event = |text| Event::parse(text);
        let ids = |ids: &[&str]| ids.iter().map(ToString::to_string).collect();
        assert_eq!(
            event(
                r#"{"MessageType":"LibraryChanged","Data":{"ItemsAdded":["new"],"ItemsUpdated":["show"],
                "ItemsRemoved":["old"],"FoldersAddedTo":["season"],"FoldersRemovedFrom":["show"],"CollectionFolders":["library"],"IsEmpty":false}}"#
            ),
            Some(Event::Library(Some(LibraryChange {
                added: ids(&["new"]),
                updated: ids(&["show"]),
                removed: ids(&["old"]),
                parents: ids(&["season"]),
                emptied: ids(&["show"]),
                libraries: ids(&["library"]),
            })))
        );
        // An unreadable message must not hide that something changed.
        assert_eq!(
            event(r#"{"MessageType":"LibraryChanged","Data":null}"#),
            Some(Event::Library(None))
        );
        assert_eq!(
            event(r#"{"MessageType":"UserUpdated","Data":{}}"#),
            Some(Event::Permissions)
        );
        assert_eq!(event(r#"{"MessageType":"Sessions","Data":[]}"#), None);
        assert_eq!(event("not json"), None);
        let Some(Event::UserData(items)) = event(
            r#"{"MessageType":"UserDataChanged","Data":{"UserId":"alice","UserDataList":[
                {"ItemId":"movie","Key":"tt1","PlaybackPositionTicks":5,"PlayCount":1,"IsFavorite":true,"Played":false}]}}"#,
        ) else {
            panic!("user data expected");
        };
        assert_eq!(items[0].item_id.as_deref(), Some("movie"));
        assert!(items[0].is_favorite);
    }

    #[test]
    fn keep_alive_follows_half_the_server_timeout() {
        let period = |text| keep_alive_period(text);
        assert_eq!(
            period(r#"{"MessageType":"ForceKeepAlive","Data":60}"#),
            Some(PING)
        );
        assert_eq!(
            period(r#"{"MessageType":"ForceKeepAlive","Data":10}"#),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            period(r#"{"MessageType":"ForceKeepAlive","Data":0}"#),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            period(r#"{"MessageType":"ForceKeepAlive","Data":18446744073709551615}"#),
            Some(PING)
        );
        assert_eq!(period(r#"{"MessageType":"KeepAlive"}"#), None);
        assert_eq!(period("not json"), None);
    }

    #[tokio::test]
    async fn a_listener_signs_in_keeps_the_stream_alive_and_reports_its_end() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut server = crate::test_support::server(1);
        let url = format!("http://{}/jellyfin", listener.local_addr().unwrap());
        server.url = crate::servers::url::ServerUrl::parse(&url).unwrap();
        let (session, _) = crate::test_support::session_on(&server);
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            listen(&server, &session, |event| sender.send(event).unwrap()).await;
        });
        let (connection, _) = listener.accept().await.unwrap();
        #[expect(
            clippy::result_large_err,
            reason = "tungstenite fixes the handshake callback error type"
        )]
        let check = |request: &Request, response: Response| {
            assert_eq!(request.uri().path(), "/jellyfin/socket");
            let auth = request.headers()["authorization"].to_str().unwrap();
            assert!(auth.contains("backend-token"));
            Ok(response)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(connection, check)
            .await
            .unwrap();
        async fn next_keep_alive(
            ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        ) -> String {
            timeout(Duration::from_secs(3), async {
                loop {
                    if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
                        return text.to_string();
                    }
                }
            })
            .await
            .unwrap()
        }
        assert_eq!(events.recv().await, Some(Event::Connected));
        // The first heartbeat announces the client before any request.
        assert_eq!(next_keep_alive(&mut ws).await, KEEP_ALIVE);
        ws.send(Message::text(
            r#"{"MessageType":"ForceKeepAlive","Data":2}"#,
        ))
        .await
        .unwrap();
        // Answered immediately, then again within the shortened interval.
        assert_eq!(next_keep_alive(&mut ws).await, KEEP_ALIVE);
        let started = Instant::now();
        assert_eq!(next_keep_alive(&mut ws).await, KEEP_ALIVE);
        assert!(started.elapsed() < Duration::from_secs(2));
        ws.send(Message::text(r#"{"MessageType":"UserUpdated"}"#))
            .await
            .unwrap();
        assert_eq!(events.recv().await, Some(Event::Permissions));
        ws.close(None).await.unwrap();
        assert_eq!(events.recv().await, Some(Event::Disconnected));
        task.await.unwrap();
    }
}
