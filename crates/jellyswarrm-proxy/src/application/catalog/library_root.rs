//! Build visible virtual-library roots and merge library metadata for catalog responses.
use std::collections::{BTreeMap, HashMap};

use tracing::error;

use crate::{
    application::error::{ApplicationError, FailureStage},
    application::media_services::MediaServices,
    application::request::input::OperationRequest,
    libraries::service::{
        automatic_library_key, normalize_library_id, AutomaticVirtualLibrary, LibraryIndex,
        VirtualLibraryAccessScope, VirtualLibraryResolution,
    },
    media::presentation::CatalogItem,
    protocol::models::MediaItem,
    servers::compare_routes,
};

use super::{
    fetch::{fetch_inventory, process_items_response_json, FetchedCatalog, RawServerItems},
    finalize_snapshot_response,
    library_resolution::{library_metadata, CatalogFetchTarget},
    postprocessing::FederatedItems,
    snapshots::SnapshotResponse,
};

type ServerMediaItem = crate::media::grouping::TaggedMediaItem;

/// A surviving singleton keeps its published ID only if this viewer had access
/// to the virtual library. A new singleton is still an ordinary server folder.
async fn automatic_group(
    state: &MediaServices,
    index: &LibraryIndex,
    key: &str,
    group: &[ServerMediaItem],
    scope: &VirtualLibraryAccessScope,
) -> Result<Option<AutomaticVirtualLibrary>, ApplicationError> {
    let libraries = &state.virtual_library_service;
    let existing = index.automatic_group(key);
    if group.len() == 1 {
        let Some(existing) = existing else {
            return Ok(None);
        };
        let resolution = libraries
            .resolve(&existing.virtual_id, Some(scope))
            .await
            .map_err(ApplicationError::Storage)?;
        return Ok(
            matches!(resolution, VirtualLibraryResolution::Resolved(_)).then(|| existing.clone())
        );
    }
    let display = group
        .first()
        .and_then(|source| source.item.name.as_deref())
        .unwrap_or_else(|| key.split_once(':').map_or(key, |(_, name)| name));
    if let Some(existing) = existing.filter(|library| library.name == display) {
        return Ok(Some(existing.clone()));
    }
    match libraries
        .get_or_create_automatic_library(key, display)
        .await
    {
        Ok(library) => Ok(Some(library)),
        Err(error) => {
            error!("Failed to get/create merged library for '{key}': {error}");
            Ok(None)
        }
    }
}

// Configured groups follow admin order. Remaining folders follow their stable key.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum FolderGroup {
    Configured(usize),
    Unassigned(String),
}

