//! Build visible virtual-library roots and merge library metadata for catalog responses.
use std::collections::{BTreeMap, HashMap};

use jellyswarrm_catalog::CatalogItem;
use jellyswarrm_media::{ItemsResponseVariants, MediaItem, ServerId};
use serde::Deserialize;
use serde_json::Value;
use tracing::error;

use crate::{
    error::ApplicationError,
    index::{
        build,
        fetch::{fetch_inventory, Fetched},
        postprocessing::FederatedItems,
        request_policy::CatalogRequestPolicy,
        snapshots::{SnapshotBody, SnapshotResponse},
        sources::{is_library_folder, library_metadata, Sources},
    },
    indexer::scan,
    libraries::service::{
        automatic_library_key, normalize_library_id, AutomaticVirtualLibrary, LibraryIndex,
        VirtualLibraryAccessScope, VirtualLibraryResolution,
    },
    media::grouping::best_route,
    protocol::caller::JellyfinAuthorization,
    request::ClientRequest,
    services::Services,
};

type ServerMediaItem = crate::media::grouping::TaggedMediaItem;

/// A surviving singleton keeps its published ID only if this viewer had access
/// to the virtual library. A new singleton is still an ordinary server folder.
async fn automatic_group(
    state: &Services,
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
        let resolution = libraries.resolve(&existing.virtual_id, Some(scope)).await?;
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
    state: &Services,
    request: ClientRequest,
    sources: Sources,
    policy: CatalogRequestPolicy,
    automatic: bool,
) -> Result<SnapshotResponse, ApplicationError> {
    let viewer = if automatic {
        Some(request.context.signed_in()?)
    } else {
        None
    };
    let Fetched {
        sources,
        shape,
        report,
    } = fetch_inventory(state, &request.http, &policy, sources).await?;
    let index = state.virtual_library_service.index().await?;
    let names = build::name_policy(state).await;
    let grouped = automatic || !index.groups.is_empty();
    let mut groups: BTreeMap<FolderGroup, Vec<ServerMediaItem>> = BTreeMap::new();
    let mut interleaved = Vec::new();
    let original_request = request.http;
    let token = JellyfinAuthorization::token_from_request(&original_request);
    for source in sources {
        let server = source.server;
        let mut items = source.items.into_items();
        let scope = request.context.access_scope();
        items.retain(|item| {
            let allowed = scope.is_none_or(|on| on.allows_library(server.id, &item.id));
            allowed || !is_library_folder(item)
        });
        let mut response = ItemsResponseVariants::Bare(items);
        // Assign before translation replaces upstream IDs. Translation preserves order.
        let keys: Vec<_> = response
            .items()
            .iter()
            .map(|item| {
                if !grouped {
                    return None;
                }
                let (kind, name) = library_metadata(item)?;
                if let Some(position) = index.position(server.id, &item.id) {
                    return Some(FolderGroup::Configured(position));
                }
                if kind.is_empty() {
                    return None;
                }
                let key = if automatic {
                    automatic_library_key(kind, name)
                } else {
                    format!("{}:{}", server.id, normalize_library_id(&item.id))
                };
                Some(FolderGroup::Unassigned(key))
            })
            .collect();
        scan::translate(&mut response, state, &server, token.as_deref()).await?;
        let mut other = Vec::new();
        for (key, item) in keys.into_iter().zip(response.into_items()) {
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
            .await?;
    }
    let items = FederatedItems::from_merged_items(library_items).merge_interleaved(interleaved);
    Ok(SnapshotResponse {
        response: SnapshotBody::Json(items.into_json(&policy, shape)?),
        report,
        matches: None,
    })
}

/// Jellyfin for Kodi assigns an item to a synced library by finding one of the
/// view IDs among its ancestors, so a grouped library has to appear there under
/// its virtual ID too. `backend` holds the same ancestors before translation.
pub(crate) async fn publish_ancestors(
    state: &Services,
    server: ServerId,
    scope: Option<&VirtualLibraryAccessScope>,
    backend: &Value,
    ancestors: &mut Value,
) -> Result<bool, ApplicationError> {
    let (Some(backend), Some(ancestors)) = (backend.as_array(), ancestors.as_array_mut()) else {
        return Ok(false);
    };
    let libraries = &state.virtual_library_service;
    let index = libraries.index().await?;
    let automatic = state.merge_libraries_enabled().await;
    let mut changed = false;
    for (position, source) in backend.iter().enumerate() {
        let Ok(source) = MediaItem::deserialize(source) else {
            continue;
        };
        let Some((kind, name)) = library_metadata(&source) else {
            continue;
        };
        let virtual_id = match index.assignment(server, &source.id) {
            Some(group) => &group.virtual_id,
            None => match index.automatic_group(&automatic_library_key(kind, name)) {
                Some(library) if automatic => &library.virtual_id,
                _ => continue,
            },
        };
        // Only a library that is part of this viewer's views.
        let VirtualLibraryResolution::Resolved(library) =
            libraries.resolve(virtual_id, scope).await?
        else {
            continue;
        };
        let Some(own_id) = ancestors.get(position).and_then(|item| item["Id"].as_str()) else {
            continue;
        };
        if !library.members.iter().any(|member| {
            member.server.id == server && member.mapping.virtual_media_id.as_str() == own_id
        }) {
            continue;
        }
        let own_id = Value::from(own_id);
        let item = &mut ancestors[position];
        item["Id"] = virtual_id.as_str().into();
        item["Name"] = library.name.into();
        if item.get("DisplayPreferencesId").is_some() {
            item["DisplayPreferencesId"] = virtual_id.as_str().into();
        }
        for child in ancestors.iter_mut() {
            if child.get("ParentId") == Some(&own_id) {
                child["ParentId"] = virtual_id.as_str().into();
            }
        }
        changed = true;
    }
    Ok(changed)
}

/// Shared presentation for roots and explicit ID lookups. Members have already
/// crossed the response translation boundary, so their artwork IDs stay concrete.
pub(super) fn merge_virtual_library_items(
    mut group: Vec<ServerMediaItem>,
    display_name: String,
    virtual_id: String,
) -> Result<CatalogItem, ApplicationError> {
    let preferred = best_route(&group, |_| true).ok_or(ApplicationError::MissingIdentity(
        "preferred library source",
    ))?;
    let artwork = best_route(&group, has_primary_image).map(|i| {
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

fn has_primary_image(item: &MediaItem) -> bool {
    item.image_tags
        .as_ref()
        .is_some_and(|tags| tags.contains_key("Primary"))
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
    use jellyswarrm_media::ServerId;
    use serde_json::json;

    use crate::{
        config::MediaStreamingMode,
        servers::{storage::Server, url::ServerUrl},
    };

    use super::*;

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
                let metadata = best_route(&group, |_| true).unwrap();
                let artwork = best_route(&group, has_primary_image).unwrap();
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
