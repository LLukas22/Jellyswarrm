//! The commands members send. Each changes its group and tells the members
//! under the service's write lock; HTTP callers cannot supply arbitrary changes.
use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use super::{
    models::*,
    service::{notify, SyncPlayService},
};
use crate::client_sessions::{connections::ConnectionHub, SessionCaller};

/// Capture before awaiting access checks; revalidate group identity as well as
/// membership when the command commits under the service's exclusive lock.
pub(crate) struct QueueAccessSnapshot {
    group_id: Uuid,
    participants: HashSet<String>,
    pub(crate) users: HashSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QueueOutcome {
    Applied,
    NotInGroup,
    AccessChanged,
}

fn queue_entries(item_ids: Vec<String>) -> impl Iterator<Item = SyncPlayQueueItem> {
    item_ids.into_iter().map(|item_id| SyncPlayQueueItem {
        item_id,
        playlist_item_id: Uuid::new_v4(),
    })
}

impl SyncPlayGroup {
    pub(crate) fn queue_access_snapshot(&self) -> QueueAccessSnapshot {
        QueueAccessSnapshot {
            group_id: self.group_id,
            participants: self.participants.keys().cloned().collect(),
            users: self
                .participants
                .values()
                .map(|p| p.user_id.clone())
                .collect(),
        }
    }

    fn replace_queue(&mut self, payload: PlayRequestDto, now: DateTime<Utc>) {
        self.playlist = queue_entries(payload.playing_queue).collect();
        self.playing_item_index = if self.playlist.is_empty() {
            None
        } else {
            Some(payload.playing_item_position.min(self.playlist.len() - 1))
        };
        self.set_position(payload.start_position_ticks, now);
        self.pending_position_ticks = Some(self.start_position_ticks);
        self.is_playing = true;
        if self.playlist.is_empty() {
            self.state = GroupStateType::Idle;
            self.is_playing = false;
            self.set_position(0, now);
            self.pending_position_ticks = None;
        } else {
            self.transition_to_waiting();
        }
        self.last_updated_at = now;
    }
}

impl SyncPlayService {
    pub(crate) async fn queue_items(
        &self,
        session: &SessionCaller,
        payload: QueueRequestDto,
        checked: QueueAccessSnapshot,
    ) -> QueueOutcome {
        self.change_queue(session, checked, |group, hub| {
            let items = queue_entries(payload.item_ids);
            let reason = match payload.mode {
                GroupQueueMode::Queue => {
                    group.playlist.extend(items);
                    PlayQueueUpdateReason::Queue
                }
                GroupQueueMode::QueueNext => {
                    let index = group.playing_item_index.map_or(0, |index| index + 1);
                    group.playlist.splice(index..index, items);
                    PlayQueueUpdateReason::QueueNext
                }
            };
            if group.playing_item_index.is_none() && !group.playlist.is_empty() {
                group.playing_item_index = Some(0);
            }
            group.touch();
            group.broadcast_queue_update(hub, reason);
        })
        .await
    }

    pub(crate) async fn set_queue(
        &self,
        session: &SessionCaller,
        payload: PlayRequestDto,
        checked: QueueAccessSnapshot,
        now: DateTime<Utc>,
    ) -> QueueOutcome {
        self.change_queue(session, checked, |group, hub| {
            group.replace_queue(payload, now);
            group.broadcast_queue_update(hub, PlayQueueUpdateReason::NewPlaylist);
            if group.playlist.is_empty() {
                group.broadcast_command(hub, SendCommandType::Stop, None);
                group.broadcast_state_update(hub, "Stop");
            } else {
                group.broadcast_state_update(hub, "Play");
                group.resolve_waiting(hub, "Ready");
            }
        })
        .await
    }

