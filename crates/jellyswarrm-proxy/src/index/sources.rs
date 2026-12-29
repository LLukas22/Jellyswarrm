//! Where a listing comes from: the backends it reads, the library or show it
//! reads on each, and how their rows become one listing.
use std::collections::{BTreeMap, HashSet};

use jellyswarrm_catalog::{asks_only_for_lists, CatalogEndpoint, CatalogQuery};
use jellyswarrm_media::{BaseItemKind, CollectionType, MediaItem, VirtualItemId};

use crate::{
    auth::service::AuthorizationSession,
    domain::ids::BackendItemId,
    error::ApplicationError,
    libraries::service::{
        normalize_library_id, VirtualLibraryAccessScope, VirtualLibraryResolution,
    },
    media::{
        scope::{MediaScopeKind, WHOLE_CATALOG},
        storage::{best_per_server, MappedMember, MediaMapping},
    },
    request::ClientRequest,
    servers::storage::Server,
    services::Services,
};

pub(crate) enum CatalogPlan {
    /// A virtual library without usable members.
    Empty,
    /// The owning backend's own answer.
    SingleServer,
    Listing(Sources),
}

pub(crate) struct Sources {
    pub(crate) targets: Vec<CatalogFetchTarget>,
    /// Sources missing from `targets` because their server is unavailable.
    pub(crate) skipped: usize,
    pub(crate) combine: Combine,
}

/// How the rows of several sources become one listing.
pub(crate) enum Combine {
    /// One library of one server, under its own names.
    Owner,
    /// Side by side.
    Interleave,
    /// The library root. Its folders are grouped as configured, and by name
    /// and type if `automatic`.
    Root { automatic: bool },
    /// Copies of the same media become one item, under the identities
    /// published for `scope`. `show` is the merged show whose seasons or
    /// episodes these are, and `home` the scope that lists what these belong to.
    Copies {
        scope: String,
        show: Option<String>,
        home: Option<String>,
    },
}

impl Sources {
    /// Every backend of the caller. Those without a session count as skipped.
    pub(super) fn all(request: &ClientRequest, combine: Combine) -> Self {
        let targets = unique_targets(request.context.sessions()).collect::<Vec<_>>();
        let missing = |id: &&_| !targets.iter().any(|target| target.server.id == **id);
        Self {
            skipped: request
                .context
                .access_scope()
                .map_or(0, |scope| scope.server_ids().iter().filter(missing).count()),
            targets,
            combine,
        }
    }

    /// One backend on its own.
    pub(super) fn one(target: CatalogFetchTarget) -> Self {
        Self {
            targets: vec![target],
            skipped: 0,
            combine: Combine::Interleave,
        }
    }

    /// Ask servers that limit the viewer to some libraries for each of these.
    pub(super) async fn by_library(
        mut self,
        state: &Services,
        request: &ClientRequest,
        query: &CatalogQuery,
    ) -> Result<Self, sqlx::Error> {
        let mut targets = Vec::with_capacity(self.targets.len());
        for target in self.targets {
            let limit = limit_on(request, &target).filter(|_| target.parent.is_none());
            let Some(libraries) = limit.and_then(|limit| libraries_to_ask(query, limit)) else {
                targets.push(target);
                continue;
            };
            for library in libraries {
                let media = &state.media_storage;
                let library = library.as_str().into();
                let mapping = media.get_or_create_media_mapping(&library, &target.server);
                let mapping = mapping.await?;
                targets.push(CatalogFetchTarget {
                    session: target.session.clone(),
                    server: target.server.clone(),
                    parent: Some(ResolvedCatalogParent {
                        requested: None,
                        member: mapping.virtual_media_id,
                        backend: mapping.original_media_id,
                    }),
                });
            }
        }
        self.targets = targets;
        Ok(self)
    }

    /// Whether a server is asked for several libraries, which can share items.
    pub(super) fn is_split(&self) -> bool {
        let mut servers = HashSet::new();
        let mut targets = self.targets.iter();
        !targets.all(|target| servers.insert(target.server.id))
    }

