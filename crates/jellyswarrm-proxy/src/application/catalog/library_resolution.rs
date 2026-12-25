//! Catalog target planning and library eligibility/grouping policy.
use crate::protocol::models::{
    enums::{BaseItemKind, CollectionType},
    MediaItem,
};
use std::collections::HashSet;

use crate::application::error::{ApplicationError, FailureStage};
use crate::domain::ids::{BackendItemId, VirtualItemId};
use tracing::debug;

use super::query::{CatalogEndpoint, CatalogQuery};
use crate::application::media_services::MediaServices;
use crate::{
    application::request::input::OperationRequest,
    auth::service::AuthorizationSession,
    libraries::service::{
        normalize_library_id, LibrarySource, TitleFilter, VirtualLibraryAccessScope,
        VirtualLibraryResolution,
    },
    media::scope::{MediaCatalogScope, MediaScopeKind},
    media::storage::MappedMember,
    servers::storage::Server,
};

pub(crate) enum CatalogPlan {
    EmptyVirtual,
    SingleServer,
    Virtual {
        catalog_scope_key: String,
        targets: Vec<CatalogFetchTarget>,
        skipped_targets: usize,
    },
    Interleaved(Vec<CatalogFetchTarget>),
}

pub(crate) struct CatalogFetchTarget {
    pub(crate) session: AuthorizationSession,
    pub(crate) server: Server,
    pub(crate) parent: Option<ResolvedCatalogParent>,
}

/// Substitution and inventory attribution are one selection, never independently
/// optional. Only virtual identities enter the request builder.
#[derive(Debug)]
pub(crate) struct ResolvedCatalogParent {
    pub(crate) requested: VirtualItemId,
    pub(crate) member: VirtualItemId,
    pub(crate) backend: BackendItemId,
    /// Leaves out titles an administrator placed in another library.
    pub(crate) titles: Option<TitleFilter>,
}

/// Exclude inaccessible members and count unavailable sessions as missing.
fn request_targets(
    request: &OperationRequest,
    requested: &str,
    sources: Vec<LibrarySource>,
) -> Result<(Vec<CatalogFetchTarget>, usize), ApplicationError> {
    let sessions = available_sessions(request)?;
    let scope = request.context.access_scope();
    let mut skipped = 0;
    let mut targets = Vec::with_capacity(sources.len());
    for LibrarySource { member, titles } in sources {
        let MappedMember { mapping, server } = member;
        if !VirtualLibraryAccessScope::permits(server.id, scope, None) {
            continue;
        }
        let Some((session, _)) = sessions.iter().find(|(_, s)| s.id == server.id) else {
            skipped += 1;
            continue;
        };
        targets.push(CatalogFetchTarget {
            session: session.clone(),
            server,
            parent: Some(ResolvedCatalogParent {
                requested: requested.into(),
                member: mapping.virtual_media_id,
                backend: mapping.original_media_id,
                titles,
            }),
        });
    }
    Ok((targets, skipped))
}

pub(super) fn unavailable_source_count(
    preprocessed: &OperationRequest,
    targets: &[CatalogFetchTarget],
) -> usize {
    preprocessed.context.access_scope().map_or(0, |scope| {
        scope
            .server_ids()
            .iter()
            .filter(|id| !targets.iter().any(|target| target.server.id == **id))
            .count()
    })
}

pub(crate) async fn resolve_catalog_plan(
    state: &MediaServices,
    preprocessed: &OperationRequest,
) -> Result<CatalogPlan, ApplicationError> {
    resolve_plan(state, preprocessed, &preprocessed.catalog_query(), false).await
}