    /// Change the queue only if the group is still the one whose access was checked.
    async fn change_queue(
        &self,
        session: &SessionCaller,
        checked: QueueAccessSnapshot,
        change: impl FnOnce(&mut SyncPlayGroup, &ConnectionHub),
    ) -> QueueOutcome {
        self.with_group_for_session(session, |group, hub| {
            if !checked.matches(group) {
                let denied = GroupUpdateType::LibraryAccessDenied;
                notify(hub, &session.session_id, group.group_id, denied);
                return QueueOutcome::AccessChanged;
            }
            change(group, hub);
            QueueOutcome::Applied
        })
        .await
        .unwrap_or(QueueOutcome::NotInGroup)
    }

    pub(crate) async fn set_playlist_item(
        &self,
        session: &SessionCaller,
        payload: SetPlaylistItemRequestDto,
    ) {
        self.with_group_for_session(session, |group, hub| {
            if let Some(index) = group.position_of(payload.playlist_item_id) {
                let reason = PlayQueueUpdateReason::SetCurrentItem;
                group.play_from_start(hub, index, reason, "SetPlaylistItem");
            }
        })
        .await;
    }

    pub(crate) async fn remove_from_playlist(
        &self,
        session: &SessionCaller,
        payload: RemoveFromPlaylistRequestDto,
    ) {
        self.with_group_for_session(session, |group, hub| {
            let current = group.current_playlist_item_id();
            if payload.clear_playlist {
                group.playlist.clear();
            } else {
                let to_remove: HashSet<_> = payload.playlist_item_ids.into_iter().collect();
                group
                    .playlist
                    .retain(|item| !to_remove.contains(&item.playlist_item_id));
            }
            group.playing_item_index = if payload.clear_playing_item {
                None
            } else {
                group.position_of(current)
            };
            let stop = group.playlist.is_empty()
                || (!current.is_nil() && group.playing_item_index.is_none());
            if stop {
                group.reset_playback();
            }
            group.touch();
            group.broadcast_queue_update(hub, PlayQueueUpdateReason::RemoveItems);
            if stop {
                group.broadcast_command(hub, SendCommandType::Stop, None);
                let reason = if payload.clear_playlist {
                    "RemoveFromPlaylist"
                } else {
                    "Stop"
                };
                group.broadcast_state_update(hub, reason);
            }
        })
        .await;
    }

    pub(crate) async fn move_playlist_item(
        &self,
        session: &SessionCaller,
        payload: MovePlaylistItemRequestDto,
    ) {
        self.with_group_for_session(session, |group, hub| {
            if let Some(index) = group.position_of(payload.playlist_item_id) {
                let current = group.current_playlist_item_id();
                let item = group.playlist.remove(index);
                let new_index = payload.new_index.min(group.playlist.len());
                group.playlist.insert(new_index, item);
                if let Some(playing) = group.position_of(current) {
                    group.playing_item_index = Some(playing);
                }
                group.touch();
                group.broadcast_queue_update(hub, PlayQueueUpdateReason::MoveItem);
            }
        })
        .await;
    }

    pub(crate) async fn unpause(&self, session: &SessionCaller) {
        self.with_group_for_session(session, |group, hub| {
            if group.state == GroupStateType::Playing || group.playing_item_index.is_none() {
                return;
            }
            group.is_playing = true;
            group.state = GroupStateType::Waiting;
            group.resolve_waiting(hub, "Unpause");
        })
        .await;
    }

    pub(crate) async fn pause(&self, session: &SessionCaller) {
        self.with_group_for_session(session, |group, hub| {
            if matches!(group.state, GroupStateType::Idle | GroupStateType::Paused) {
                return;
            }
            let position = group.freeze_at_estimated_position(Utc::now());
            group.state = GroupStateType::Paused;
            group.is_playing = false;
            group.pending_position_ticks = None;
            group.touch();
            group.broadcast_command(hub, SendCommandType::Pause, Some(position));
            group.broadcast_state_update(hub, "Pause");
        })
        .await;
    }

    pub(crate) async fn stop(&self, session: &SessionCaller) {
        self.with_group_for_session(session, |group, hub| {
            group.reset_playback();
            group.touch();
            group.broadcast_command(hub, SendCommandType::Stop, None);
            group.broadcast_state_update(hub, "Stop");
        })
        .await;
    }

