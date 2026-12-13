//! SyncPlay operations that check the caller's media access before changing
//! group state.
use std::sync::Arc;

use crate::{
    application::client_sessions::access::MediaAccess,
    client_sessions::SessionCaller,
    syncplay::{
        models::{GroupInfoDto, PlayRequestDto, QueueRequestDto},
        service::SyncPlayService,
        QueueAccessSnapshot,
    },
};

/// Owned handles, built once at startup; clones share the same services.
#[derive(Clone)]
pub(crate) struct SyncPlayOperations {
    pub(crate) groups: Arc<SyncPlayService>,
    access: MediaAccess,
}

pub(crate) enum JoinOutcome {
    Accepted,
    AccessDenied,
    Rejected,
}
impl SyncPlayOperations {
    pub(crate) fn new(groups: Arc<SyncPlayService>, access: MediaAccess) -> Self {
        Self { groups, access }
    }

    async fn check_queue(
        &self,
        session: &SessionCaller,
        items: &[String],
    ) -> Result<Option<QueueAccessSnapshot>, sqlx::Error> {
        let Some(expected) = self.groups.queue_access(&session.session_id).await else {
            return Ok(None);
        };
        for user in &expected.users {
            if !self.access.allows(user, items, None).await? {
                self.groups
                    .send_library_access_denied_to_session(&session.session_id)
                    .await;
                return Ok(None);
            }
        }
        Ok(Some(expected))
    }

    pub(crate) async fn set_queue(
        &self,
        session: &SessionCaller,
        payload: PlayRequestDto,
    ) -> Result<(), sqlx::Error> {
        if let Some(expected) = self.check_queue(session, &payload.playing_queue).await? {
            self.groups
                .set_queue(session, payload, Some(expected), chrono::Utc::now())
                .await;
        }
        Ok(())
    }

    pub(crate) async fn queue_items(
        &self,
        session: &SessionCaller,
        payload: QueueRequestDto,
    ) -> Result<(), sqlx::Error> {
        if let Some(expected) = self.check_queue(session, &payload.item_ids).await? {
            self.groups
                .queue_items(session, payload, Some(expected))
                .await;
        }
        Ok(())
    }

    pub(crate) async fn join(
        &self,
        session: &SessionCaller,
        id: uuid::Uuid,
    ) -> Result<JoinOutcome, sqlx::Error> {
        let mut expected = None;
        if let Some((_, items)) = self.groups.group_snapshot(id).await {
            if !self.access.allows(&session.user.id, &items, None).await? {
                self.groups
                    .send_library_access_denied_to_session(&session.session_id)
                    .await;
                return Ok(JoinOutcome::AccessDenied);
            }
            expected = Some(items);
        }
        Ok(if self.groups.join_group(session, id, expected).await {
            JoinOutcome::Accepted
        } else {
            JoinOutcome::Rejected
        })
    }

    pub(crate) async fn list(
        &self,
        session: &SessionCaller,
    ) -> Result<Vec<GroupInfoDto>, sqlx::Error> {
        let mut groups = Vec::new();
        for (group, items) in self.groups.list_group_snapshots().await {
            if self.access.allows(&session.user.id, &items, None).await? {
                groups.push(group);
            }
        }
        Ok(groups)
    }

    pub(crate) async fn get(
        &self,
        session: &SessionCaller,
        id: uuid::Uuid,
    ) -> Result<Option<GroupInfoDto>, sqlx::Error> {
        let Some((group, items)) = self.groups.group_snapshot(id).await else {
            return Ok(None);
        };
        if !self.access.allows(&session.user.id, &items, None).await? {
            return Ok(None);
        }
        Ok(Some(group))
    }
}
