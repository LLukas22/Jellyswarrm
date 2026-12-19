//! Coordinate SyncPlay groups, queue state, playback timing, and shared connections notifications.
use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, RwLock};
use tokio::time::{sleep, Duration};
use tracing::{debug, info};
use uuid::Uuid;

#[cfg(test)]
use crate::auth::service::LocalUser;
use crate::client_sessions::{
    connections::{ConnectionHub, SendError},
    SessionCaller,
};

#[derive(thiserror::Error)]
pub(crate) enum RemoteCommandError {
    #[error("target playback is controlled by SyncPlay")]
    GroupPlayback,
    #[error("remote command delivery failed")]
    Delivery(#[from] SendError),
}

impl std::fmt::Debug for RemoteCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

use super::models::{
    GroupInfoDto, GroupParticipant, GroupStateType, GroupStateUpdate, GroupUpdateEnvelope,
    GroupUpdateType, PlayQueueUpdate, PlayQueueUpdateReason, SendCommandEnvelope, SendCommandType,
    SyncPlayGroup,
};

pub(crate) const DEFAULT_PING_MS: i64 = 500;
const WEBSOCKET_DISCONNECT_GRACE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct SyncPlayState {
    groups: HashMap<Uuid, SyncPlayGroup>,
    session_to_group: HashMap<String, Uuid>,
    connections: ConnectionHub,
    disconnect_grace_ids: HashMap<String, Uuid>,
}

impl SyncPlayState {
    /// Send a group-update envelope to specific sessions.
    fn send_group_update<'a>(
        &self,
        sessions: impl IntoIterator<Item = &'a str>,
        group_id: Uuid,
        update_type: GroupUpdateType,
        data: impl Serialize,
    ) {
        let msg = GroupUpdateEnvelope {
            group_id,
            update_type,
            data,
        };
        self.connections
            .broadcast(sessions, "SyncPlayGroupUpdate", &msg);
    }

    /// Broadcast a group-update to all participants in a group.
    fn broadcast_group_update(
        &self,
        group: &SyncPlayGroup,
        update_type: GroupUpdateType,
        data: impl Serialize,
    ) {
        let sessions = group.participants.keys().map(String::as_str);
        self.send_group_update(sessions, group.group_id, update_type, data);
    }

    /// Send a one-shot notification (empty data) to a single session.
    pub(crate) fn notify_session(&self, session_id: &str, update_type: GroupUpdateType) {
        self.send_group_update([session_id], Uuid::nil(), update_type, "");
    }

    /// Send a one-shot notification scoped to a known group.
    pub(crate) fn notify_session_for_group(
        &self,
        session_id: &str,
        group_id: Uuid,
        update_type: GroupUpdateType,
    ) {
        self.send_group_update([session_id], group_id, update_type, "");
    }

    /// Broadcast a playback command to all group participants.
    pub(crate) fn broadcast_command(
        &self,
        group: &SyncPlayGroup,
        command: SendCommandType,
        position_ticks: Option<i64>,
    ) {
        let emitted_at = Utc::now();
        let when = if matches!(command, SendCommandType::Unpause) {
            group.position_base_when
        } else {
            emitted_at
        };
        let cmd = SendCommandEnvelope {
            group_id: group.group_id,
            playlist_item_id: group.current_playlist_item_id(),
            when,
            position_ticks,
            command,
            emitted_at,
        };
        self.connections.broadcast(
            group.participants.keys().map(String::as_str),
            "SyncPlayCommand",
            &cmd,
        );
    }

    /// Broadcast a state update to all group participants.
    pub(crate) fn broadcast_state_update(&self, group: &SyncPlayGroup, reason: &'static str) {
        let update = GroupStateUpdate {
            state: group.state.clone(),
            reason,
        };
        self.broadcast_group_update(group, GroupUpdateType::StateUpdate, update);
    }

    /// Broadcast a play-queue update to all group participants.
    pub(crate) fn broadcast_queue_update(
        &self,
        group: &SyncPlayGroup,
        reason: PlayQueueUpdateReason,
    ) {
        let sessions = group.participants.keys().map(String::as_str);
        self.send_queue_update_to(group, reason, sessions);
    }