    pub(crate) async fn seek(&self, session: &SessionCaller, payload: SeekRequestDto) {
        self.with_group_for_session(session, |group, hub| {
            if group.playing_item_index.is_none() {
                return;
            }
            group.set_position(payload.position_ticks, Utc::now());
            group.pending_position_ticks = Some(group.start_position_ticks);
            group.transition_to_waiting();
            group.touch();
            group.broadcast_command(hub, SendCommandType::Seek, Some(group.start_position_ticks));
            group.broadcast_state_update(hub, "Seek");
            group.resolve_waiting(hub, "Ready");
        })
        .await;
    }

    pub(crate) async fn buffering(&self, session: &SessionCaller, payload: BufferRequestDto) {
        self.report_buffering(session, payload, true).await;
    }

    pub(crate) async fn ready(&self, session: &SessionCaller, payload: BufferRequestDto) {
        self.report_buffering(session, payload, false).await;
    }

    async fn report_buffering(
        &self,
        session: &SessionCaller,
        payload: BufferRequestDto,
        buffering: bool,
    ) {
        self.with_group_for_session(session, |group, hub| {
            if group.state == GroupStateType::Idle
                || group.playing_item_index.is_none()
                || group.correct_playlist(hub, payload.playlist_item_id, &session.session_id)
            {
                return;
            }
            let Some(member) = group.participants.get_mut(&session.session_id) else {
                return;
            };
            let when = sanitize_client_when(payload.when);
            if !member.is_connected || member.last_client_when.is_some_and(|last| when < last) {
                return;
            }
            member.last_client_when = Some(when);
            member.is_buffering = buffering;
            if !buffering {
                group.resolve_waiting(hub, "Ready");
                return;
            }
            // Only the first buffering device freezes the group clock. Later reports
            // describe local playback and cannot change the group's resume intent.
            if member.ignore_wait || group.state == GroupStateType::Waiting {
                return;
            }
            let was_playing = group.state == GroupStateType::Playing;
            let position = if was_playing {
                group.freeze_at_estimated_position(Utc::now())
            } else {
                payload.position_ticks.max(0)
            };
            group.pending_position_ticks = Some(position);
            group.is_playing = was_playing || payload.is_playing;
            group.state = GroupStateType::Waiting;
            group.touch();
            if was_playing {
                group.broadcast_command(hub, SendCommandType::Pause, Some(position));
            }
            group.broadcast_state_update(hub, "Buffer");
        })
        .await;
    }

    pub(crate) async fn set_ignore_wait(
        &self,
        session: &SessionCaller,
        payload: IgnoreWaitRequestDto,
    ) {
        self.with_group_for_session(session, |group, hub| {
            if let Some(member) = group.participants.get_mut(&session.session_id) {
                member.ignore_wait = payload.ignore_wait;
            }
            group.touch();
            group.resolve_waiting(hub, "IgnoreWait");
        })
        .await;
    }

    pub(crate) async fn next_item(&self, session: &SessionCaller, item: Option<Uuid>) {
        self.with_group_for_session(session, |group, hub| {
            group.navigate(hub, item, 1, PlayQueueUpdateReason::NextItem, "NextItem")
        })
        .await;
    }

    pub(crate) async fn previous_item(&self, session: &SessionCaller, item: Option<Uuid>) {
        self.with_group_for_session(session, |group, hub| {
            group.navigate(
                hub,
                item,
                -1,
                PlayQueueUpdateReason::PreviousItem,
                "PreviousItem",
            )
        })
        .await;
    }

    pub(crate) async fn set_repeat_mode(
        &self,
        session: &SessionCaller,
        payload: SetRepeatModeRequestDto,
    ) {
        self.with_group_for_session(session, |group, hub| {
            group.repeat_mode = payload.mode;
            group.touch();
            group.broadcast_queue_update(hub, PlayQueueUpdateReason::RepeatMode);
        })
        .await;
    }

