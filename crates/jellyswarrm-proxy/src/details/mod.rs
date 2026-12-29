//! One item with everything the client may know about it: the owner's full
//! document, plus the versions other backends have of it (`sources`).
pub(crate) mod shows;
pub(crate) mod sources;
#[cfg(test)]
mod tests;
use anyhow::anyhow;
use futures_util::future::try_join_all;
use http::StatusCode;
use jellyswarrm_media::{MediaItem, VirtualItemId};
use serde_json::Value;

use crate::{
    details::{
        shows::complete_folder,
        sources::{merge_media_detail, normalize_detail_member, DetailMergeContext},
    },
    error::ApplicationError,
    libraries::service::{
        ResolvedVirtualLibrary, VirtualLibraryAccessScope, VirtualLibraryResolution,
    },
    media::storage::{Copies, MappedMember},
    protocol::url::{contains_id, ensure_query_list_values},
    request::{caller::RequestContext, ClientRequest},
    servers::Server,
    services::Services,
};

/// Fetch the JSON document `input` names. `merge_versions` adds the sources of
/// every copy the caller can reach.
pub(crate) async fn get_item_detail(
    state: &Services,
    input: ClientRequest,
    merge_versions: bool,
) -> Result<Value, ApplicationError> {
    let mut target = input.resolve_target(state).await?;
    let scope = input.context.access_scope();
    let token = input.context.token();
    let url = input.http.url();
    let library_id = url.path_segments().and_then(Iterator::last);
    let item_id = contains_id(url, "Items").filter(|_| merge_versions);
    let mut request = cloned(&input.http)?;
    let mut selected_group = None;
    if let (Some(item_id), Some(scope)) = (&item_id, scope) {
        let route = state
            .media_storage
            .get_media_version_detail_route(&item_id.as_str().into(), scope.user_id())
            .await?;
        if let Some((group, owner)) = route {
            target = input.context.target(owner.server_id)?;
            // A source ID is not necessarily its owning item ID. Normalize with
            // the virtual member ID so the builder translates exactly once.
            normalize_detail_member(&mut request, &owner)?;
            selected_group = Some(group);
        }
    }
    let mut generation = None;
    if merge_versions {
        generation = Some(state.media_storage.begin_media_reconciliation().await?);
        ensure_query_list_values(request.url_mut(), "Fields", &["MediaSources"]);
    }
    let upstream = state.translation.to_backend(&target, &request).await?;
    let failed_id = contains_id(upstream.url(), "Items");
    let answer = state
        .catalog_snapshots
        .metadata(state, upstream, &target, token)
        .await;
    let (mut response, server) = match answer {
        Ok(response) => (response, target.server().clone()),
        Err(error) if error.allows_detail_fallback() => {
            let members = match resolve_library(state, &input, library_id).await? {
                Some(library) => library.members,
                None => entry_copies(state, &input, library_id, &error).await?,
            };
            let failed = (target.server(), failed_id.as_deref());
            fetch_from_other_member(state, &input, &request, &members, failed)
                .await?
                .ok_or(error)?
        }
        Err(error) => return Err(error),
    };

    if let (Some(requested_item_id), Some(source_generation)) = (&item_id, generation) {
        let detail = DetailMergeContext {
            request: &input,
            requested_item_id,
            selected_group,
            base_server: &server,
            source_generation,
        };
        merge_media_detail(state, detail, &mut response).await?;
    }

    // Visibility can change during the request, so look the library up again.
    if let Some(library) = resolve_library(state, &input, library_id).await? {
        let id = library_id.unwrap_or_default();
        response["Id"] = id.into();
        response["DisplayPreferencesId"] = id.into();
        response["SortName"] = library.name.to_lowercase().into();
        response["Name"] = library.name.into();
        if let (true, Some(detail)) = (library.mixed, response.as_object_mut()) {
            detail.remove("CollectionType");
        }
    }

    if let Some(token) = token {
        let sessions = &state.client_sessions;
        sessions.cache_media_response(token, &response).await;
    }
    Ok(response)
}

/// A list that the owner of an item has for it, such as similar items. They lead
/// to what the other listings show for them, not to the copies of the owner.
pub(crate) async fn get_item_list(
    state: &Services,
    input: ClientRequest,
) -> Result<Value, ApplicationError> {
    let context = input.context.clone();
    let mut list = get_item_detail(state, input, false).await?;
    let Some(scope) = context.access_scope() else {
        return Ok(list);
    };
    if scope.is_limited() {
        leave_out_hidden(state, &context, scope, &mut list).await?;
    }
    let Some(items) = list.get_mut("Items").and_then(Value::as_array_mut) else {
        return Ok(list);
    };
    if !state.deduplicate_media_enabled().await {
        return Ok(list);
    }
    let id = |item: &Value| Some(VirtualItemId::from(item.get("Id")?.as_str()?).normalized());
    let media = &state.media_storage;
    let viewer = Some(scope.user_id());
    let ids = items.iter().filter_map(id).collect();
    let merged = media.media_parent_groups(ids, viewer, &[]).await?;
    let merged = items.iter_mut().filter_map(|item| {
        let merged = merged.get(&id(item)?)?;
        Some((item, merged))
    });
    let shown = merged.map(|(item, merged)| async {
        let copies = media.copies(merged, viewer).await?;
        let mut shown: MediaItem =
            serde_json::from_value(item.take()).map_err(ApplicationError::Serialization)?;
        complete_folder(state, &context, &copies, &mut shown).await;
        shown.id = merged.as_str().to_owned();
        if let Some(data) = &mut shown.user_data {
            data.item_id = Some(shown.id.clone());
        }
        *item = serde_json::to_value(shown).map_err(ApplicationError::Serialization)?;
        Ok::<_, ApplicationError>(())
    });
    try_join_all(shown).await?;
    if let Some(token) = context.token() {
        state
            .client_sessions
            .cache_media_response(token, &list)
            .await;
    }
    Ok(list)
}