    /// Send a play-queue update to specific sessions.
    pub(crate) fn send_queue_update_to<'a>(
        &self,
        group: &SyncPlayGroup,
        reason: PlayQueueUpdateReason,
        sessions: impl IntoIterator<Item = &'a str>,
    ) {
        let playing_item_index = group
            .playing_item_index
            .filter(|index| *index < group.playlist.len())
            .map(|index| index as i64)
            .unwrap_or(-1);

        let update = PlayQueueUpdate {
            reason,
            last_update: group.last_updated_at,
            playlist: &group.playlist,
            playing_item_index,
            start_position_ticks: group.estimated_position_ticks(Utc::now()),
            is_playing: group.is_playing,
            shuffle_mode: group.shuffle_mode,
            repeat_mode: group.repeat_mode,
        };
        self.send_group_update(sessions, group.group_id, GroupUpdateType::PlayQueue, update);
    }

    /// New and returning devices receive the same queue and playback clock.
    fn sync_member(&self, group: &mut SyncPlayGroup, id: &str) {
        let active = group.state != GroupStateType::Idle && group.playing_item_index.is_some();
        let member = group
            .participants
            .get_mut(id)
            .expect("registered participant");
        member.is_connected = true;
        member.is_buffering = active;
        member.last_client_when = None;
        let wait = active && !member.ignore_wait && group.state != GroupStateType::Waiting;
        if wait {
            group.pending_position_ticks = Some(group.freeze_at_estimated_position(Utc::now()));
            group.state = GroupStateType::Waiting;
        }
        group.touch();
        self.send_group_update(
            [id],
            group.group_id,
            GroupUpdateType::GroupJoined,
            group.to_group_info(),
        );
        // Jellyfin Web starts playback on NewPlaylist, even for a stopped queue.
        let reason = if active || group.playlist.is_empty() {
            PlayQueueUpdateReason::NewPlaylist
        } else {
            PlayQueueUpdateReason::Queue
        };
        self.send_queue_update_to(group, reason, [id]);
        if wait {
            if group.is_playing {
                self.broadcast_command(
                    group,
                    SendCommandType::Pause,
                    Some(group.start_position_ticks),
                );
            }
            self.broadcast_state_update(group, "Buffer");
        }
    }

    /// Resolve the Waiting state: if all participants are ready, transition to
    /// Playing (with delayed unpause) or Paused.
    pub(crate) fn resolve_waiting(&self, group: &mut SyncPlayGroup, reason: &'static str) {
        if group.state != GroupStateType::Waiting || !group.all_ready() {
            return;
        }
        let now = Utc::now();
        let (cmd, delay_ms) = if group.is_playing {
            group.state = GroupStateType::Playing;
            (SendCommandType::Unpause, group.ping_delay_ms())
        } else {
            group.state = GroupStateType::Paused;
            (SendCommandType::Pause, 0)
        };
        if let Some(position_ticks) = group.pending_position_ticks.take() {
            group.set_position(position_ticks, now);
        }
        group.position_base_when = now + chrono::Duration::milliseconds(delay_ms);
        group.touch();
        self.broadcast_command(group, cmd, Some(group.start_position_ticks));
        self.broadcast_state_update(group, reason);
    }
}

#[derive(Clone, Default)]
pub(crate) struct SyncPlayService {
    state: Arc<RwLock<SyncPlayState>>,
}

impl SyncPlayGroup {
    fn all_ready(&self) -> bool {
        self.participants
            .values()
            .all(|p| !p.is_connected || !p.is_buffering || p.ignore_wait)
    }
}