    pub(crate) async fn set_shuffle_mode(
        &self,
        session: &SessionCaller,
        payload: SetShuffleModeRequestDto,
    ) {
        self.with_group_for_session(session, |group, hub| {
            group.shuffle_mode = payload.mode;
            group.touch();
            group.broadcast_queue_update(hub, PlayQueueUpdateReason::ShuffleMode);
        })
        .await;
    }

    pub(crate) async fn ping(&self, session: &SessionCaller, payload: PingRequestDto) {
        self.with_group_for_session(session, |group, _| {
            if let Some(member) = group.participants.get_mut(&session.session_id) {
                // Bound scheduling even if a device reports an invalid RTT.
                member.ping = payload.ping.clamp(0.0, 2500.0).round() as u64;
            }
        })
        .await;
    }
}

impl QueueAccessSnapshot {
    fn matches(&self, group: &SyncPlayGroup) -> bool {
        self.group_id == group.group_id
            && self.participants.len() == group.participants.len()
            && group
                .participants
                .keys()
                .all(|id| self.participants.contains(id))
    }
}

impl SyncPlayGroup {
    fn position_of(&self, playlist_item_id: Uuid) -> Option<usize> {
        let mut items = self.playlist.iter();
        items.position(|item| item.playlist_item_id == playlist_item_id)
    }

    fn reset_playback(&mut self) {
        for member in self.participants.values_mut() {
            member.is_buffering = false;
        }
        self.state = GroupStateType::Idle;
        self.is_playing = false;
        self.set_position(0, Utc::now());
        self.pending_position_ticks = None;
    }

    /// Wait for everyone at the start of another item.
    fn play_from_start(
        &mut self,
        hub: &ConnectionHub,
        index: usize,
        reason: PlayQueueUpdateReason,
        label: &'static str,
    ) {
        self.playing_item_index = Some(index);
        self.set_position(0, Utc::now());
        self.pending_position_ticks = Some(0);
        self.transition_to_waiting();
        self.touch();
        self.broadcast_queue_update(hub, reason);
        self.broadcast_state_update(hub, label);
        self.resolve_waiting(hub, "Ready");
    }

    fn navigate(
        &mut self,
        hub: &ConnectionHub,
        from: Option<Uuid>,
        direction: isize,
        reason: PlayQueueUpdateReason,
        label: &'static str,
    ) {
        if self.playlist.is_empty() {
            return;
        }
        let current = from
            .and_then(|id| self.position_of(id))
            .or(self.playing_item_index)
            .unwrap_or(0);
        let index = (current as isize + direction).rem_euclid(self.playlist.len() as isize);
        self.play_from_start(hub, index as usize, reason, label);
    }

