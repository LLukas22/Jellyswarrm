//! Which backend plays an item, and which of its copies. An owner the request
//! names is final: nothing here falls back to another backend.
use jellyswarrm_media::VirtualItemId;

use tracing::debug;

use crate::{
    domain::{ids::PlaybackSessionId, user_id::UserId},
    error::ApplicationError,
    media::storage::{MappedMember, MediaMapping, MediaStorageService},
    playback::{PlaybackRegistry, PlaybackSession},
    request::caller::{AuthorizedTarget, RequestContext},
    services::Services,
};

/// What a playback request names: an item, maybe one version of it, and maybe
/// the play session it belongs to.
#[derive(Clone, Copy)]
pub(crate) struct PlaybackIntent<'a> {
    pub(crate) item: &'a VirtualItemId,
    pub(crate) source: Option<&'a VirtualItemId>,
    pub(crate) binding: Option<&'a PlaybackSession>,
}

/// The backend that plays an item. `member` is its copy of a merged item.
pub(crate) struct PlaybackTarget {
    pub(crate) backend: AuthorizedTarget,
    pub(crate) member: Option<MediaMapping>,
}

impl PlaybackIntent<'_> {
    /// The play session decides, then the named version, then `default`. The
    /// first two have to be online, `require_online` asks the same of `default`.
    pub(crate) async fn select(
        self,
        state: &Services,
        context: &RequestContext,
        default: AuthorizedTarget,
        require_online: bool,
    ) -> Result<PlaybackTarget, ApplicationError> {
        let (media, servers) = (&state.media_storage, &state.server_storage);
        if let Some(owner) = self.binding.map(|binding| binding.server_id) {
            if servers.get_server_by_id(owner).await?.is_none() {
                let registry = &state.playback_registry;
                registry.remove_sessions_for_server(owner).await;
                return Err(ApplicationError::Unavailable);
            }
        }
        let merged = media.get_media_version_group(self.item).await?.is_some();
        let copies = if merged {
            self.copies(media, context.viewer_key()).await?
        } else {
            Vec::new()
        };
        let named = match (self.binding, self.source()) {
            (Some(binding), _) => Some(binding.server_id),
            (None, Some(_)) => copies.first().map(|copy| copy.server.id),
            (None, None) => None,
        };
        let owner = named.unwrap_or(default.server().id);
        let backend = if default.server().id == owner {
            default
        } else {
            context.target(owner)?
        };
        let online = servers.is_online(owner).await;
        if !online && (named.is_some() || require_online) {
            return Err(ApplicationError::Unavailable);
        }
        debug!(server_id = %owner, play_session = self.binding.is_some(), named = named.is_some(), "Selected playback backend");
        let on_owner = copies.into_iter().filter(|copy| copy.server.id == owner);
        let member = on_owner.max_by(MappedMember::compare_route);
        Ok(PlaybackTarget {
            backend,
            member: member.map(|copy| copy.mapping),
        })
    }

    /// The copies this can mean, online or not: the one with the named version or
    /// the one the play session plays, else every copy that `viewer` sees.
    pub(crate) async fn copies(
        self,
        media: &MediaStorageService,
        viewer: &str,
    ) -> Result<Vec<MappedMember>, ApplicationError> {
        let chosen = self.source().is_some() || self.binding.is_some();
        let viewer = (!chosen).then_some(viewer);
        let mut copies = media.copies(self.item, viewer).await?.to_vec();
        if copies.is_empty() {
            return Err(ApplicationError::InvalidInput("unknown playback item"));
        }
        if let Some(source) = self.source() {
            const UNKNOWN: ApplicationError =
                ApplicationError::InvalidInput("the item has no such media source");
            if let Some(group) = media.get_media_version_group(self.item).await? {
                let route = media.get_media_version_source_route(group.id, source);
                let route = route.await?.ok_or(UNKNOWN)?;
                copies.retain(|copy| copy.mapping.id == route.id);
            } else {
                let source = media.item(source).await?.ok_or(UNKNOWN)?;
                copies.retain(|copy| copy.server.id == source.server.id);
            }
        }
        if let Some(binding) = self.binding {
            let plays = |copy: &MappedMember| {
                let bound = binding.original_item_id.as_ref();
                bound.is_none_or(|id| *id == copy.mapping.original_media_id)
            };
            copies.retain(|copy| copy.server.id == binding.server_id && plays(copy));
        }
        if copies.is_empty() {
            return Err(ApplicationError::InvalidInput(
                "item, media source and play session belong to different copies",
            ));
        }
        Ok(copies)
    }

    /// Clients may send a blank one instead of leaving it out.
    fn source(&self) -> Option<&VirtualItemId> {
        let source = self.source;
        source.filter(|source| !source.as_str().trim().is_empty())
    }
}