/// A global search inventory follows search deduplication even when the
/// viewer keeps their individual library folders separate.
pub(super) async fn resolve_plan(
    state: &MediaServices,
    preprocessed: &OperationRequest,
    query: &CatalogQuery,
    search_inventory: bool,
) -> Result<CatalogPlan, ApplicationError> {
    let url = preprocessed.original_request.url();
    let parent = parent_id(url);
    if let Some(parent_id) = parent.as_deref() {
        let resolution = state
            .virtual_library_service
            .resolve(parent_id, preprocessed.context.access_scope())
            .await
            .map_err(ApplicationError::Storage)?;

        match resolution {
            VirtualLibraryResolution::Resolved(mut resolved) => {
                // A directory of genres or people cannot tell which titles
                // it came from, so another library must not contribute to it.
                if !query.endpoint().lists_titles() {
                    resolved.sources.retain(|source| !source.borrowed());
                }
                let (targets, skipped_targets) =
                    request_targets(preprocessed, parent_id, resolved.sources)?;
                return Ok(CatalogPlan::Virtual {
                    catalog_scope_key: resolved.catalog_scope_key,
                    targets,
                    skipped_targets,
                });
            }
            VirtualLibraryResolution::Empty { name } => {
                debug!("Virtual library '{name}' has no resolvable members");
                return Ok(CatalogPlan::EmptyVirtual);
            }
            VirtualLibraryResolution::Unknown => {
                if let Some(plan) = resolve_aggregate_plan(state, preprocessed, parent_id).await? {
                    return Ok(plan);
                }
                if let Some(mapping) = state
                    .media_storage
                    .get_media_mapping_by_virtual(&parent_id.into())
                    .await
                    .map_err(ApplicationError::Storage)?
                {
                    return owner_plan(state, preprocessed, query, mapping).await;
                }
            }
        }
    } else if let Some(series) = series_parent_id(url) {
        if let Some(plan) = resolve_aggregate_plan(state, preprocessed, &series).await? {
            return Ok(plan);
        }
    }

    let endpoint = query.endpoint();
    let targets = unique_targets(available_sessions(preprocessed)?).collect::<Vec<_>>();

    let kind = match endpoint {
        endpoint if endpoint.is_library_root() => None,
        _ if query
            .parameters()
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("SearchTerm")) =>
        {
            Some(MediaScopeKind::Search)
        }
        CatalogEndpoint::Items if search_inventory => Some(MediaScopeKind::Catalog),
        CatalogEndpoint::Resume => Some(MediaScopeKind::Resume),
        CatalogEndpoint::NextUp => Some(MediaScopeKind::NextUp),
        CatalogEndpoint::Latest => Some(MediaScopeKind::Latest),
        CatalogEndpoint::Items if query.is_uncounted_item_listing() => Some(MediaScopeKind::Row),
        CatalogEndpoint::Artists => Some(MediaScopeKind::Catalog),
        CatalogEndpoint::Items
            if query.included_media_types().next().is_some()
                || query.parameters().iter().any(|(key, value)| {
                    (key.eq_ignore_ascii_case("MediaTypes") && value.eq_ignore_ascii_case("Video"))
                        || (key.eq_ignore_ascii_case("Recursive")
                            && value.eq_ignore_ascii_case("true"))
                }) =>
        {
            Some(MediaScopeKind::Catalog)
        }
        _ => None,
    };
    if let Some(kind) = kind {
        // Unmerged browsing keeps the compact, shared listing cache.
        if !state.deduplicate_media_enabled().await
            || (!search_inventory
                && kind == MediaScopeKind::Catalog
                && !state.merge_libraries_enabled().await)
        {
            return Ok(CatalogPlan::Interleaved(targets));
        }
        let viewer = preprocessed
            .context
            .access_scope()
            .map(|scope| scope.user_id())
            .or_else(|| preprocessed.context.user().map(|user| user.id.as_str()))
            .ok_or_else(|| {
                ApplicationError::MissingIdentity("catalog viewer")
                    .at(FailureStage::CallerAuthentication)
            })?;
        // Keep one identity scope across windows, terms and missing sessions.
        let resource = if kind == MediaScopeKind::Catalog {
            "all".to_owned()
        } else {
            parent
                .as_deref()
                .map(normalize_library_id)
                .unwrap_or_default()
        };
        return Ok(CatalogPlan::Virtual {
            catalog_scope_key: MediaCatalogScope {
                kind,
                viewer,
                resource_id: &resource,
            }
            .to_string(),
            skipped_targets: unavailable_source_count(preprocessed, &targets),
            targets,
        });
    }

    Ok(CatalogPlan::Interleaved(targets))
}