    /// A report about another item than the current one comes from a device
    /// that is behind. Send it the queue instead of applying the report.
    fn correct_playlist(&self, hub: &ConnectionHub, reported: Option<Uuid>, session: &str) -> bool {
        let current = self.current_playlist_item_id();
        let behind = !current.is_nil() && reported.is_some_and(|reported| reported != current);
        if behind {
            self.send_queue_update_to(hub, PlayQueueUpdateReason::SetCurrentItem, [session]);
        }
        behind
    }
}

fn sanitize_client_when(when: DateTime<Utc>) -> DateTime<Utc> {
    when.min(Utc::now() + Duration::seconds(2))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use tokio::sync::mpsc;

    use crate::auth::service::{LocalCredential, LocalUser};

    use super::*;

    async fn fixture() -> (SyncPlayService, SessionCaller, mpsc::Receiver<String>) {
        let service = SyncPlayService::new();
        let session = SessionCaller {
            login_token: None,
            session_id: "caller".into(),
            user: LocalUser {
                id: "user".into(),
                login_id: None,
                fixture_token: "key".into(),
                original_username: "User".into(),
                local_credential: LocalCredential::Passwordless,
            },
        };
        let (tx, mut rx) = mpsc::channel(128);
        service
            .register_websocket(session.session_id.clone(), tx)
            .await;
        service
            .create_group(&session, "Party".into())
            .await
            .unwrap();
        let checked = snapshot(&service, &session).await.queue_access_snapshot();
        service
            .set_queue(
                &session,
                PlayRequestDto {
                    playing_queue: vec!["one".into(), "two".into(), "three".into()],
                    playing_item_position: 1,
                    start_position_ticks: 0,
                },
                checked,
                Utc::now(),
            )
            .await;
        drain(&mut rx);
        (service, session, rx)
    }

    async fn snapshot(service: &SyncPlayService, session: &SessionCaller) -> SyncPlayGroup {
        service
            .get_group_snapshot_for_session(&session.session_id)
            .await
            .unwrap()
    }

    fn drain(rx: &mut mpsc::Receiver<String>) -> Vec<Value> {
        let mut messages = Vec::new();
        while let Ok(message) = rx.try_recv() {
            messages.push(serde_json::from_str(&message).unwrap());
        }
        messages
    }

    #[tokio::test]
    async fn playlist_edits_preserve_current_identity_and_publish_queue_before_stop() {
        let (service, session, mut rx) = fixture().await;
        let group = snapshot(&service, &session).await;
        let current = group.current_playlist_item_id();
        service
            .move_playlist_item(
                &session,
                MovePlaylistItemRequestDto {
                    playlist_item_id: group.playlist[0].playlist_item_id,
                    new_index: usize::MAX,
                },
            )
            .await;
        assert_eq!(
            snapshot(&service, &session)
                .await
                .current_playlist_item_id(),
            current
        );
        service
            .remove_from_playlist(
                &session,
                RemoveFromPlaylistRequestDto {
                    playlist_item_ids: vec![group.playlist[2].playlist_item_id],
                    clear_playlist: false,
                    clear_playing_item: false,
                },
            )
            .await;
        assert_eq!(
            snapshot(&service, &session)
                .await
                .current_playlist_item_id(),
            current
        );
        drain(&mut rx);
        service
            .remove_from_playlist(
                &session,
                RemoveFromPlaylistRequestDto {
                    playlist_item_ids: vec![],
                    clear_playlist: true,
                    clear_playing_item: false,
                },
            )
            .await;
        let group = snapshot(&service, &session).await;
        assert!(group.playlist.is_empty());
        assert_eq!(group.playing_item_index, None);
        assert_eq!(group.pending_position_ticks, None);
        assert_eq!(group.state, GroupStateType::Idle);
        assert!(!group.is_playing);
        let messages = drain(&mut rx);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["Data"]["Type"], "PlayQueue");
        assert_eq!(messages[1]["Data"]["Command"], "Stop");
        assert_eq!(messages[2]["Data"]["Data"]["Reason"], "RemoveFromPlaylist");
    }

    #[tokio::test]
    async fn navigation_wraps_and_unknown_item_selection_is_a_noop() {
        let (service, session, mut rx) = fixture().await;
        service
            .set_playlist_item(
                &session,
                SetPlaylistItemRequestDto {
                    playlist_item_id: Uuid::new_v4(),
                },
            )
            .await;
        assert!(drain(&mut rx).is_empty());
        let group = snapshot(&service, &session).await;
        service
            .next_item(&session, Some(group.playlist[2].playlist_item_id))
            .await;
        assert_eq!(
            snapshot(&service, &session).await.playing_item_index,
            Some(0)
        );
        service.previous_item(&session, None).await;
        let group = snapshot(&service, &session).await;
        assert_eq!(group.playing_item_index, Some(2));
        assert_eq!(group.pending_position_ticks, Some(0));
        assert_eq!(group.state, GroupStateType::Waiting);
    }

