//! Shared playback authority and identity resolution. Endpoint adapters choose
//! availability/status policy; this module never falls back from an explicit owner.
use crate::{
    application::request::context::{AuthorizedTarget, RequestContext, TargetError},
    domain::ids::{PlaybackSessionId, ViewerId},
    media::storage::{MappedMember, MediaMapping, MediaStorageService},
    playback::{LiveStreamBinding, PlaybackRegistry, PlaybackSession, RevisionedPlaybackSession},
    servers::storage::ServerStorageService,
};
use jellyswarrm_media::{ServerId, VirtualItemId};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResolutionError {
    #[error("unknown playback item")]
    UnknownItem,
    #[error("media source does not belong to playback item")]
    InvalidSource,
    #[error("unknown playback source")]
    UnknownSource,
    #[error("conflicting playback item and source servers")]
    SourceConflict,
    #[error("conflicting playback session and item/source authority")]
    BindingConflict,
    #[error("playback item member is unavailable or ambiguous")]
    AmbiguousMember,
    #[error("playback session belongs to another viewer")]
    ViewerMismatch(#[source] anyhow::Error),
    #[error("selected playback owner is offline")]
    OfflineOwner,
    #[error("selected playback owner no longer exists")]
    MissingOwner,
    #[error("unknown live stream binding")]
    UnknownLiveBinding,
    #[error(transparent)]
    Target(#[from] TargetError),
    #[error("playback identity storage failed: {0}")]
    Storage(#[from] sqlx::Error),
}

/// A selected backend and exact item identity, before any URL/credential rewriting.
pub(crate) struct ResolvedMediaTarget {
    pub(crate) backend: AuthorizedTarget,
    pub(crate) member: Option<MediaMapping>,
}

/// The server a preference remembers for a merged item. `None` leaves normal
/// routing in charge: the server hosts no copy anymore, is unhealthy, or the
/// caller has no session on it.
pub(super) async fn remembered_target(
    servers: &ServerStorageService,
    context: &RequestContext,
    copies: &[MappedMember],
    server_id: ServerId,
) -> Option<AuthorizedTarget> {
    let hosted = copies.iter().any(|copy| copy.server.id == server_id);
    if !hosted || !servers.server_status(server_id).await.is_healthy() {
        return None;
    }
    context.target(server_id).ok()
}

#[derive(Clone, Copy)]
pub(crate) enum SelectionPolicy {
    Negotiation,
    Direct,
    Resource,
}

pub(crate) struct PlaybackSelectionPlan {
    pub(crate) target: ResolvedMediaTarget,
    pub(crate) reason: SelectionReason,
}

/// Normalized identity intent; endpoint query/body precedence is resolved by
/// the caller before selection, while a known binding retains its authority.
pub(crate) struct PlaybackIntent<'a> {
    pub(crate) item: &'a VirtualItemId,
    pub(crate) source: Option<&'a VirtualItemId>,
    pub(crate) binding: Option<&'a PlaybackSession>,
}

#[derive(Debug)]
pub(crate) enum SelectionReason {
    KnownBinding,
    ExplicitSource,
    DefaultMapping,
}

pub(crate) struct MediaTargetResolver<'a> {
    pub(crate) media: &'a MediaStorageService,
}

impl MediaTargetResolver<'_> {
    /// Shared explicit/session/default precedence. Availability is deliberately
    /// endpoint-specific: direct initial targets retain routing policy, resources
    /// and known bindings require a healthy owner, negotiation checks selections.
    pub(crate) async fn plan(
        &self,
        context: &RequestContext,
        initial: AuthorizedTarget,
        intent: PlaybackIntent<'_>,
        servers: &ServerStorageService,
        policy: SelectionPolicy,
    ) -> Result<PlaybackSelectionPlan, ResolutionError> {
        let PlaybackIntent {
            item,
            source,
            binding,
        } = intent;
        let group = self.media.get_media_version_group(item).await?;
        let explicit = source.filter(|source| !source.as_str().trim().is_empty());
        let backend = if let Some(binding) = binding {
            if servers.get_server_by_id(binding.server_id).await?.is_none() {
                return Err(ResolutionError::MissingOwner);
            }
            if !servers.server_status(binding.server_id).await.is_healthy() {
                return Err(ResolutionError::OfflineOwner);
            }
            if initial.server().id == binding.server_id {
                initial
            } else {
                context.target(binding.server_id)?
            }
        } else if let (Some(_), Some(source)) = (&group, explicit) {
            let owner = self.owners(item, Some(source), None).await?[0];
            let backend = if initial.server().id == owner {
                initial
            } else {
                context.target(owner)?
            };
            let member = self.member(item, Some(source), None, owner).await?;
            if !servers.server_status(owner).await.is_healthy() {
                return Err(ResolutionError::OfflineOwner);
            }
            return Ok(PlaybackSelectionPlan {
                target: ResolvedMediaTarget {
                    backend,
                    member: Some(member),
                },
                reason: SelectionReason::ExplicitSource,
            });
        } else {
            initial
        };
        if matches!(policy, SelectionPolicy::Resource)
            && !servers
                .server_status(backend.server().id)
                .await
                .is_healthy()
        {
            return Err(ResolutionError::OfflineOwner);
        }
        let member = if let Some(group) = group {
            if binding.is_some_and(|binding| binding.original_item_id.is_some()) {
                Some(
                    self.member(item, explicit, binding, backend.server().id)
                        .await?,
                )
            } else if binding.is_none()
                && servers
                    .server_status(backend.server().id)
                    .await
                    .is_healthy()
            {
                // The same ordering as existing aggregate URL translation, but
                // now fixed before request construction rather than inside it.
                self.media
                    .get_media_version_members(group.id)
                    .await?
                    .into_iter()
                    .filter(|member| member.server.id == backend.server().id)
                    .max_by(MappedMember::compare_route)
                    .map(|member| member.mapping)
            } else {
                None
            }
        } else {
            None
        };
        Ok(PlaybackSelectionPlan {
            target: ResolvedMediaTarget { backend, member },
            reason: if binding.is_some() {
                SelectionReason::KnownBinding
            } else {
                SelectionReason::DefaultMapping
            },
        })
    }

    /// All identity-compatible owners, before availability filtering. Reports
    /// require one available owner; default negotiation uses its ordered policy.
    pub(crate) async fn owners(
        &self,
        item: &VirtualItemId,
        source: Option<&VirtualItemId>,
        binding: Option<&PlaybackSession>,
    ) -> Result<Vec<ServerId>, ResolutionError> {
        let mut owners = if let Some(group) = self.media.get_media_version_group(item).await? {
            if let Some(source) = source {
                vec![
                    self.media
                        .get_media_version_source_route(group.id, source)
                        .await?
                        .ok_or(ResolutionError::InvalidSource)?
                        .member_mapping
                        .server_id,
                ]
            } else {
                self.media
                    .get_media_version_members(group.id)
                    .await?
                    .into_iter()
                    .map(|member| member.mapping.server_id)
                    .collect()
            }
        } else {
            let member = self
                .media
                .get_media_mapping_by_virtual(item)
                .await?
                .ok_or(ResolutionError::UnknownItem)?;
            if let Some(source) = source {
                let source = self
                    .media
                    .get_media_mapping_by_virtual(source)
                    .await?
                    .ok_or(ResolutionError::UnknownSource)?;
                if source.server_id != member.server_id {
                    return Err(ResolutionError::SourceConflict);
                }
            }
            vec![member.server_id]
        };
        if let Some(binding) = binding {
            if !owners.contains(&binding.server_id) {
                return Err(ResolutionError::BindingConflict);
            }
            owners.retain(|id| *id == binding.server_id);
        }
        Ok(owners)
    }

    /// Resolve an exact member without conflating upstream source and item IDs.
    pub(crate) async fn member(
        &self,
        item: &VirtualItemId,
        source: Option<&VirtualItemId>,
        binding: Option<&PlaybackSession>,
        server: ServerId,
    ) -> Result<MediaMapping, ResolutionError> {
        let member = if let Some(group) = self.media.get_media_version_group(item).await? {
            if let Some(source) = source {
                self.media
                    .get_media_version_source_route(group.id, source)
                    .await?
                    .ok_or(ResolutionError::InvalidSource)?
                    .member_mapping
            } else {
                let bound_item = binding.and_then(|b| b.original_item_id.as_ref());
                let mut members = self
                    .media
                    .get_media_version_members(group.id)
                    .await?
                    .into_iter()
                    .filter(|member| {
                        member.mapping.server_id == server
                            && bound_item.is_none_or(|id| &member.mapping.original_media_id == id)
                    });
                let member = members.next().ok_or(ResolutionError::AmbiguousMember)?;
                if members.next().is_some() {
                    return Err(ResolutionError::AmbiguousMember);
                }
                member.mapping
            }
        } else {
            // Also validate source ownership on non-aggregate items.
            self.owners(item, source, binding).await?;
            self.media
                .get_media_mapping_by_virtual(item)
                .await?
                .ok_or(ResolutionError::UnknownItem)?
        };
        if member.server_id != server
            || binding.is_some_and(|binding| {
                binding.server_id != member.server_id
                    || binding
                        .original_item_id
                        .as_ref()
                        .is_some_and(|id| id != &member.original_media_id)
            })
        {
            return Err(ResolutionError::BindingConflict);
        }
        Ok(member)
    }

    /// Explicit known sessions must match a registered item alias and viewer.
    /// Unknown sessions remain unbound; delivery may bind only after success.
    /// Ambiguous implicit matches deliberately return None (mapping fallback).
    pub(crate) async fn session(
        &self,
        sessions: &PlaybackRegistry,
        item: &VirtualItemId,
        session: Option<&PlaybackSessionId>,
        viewer: &ViewerId,
        explicit_source: bool,
    ) -> Result<Option<PlaybackSession>, ResolutionError> {
        let candidates = sessions.get_sessions_by_item_id(item).await;
        if let Some(session) = session {
            let known = owned_session(sessions, session, viewer).await?;
            let matching = matching_session(candidates, Some(session), Some(viewer)).ok();
            if known.is_some() && matching.is_none() {
                return Err(ResolutionError::BindingConflict);
            }
            return Ok(matching);
        }
        if explicit_source {
            return Ok(None);
        }
        Ok(matching_session(candidates, None, Some(viewer)).ok())
    }
}

