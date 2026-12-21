//! Forward the backends' library and user data notifications to the user's connected clients.
//!
//! Jellyfin clients refresh their lists when the server sends `LibraryChanged` over the
//! WebSocket. The proxy's WebSocket is its own (client sessions, SyncPlay), so without
//! this the clients never heard of an added or deleted item until they reloaded.
//!
//! While a user has at least one client WebSocket open (`watch` returns a guard per
//! socket), the proxy keeps one WebSocket to each backend the user is signed in to,
//! authenticated with one of the user's existing authorization sessions exactly as the
//! proxy's requests on that session are (Jellyfin sends a user only the changes of items
//! that user can see). It never signs in and never stores anything: tokens, devices and
//! sessions on the backends stay as they are. `LibraryChanged` is translated to
//! virtual ids and sent to every connected client session of the user:
//! - items and folders through their media mappings (added / updated items get one, as
//!   any listing would; a removed item the proxy never mapped was never shown, dropped);
//! - a backend library (`CollectionFolders`, folders) also as the virtual libraries that
//!   contain it (configured groups, automatic merged libraries), so lists bound to a merged
//!   library refresh too.
//!
//! The backend sockets close a short while after the user's last client socket.
use crate::{
    auth::{
        mapping_authentication::backend_device_id, models::AuthorizationSession,
        UserAuthorizationService,
    },
    client_sessions::ClientSessionService,
    domain::ids::BackendItemId,
    libraries::VirtualLibraryService,
    media::MediaStorageService,
    servers::storage::Server,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue, Message};
use tracing::{debug, warn};

/// Backend sockets stay open this long after the user's last client socket closes
/// (a page reload or a TV app resuming reconnects within it).
const LINGER: Duration = Duration::from_secs(60);
/// Jellyfin closes a socket that sends nothing for about a minute.
const KEEP_ALIVE: Duration = Duration::from_secs(30);
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);

const ID_LISTS: [&str; 6] = [
    "ItemsAdded",
    "ItemsUpdated",
    "ItemsRemoved",
    "FoldersAddedTo",
    "FoldersRemovedFrom",
    "CollectionFolders",
];
const FOLDER_LISTS: [&str; 3] = ["FoldersAddedTo", "FoldersRemovedFrom", "CollectionFolders"];

#[derive(Clone)]
pub(crate) struct LibraryEvents {
    inner: Arc<Inner>,
}

struct Inner {
    authorization: Arc<UserAuthorizationService>,
    media: Arc<MediaStorageService>,
    libraries: Arc<VirtualLibraryService>,
    sessions: Arc<ClientSessionService>,
    users: Mutex<HashMap<String, Watched>>,
    linger: Duration,
}

#[derive(Default)]
struct Watched {
    clients: usize,
    /// Bumped on every watch: a linger timer only stops the relays it was started for.
    epoch: u64,
    relays: HashMap<i64, JoinHandle<()>>,
}

/// Held by a client WebSocket; dropping it lets the user's backend sockets close.
pub(crate) struct WatchGuard {
    events: LibraryEvents,
    user_id: String,
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.events.release(&self.user_id);
    }
}