    #[tokio::test]
    async fn seek_ready_pause_stop_preserve_timing_and_notification_contracts() {
        let (service, session, mut rx) = fixture().await;
        service
            .seek(
                &session,
                SeekRequestDto {
                    position_ticks: -10,
                },
            )
            .await;
        let messages = drain(&mut rx);
        assert_eq!(messages[0]["Data"]["Command"], "Seek");
        assert_eq!(messages[0]["Data"]["PositionTicks"], 0);
        assert_eq!(messages[1]["Data"]["Data"]["Reason"], "Seek");
        service
            .ready(
                &session,
                BufferRequestDto {
                    when: Utc::now(),
                    position_ticks: 0,
                    is_playing: true,
                    playlist_item_id: None,
                },
            )
            .await;
        assert_eq!(
            snapshot(&service, &session).await.state,
            GroupStateType::Playing
        );
        service.pause(&session).await;
        let group = snapshot(&service, &session).await;
        assert_eq!(group.state, GroupStateType::Paused);
        assert!(!group.is_playing);
        assert!(group.pending_position_ticks.is_none());
        service.unpause(&session).await;
        assert_eq!(
            snapshot(&service, &session).await.state,
            GroupStateType::Playing
        );
        service.stop(&session).await;
        let group = snapshot(&service, &session).await;
        assert_eq!(group.start_position_ticks, 0);
        assert!(!group.is_playing);
        assert_eq!(group.state, GroupStateType::Idle);
    }

    #[tokio::test]
    async fn ignored_buffering_and_duplicate_unpause_leave_the_playback_clock_alone() {
        let (service, session, mut rx) = fixture().await;
        service.ping(&session, PingRequestDto { ping: 1e30 }).await;
        service
            .set_ignore_wait(&session, IgnoreWaitRequestDto { ignore_wait: true })
            .await;
        let playing = snapshot(&service, &session).await;
        assert_eq!(playing.ping_delay_ms(), 5000);
        drain(&mut rx);
        service
            .buffering(
                &session,
                BufferRequestDto {
                    when: Utc::now(),
                    position_ticks: 0,
                    is_playing: false,
                    playlist_item_id: None,
                },
            )
            .await;
        service.unpause(&session).await;
        let after = snapshot(&service, &session).await;
        assert_eq!(after.position_base_when, playing.position_base_when);
        assert!(drain(&mut rx).is_empty());
        service
            .seek(
                &session,
                SeekRequestDto {
                    position_ticks: 345,
                },
            )
            .await;
        let after = snapshot(&service, &session).await;
        assert_eq!(after.state, GroupStateType::Playing);
        assert_eq!(after.start_position_ticks, 345);
    }

    #[tokio::test]
    async fn removing_active_item_stops_even_with_other_items_queued() {
        let (service, session, mut rx) = fixture().await;
        let current = snapshot(&service, &session)
            .await
            .current_playlist_item_id();
        service
            .remove_from_playlist(
                &session,
                RemoveFromPlaylistRequestDto {
                    playlist_item_ids: vec![current],
                    clear_playlist: false,
                    clear_playing_item: false,
                },
            )
            .await;
        let group = snapshot(&service, &session).await;
        assert_eq!(group.state, GroupStateType::Idle);
        assert_eq!(group.playlist.len(), 2);
        assert_eq!(drain(&mut rx)[1]["Data"]["Command"], "Stop");
        service
            .buffering(
                &session,
                BufferRequestDto {
                    when: Utc::now(),
                    position_ticks: 0,
                    is_playing: true,
                    playlist_item_id: Some(current),
                },
            )
            .await;
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn stale_and_wrong_playlist_reports_cannot_mutate_participant_state() {
        let (service, session, mut rx) = fixture().await;
        let when = Utc::now();
        service
            .ready(
                &session,
                BufferRequestDto {
                    when,
                    position_ticks: 0,
                    is_playing: true,
                    playlist_item_id: None,
                },
            )
            .await;
        drain(&mut rx);
        service
            .buffering(
                &session,
                BufferRequestDto {
                    when: when - Duration::milliseconds(10),
                    position_ticks: 42,
                    is_playing: false,
                    playlist_item_id: None,
                },
            )
            .await;
        assert!(drain(&mut rx).is_empty());
        assert_eq!(
            snapshot(&service, &session).await.state,
            GroupStateType::Playing
        );
        service
            .buffering(
                &session,
                BufferRequestDto {
                    when,
                    position_ticks: 42,
                    is_playing: false,
                    playlist_item_id: Some(Uuid::new_v4()),
                },
            )
            .await;
        let messages = drain(&mut rx);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["Data"]["Type"], "PlayQueue");
        assert!(!snapshot(&service, &session).await.participants[&session.session_id].is_buffering);
    }