    /// Names the listing in cache keys, besides its query and targets.
    pub(super) fn scope(&self) -> &str {
        match &self.combine {
            Combine::Owner => "owner-library",
            Combine::Interleave => "listing",
            Combine::Root { automatic: true } => "automatic-root",
            Combine::Root { automatic: false } => "library-root",
            Combine::Copies { scope, .. } => scope,
        }
    }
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
    /// `None` if a whole server was asked for.
    pub(crate) requested: Option<VirtualItemId>,
    pub(crate) member: VirtualItemId,
    pub(crate) backend: BackendItemId,
}

fn limit_on<'a>(
    request: &'a ClientRequest,
    target: &CatalogFetchTarget,
) -> Option<&'a BTreeMap<String, String>> {
    request.context.access_scope()?.limit_on(target.server.id)
}

/// Whether Jellyfin answers `query` from all libraries, also if it is asked for one,
/// so that nothing can be shown to a viewer who may only see `libraries`.
fn ignores_libraries(query: &CatalogQuery, libraries: &BTreeMap<String, String>) -> bool {
    let kinds = included_kinds(query);
    if asks_only_for_lists(&kinds) {
        let has = |kind: &str| libraries.values().any(|of| of.eq_ignore_ascii_case(kind));
        return !kinds.iter().all(|kind| match *kind {
            kind if kind.eq_ignore_ascii_case("Playlist") => has("playlists"),
            _ => has("boxsets"),
        });
    }
    let path = query.path().trim_end_matches('/').to_ascii_lowercase();
    query.endpoint() == CatalogEndpoint::Suggestions || path.ends_with("/persons")
}

fn included_kinds(query: &CatalogQuery) -> Vec<&str> {
    let parameters = query.parameters().iter();
    parameters
        .filter(|(key, _)| key.eq_ignore_ascii_case("IncludeItemTypes"))
        .flat_map(|(_, kinds)| kinds.split(',').map(str::trim))
        .collect()
}

/// List `query` from the `sources` that have something the viewer may see.
fn listing(request: &ClientRequest, query: &CatalogQuery, mut sources: Sources) -> CatalogPlan {
    let count = sources.targets.len();
    sources.targets.retain(|target| {
        limit_on(request, target).is_none_or(|limit| {
            let is_empty = || libraries_to_ask(query, limit).is_some_and(|ids| ids.is_empty());
            !ignores_libraries(query, limit) && (target.parent.is_some() || !is_empty())
        })
    });
    if sources.targets.is_empty() && count > 0 {
        return CatalogPlan::Empty;
    }
    CatalogPlan::Listing(sources)
}

/// Which of the only `libraries` a viewer may see to ask for `query`. `None` if the
/// whole server can be asked, because its answer is not from any other library.
fn libraries_to_ask<'a>(
    query: &CatalogQuery,
    libraries: &'a BTreeMap<String, String>,
) -> Option<Vec<&'a String>> {
    // The library root is filtered later, and tells which libraries there are.
    if query.endpoint().is_library_root() || asks_only_for_lists(&included_kinds(query)) {
        return None;
    }
    let path = query.path().to_ascii_lowercase();
    if path.split('/').any(|segment| segment == "livetv") {
        return None;
    }
    let libraries = libraries.iter();
    let libraries = libraries.filter(|(_, kind)| !kind.eq_ignore_ascii_case("playlists"));
    Some(libraries.map(|(id, _)| id).collect())
}