/// Shared viewer authority for delivery, live-open and transcoder cancellation.
pub(crate) async fn owned_session(
    sessions: &PlaybackRegistry,
    id: &PlaybackSessionId,
    viewer: &ViewerId,
) -> Result<Option<RevisionedPlaybackSession>, ResolutionError> {
    sessions
        .resolve_report_binding(id, viewer)
        .await
        .map_err(ResolutionError::ViewerMismatch)
}

/// Live IDs are opaque caller-scoped aliases, not media IDs. Their registered
/// owner, rather than a default server or item lookup, is authoritative.
pub(crate) async fn live_target(
    context: &RequestContext,
    sessions: &PlaybackRegistry,
    id: &crate::domain::ids::VirtualLiveStreamId,
    viewer: &crate::domain::ids::ViewerId,
) -> Result<(AuthorizedTarget, LiveStreamBinding), ResolutionError> {
    let binding = sessions
        .live_binding(id, viewer)
        .await
        .ok_or(ResolutionError::UnknownLiveBinding)?;
    let backend = context.target(binding.server_id)?;
    Ok((backend, binding))
}

pub(crate) fn matching_session(
    mut candidates: Vec<PlaybackSession>,
    session: Option<&PlaybackSessionId>,
    viewer: Option<&ViewerId>,
) -> Result<PlaybackSession, usize> {
    candidates.retain(|candidate| {
        session.is_none_or(|id| &candidate.session_id == id)
            && viewer.is_none_or(|id| candidate.user_id.as_str() == id.as_str())
    });
    match candidates.len() {
        1 => Ok(candidates.remove(0)),
        count => Err(count),
    }
}