    #[tokio::test]
    async fn queue_appends_preserve_order_and_reject_stale_access() {
        let (service, session, _rx) = fixture().await;
        let group = snapshot(&service, &session).await;
        let current = group.current_playlist_item_id();
        assert_eq!(
            service
                .queue_items(
                    &session,
                    QueueRequestDto {
                        item_ids: vec!["next-a".into(), "next-b".into()],
                        mode: GroupQueueMode::QueueNext
                    },
                    group.queue_access_snapshot()
                )
                .await,
            QueueOutcome::Applied
        );
        let group = snapshot(&service, &session).await;
        assert_eq!(
            group.queue_item_ids(),
            ["one", "two", "next-a", "next-b", "three"]
        );
        assert_eq!(group.current_playlist_item_id(), current);
        let checked = group.queue_access_snapshot();
        service.leave_group(&session).await;
        service
            .create_group(&session, "Different".into())
            .await
            .unwrap();
        assert_eq!(
            service
                .queue_items(
                    &session,
                    QueueRequestDto {
                        item_ids: vec!["stale".into()],
                        mode: GroupQueueMode::Queue
                    },
                    checked
                )
                .await,
            QueueOutcome::AccessChanged
        );
        assert!(snapshot(&service, &session).await.playlist.is_empty());
    }

