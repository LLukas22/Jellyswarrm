//! Which copy of a merged item plays when the client names no version of it.
//! These are hints: a named version or a play session always wins, and a hint
//! whose server is not usable leaves the normal choice in place.
use jellyswarrm_media::{ServerId, VirtualItemId};
use tracing::warn;

use crate::{
    error::ApplicationError,
    media::storage::MappedMember,
    playback::ResumePoint,
    request::caller::{AuthorizedTarget, RequestContext},
    services::Services,
};

/// A backend to start on, and the version there if the hint knows one.
type Start = (AuthorizedTarget, Option<VirtualItemId>);

/// The copy the viewer stopped at `ticks`, else the server of the previous
/// episode, else the version they chose before, else the best version. The last
/// two need `prefer_best_version`.
pub(crate) async fn preferred_start(
    state: &Services,
    context: &RequestContext,
    item: &VirtualItemId,
    ticks: i64,
    series: Option<&EpisodeSeries>,
) -> Result<Option<Start>, ApplicationError> {
    let media = &state.media_storage;
    let Some(group) = media.get_media_version_group(item).await? else {
        return Ok(None);
    };
    let viewer = context.viewer_key();
    let copies = media.get_media_version_members(group.id, Some(viewer));
    let copies = copies.await?;
    if ticks > 0 {
        let start = resumed_copy(state, context, group.id, &copies, ticks).await?;
        if start.is_some() {
            return Ok(start);
        }
    }
    let previous = match series {
        Some(series) => series.server(state).await,
        None => None,
    };
    let version = if state.prefer_best_version_enabled().await {
        state.version_hints.preferred_server(viewer, group.id).await
    } else {
        None
    };
    for server in [previous, version].into_iter().flatten() {
        if copies.iter().any(|copy| copy.server.id == server) {
            if let Ok(target) = context.target(server) {
                return Ok(Some((target, None)));
            }
        }
    }
    Ok(None)
}

/// A resume position belongs to one copy. Of several stopped at the same
/// position, the one played last.
async fn resumed_copy(
    state: &Services,
    context: &RequestContext,
    group: i64,
    copies: &[MappedMember],
    ticks: i64,
) -> Result<Option<Start>, ApplicationError> {
    let mut latest: Option<(ResumePoint, AuthorizedTarget, i64)> = None;
    for copy in copies {
        let Ok(target) = context.target(copy.server.id) else {
            continue;
        };
        let Some(session) = target.session() else {
            continue;
        };
        let item = &copy.mapping.virtual_media_id;
        let Some(point) = state.playback_registry.resume_point(session, item).await else {
            continue;
        };
        let newest = latest
            .as_ref()
            .is_none_or(|(other, ..)| point.played_at > other.played_at);
        if point.ticks == ticks && newest {
            latest = Some((point, target, copy.mapping.id));
        }
    }
    let Some((point, target, copy)) = latest else {
        return Ok(None);
    };
    let mut source = point.source;
    // The library and the Resume row can group the same copies differently, so
    // the version may have no route in this group yet.
    if let Some(id) = &source {
        let media = &state.media_storage;
        let route = media.get_media_version_source_route(group, id).await?;
        source = source.filter(|_| route.is_some_and(|route| route.id == copy));
    }
    Ok(Some((target, source)))
}

/// Remember the server of a version the viewer started by naming it, so a later
/// start without one (resuming from the home screen) stays on that copy.
///
/// Playback already succeeded, so a lookup failure only skips the hint.
pub(crate) async fn remember_choice(
    state: &Services,
    context: &RequestContext,
    item: &VirtualItemId,
    server: ServerId,
) {
    if !state.prefer_best_version_enabled().await {
        return;
    }
    match state.media_storage.get_media_version_group(item).await {
        Ok(Some(group)) => {
            let (hints, viewer) = (&state.version_hints, context.viewer_key());
            hints.remember_choice(viewer, group.id, server).await;
        }
        Ok(None) => {}
        Err(error) => warn!(
            error = &error as &dyn std::error::Error,
            "Could not remember the chosen media version"
        ),
    }
}

/// The series an episode belongs to, as one client plays it. Its episodes keep
/// playing from the same server.
pub(crate) struct EpisodeSeries {
    client_session: String,
    series_id: String,
}

impl EpisodeSeries {
    pub(crate) async fn of(
        state: &Services,
        context: &RequestContext,
        item: &VirtualItemId,
    ) -> Result<Option<Self>, ApplicationError> {
        let named_device = context
            .device()
            .is_some_and(|device| !device.device_id.is_empty());
        let (Some(user), Some(client), true) =
            (context.user(), context.client_session(), named_device)
        else {
            return Ok(None);
        };
        let media = &state.media_storage;
        let Some(series_id) = media.get_episode_series_id(item, user.id.as_str()).await? else {
            return Ok(None);
        };
        Ok(Some(Self {
            client_session: client.to_owned(),
            series_id,
        }))
    }

    async fn server(&self, state: &Services) -> Option<ServerId> {
        let sessions = &state.client_sessions;
        sessions
            .preferred_episode_server(&self.client_session, &self.series_id)
            .await
    }

    pub(crate) async fn remember(&self, state: &Services, server: ServerId) {
        let sessions = &state.client_sessions;
        sessions
            .remember_episode_server(&self.client_session, &self.series_id, server)
            .await;
    }
}