/// Drop items of libraries that the viewer may not see. Jellyfin does not know of
/// these limits.
async fn leave_out_hidden(
    state: &Services,
    context: &RequestContext,
    scope: &VirtualLibraryAccessScope,
    list: &mut Value,
) -> Result<(), ApplicationError> {
    let Some(items) = list.get_mut("Items").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    let mut shown = Vec::with_capacity(items.len());
    for item in std::mem::take(items) {
        let id = item["Id"].as_str().unwrap_or_default().into();
        let copy = state.media_storage.item(&id).await?;
        let is_hidden = copy.is_some_and(|MappedMember { mapping, server }| {
            let account = context
                .session_on(server.id)
                .and_then(|(session, server)| state.indexer.account(session, server, true));
            let allowed = |library: &str| scope.allows_library(server.id, library);
            account.is_some_and(|account| {
                account.is_only_outside(mapping.original_media_id.as_str(), allowed)
            })
        });
        if !is_hidden {
            shown.push(item);
        }
    }
    let count = shown.len();
    *items = shown;
    if let Some(total) = list.get_mut("TotalRecordCount") {
        *total = count.into();
    }
    Ok(())
}

fn cloned(request: &reqwest::Request) -> Result<reqwest::Request, ApplicationError> {
    let request = request.try_clone();
    request.ok_or_else(|| ApplicationError::Internal(anyhow!("detail request is not cloneable")))
}

async fn resolve_library(
    state: &Services,
    input: &ClientRequest,
    id: Option<&str>,
) -> Result<Option<ResolvedVirtualLibrary>, ApplicationError> {
    let Some(id) = id else { return Ok(None) };
    let libraries = &state.virtual_library_service;
    let scope = input.context.access_scope();
    Ok(match libraries.resolve(id, scope).await? {
        VirtualLibraryResolution::Resolved(library) => Some(library),
        _ => None,
    })
}

/// A server can delete a genre, studio, person or year that others still have.
/// Returns the caller's copies of it if that is what the `error` can mean.
async fn entry_copies(
    state: &Services,
    input: &ClientRequest,
    id: Option<&str>,
    error: &ApplicationError,
) -> Result<Copies, ApplicationError> {
    let (Some(id), Some(scope)) = (id, input.context.access_scope()) else {
        return Ok(Copies::default());
    };
    if !matches!(error, ApplicationError::UpstreamStatus(status) if *status == StatusCode::NOT_FOUND)
    {
        return Ok(Copies::default());
    }
    let copies = state.media_storage.named_entry(&id.into()).await?;
    let copies = copies.iter();
    let copies = copies.filter(|copy| scope.allows(copy.server.id));
    Ok(copies.cloned().collect())
}

/// Visibility can change after a root refresh, or a client may open a saved ID
/// first. Any other member the caller may use describes the library as well.
async fn fetch_from_other_member(
    state: &Services,
    input: &ClientRequest,
    request: &reqwest::Request,
    members: &[MappedMember],
    (failed_server, failed_id): (&Server, Option<&str>),
) -> Result<Option<(Value, Server)>, ApplicationError> {
    let mut members: Vec<_> = members.iter().collect();
    members.sort_by(|a, b| b.compare_route(a));
    for member in members {
        let id = member.mapping.original_media_id.as_str();
        if member.server.id == failed_server.id && failed_id == Some(id) {
            continue;
        }
        let target = match input.context.target(member.server.id) {
            Err(ApplicationError::Unavailable) => continue,
            target => target?,
        };
        let mut request = cloned(request)?;
        normalize_detail_member(&mut request, &member.mapping)?;
        let request = state.translation.to_backend(&target, &request).await?;
        let token = input.context.token();
        let snapshots = &state.catalog_snapshots;
        match snapshots.metadata(state, request, &target, token).await {
            Ok(response) => return Ok(Some((response, member.server.clone()))),
            Err(error @ ApplicationError::AccessDenied) => return Err(error),
            // One failed candidate must not hide the next, or replace the
            // initial error.
            Err(_) => {}
        }
    }
    Ok(None)
}