pub(super) async fn build(
    state: &MediaServices,
    request: OperationRequest,
    targets: Vec<CatalogFetchTarget>,
    policy: super::CatalogRequestPolicy,
    automatic: bool,
) -> Result<SnapshotResponse, ApplicationError> {
    let viewer = if automatic {
        Some(request.context.access_scope().ok_or_else(|| {
            ApplicationError::MissingIdentity("library viewer scope")
                .at(FailureStage::CallerAuthentication)
        })?)
    } else {
        None
    };
    let viewer_policies = if let Some(scope) = request.context.access_scope() {
        state
            .virtual_library_service
            .list_user_library_policies(scope.user_id())
            .await
            .map_err(ApplicationError::Storage)?
    } else {
        HashMap::new()
    };
    let FetchedCatalog {
        server_items,
        response_shape,
        report,
    } = fetch_inventory(state, &request, &policy, targets).await?;
    let index = state
        .virtual_library_service
        .index()
        .await
        .map_err(ApplicationError::Storage)?;
    let names = super::catalog_name_policy(state).await;
    let grouped = automatic || !index.groups.is_empty();
    let mut groups: BTreeMap<FolderGroup, Vec<ServerMediaItem>> = BTreeMap::new();
    let mut interleaved = Vec::new();
    let original_request = request.original_request;
    let auth = crate::protocol::caller::JellyfinAuthorization::from_headers_url(
        original_request.headers(),
        original_request.url(),
    );
    let token = auth.as_ref().and_then(|auth| auth.token_ref());
    for fetched in server_items {
        let RawServerItems {
            mut response,
            server,
        } = fetched.server_items;
        // Assign before translation replaces upstream IDs. Translation preserves order.
        let policy_for_server = viewer_policies.get(&server.id);
        let keys: Vec<_> = response
            .items()
            .iter()
            .map(|item| {
                let meta = library_metadata(item);
                let is_mixed_folder = meta.is_none()
                    && item.collection_type.is_none()
                    && super::library_resolution::is_library_folder(item)
                    && !item.id.trim().is_empty();
                if let Some(policy) = policy_for_server {
                    if !policy.allow_all_libraries
                        && (meta.is_some() || is_mixed_folder)
                        && !policy
                            .allowed_library_ids
                            .contains(&normalize_library_id(&item.id))
                    {
                        return (false, None);
                    }
                }
                if !grouped {
                    return (true, None);
                }
                let Some((kind, name)) = meta else {
                    return (true, None);
                };
                if let Some(position) = index.position(server.id, &item.id) {
                    return (true, Some(FolderGroup::Configured(position)));
                }
                if kind.is_empty() {
                    return (true, None);
                }
                let key = if automatic {
                    automatic_library_key(kind, name)
                } else {
                    format!("{}:{}", server.id, normalize_library_id(&item.id))
                };
                (true, Some(FolderGroup::Unassigned(key)))
            })
            .collect();
        process_items_response_json(&mut response, state, &server, token).await?;
        let mut other = Vec::new();
        for ((allowed, key), item) in keys.into_iter().zip(response.into_items()) {
            if !allowed {
                continue;
            }
            if let Some(key) = key {
                groups.entry(key).or_default().push(ServerMediaItem {
                    item,
                    server: server.clone(),
                });
            } else {
                other.push(names.annotate(item, &server.name));
            }
        }
        interleaved.push(other);
    }
    let mut library_items = Vec::with_capacity(groups.len());
    let mut published = Vec::new();
    for (key, group) in groups {
        match (key, viewer) {
            (FolderGroup::Configured(position), _) => {
                let library = &index.groups[position].0;
                library_items.push(merge_virtual_library_items(
                    group,
                    library.name.clone(),
                    library.virtual_id.clone(),
                )?);
            }
            (FolderGroup::Unassigned(key), Some(scope)) => {
                if let Some(library) = automatic_group(state, &index, &key, &group, scope).await? {
                    published.push(library.virtual_id.clone());
                    library_items.push(merge_virtual_library_items(
                        group,
                        library.name,
                        library.virtual_id,
                    )?);
                } else {
                    library_items.extend(
                        group
                            .into_iter()
                            .map(|source| names.annotate(source.item, &source.server.name)),
                    );
                }
            }
            (FolderGroup::Unassigned(_), None) => {
                if let Some(ServerMediaItem { mut item, server }) = group.into_iter().next() {
                    let id = item.id.clone();
                    attach_library_folder_image_source(&mut item, &id, None, true);
                    library_items.push(names.annotate(item, &server.name));
                }
            }
        }
    }
    if let Some(scope) = viewer {
        state
            .virtual_library_service
            .publish_automatic_libraries(scope.user_id(), &published)
            .await
            .map_err(ApplicationError::Storage)?;
    }
    let items = FederatedItems::from_merged_items(library_items).merge_interleaved(interleaved);
    Ok(SnapshotResponse {
        response: finalize_snapshot_response(
            state,
            &original_request,
            items,
            &policy,
            response_shape,
        )
        .await?,
        report,
    })
}

/// Shared presentation for roots and explicit ID lookups. Members have already
/// crossed the response translation boundary, so their artwork IDs stay concrete.
pub(super) fn merge_virtual_library_items(
    mut group: Vec<ServerMediaItem>,
    display_name: String,
    virtual_id: String,
) -> Result<CatalogItem, ApplicationError> {
    let preferred = preferred_library_source_index(&group).ok_or(
        ApplicationError::MissingIdentity("preferred library source"),
    )?;
    let artwork = preferred_library_image_source_index(&group).map(|i| {
        let source = &group[i].item;
        (
            source.id.clone(),
            source
                .image_tags
                .as_ref()
                .and_then(|tags| tags.get("Primary"))
                .cloned(),
        )
    });
    let total_child_count = group.iter().filter_map(|m| m.item.child_count).sum();
    let mixed = group
        .iter()
        .any(|source| source.item.collection_type != group[preferred].item.collection_type);
    let mut item = group.swap_remove(preferred).item;
    if mixed {
        item.collection_type = None;
    }
    item.id = virtual_id.clone();
    item.display_preferences_id = Some(virtual_id);
    item.name = Some(display_name.clone());
    item.sort_name = Some(display_name.to_lowercase());
    item.child_count = Some(total_child_count);
    // Metadata stays on the preferred source. Artwork falls back to the next-best
    // server that actually has a Primary image; the concrete member ID also
    // prevents image requests from being re-routed through the merged snapshot.
    if let Some((image_source_id, primary_tag)) = artwork {
        attach_library_folder_image_source(
            &mut item,
            &image_source_id,
            primary_tag.as_deref(),
            false,
        );
    }
    Ok(item.into())
}

fn preferred_library_source_index(group: &[ServerMediaItem]) -> Option<usize> {
    group
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| {
            compare_routes(&left.server, &left.item.id, &right.server, &right.item.id)
        })
        .map(|(index, _)| index)
}

/// Picks the highest-ranked server that actually has a Primary image, walking down
/// the same deterministic order used for request routing.
fn preferred_library_image_source_index(group: &[ServerMediaItem]) -> Option<usize> {
    group
        .iter()
        .enumerate()
        .filter(|(_, source)| {
            source
                .item
                .image_tags
                .as_ref()
                .is_some_and(|tags| tags.contains_key("Primary"))
        })
        .max_by(|(_, left), (_, right)| {
            compare_routes(&left.server, &left.item.id, &right.server, &right.item.id)
        })
        .map(|(index, _)| index)
}

