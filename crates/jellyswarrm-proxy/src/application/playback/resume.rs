//! A resume position belongs to a particular copy. Different catalog scopes
//! can publish different aggregate IDs for that same set of copies.
use crate::{
    application::{
        error::ApplicationError,
        media_services::MediaServices,
        request::context::{AuthorizedTarget, RequestContext},
    },
    domain::ids::VirtualItemId,
};

/// Use a hint only within the current viewer's reachable members. A source
/// from the library scope may not have a route in the Resume scope yet.
pub(super) async fn selection(
    state: &MediaServices,
    context: &RequestContext,
    item: &VirtualItemId,
    ticks: i64,
) -> Result<Option<(AuthorizedTarget, Option<VirtualItemId>)>, ApplicationError> {
    let Some(group) = state
        .media_storage
        .get_media_version_group(item)
        .await
        .map_err(ApplicationError::Storage)?
    else {
        return Ok(None);
    };
    let members = state
        .media_storage
        .get_media_version_members(group.id)
        .await
        .map_err(ApplicationError::Storage)?;
    let mut best = None;
    for member in members {
        let Ok(target) = context.target(member.server.id) else {
            continue;
        };
        let Some(session) = target.session() else {
            continue;
        };
        let Some(point) = state
            .playback_registry
            .resume_point(session, &member.mapping.virtual_media_id)
            .await
        else {
            continue;
        };
        if point.ticks != ticks
            || !state
                .server_storage
                .server_status(member.server.id)
                .await
                .is_healthy()
        {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(date, _, _, _)| point.played_at > *date)
        {
            best = Some((point.played_at, target, member.mapping.id, point.source));
        }
    }
    let Some((_, target, member, source)) = best else {
        return Ok(None);
    };
    let source = if let Some(source) = source {
        let route = state
            .media_storage
            .get_media_version_source_route(group.id, &source)
            .await
            .map_err(ApplicationError::Storage)?;
        route
            .filter(|r| r.member_mapping.id == member)
            .map(|_| source)
    } else {
        None
    };
    Ok(Some((target, source)))
}