impl SyncPlayService {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_connections(ConnectionHub::default())
    }

    pub(crate) fn with_connections(connections: ConnectionHub) -> Self {
        Self {
            state: Arc::new(RwLock::new(SyncPlayState {
                connections,
                ..Default::default()
            })),
        }
    }

    pub(crate) async fn end_session(&self, session_id: &str) {
        let mut state = self.state.write().await;
        state.connections.remove(session_id);
        state.disconnect_grace_ids.remove(session_id);
        Self::leave_locked(&mut state, session_id);
    }

    /// Serialize the membership check and enqueue against group joins/mutations.
    pub(crate) async fn send_remote_command(
        &self,
        session_id: &str,
        message_type: &str,
        data: &Value,
        playback_mutation: bool,
    ) -> Result<(), RemoteCommandError> {
        let state = self.state.read().await;
        if playback_mutation && state.session_to_group.contains_key(session_id) {
            return Err(RemoteCommandError::GroupPlayback);
        }
        state
            .connections
            .send(session_id, message_type, data)
            .map_err(Into::into)
    }

    #[cfg(test)]
    pub(crate) async fn is_group_member(&self, session_id: &str) -> bool {
        self.state
            .read()
            .await
            .session_to_group
            .contains_key(session_id)
    }

    pub(crate) async fn register_websocket(
        &self,
        session_id: String,
        tx: mpsc::Sender<String>,
    ) -> Uuid {
        let mut state = self.state.write().await;
        let connection_id = state.connections.register(session_id.clone(), tx);
        state.disconnect_grace_ids.remove(&session_id);
        debug!(session_id = %session_id, "Registered SyncPlay websocket");
        let _ = state
            .connections
            .send(&session_id, "ForceKeepAlive", &15_u64);

        if let Some(group_id) = state.session_to_group.get(&session_id).copied() {
            if let Some(mut group) = state.groups.remove(&group_id) {
                state.sync_member(&mut group, &session_id);
                state.groups.insert(group_id, group);
            }
        }

        connection_id
    }

    pub(crate) async fn unregister_websocket_with_grace(
        &self,
        session_id: String,
        connection_id: Uuid,
    ) {
        {
            let mut state = self.state.write().await;
            if !state.connections.unregister(&session_id, connection_id) {
                return;
            }
            let Some(group_id) = state.session_to_group.get(&session_id).copied() else {
                return;
            };
            let disconnect_grace_id = Uuid::new_v4();
            state
                .disconnect_grace_ids
                .insert(session_id.clone(), disconnect_grace_id);
            if let Some(mut group) = state.groups.remove(&group_id) {
                if let Some(member) = group.participants.get_mut(&session_id) {
                    member.is_connected = false;
                }
                state.resolve_waiting(&mut group, "Disconnect");
                state.groups.insert(group_id, group);
            }
            debug!(session_id = %session_id, "Unregistered SyncPlay websocket with reconnect grace");

            let service = self.clone();
            tokio::spawn(async move {
                sleep(WEBSOCKET_DISCONNECT_GRACE).await;
                service
                    .leave_if_still_disconnected(&session_id, disconnect_grace_id)
                    .await;
            });
        }
    }

    async fn leave_if_still_disconnected(&self, session_id: &str, disconnect_grace_id: Uuid) {
        let mut state = self.state.write().await;
        if state.connections.is_connected(session_id) {
            return;
        }
        if state.disconnect_grace_ids.get(session_id) != Some(&disconnect_grace_id) {
            return;
        }
        state.disconnect_grace_ids.remove(session_id);
        debug!(session_id = %session_id, "SyncPlay websocket grace expired; leaving group");
        Self::leave_locked(&mut state, session_id);
    }

    fn make_participant(session: &SessionCaller) -> GroupParticipant {
        GroupParticipant {
            user_id: session.user.id.to_string(),
            user_name: session.user.original_username.clone(),
            ping: DEFAULT_PING_MS as u64,
            is_buffering: false,
            ignore_wait: false,
            is_connected: true,
            last_client_when: None,
        }
    }

    pub(crate) async fn create_group(
        &self,
        session: &SessionCaller,
        group_name: String,
    ) -> Option<GroupInfoDto> {
        let group_id = Uuid::new_v4();
        let mut state = self.state.write().await;
        if !state.connections.is_connected(&session.session_id) {
            return None;
        }
        Self::leave_locked(&mut state, &session.session_id);

        let participant = Self::make_participant(session);

        let group = SyncPlayGroup {
            group_id,
            group_name,
            state: GroupStateType::Idle,
            participants: HashMap::from([(session.session_id.clone(), participant)]),
            playlist: Vec::new(),
            playing_item_index: None,
            start_position_ticks: 0,
            pending_position_ticks: None,
            position_base_when: Utc::now(),
            is_playing: false,
            shuffle_mode: super::models::GroupShuffleMode::Sorted,
            repeat_mode: super::models::GroupRepeatMode::RepeatNone,
            last_updated_at: Utc::now(),
        };

        state
            .session_to_group
            .insert(session.session_id.clone(), group_id);
        let info = group.to_group_info();

        info!(
            group_id = %group_id,
            group_name = %group.group_name,
            user = %session.user.original_username,
            session_id = %session.session_id,
            "SyncPlay group created"
        );

        state.send_group_update(
            [session.session_id.as_str()],
            group_id,
            GroupUpdateType::GroupJoined,
            &info,
        );

        state.groups.insert(group_id, group);
        Some(info)
    }

    pub(crate) async fn join_group(
        &self,
        session: &SessionCaller,
        group_id: Uuid,
        expected_queue_item_ids: Option<Vec<String>>,
    ) -> bool {
        let mut state = self.state.write().await;
        if !state.connections.is_connected(&session.session_id) {
            return false;
        }
        let Some(target) = state.groups.get(&group_id) else {
            state.notify_session(&session.session_id, GroupUpdateType::GroupDoesNotExist);
            return true;
        };
        if expected_queue_item_ids.as_ref().is_some_and(|expected| {
            !expected
                .iter()
                .eq(target.playlist.iter().map(|item| &item.item_id))
        }) {
            state.notify_session(&session.session_id, GroupUpdateType::LibraryAccessDenied);
            return true;
        }
        if target.participants.contains_key(&session.session_id) {
            return true;
        }
        Self::leave_locked(&mut state, &session.session_id);
        let mut group = state
            .groups
            .remove(&group_id)
            .expect("validated under write lock");
        let first_device = !group
            .participants
            .values()
            .any(|p| p.user_id == session.user.id.as_str());
        group
            .participants
            .insert(session.session_id.clone(), Self::make_participant(session));
        state
            .session_to_group
            .insert(session.session_id.clone(), group_id);
        state.sync_member(&mut group, &session.session_id);
        if first_device {
            state.send_group_update(
                group
                    .participants
                    .keys()
                    .filter(|id| *id != &session.session_id)
                    .map(String::as_str),
                group_id,
                GroupUpdateType::UserJoined,
                &session.user.original_username,
            );
        }
        state.groups.insert(group_id, group);
        info!(
            group_id = %group_id,
            user = %session.user.original_username,
            session_id = %session.session_id,
            "SyncPlay member joined group"
        );
        true
    }

    fn leave_locked(state: &mut SyncPlayState, session_id: &str) {
        state.disconnect_grace_ids.remove(session_id);
        let Some(group_id) = state.session_to_group.remove(session_id) else {
            return;
        };

        if let Some(mut group) = state.groups.remove(&group_id) {
            let member = group
                .participants
                .remove(session_id)
                .expect("registered participant");
            let username = member.user_name;
            group.touch();
            if !group
                .participants
                .values()
                .any(|p| p.user_id == member.user_id)
            {
                state.broadcast_group_update(&group, GroupUpdateType::UserLeft, &username);
            }
            state.send_group_update([session_id], group_id, GroupUpdateType::GroupLeft, group_id);
            if !group.participants.is_empty() {
                state.resolve_waiting(&mut group, "Leave");
                state.groups.insert(group_id, group);
                info!(
                    group_id = %group_id,
                    user = %username,
                    session_id = %session_id,
                    "SyncPlay member left group"
                );
            } else {
                info!(
                    group_id = %group_id,
                    user = %username,
                    session_id = %session_id,
                    "SyncPlay member left and group was removed"
                );
            }
        }
    }

    pub(crate) async fn leave_group(&self, session: &SessionCaller) {
        let mut state = self.state.write().await;
        Self::leave_locked(&mut state, &session.session_id);
    }

    pub(crate) async fn list_group_snapshots(&self) -> Vec<(GroupInfoDto, Vec<String>)> {
        let state = self.state.read().await;
        state
            .groups
            .values()
            .map(|g| (g.to_group_info(), g.queue_item_ids()))
            .collect()
    }

    pub(super) async fn with_group_for_session(
        &self,
        session: &SessionCaller,
        f: impl FnOnce(&mut SyncPlayGroup, &mut SyncPlayState),
    ) -> bool {
        let mut state = self.state.write().await;
        let Some(group_id) = state.session_to_group.get(&session.session_id).copied() else {
            state.notify_session(&session.session_id, GroupUpdateType::NotInGroup);
            return false;
        };

        let mut group = match state.groups.remove(&group_id) {
            Some(g) => g,
            None => {
                state.notify_session(&session.session_id, GroupUpdateType::NotInGroup);
                return false;
            }
        };

        f(&mut group, &mut state);
        state.groups.insert(group_id, group);
        true
    }

    pub(crate) async fn group_snapshot(&self, id: Uuid) -> Option<(GroupInfoDto, Vec<String>)> {
        let state = self.state.read().await;
        let group = state.groups.get(&id)?;
        Some((group.to_group_info(), group.queue_item_ids()))
    }

    pub(crate) async fn queue_access(
        &self,
        session_id: &str,
    ) -> Option<super::QueueAccessSnapshot> {
        let state = self.state.read().await;
        let Some(id) = state.session_to_group.get(session_id) else {
            state.notify_session(session_id, GroupUpdateType::NotInGroup);
            return None;
        };
        Some(state.groups.get(id)?.queue_access_snapshot())
    }

    #[cfg(test)]
    pub(crate) async fn get_group_snapshot_by_id(&self, group_id: Uuid) -> Option<SyncPlayGroup> {
        let state = self.state.read().await;
        state.groups.get(&group_id).cloned()
    }

    #[cfg(test)]
    pub(crate) async fn get_group_snapshot_for_session(
        &self,
        session_id: &str,
    ) -> Option<SyncPlayGroup> {
        let state = self.state.read().await;
        let group_id = state.session_to_group.get(session_id).copied()?;
        state.groups.get(&group_id).cloned()
    }

    pub(crate) async fn send_library_access_denied_to_session(&self, session_id: &str) {
        let state = self.state.read().await;
        state.notify_session(session_id, GroupUpdateType::LibraryAccessDenied);
    }
}