    #[tokio::test]
    async fn queue_append_rejects_membership_changes_during_authorization() {
        let (service, session, mut rx) = fixture().await;
        let group = snapshot(&service, &session).await;
        let checked = group.queue_access_snapshot();
        let mut other = session.clone();
        other.session_id = "other-session".into();
        other.user.id = "other-user".into();
        let (tx, mut other_rx) = mpsc::channel(64);
        service
            .register_websocket(other.session_id.clone(), tx)
            .await;
        service.join_group(&other, group.group_id, None).await;
        drain(&mut rx);
        drain(&mut other_rx);
        assert_eq!(
            service
                .queue_items(
                    &session,
                    QueueRequestDto {
                        item_ids: vec!["unchecked-for-other".into()],
                        mode: GroupQueueMode::Queue
                    },
                    checked
                )
                .await,
            QueueOutcome::AccessChanged
        );
        assert_eq!(
            snapshot(&service, &session).await.queue_item_ids(),
            group.queue_item_ids()
        );
        let messages = drain(&mut rx);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["Data"]["Type"], "LibraryAccessDenied");
        assert!(drain(&mut other_rx).is_empty());
    }

    #[tokio::test]
    async fn ignore_wait_and_mode_commands_update_only_their_owned_state() {
        let (service, session, mut rx) = fixture().await;
        service
            .set_ignore_wait(&session, IgnoreWaitRequestDto { ignore_wait: true })
            .await;
        let group = snapshot(&service, &session).await;
        assert!(group.participants[&session.session_id].ignore_wait);
        assert_eq!(group.state, GroupStateType::Playing);
        service.ping(&session, PingRequestDto { ping: -5.0 }).await;
        assert_eq!(
            snapshot(&service, &session).await.participants[&session.session_id].ping,
            0
        );
        service.ping(&session, PingRequestDto { ping: 12.6 }).await;
        assert_eq!(
            snapshot(&service, &session).await.participants[&session.session_id].ping,
            13
        );
        drain(&mut rx);
        // Parse wire enums to exercise the same values accepted by adapters.
        service
            .set_repeat_mode(
                &session,
                serde_json::from_value(serde_json::json!({"Mode":"RepeatAll"})).unwrap(),
            )
            .await;
        service
            .set_shuffle_mode(
                &session,
                serde_json::from_value(serde_json::json!({"Mode":"Shuffle"})).unwrap(),
            )
            .await;
        let group = snapshot(&service, &session).await;
        assert_eq!(group.queue_item_ids(), ["one", "two", "three"]);
        let messages = drain(&mut rx);
        assert_eq!(messages[0]["Data"]["Data"]["RepeatMode"], "RepeatAll");
        assert_eq!(messages[1]["Data"]["Data"]["ShuffleMode"], "Shuffle");
    }

    fn session(id: &str) -> SessionCaller {
        SessionCaller {
            login_token: None,
            session_id: id.into(),
            user: LocalUser {
                id: id.into(),
                login_id: None,
                fixture_token: "key".into(),
                original_username: id.into(),
                local_credential: LocalCredential::Passwordless,
            },
        }
    }
    fn payload(items: &[&str]) -> PlayRequestDto {
        PlayRequestDto {
            playing_queue: items.iter().map(|s| (*s).into()).collect(),
            playing_item_position: 99,
            start_position_ticks: -1,
        }
    }

    #[tokio::test]
    async fn queue_command_preserves_transition_invariants_and_uses_supplied_time() {
        let service = SyncPlayService::new();
        let caller = session("caller");
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        service
            .register_websocket(caller.session_id.clone(), tx)
            .await;
        let group = service.create_group(&caller, "party".into()).await.unwrap();
        let now = Utc::now();
        let checked = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .unwrap()
            .queue_access_snapshot();
        assert_eq!(
            service
                .set_queue(&caller, payload(&["one", "two"]), checked, now)
                .await,
            QueueOutcome::Applied
        );
        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .unwrap();
        assert_eq!(snapshot.playing_item_index, Some(1));
        assert_eq!(snapshot.state, GroupStateType::Waiting);
        assert_eq!(snapshot.pending_position_ticks, Some(0));
        assert_eq!(snapshot.last_updated_at, now);
        assert!(snapshot.participants.values().all(|p| p.is_buffering));
        let checked = snapshot.queue_access_snapshot();
        service.set_queue(&caller, payload(&[]), checked, now).await;
        let snapshot = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .unwrap();
        assert_eq!(snapshot.state, GroupStateType::Idle);
        assert_eq!(snapshot.playing_item_index, None);
        assert_eq!(snapshot.pending_position_ticks, None);
        assert!(!snapshot.is_playing);
    }

    #[tokio::test]
    async fn membership_or_group_changes_during_access_checks_do_not_commit() {
        let service = SyncPlayService::new();
        let caller = session("caller");
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        service
            .register_websocket(caller.session_id.clone(), tx)
            .await;
        let other = session("other");
        let (tx, _other_rx) = tokio::sync::mpsc::channel(64);
        service
            .register_websocket(other.session_id.clone(), tx)
            .await;
        let group = service.create_group(&caller, "party".into()).await.unwrap();
        let checked = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .unwrap()
            .queue_access_snapshot();
        service.join_group(&other, group.group_id, None).await;
        assert_eq!(
            service
                .set_queue(&caller, payload(&["secret"]), checked, Utc::now())
                .await,
            QueueOutcome::AccessChanged
        );
        assert!(service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .unwrap()
            .playlist
            .is_empty());
        service.leave_group(&other).await;
        let checked = service
            .get_group_snapshot_by_id(group.group_id)
            .await
            .unwrap()
            .queue_access_snapshot();
        service.leave_group(&caller).await;
        let replacement = service
            .create_group(&caller, "replacement".into())
            .await
            .unwrap();
        assert_ne!(replacement.group_id, group.group_id);
        assert_eq!(
            service
                .set_queue(&caller, payload(&["stale-group"]), checked, Utc::now())
                .await,
            QueueOutcome::AccessChanged
        );
        assert!(service
            .get_group_snapshot_by_id(replacement.group_id)
            .await
            .unwrap()
            .playlist
            .is_empty());
    }
}
