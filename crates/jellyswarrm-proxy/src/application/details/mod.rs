//! Serve covered detail fields locally. Otherwise select the owner and reconcile sources.
//! Entry point: `get_item_detail`. Source-merging logic lives in `sources`.
pub(crate) mod sources;

#[cfg(test)]
mod tests;

use crate::application::media_services::MediaServices;
use crate::{
    application::details::sources::{
        merge_media_detail, normalize_detail_member, DetailMergeContext,
    },
    application::error::ApplicationError,
    application::request::{context::TargetError, input::OperationRequest},
    libraries::service::VirtualLibraryResolution,
    protocol::url::{contains_id, ensure_query_list_value},
};

/// Fetch item JSON, applying the established fallback and optional source merge.
pub(crate) async fn get_item_detail(
    state: &MediaServices,
    input: OperationRequest,
    merge_media_versions: bool,
) -> Result<serde_json::Value, ApplicationError> {
    if merge_media_versions {
        if let Some(result) = crate::application::catalog::derived::try_read(state, &input).await? {
            return Ok(result);
        }
    }
    let mut target = input.resolve_target(state).await?.target;
    let virtual_library = input
        .original_request
        .url()
        .path_segments()
        .and_then(Iterator::last)
        .map(str::to_string);
    let requested_item_id = contains_id(input.original_request.url(), "Items");
    let mut normalized_request = input.original_request.try_clone().ok_or_else(|| {
        ApplicationError::Internal(anyhow::anyhow!("detail request is not cloneable"))
    })?;
    let mut selected_group = None;
    if let (true, Some(item_id), Some(scope)) = (
        merge_media_versions,
        requested_item_id.as_deref(),
        input.context.access_scope(),
    ) {
        if let Some((group, owner)) = state
            .media_storage
            .get_media_version_detail_route(&item_id.into(), scope.user_id())
            .await
            .map_err(ApplicationError::Storage)?
        {
            target = input
                .context
                .target(owner.server_id)
                .map_err(target_error)?;
            // A source ID is not necessarily its owning item ID. Normalize with
            // the virtual member ID so the builder translates exactly once.
            normalize_detail_member(&mut normalized_request, &owner)?;
            selected_group = Some(group);
        }
    }
    let source_generation = if merge_media_versions {
        Some(
            state
                .media_storage
                .begin_media_reconciliation()
                .await
                .map_err(ApplicationError::Storage)?,
        )
    } else {
        None
    };
    let mut server = target.server().clone();
    let proxy_api_key = input
        .context
        .authorization()
        .and_then(|auth| auth.token_ref())
        .map(str::to_string);

    if merge_media_versions {
        ensure_query_list_value(normalized_request.url_mut(), "Fields", "MediaSources");
    }
    let builder = state.request_builder();
    let request = builder.build(&target, &normalized_request).await?;
    let failed_id = contains_id(request.url(), "Items");
    let result = state
        .catalog_snapshots
        .metadata(state, request, &target, proxy_api_key.as_deref())
        .await;
    let mut response = match result {
        Ok(response) => response,
        Err(error) => {
            if !error.allows_detail_fallback() {
                return Err(error);
            }
            let Some(id) = virtual_library.as_deref() else {
                return Err(error);
            };
            let VirtualLibraryResolution::Resolved(mut library) = state
                .virtual_library_service
                .resolve(id, input.context.access_scope())
                .await
                .map_err(ApplicationError::Storage)?
            else {
                return Err(error);
            };
            // Visibility can change after a root refresh (or a client may open
            // a saved ID first). Retry other authorized members on source failure.
            library.members.sort_by(|a, b| b.compare_route(a));
            let mut fallback = None;
            for member in library.members {
                if member.server.id == server.id
                    && failed_id.as_deref() == Some(member.mapping.original_media_id.as_str())
                {
                    continue;
                }
                let member_target = match input.context.target(member.server.id) {
                    Ok(target) => target,
                    Err(TargetError::UnavailableOwner) => continue,
                    Err(error) => return Err(target_error(error)),
                };
                let mut request = normalized_request.try_clone().ok_or_else(|| {
                    ApplicationError::Internal(anyhow::anyhow!("detail request is not cloneable"))
                })?;
                normalize_detail_member(&mut request, &member.mapping)?;
                let request = builder.build(&member_target, &request).await?;
                match state
                    .catalog_snapshots
                    .metadata(state, request, &member_target, proxy_api_key.as_deref())
                    .await
                {
                    Ok(response) => {
                        server = member.server;
                        fallback = Some(response);
                        break;
                    }
                    Err(error @ ApplicationError::AccessDenied) => return Err(error),
                    // Eligibility is checked on the initial failure. Once the
                    // fallback search begins, a failed upstream candidate must
                    // not hide another member (or replace the initial error).
                    Err(_) => continue,
                }
            }
            fallback.ok_or(error)?
        }
    };

    if let (true, Some(requested_item_id)) = (merge_media_versions, requested_item_id.as_deref()) {
        merge_media_detail(
            state,
            DetailMergeContext {
                requested_item_id,
                selected_group,
                base_server: &server,
                auth: &input.context.authorization().cloned(),
                access_scope: input.context.access_scope(),
                sessions: input.context.backends().sessions.as_deref(),
                original_request: &input.original_request,
                source_generation: source_generation
                    .expect("merged detail has a source generation"),
            },
            proxy_api_key.as_deref(),
            &mut response,
        )
        .await?;
    }

    if let Some(virtual_id) = virtual_library {
        let resolution = state
            .virtual_library_service
            .resolve(&virtual_id, input.context.access_scope())
            .await
            .map_err(ApplicationError::Storage)?;
        if let VirtualLibraryResolution::Resolved(resolved) = resolution {
            let name = resolved.name;
            response["Id"] = serde_json::Value::String(virtual_id.clone());
            response["DisplayPreferencesId"] = serde_json::Value::String(virtual_id);
            response["Name"] = serde_json::Value::String(name.clone());
            response["SortName"] = serde_json::Value::String(name.to_lowercase());
            if let Some(object) = response.as_object_mut() {
                match resolved.collection_type {
                    Some(collection_type) => {
                        object.insert(
                            "CollectionType".to_string(),
                            serde_json::Value::String(collection_type),
                        );
                    }
                    None => {
                        object.remove("CollectionType");
                    }
                }
            }
        }
    }

    if let Some(token) = proxy_api_key.as_deref() {
        state
            .client_sessions
            .cache_media_response(token, &response)
            .await;
    }
    Ok(response)
}

fn target_error(error: TargetError) -> ApplicationError {
    match error {
        TargetError::AccessDenied | TargetError::ViewerMismatch => ApplicationError::AccessDenied,
        TargetError::UnavailableOwner => ApplicationError::UnavailableOwner,
    }
}