fn attach_library_folder_image_source(
    item: &mut MediaItem,
    image_source_id: &str,
    primary_tag: Option<&str>,
    use_item_id_for_image: bool,
) {
    let Some(primary_tag) = primary_tag.map(str::to_string).or_else(|| {
        item.image_tags
            .as_ref()
            .and_then(|tags| tags.get("Primary").cloned())
    }) else {
        return;
    };

    if let Some(image_tags) = item.image_tags.as_mut() {
        image_tags.remove("Primary");
        if image_tags.is_empty() {
            item.image_tags = None;
        }
    }

    item.extra.insert(
        "PrimaryImageItemId".to_string(),
        serde_json::Value::String(image_source_id.to_string()),
    );
    item.extra.insert(
        "PrimaryImageTag".to_string(),
        serde_json::Value::String(primary_tag.clone()),
    );
    if use_item_id_for_image {
        item.image_tags
            .get_or_insert_with(HashMap::new)
            .insert("Primary".to_string(), primary_tag);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::MediaStreamingMode,
        domain::ids::ServerId,
        servers::{storage::Server, url::ServerUrl},
    };
    use serde_json::json;

    fn typed_media_item(id: &str, item_type: &str, collection_type: Option<&str>) -> MediaItem {
        let mut item = json!({
            "Id": id,
            "Type": item_type,
        });

        if let Some(collection_type) = collection_type {
            item["CollectionType"] = json!(collection_type);
        }

        serde_json::from_value(item).unwrap()
    }

    fn library_source(
        id: &str,
        image_tag: Option<&str>,
        server_id: i64,
        priority: i32,
    ) -> ServerMediaItem {
        let mut item = typed_media_item(id, "CollectionFolder", Some("movies"));
        if let Some(image_tag) = image_tag {
            item.image_tags = Some(HashMap::from([(
                "Primary".to_string(),
                image_tag.to_string(),
            )]));
        }
        ServerMediaItem {
            item,
            server: Server {
                id: ServerId::new(server_id),
                name: format!("Server {server_id}"),
                url: ServerUrl::parse(&format!("http://server-{server_id}.example")).unwrap(),
                priority,
                media_streaming_mode: MediaStreamingMode::Redirect,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
        }
    }

    #[test]
    fn attach_library_folder_image_source_points_client_at_source_library() {
        let mut item = typed_media_item("group-id", "CollectionFolder", Some("movies"));
        item.image_tags = Some(std::collections::HashMap::from([(
            "Primary".to_string(),
            "tag-123".to_string(),
        )]));

        super::attach_library_folder_image_source(
            &mut item,
            "source-library-id",
            Some("tag-123"),
            true,
        );

        assert_eq!(
            item.image_tags
                .as_ref()
                .and_then(|tags| tags.get("Primary"))
                .map(String::as_str),
            Some("tag-123")
        );
        assert_eq!(
            item.extra.get("PrimaryImageItemId"),
            Some(&json!("source-library-id"))
        );
        assert_eq!(item.extra.get("PrimaryImageTag"), Some(&json!("tag-123")));
    }

    #[test]
    fn metadata_and_artwork_choose_highest_eligible_priority_in_either_order() {
        for (primary, expected, tag) in [
            (Some("preferred-tag"), "preferred", "preferred-tag"),
            (None, "middle", "middle-tag"),
        ] {
            let mut group = [
                library_source("lowest", Some("lowest-tag"), 1, 100),
                library_source("middle", Some("middle-tag"), 2, 200),
                library_source("preferred", primary, 3, 300),
            ];
            for _ in 0..2 {
                let metadata = preferred_library_source_index(&group).unwrap();
                let artwork = preferred_library_image_source_index(&group).unwrap();
                assert_eq!(group[metadata].item.id, "preferred");
                let image = &group[artwork].item;
                assert_eq!(image.id, expected);
                assert_eq!(image.image_tags.as_ref().unwrap()["Primary"], tag);
                group.reverse();
            }
        }
    }

    #[test]
    fn library_image_omits_direct_tag_when_item_id_routes_to_another_source() {
        let mut item = typed_media_item("group-id", "CollectionFolder", Some("movies"));

        super::attach_library_folder_image_source(
            &mut item,
            "fallback-source-id",
            Some("fallback-tag"),
            false,
        );

        assert_eq!(
            (
                item.image_tags
                    .as_ref()
                    .is_some_and(|tags| tags.contains_key("Primary")),
                item.extra.get("PrimaryImageItemId"),
                item.extra.get("PrimaryImageTag"),
            ),
            (
                false,
                Some(&json!("fallback-source-id")),
                Some(&json!("fallback-tag")),
            )
        );
    }
}