#[cfg(test)]
mod tests {
    use super::super::models::SyncPlayQueueItem;
    use super::*;
    use crate::{auth::service::LocalCredential, domain::security::HashedPassword};
    use chrono::DateTime;
    use tokio::time::{timeout, Duration};

    fn make_user(id: &str, name: &str) -> LocalUser {
        LocalUser {
            id: id.into(),
            login_id: None,
            fixture_token: format!("vk-{id}"),
            original_username: name.to_string(),
            local_credential: LocalCredential::Password(HashedPassword::from_hashed(
                "0".repeat(64),
            )),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn make_session(user: LocalUser, device: &str) -> SessionCaller {
        SessionCaller {
            login_token: None,
            session_id: format!("{}:{}", user.id, device),
            user,
        }
    }

    async fn recv_json(rx: &mut mpsc::Receiver<String>) -> serde_json::Value {
        let msg = timeout(Duration::from_millis(1000), rx.recv())
            .await
            .expect("timed out waiting for websocket message")
            .expect("channel closed unexpectedly");
        serde_json::from_str(&msg).expect("invalid json message")
    }

    async fn recv_many(rx: &mut mpsc::Receiver<String>, max: usize) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for _ in 0..max {
            match timeout(Duration::from_millis(150), rx.recv()).await {
                Ok(Some(msg)) => {
                    out.push(serde_json::from_str(&msg).expect("invalid json message"))
                }
                _ => break,
            }
        }
        out
    }

    #[tokio::test]
    async fn test_group_lifecycle_uses_jellyswarrm_users() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, _rx1) = mpsc::channel::<String>(64);
        let (tx2, _rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        assert_eq!(group.participants, vec!["alice".to_string()]);

        service.join_group(&s2, group.group_id, None).await;
        let joined = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing")
            .to_group_info();
        assert!(joined.participants.contains(&"alice".to_string()));
        assert!(joined.participants.contains(&"bob".to_string()));

        service.leave_group(&s1).await;
        let after_leave = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing")
            .to_group_info();
        assert_eq!(after_leave.participants, vec!["bob".to_string()]);

        service.leave_group(&s2).await;
        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn test_queue_media_ids_and_playlist_ids() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, _rx) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");