/// Exclude inaccessible members and count unavailable sessions as missing.
fn request_targets(
    request: &ClientRequest,
    requested: &str,
    members: &[MappedMember],
) -> Result<(Vec<CatalogFetchTarget>, usize), ApplicationError> {
    let sessions = request.context.some_sessions()?;
    let scope = request.context.access_scope();
    let mut skipped = 0;
    let mut targets = Vec::with_capacity(members.len());
    for MappedMember { mapping, server } in members {
        if !VirtualLibraryAccessScope::permits(server.id, scope, None) {
            continue;
        }
        let Some((session, _)) = sessions.iter().find(|(_, s)| s.id == server.id) else {
            skipped += 1;
            continue;
        };
        targets.push(CatalogFetchTarget {
            session: session.clone(),
            server: server.clone(),
            parent: Some(ResolvedCatalogParent {
                requested: Some(requested.into()),
                member: mapping.virtual_media_id.clone(),
                backend: mapping.original_media_id.clone(),
            }),
        });
    }
    Ok((targets, skipped))
}

/// Resolve the sources `query` reads. A global search inventory
/// (`search_inventory`) follows search deduplication even when the viewer
/// keeps their individual library folders separate.
pub(super) async fn resolve_plan(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
    search_inventory: bool,
) -> Result<CatalogPlan, ApplicationError> {
    let parent = query.parent_id();
    if let Some(id) = parent {
        let scope = request.context.access_scope();
        match state.virtual_library_service.resolve(id, scope).await? {
            VirtualLibraryResolution::Resolved(library) => {
                let (targets, skipped) = request_targets(request, id, &library.members)?;
                let sources = Sources {
                    targets,
                    skipped,
                    combine: Combine::Copies {
                        scope: library.catalog_scope_key,
                        show: None,
                        home: None,
                    },
                };
                return Ok(listing(request, query, sources));
            }
            VirtualLibraryResolution::Empty => {
                request.context.signed_in()?;
                return Ok(CatalogPlan::Empty);
            }
            VirtualLibraryResolution::Unknown => {}
        }
    }
    if let Some(id) = parent.or_else(|| query.series_parent_id()) {
        if let Some(sources) = merged_item(state, request, id, false).await? {
            return Ok(listing(request, query, sources));
        }
    }
    if let Some(id) = parent {
        if let Some(item) = state.media_storage.item(&id.into()).await? {
            return owner_plan(state, request, query, item.mapping).await;
        }
    }

    let mut entry = None;
    if let Some(id) = parent {
        let copies = state.media_storage.named_entry(&id.into()).await?;
        if !copies.is_empty() {
            let (mut targets, skipped) = request_targets(request, id, &best_per_server(&copies))?;
            // Jellyfin cannot list what a genre or person has in some libraries only.
            let count = targets.len();
            targets.retain(|target| limit_on(request, target).is_none());
            if targets.is_empty() && count > 0 {
                return Ok(CatalogPlan::Empty);
            }
            entry = Some((targets, skipped));
        }
    }

    request.context.some_sessions()?;
    let endpoint = query.endpoint();
    let combine = if endpoint.is_library_root() {
        Combine::Root {
            automatic: state.merge_libraries_enabled().await,
        }
    } else {
        let kind = match endpoint {
            _ if query.has("SearchTerm") => Some(MediaScopeKind::Search),
            CatalogEndpoint::Items if search_inventory => Some(MediaScopeKind::Catalog),
            CatalogEndpoint::Resume => Some(MediaScopeKind::Resume),
            CatalogEndpoint::NextUp => Some(MediaScopeKind::NextUp),
            CatalogEndpoint::Latest => Some(MediaScopeKind::Latest),
            CatalogEndpoint::Suggestions => Some(MediaScopeKind::Row),
            CatalogEndpoint::Items if query.is_uncounted_item_listing() => {
                Some(MediaScopeKind::Row)
            }
            CatalogEndpoint::Artists => Some(MediaScopeKind::Catalog),
            CatalogEndpoint::Items
                if query.included_media_types().next().is_some()
                    || query.has_value("MediaTypes", "Video")
                    || query.has_value("Recursive", "true") =>
            {
                Some(MediaScopeKind::Catalog)
            }
            _ => None,
        };
        // Unmerged browsing keeps the compact, shared listing cache.
        let browsing = kind == Some(MediaScopeKind::Catalog) && !search_inventory;
        let merged = state.deduplicate_media_enabled().await
            && (!browsing || state.merge_libraries_enabled().await);
        match kind.filter(|_| merged) {
            Some(kind) => {
                // Keep one identity scope across windows, terms and missing sessions.
                let resource = if kind == MediaScopeKind::Catalog {
                    WHOLE_CATALOG.to_owned()
                } else {
                    parent.map(normalize_library_id).unwrap_or_default()
                };
                request.context.signed_in()?;
                Combine::Copies {
                    scope: kind.key(&resource),
                    show: None,
                    home: None,
                }
            }
            None => Combine::Interleave,
        }
    };
    let sources = match entry {
        Some((targets, skipped)) => Sources {
            targets,
            skipped,
            combine,
        },
        None => Sources::all(request, combine),
    };
    Ok(listing(request, query, sources))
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

/// The copies of a merged series, season, artist or album, whose contents are
/// merged too. `None` if `id` is no merged item or no copy is reachable.
/// `is_show` if the listing is the show's own seasons or episodes.
pub(super) async fn merged_item(
    state: &Services,
    request: &ClientRequest,
    id: &str,
    is_show: bool,
) -> Result<Option<Sources>, ApplicationError> {
    let media = &state.media_storage;
    let Some(group) = media.get_media_version_group(&id.into()).await? else {
        return Ok(None);
    };
    let viewer = Some(request.context.viewer_key());
    let members = media.get_media_version_members(group.id, viewer).await?;
    if members.is_empty() {
        return Ok(None);
    }
    let (targets, skipped) = request_targets(request, id, &members)?;
    let id = group.canonical_id.into_string();
    Ok((!targets.is_empty()).then(|| Sources {
        targets,
        skipped,
        combine: Combine::Copies {
            scope: MediaScopeKind::Aggregate.key(&id),
            show: is_show.then_some(id),
            home: Some(group.scope),
        },
    }))
}

/// A library folder of one backend still has a complete catalog. Index it with
/// the ordinary listing pipeline, scoped strictly to its one authorized owner.
async fn owner_plan(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
    mapping: MediaMapping,
) -> Result<CatalogPlan, ApplicationError> {
    let Some(scope) = request.context.access_scope() else {
        return Ok(CatalogPlan::SingleServer);
    };
    let library = mapping.original_media_id.as_str();
    let libraries = &state.virtual_library_service;
    let limit = scope.limit_on(mapping.server_id);
    if limit.is_some_and(|limit| ignores_libraries(query, limit))
        || libraries
            .hides_library(scope, mapping.server_id, library)
            .await?
    {
        return Ok(CatalogPlan::Empty);
    }
    if !scope.allows(mapping.server_id)
        || !(query.endpoint() == CatalogEndpoint::Items || query.is_search_directory())
        || !state
            .virtual_library_service
            .is_viewer_library(scope.user_id(), mapping.server_id, library)
            .await?
    {
        return Ok(CatalogPlan::SingleServer);
    }
    let Some((session, server)) = request.context.session_on(mapping.server_id) else {
        return Ok(CatalogPlan::SingleServer);
    };
    Ok(CatalogPlan::Listing(Sources {
        combine: Combine::Owner,
        ..Sources::one(CatalogFetchTarget {
            server: server.clone(),
            session: session.clone(),
            parent: Some(ResolvedCatalogParent {
                requested: Some(mapping.virtual_media_id.clone()),
                member: mapping.virtual_media_id,
                backend: mapping.original_media_id,
            }),
        })
    }))
}

// Library eligibility and grouping used by planning, roots, and presentation.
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

        assert_eq!(CatalogQuery::from_url(&url).parent_id(), Some("library-id"));
    }

    #[test]
    fn parent_id_does_not_match_query_values() {
        let url = url::Url::parse("http://localhost/Items?Filter=ParentId").unwrap();

        assert_eq!(CatalogQuery::from_url(&url).parent_id(), None);
    }
}