/// The play session a media URL belongs to. A session ID the proxy knows has to
/// match the item and viewer. An unknown one stays unbound, and so does a URL
/// without a session ID unless exactly one session plays the item.
pub(crate) async fn play_session(
    sessions: &PlaybackRegistry,
    item: &VirtualItemId,
    session: Option<&PlaybackSessionId>,
    viewer: &UserId,
    names_version: bool,
) -> Result<Option<PlaybackSession>, ApplicationError> {
    let known = match session {
        Some(session) => sessions.owned_session(session, viewer).await?.is_some(),
        None if names_version => return Ok(None),
        None => false,
    };
    let candidates = sessions.get_sessions_by_item_id(item).await;
    let matching = matching_session(candidates, session, viewer);
    if known && matching.is_none() {
        return Err(ApplicationError::InvalidInput(
            "the play session plays another item",
        ));
    }
    Ok(matching)
}

fn matching_session(
    mut candidates: Vec<PlaybackSession>,
    session: Option<&PlaybackSessionId>,
    viewer: &UserId,
) -> Option<PlaybackSession> {
    candidates.retain(|candidate| {
        session.is_none_or(|id| &candidate.session_id == id) && &candidate.user_id == viewer
    });
    candidates.pop().filter(|_| candidates.is_empty())
}

#[cfg(test)]
mod tests {
    use jellyswarrm_media::ServerId;

    use super::*;

    fn playback_session(session_id: &str, user_id: &str, server_id: i64) -> PlaybackSession {
        PlaybackSession {
            session_id: session_id.into(),
            item_id: "item-1".into(),
            user_id: user_id.into(),
            server_id: ServerId::new(server_id),
            original_item_id: None,
        }
    }

    #[test]
    fn matching_play_session_accepts_one_candidate() {
        let session = matching_session(
            vec![playback_session("session-1", "user-1", 1)],
            None,
            &"user-1".into(),
        )
        .unwrap();

        assert_eq!(session.session_id.as_str(), "session-1");
        assert_eq!(session.server_id, ServerId::new(1));
    }

    #[test]
    fn matching_play_session_filters_by_user() {
        let session = matching_session(
            vec![
                playback_session("session-1", "user-1", 1),
                playback_session("session-2", "user-2", 2),
            ],
            None,
            &"user-2".into(),
        )
        .unwrap();

        assert_eq!(session.session_id.as_str(), "session-2");
        assert_eq!(session.server_id, ServerId::new(2));
    }

    #[test]
    fn matching_play_session_rejects_ambiguous_matches() {
        let result = matching_session(
            vec![
                playback_session("session-1", "user-1", 1),
                playback_session("session-2", "user-1", 2),
            ],
            None,
            &"user-1".into(),
        );

        assert!(result.is_none());
    }

    #[test]
    fn matching_play_session_rejects_missing_user_match() {
        let result = matching_session(
            vec![playback_session("session-1", "user-1", 1)],
            None,
            &"user-2".into(),
        );

        assert!(result.is_none());
    }

    #[test]
    fn matching_play_session_does_not_replace_unknown_session() {
        let result = matching_session(
            vec![playback_session("session-1", "user-1", 1)],
            Some(&"unknown".into()),
            &"user-1".into(),
        );

        assert!(result.is_none());
    }
}