        let ok = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![
                    SyncPlayQueueItem {
                        item_id: "virtual-media-a".to_string(),
                        playlist_item_id: Uuid::new_v4(),
                    },
                    SyncPlayQueueItem {
                        item_id: "virtual-media-b".to_string(),
                        playlist_item_id: Uuid::new_v4(),
                    },
                ];
                g.playing_item_index = Some(0);
            })
            .await;
        assert!(ok);

        let state = service.state.read().await;
        let g = state.groups.get(&group.group_id).expect("group missing");
        assert_eq!(g.playlist[0].item_id, "virtual-media-a");
        assert_eq!(g.playlist[1].item_id, "virtual-media-b");
        assert_ne!(g.playlist[0].playlist_item_id, Uuid::nil());
        assert_ne!(g.playlist[1].playlist_item_id, Uuid::nil());
        assert_ne!(
            g.playlist[0].playlist_item_id,
            g.playlist[1].playlist_item_id
        );
    }

    #[tokio::test]
    async fn test_websocket_envelopes_for_commands_and_updates() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx).await;
        let keepalive = recv_json(&mut rx).await;
        assert_eq!(keepalive["MessageType"], "ForceKeepAlive");

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let joined = recv_json(&mut rx).await;
        assert_eq!(joined["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(joined["Data"]["Type"], "GroupJoined");

        let ok = service
            .with_group_for_session(&s1, |g, sync_state| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.start_position_ticks = 123;
                g.state = GroupStateType::Paused;
                g.touch();
                sync_state.broadcast_command(g, SendCommandType::Pause, Some(123));
                sync_state.broadcast_state_update(g, "Pause");
            })
            .await;
        assert!(ok);

        let m1 = recv_json(&mut rx).await;
        let m2 = recv_json(&mut rx).await;
        let messages = [m1, m2];
        assert!(messages
            .iter()
            .any(|m| m["MessageType"] == "SyncPlayCommand"
                && m["Data"]["Command"] == "Pause"
                && m["Data"]["PositionTicks"] == 123));
        assert!(messages.iter().any(
            |m| m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "StateUpdate"
        ));

        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_not_in_group_update_is_emitted() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx).await;
        let _ = recv_json(&mut rx).await;

        let ok = service.with_group_for_session(&s1, |_g, _| {}).await;
        assert!(!ok);

        let not_in_group = recv_json(&mut rx).await;
        assert_eq!(not_in_group["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(not_in_group["Data"]["Type"], "NotInGroup");
    }

    #[tokio::test]
    async fn test_group_scoped_notification_uses_current_group_id() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx).await;
        let _ = recv_json(&mut rx).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx).await;

        let session_id = s1.session_id.clone();
        let ok = service
            .with_group_for_session(&s1, move |g, sync_state| {
                sync_state.notify_session_for_group(
                    &session_id,
                    g.group_id,
                    GroupUpdateType::LibraryAccessDenied,
                );
            })
            .await;
        assert!(ok);

        let access_denied = recv_json(&mut rx).await;
        assert_eq!(access_denied["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(access_denied["Data"]["Type"], "LibraryAccessDenied");
        assert_eq!(access_denied["Data"]["GroupId"], group.group_id.to_string());
    }

    #[tokio::test]
    async fn test_websocket_disconnect_keeps_group_during_grace() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        let connection_id = service.register_websocket(s1.session_id.clone(), tx).await;
        let _ = recv_json(&mut rx).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx).await;

        service
            .unregister_websocket_with_grace(s1.session_id.clone(), connection_id)
            .await;
        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_stale_websocket_close_does_not_unregister_reconnect() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        let old_connection_id = service.register_websocket(s1.session_id.clone(), tx1).await;
        let _ = recv_json(&mut rx1).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;

        service.register_websocket(s1.session_id.clone(), tx2).await;
        service
            .unregister_websocket_with_grace(s1.session_id.clone(), old_connection_id)
            .await;
        service
            .state
            .read()
            .await
            .connections
            .send(&s1.session_id, "KeepAlive", &Value::Null)
            .unwrap();

        let messages = recv_many(&mut rx2, 6).await;
        assert!(messages.iter().any(|m| m["MessageType"] == "KeepAlive"));
        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_stale_disconnect_grace_does_not_remove_later_disconnect() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        let first_connection_id = service.register_websocket(s1.session_id.clone(), tx1).await;
        let _ = recv_json(&mut rx1).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;

        service
            .unregister_websocket_with_grace(s1.session_id.clone(), first_connection_id)
            .await;
        let first_grace_id = {
            let state = service.state.read().await;
            *state
                .disconnect_grace_ids
                .get(&s1.session_id)
                .expect("disconnect grace missing")
        };

        let second_connection_id = service.register_websocket(s1.session_id.clone(), tx2).await;
        let _ = recv_many(&mut rx2, 6).await;
        service
            .unregister_websocket_with_grace(s1.session_id.clone(), second_connection_id)
            .await;

        service
            .leave_if_still_disconnected(&s1.session_id, first_grace_id)
            .await;

        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_reconnect_receives_group_and_queue_snapshot() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx1).await;
        let _ = recv_json(&mut rx1).await;
        service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;
        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
            })
            .await;

        service.register_websocket(s1.session_id.clone(), tx2).await;

        let messages = recv_many(&mut rx2, 6).await;
        assert!(messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "GroupJoined"
        }));
        assert!(messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate"
                && m["Data"]["Type"] == "PlayQueue"
                && m["Data"]["Data"]["Reason"] == "Queue"
        }));
    }

    #[tokio::test]
    async fn test_disconnect_resolves_waiting_when_remaining_members_ready() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        let s1_connection_id = service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;
        service.join_group(&s2, group.group_id, None).await;
        let _ = recv_many(&mut rx1, 8).await;
        let _ = recv_many(&mut rx2, 8).await;

        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.state = GroupStateType::Waiting;
                g.is_playing = true;
                g.pending_position_ticks = Some(500);
                for p in g.participants.values_mut() {
                    p.is_buffering = true;
                }
                g.participants
                    .get_mut(&s2.session_id)
                    .expect("member missing")
                    .is_buffering = false;
            })
            .await;

        service
            .unregister_websocket_with_grace(s1.session_id.clone(), s1_connection_id)
            .await;

        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing");
        assert_eq!(snapshot.state, GroupStateType::Playing);
    }

    #[tokio::test]
    async fn test_leave_resolves_waiting_when_remaining_members_ready() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");
        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;
        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;
        service.join_group(&s2, group.group_id, None).await;
        let _ = recv_many(&mut rx1, 8).await;
        let _ = recv_many(&mut rx2, 8).await;

        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.state = GroupStateType::Waiting;
                g.is_playing = true;
                g.pending_position_ticks = Some(500);
                for p in g.participants.values_mut() {
                    p.is_buffering = true;
                }
                g.participants
                    .get_mut(&s2.session_id)
                    .expect("member missing")
                    .is_buffering = false;
            })
            .await;

        service.leave_group(&s1).await;

        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing");
        assert_eq!(snapshot.state, GroupStateType::Playing);
    }

    #[tokio::test]
    async fn test_waiting_ready_all_ready_emits_delayed_unpause() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;
        service.join_group(&s2, group.group_id, None).await;
        let _ = recv_many(&mut rx1, 8).await;
        let _ = recv_many(&mut rx2, 8).await;

        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.playing_item_index = Some(0);
                g.state = GroupStateType::Waiting;
                g.is_playing = true;
                g.start_position_ticks = 777;
                for p in g.participants.values_mut() {
                    p.is_buffering = true;
                }
                if let Some(p) = g.participants.get_mut(&s1.session_id) {
                    p.ping = 50;
                }
                if let Some(p) = g.participants.get_mut(&s2.session_id) {
                    p.ping = 300;
                }
            })
            .await;

        let _ = service
            .with_group_for_session(&s1, |g, sync_state| {
                g.participants
                    .get_mut(&s1.session_id)
                    .expect("member missing")
                    .is_buffering = false;
                sync_state.resolve_waiting(g, "Ready");
            })
            .await;

        let _ = service
            .with_group_for_session(&s2, |g, sync_state| {
                g.participants
                    .get_mut(&s2.session_id)
                    .expect("member missing")
                    .is_buffering = false;
                sync_state.resolve_waiting(g, "Ready");
            })
            .await;

        let msgs = recv_many(&mut rx1, 8).await;
        let cmd = msgs
            .iter()
            .find(|m| m["MessageType"] == "SyncPlayCommand" && m["Data"]["Command"] == "Unpause")
            .expect("expected unpause command");
        let when =
            DateTime::parse_from_rfc3339(cmd["Data"]["When"].as_str().expect("When missing"))
                .expect("invalid When timestamp");
        let emitted = DateTime::parse_from_rfc3339(
            cmd["Data"]["EmittedAt"]
                .as_str()
                .expect("EmittedAt missing"),
        )
        .expect("invalid EmittedAt timestamp");
        let delay_ms = (when - emitted).num_milliseconds();
        assert!(
            delay_ms >= 500,
            "expected delayed unpause, got {delay_ms}ms"
        );
    }

    #[tokio::test]
    async fn test_join_sends_queue_snapshot_to_joiner() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;

        let _ = service
            .with_group_for_session(&s1, |g, _| {
                g.playlist = vec![SyncPlayQueueItem {
                    item_id: "virtual-media-a".to_string(),
                    playlist_item_id: Uuid::new_v4(),
                }];
                g.state = GroupStateType::Paused;
                g.playing_item_index = Some(0);
            })
            .await;

        service.join_group(&s2, group.group_id, None).await;
        let msgs = recv_many(&mut rx2, 8).await;
        assert!(msgs
            .iter()
            .any(|m| m["MessageType"] == "SyncPlayGroupUpdate"
                && m["Data"]["Type"] == "PlayQueue"
                && m["Data"]["Data"]["Reason"] == "NewPlaylist"));

        let _ = recv_many(&mut rx1, 8).await;
    }

    #[tokio::test]
    async fn test_joiner_does_not_receive_user_joined_before_group_joined() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, mut rx1) = mpsc::channel::<String>(64);
        let (tx2, mut rx2) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;
        service.register_websocket(s2.session_id.clone(), tx2).await;
        let _ = recv_json(&mut rx1).await;
        let _ = recv_json(&mut rx2).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx1).await;

        service.join_group(&s2, group.group_id, None).await;

        let joiner_messages = recv_many(&mut rx2, 8).await;
        assert!(joiner_messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "GroupJoined"
        }));
        assert!(!joiner_messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate" && m["Data"]["Type"] == "UserJoined"
        }));

        let existing_member_messages = recv_many(&mut rx1, 8).await;
        assert!(existing_member_messages.iter().any(|m| {
            m["MessageType"] == "SyncPlayGroupUpdate"
                && m["Data"]["Type"] == "UserJoined"
                && m["Data"]["Data"] == "bob"
        }));
    }

    #[tokio::test]
    async fn test_empty_queue_snapshot_uses_minus_one_playing_item_index() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let (tx, mut rx) = mpsc::channel::<String>(64);

        service.register_websocket(s1.session_id.clone(), tx).await;
        let _ = recv_json(&mut rx).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");
        let _ = recv_json(&mut rx).await;

        let _ = service
            .with_group_for_session(&s1, |g, sync_state| {
                g.playlist.clear();
                g.playing_item_index = None;
                g.touch();
                sync_state.send_queue_update_to(
                    g,
                    PlayQueueUpdateReason::NewPlaylist,
                    [s1.session_id.as_str()],
                );
            })
            .await;

        let queue_update = recv_json(&mut rx).await;
        assert_eq!(queue_update["MessageType"], "SyncPlayGroupUpdate");
        assert_eq!(queue_update["Data"]["Type"], "PlayQueue");
        assert_eq!(
            queue_update["Data"]["Data"]["Playlist"],
            serde_json::json!([])
        );
        assert_eq!(queue_update["Data"]["Data"]["PlayingItemIndex"], -1);

        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn test_create_group_requires_websocket_connection() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");

        let group = service.create_group(&s1, "party".to_string()).await;
        assert!(group.is_none());
    }

    #[tokio::test]
    async fn test_join_group_requires_websocket_connection() {
        let service = SyncPlayService::new();
        let s1 = make_session(make_user("u1", "alice"), "web");
        let s2 = make_session(make_user("u2", "bob"), "tv");

        let (tx1, _rx1) = mpsc::channel::<String>(64);
        service.register_websocket(s1.session_id.clone(), tx1).await;

        let group = service
            .create_group(&s1, "party".to_string())
            .await
            .expect("group creation should succeed");

        let joined = service.join_group(&s2, group.group_id, None).await;
        assert!(!joined);

        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .expect("group missing");
        assert_eq!(snapshot.participants.len(), 1);
    }
}