/// Keep session order stable for both index identity and backend fetches.
pub(super) fn unique_targets(
    sessions: &[(AuthorizationSession, Server)],
) -> impl Iterator<Item = CatalogFetchTarget> + '_ {
    let mut seen = HashSet::new();
    sessions
        .iter()
        .filter(move |(_, server)| seen.insert(server.id))
        .cloned()
        .map(|(session, server)| CatalogFetchTarget {
            session,
            server,
            parent: None,
        })
}

fn available_sessions(
    preprocessed: &OperationRequest,
) -> Result<&[(AuthorizationSession, Server)], ApplicationError> {
    let sessions = preprocessed
        .context
        .backends()
        .sessions
        .as_ref()
        .ok_or_else(|| {
            ApplicationError::MissingIdentity("catalog sessions")
                .at(FailureStage::CallerAuthentication)
        })?;
    if sessions.is_empty() {
        Err(ApplicationError::MissingIdentity("active catalog session")
            .at(FailureStage::CallerAuthentication))
    } else {
        Ok(sessions)
    }
}

fn parent_id(url: &url::Url) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("ParentId"))
        .map(|(_, value)| value.into_owned())
}

fn series_parent_id(url: &url::Url) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| {
            key.eq_ignore_ascii_case("SeriesId") || key.eq_ignore_ascii_case("SeasonId")
        })
        .map(|(_, value)| value.into_owned())
}

pub(super) struct AggregateTargets {
    pub(super) id: String,
    pub(super) targets: Vec<CatalogFetchTarget>,
    pub(super) skipped_targets: usize,
}

pub(super) async fn aggregate_targets(
    state: &MediaServices,
    preprocessed: &OperationRequest,
    parent_id: &str,
) -> Result<Option<AggregateTargets>, ApplicationError> {
    // A merged series, season, artist or album fans out to its member IDs.
    let Some(group) = state
        .media_storage
        .get_media_version_group(&parent_id.into())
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
    if members.is_empty() {
        return Ok(None);
    }
    let members = members.into_iter().map(|member| LibrarySource {
        member,
        titles: None,
    });
    let (targets, skipped_targets) = request_targets(preprocessed, parent_id, members.collect())?;
    Ok((!targets.is_empty()).then(|| AggregateTargets {
        id: group.virtual_media_id.into_string(),
        targets,
        skipped_targets,
    }))
}

async fn resolve_aggregate_plan(
    state: &MediaServices,
    preprocessed: &OperationRequest,
    parent_id: &str,
) -> Result<Option<CatalogPlan>, ApplicationError> {
    let Some(AggregateTargets {
        id,
        targets,
        skipped_targets,
    }) = aggregate_targets(state, preprocessed, parent_id).await?
    else {
        return Ok(None);
    };
    let viewer = preprocessed
        .context
        .access_scope()
        .map(|scope| scope.user_id())
        .unwrap_or("anonymous");
    debug!(
        "ParentId {} is version aggregate '{}' - fanning out to {} members",
        parent_id,
        id.as_str(),
        targets.len()
    );
    Ok(Some(CatalogPlan::Virtual {
        catalog_scope_key: MediaCatalogScope {
            kind: MediaScopeKind::Aggregate,
            viewer,
            resource_id: id.as_str(),
        }
        .to_string(),
        targets,
        skipped_targets,
    }))
}

