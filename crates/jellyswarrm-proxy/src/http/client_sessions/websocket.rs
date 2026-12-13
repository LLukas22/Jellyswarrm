//! Authenticate client WebSockets and manage subscriptions and bounded notification delivery.
use crate::application::{client_sessions::SessionOperations, syncplay::SyncPlayOperations};
use crate::client_sessions::{
    connections::OUTBOUND_CAPACITY, models::InboundMessage, SessionCaller,
};
use crate::servers::ServerStorageService;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::StatusCode,
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::{
    sync::mpsc,
    time::{Duration, Instant, MissedTickBehavior},
};

pub(crate) async fn websocket(
    State(operations): State<SessionOperations>,
    State(syncplay): State<SyncPlayOperations>,
    State(servers): State<Arc<ServerStorageService>>,
    session: SessionCaller,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    Ok(ws
        .max_message_size(64 * 1024)
        .on_upgrade(move |socket| handle(operations, syncplay, servers, session, socket)))
}

/// Jellyfin's periodic subscription data is "initialDelayMs,intervalMs".
fn subscription_interval(data: &serde_json::Value) -> Option<(Duration, Duration)> {
    let value = data.as_str()?;
    let mut parts = value.split(',');
    let initial: u64 = parts.next()?.trim().parse().ok()?;
    let interval: u64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((
        Duration::from_millis(initial.min(30_000)),
        Duration::from_millis(interval.clamp(250, 30_000)),
    ))
}

async fn handle(
    operations: SessionOperations,
    syncplay: SyncPlayOperations,
    servers: Arc<ServerStorageService>,
    session: SessionCaller,
    socket: WebSocket,
) {
    let mut changes = operations.library_changes();
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::channel(OUTBOUND_CAPACITY);
    let generation = syncplay
        .groups
        .register_websocket(session.session_id.clone(), tx)
        .await;
    let connections = &operations.sessions.connections;
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut subscription: Option<(Instant, Duration)> = None;
    let mut auth_check = Instant::now();
    let mut last_inbound = Instant::now();
    loop {
        tokio::select! {
            change = changes.recv() => {
                if !connections.is_current(&session.session_id, generation) { break; }
                match change {
                    Ok((user, login)) => {
                        if user != session.user.id.as_str() || login.is_some() && login != session.user.login_id { continue; }
                        if login.is_none() {
                            operations.refresh_mappings(&session.user, servers.clone());
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        operations.refresh_mappings(&session.user, servers.clone());
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
                // Signal a view change without exposing any backend item IDs.
                let data = serde_json::json!({
                    "ViewsChanged": true, "ItemsAdded": [], "ItemsRemoved": [], "ItemsUpdated": [],
                    "FoldersAddedTo": [], "FoldersRemovedFrom": [], "CollectionFolders": []
                });
                let _ = connections.send(&session.session_id, "LibraryChanged", &data);
            }
            outbound = rx.recv() => {
                let Some(text) = outbound else { break; };
                if !connections.is_current(&session.session_id, generation) { break; }
                if !tokio::time::timeout(Duration::from_secs(10), sender.send(Message::Text(text.into()))).await.is_ok_and(|r| r.is_ok()) { break; }
            }
            inbound = receiver.next() => {
                let Some(Ok(inbound)) = inbound else { break; };
                if !connections.is_current(&session.session_id, generation) { break; }
                last_inbound = Instant::now();
                operations.sessions.touch(&session.session_id).await;
                match inbound {
                    Message::Text(text) => if let Ok(message) = serde_json::from_str::<InboundMessage>(&text) {
                        match message.message_type.to_ascii_lowercase().as_str() {
                            "keepalive" => { let _ = connections.send(&session.session_id, "KeepAlive", &serde_json::Value::Null); }
                            "sessionsstart" => if let Some((delay, period)) = subscription_interval(&message.data) { subscription = Some((Instant::now() + delay, period)); },
                            "sessionsstop" => subscription = None,
                            _ => {}
                        }
                    },
                    Message::Ping(payload) => {
                        if !tokio::time::timeout(Duration::from_secs(10), sender.send(Message::Pong(payload))).await.is_ok_and(|r| r.is_ok()) { break; }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            _ = interval.tick() => {
                if !connections.is_current(&session.session_id, generation) || last_inbound.elapsed() > Duration::from_secs(60) { break; }
                if auth_check.elapsed() >= Duration::from_secs(15) {
                    let Some(current) = operations.sessions.get(&session.session_id).await else { break; };
                    if !matches!(operations.valid_session(&current).await, Ok(true)) { break; }
                    auth_check = Instant::now();
                }
                if let Some((next, period)) = subscription {
                    if Instant::now() >= next {
                        match operations.snapshots(&session.user.id).await {
                            Ok(sessions) => if connections.send(&session.session_id, "Sessions", &sessions).is_err() { break; },
                            Err(_) => break,
                        }
                        subscription = Some((Instant::now() + period, period));
                    }
                }
            }
        }
    }
    syncplay
        .groups
        .unregister_websocket_with_grace(session.session_id, generation)
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subscriptions_are_bounded_and_invalid_requests_are_ignored() {
        assert_eq!(
            subscription_interval(&serde_json::json!("100,800")),
            Some((Duration::from_millis(100), Duration::from_millis(800)))
        );
        assert_eq!(
            subscription_interval(&serde_json::json!("0,0")).unwrap().1,
            Duration::from_millis(250)
        );
        assert!(subscription_interval(&serde_json::json!("100,-1")).is_none());
    }
}