impl LibraryEvents {
    pub(crate) fn new(
        authorization: Arc<UserAuthorizationService>,
        media: Arc<MediaStorageService>,
        libraries: Arc<VirtualLibraryService>,
        sessions: Arc<ClientSessionService>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                authorization,
                media,
                libraries,
                sessions,
                users: Mutex::new(HashMap::new()),
                linger: LINGER,
            }),
        }
    }

    #[cfg(test)]
    fn with_linger(mut self, linger: Duration) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("not shared yet")
            .linger = linger;
        self
    }

    /// A client socket of `user_id` opened: make sure a relay runs for each backend the
    /// user is signed in to (servers mapped since the last socket are picked up here).
    pub(crate) async fn watch(&self, user_id: &str) -> WatchGuard {
        {
            let mut users = self.inner.users.lock().unwrap();
            let watched = users.entry(user_id.to_owned()).or_default();
            watched.clients += 1;
            watched.epoch += 1;
        }
        match self
            .inner
            .authorization
            .get_user_sessions(user_id, None)
            .await
        {
            Ok(sessions) => {
                let mut users = self.inner.users.lock().unwrap();
                if let Some(watched) = users.get_mut(user_id) {
                    for (_, server) in sessions {
                        let key = server.id.as_i64();
                        if watched
                            .relays
                            .get(&key)
                            .is_some_and(|task| !task.is_finished())
                        {
                            continue;
                        }
                        let relay = tokio::spawn(self.clone().relay(user_id.to_owned(), server));
                        watched.relays.insert(key, relay);
                    }
                }
            }
            Err(error) => warn!(%error, "Library events: the user's sessions could not be read"),
        }
        WatchGuard {
            events: self.clone(),
            user_id: user_id.to_owned(),
        }
    }

    fn release(&self, user_id: &str) {
        let epoch = {
            let mut users = self.inner.users.lock().unwrap();
            let Some(watched) = users.get_mut(user_id) else {
                return;
            };
            watched.clients = watched.clients.saturating_sub(1);
            if watched.clients > 0 {
                return;
            }
            watched.epoch
        };
        let events = self.clone();
        let user_id = user_id.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(events.inner.linger).await;
            let mut users = events.inner.users.lock().unwrap();
            if users
                .get(&user_id)
                .is_some_and(|w| w.clients == 0 && w.epoch == epoch)
            {
                if let Some(watched) = users.remove(&user_id) {
                    for relay in watched.relays.into_values() {
                        relay.abort();
                    }
                }
            }
        });
    }

    #[cfg(test)]
    fn relay_count(&self, user_id: &str) -> usize {
        self.inner
            .users
            .lock()
            .unwrap()
            .get(user_id)
            .map_or(0, |w| {
                w.relays.values().filter(|t| !t.is_finished()).count()
            })
    }

    /// Keep a socket to `server` for `user_id`, reconnecting with backoff; the token is read
    /// again before each attempt (sessions are repaired or replaced by sign-ins).
    async fn relay(self, user_id: String, server: Server) {
        let mut retry = RETRY_MIN;
        loop {
            let session = match self
                .inner
                .authorization
                .get_user_sessions(&user_id, None)
                .await
            {
                Ok(sessions) => sessions
                    .into_iter()
                    .find(|(_, s)| s.id == server.id)
                    .map(|(session, _)| session),
                Err(error) => {
                    debug!(%error, "Library events: sessions unavailable");
                    None
                }
            };
            // No session any more on this server (mapping removed, signed out): stop.
            let Some(session) = session else {
                return;
            };
            match self.listen(&user_id, &server, &session).await {
                Ok(()) => retry = RETRY_MIN,
                Err(error) => {
                    debug!(server = %server.name, %error, "Library events: backend socket unavailable")
                }
            }
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(RETRY_MAX);
        }
    }

    /// Signs in to the socket with the session's token and the device that token was issued
    /// to. Never a login, never a token of its own: the backend sees no new device or
    /// session and nothing is revoked. A refused
    /// token only ends this attempt (retried later with whatever the session then holds);
    /// repairing sessions stays with the request path.
    async fn listen(
        &self,
        user_id: &str,
        server: &Server,
        session: &AuthorizationSession,
    ) -> anyhow::Result<()> {
        // The device the token was issued to: the proxy signs in with its own device id
        // (`backend_device_id`, as at login and in session recovery), while the session row
        // keeps the client's. With any other id Jellyfin would list the socket as a new session.
        let user = self
            .inner
            .authorization
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("user removed"))?;
        let mut authorization = session.to_authorization();
        authorization.device_id =
            backend_device_id(server, &user.original_username, &session.device.device_id);
        let mut request = socket_url(server)?.as_str().into_client_request()?;
        request.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&authorization.to_header_value())?,
        );
        let (socket, _) = tokio_tungstenite::connect_async(request).await?;
        let (mut outgoing, mut incoming) = socket.split();
        let mut keep_alive = tokio::time::interval(KEEP_ALIVE);
        loop {
            tokio::select! {
                _ = keep_alive.tick() => {
                    outgoing.send(Message::Text(json!({"MessageType": "KeepAlive"}).to_string().into())).await?;
                }
                message = incoming.next() => {
                    let Some(message) = message else { return Ok(()); };
                    match message? {
                        Message::Text(text) => self.on_message(user_id, server, text.as_str()).await,
                        Message::Ping(payload) => outgoing.send(Message::Pong(payload)).await?,
                        Message::Close(_) => return Ok(()),
                        _ => {}
                    }
                }
            }
        }
    }

    async fn on_message(&self, user_id: &str, server: &Server, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let data = message.get("Data").unwrap_or(&Value::Null);
        let (message_type, data) = match message.get("MessageType").and_then(Value::as_str) {
            Some("LibraryChanged") => (
                "LibraryChanged",
                self.translate(user_id, server, data).await,
            ),
            Some("UserDataChanged") => (
                "UserDataChanged",
                self.translate_user_data(user_id, server, data).await,
            ),
            _ => return,
        };
        let Some(data) = data else {
            return;
        };
        for session in self.inner.sessions.for_user(user_id).await {
            // a session without a socket, or a full queue: that client refreshes later
            let _ = self
                .inner
                .sessions
                .connections
                .send(&session.id, message_type, &data);
        }
    }

    /// `UserDataChanged` (played, position, favorite changed on another device) for the
    /// proxy user: the backend user id becomes the proxy user's, each item id its virtual
    /// id. Items the proxy never mapped were never shown and are dropped; `None` when
    /// nothing is left.
    pub(crate) async fn translate_user_data(
        &self,
        user_id: &str,
        server: &Server,
        data: &Value,
    ) -> Option<Value> {
        let mut translated = Vec::new();
        for entry in data
            .get("UserDataList")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(original) = entry.get("ItemId").and_then(Value::as_str) else {
                continue;
            };
            let Ok(Some(mapping)) = self
                .inner
                .media
                .get_media_mapping_by_original(&BackendItemId::from(original), server.id)
                .await
            else {
                continue;
            };
            let mut entry = entry.clone();
            entry["ItemId"] = json!(mapping.virtual_media_id.as_str());
            translated.push(entry);
        }
        if translated.is_empty() {
            return None;
        }
        Some(json!({ "UserId": user_id, "UserDataList": translated }))
    }

    /// `LibraryChanged` data with virtual ids; `None` when nothing the client knows changed.
    pub(crate) async fn translate(
        &self,
        user_id: &str,
        server: &Server,
        data: &Value,
    ) -> Option<Value> {
        let data = data.as_object()?;
        let mut translated = Map::new();
        let mut any = false;
        for list in ID_LISTS {
            let mut ids: Vec<String> = Vec::new();
            for original in data
                .get(list)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(original) = original.as_str() else {
                    continue;
                };
                let backend_id = BackendItemId::from(original);
                let mapping = if list == "ItemsRemoved" {
                    self.inner
                        .media
                        .get_media_mapping_by_original(&backend_id, server.id)
                        .await
                } else {
                    self.inner
                        .media
                        .get_or_create_media_mapping(&backend_id, server)
                        .await
                        .map(Some)
                };
                let Ok(Some(mapping)) = mapping else {
                    continue;
                };
                let virtual_id = mapping.virtual_media_id.into_string();
                if FOLDER_LISTS.contains(&list) {
                    if let Ok(groups) = self
                        .inner
                        .libraries
                        .virtual_libraries_containing(user_id, server.id, original, &virtual_id)
                        .await
                    {
                        ids.extend(groups);
                    }
                }
                ids.push(virtual_id);
            }
            ids.sort();
            ids.dedup();
            any |= !ids.is_empty() && !FOLDER_LISTS.contains(&list);
            translated.insert(list.to_owned(), json!(ids));
        }
        if !any {
            return None;
        }
        translated.insert("IsEmpty".into(), json!(false));
        Some(Value::Object(translated))
    }
}

/// `ws(s)://<server>/socket` (the token goes in the Authorization header, not the address).
fn socket_url(server: &Server) -> anyhow::Result<url::Url> {
    let mut url = server.url.as_url().clone();
    let scheme = match url.scheme() {
        "https" => "wss",
        _ => "ws",
    };
    url.set_scheme(scheme)
        .map_err(|()| anyhow::anyhow!("server address cannot carry a WebSocket"))?;
    let path = format!("{}/socket", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_query(None);
    Ok(url)
}

#[cfg(test)]
mod tests;