// A discovered singleton still has a complete catalog. Index it with the
// ordinary listing pipeline, scoped strictly to its one authorized owner.
async fn owner_plan(
    state: &MediaServices,
    request: &OperationRequest,
    query: &CatalogQuery,
    mapping: crate::media::storage::MediaMapping,
) -> Result<CatalogPlan, ApplicationError> {
    let Some(scope) = request.context.access_scope() else {
        return Ok(CatalogPlan::SingleServer);
    };
    let indexed = state.catalog_snapshots.caching_enabled()
        && (query.endpoint() == CatalogEndpoint::Items || query.is_search_directory());
    if !(indexed || query.endpoint().lists_titles())
        || !scope.allows(mapping.server_id)
        || !state
            .virtual_library_service
            .is_viewer_library(
                scope.user_id(),
                mapping.server_id,
                mapping.original_media_id.as_str(),
            )
            .await
            .map_err(ApplicationError::Storage)?
    {
        return Ok(CatalogPlan::SingleServer);
    }
    let Some((session, server)) = available_sessions(request)?
        .iter()
        .find(|(_, s)| s.id == mapping.server_id)
    else {
        return Ok(CatalogPlan::SingleServer);
    };
    let titles = state
        .virtual_library_service
        .placed_elsewhere(
            server,
            mapping.original_media_id.as_str(),
            None,
            Some(scope),
        )
        .await
        .map_err(ApplicationError::Storage)?;
    // The backend's own answer is right unless it lists a moved title.
    if !indexed && titles.is_none() {
        return Ok(CatalogPlan::SingleServer);
    }
    Ok(CatalogPlan::Interleaved(vec![CatalogFetchTarget {
        server: server.clone(),
        session: session.clone(),
        parent: Some(ResolvedCatalogParent {
            requested: mapping.virtual_media_id.clone(),
            member: mapping.virtual_media_id,
            backend: mapping.original_media_id,
            titles,
        }),
    }]))
}

// Library eligibility and grouping used by planning, roots, and presentation.
pub(super) fn is_live_tv_user_view(item: &MediaItem) -> bool {
    item.collection_type == Some(CollectionType::LiveTv) && item.item_type == BaseItemKind::UserView
}

pub(super) fn is_library_folder(item: &MediaItem) -> bool {
    matches!(
        item.item_type,
        BaseItemKind::UserView | BaseItemKind::CollectionFolder
    ) && item.collection_type != Some(CollectionType::LiveTv)
}

/// Discovery and grouping must agree on which folders can back a virtual ID.
/// Jellyfin omits the type of mixed libraries, reported here as an empty kind.
pub(super) fn library_metadata(item: &MediaItem) -> Option<(&str, &str)> {
    let kind = item
        .collection_type
        .as_ref()
        .map_or("", |kind| kind.as_str().trim());
    let name = item.name.as_deref()?.trim();
    (is_library_folder(item) && !item.id.trim().is_empty() && !name.is_empty())
        .then_some((kind, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unassigned_library_uses_automatic_grouping() {
        let mut item: MediaItem = serde_json::from_value(serde_json::json!({
            "Id": "library-id",
            "Type": "CollectionFolder",
            "CollectionType": "movies",
        }))
        .unwrap();
        item.name = Some("Anime".to_string());
        let (kind, name) = library_metadata(&item).unwrap();
        assert_eq!(
            crate::libraries::service::automatic_library_key(kind, name),
            "movies:anime"
        );
    }

    #[test]
    fn parent_id_is_read_case_insensitively() {
        let url = url::Url::parse("http://localhost/Items?parentid=library-id").unwrap();

        assert_eq!(parent_id(&url).as_deref(), Some("library-id"));
    }

    #[test]
    fn parent_id_does_not_match_query_values() {
        let url = url::Url::parse("http://localhost/Items?Filter=ParentId").unwrap();

        assert_eq!(parent_id(&url), None);
    }
}
