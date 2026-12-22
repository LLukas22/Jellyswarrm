//! `Ids` is a lookup of client-facing identities, not a new deduplication scope.
//! In particular, playback queues must not expand an aggregate into its copies.
use crate::protocol::url::remove_query;
use std::collections::{HashMap, HashSet};

use crate::application::error::{ApplicationError, FailureStage};

use crate::application::media_services::MediaServices;
use crate::{
    application::request::input::OperationRequest,
    media::grouping::{merge_media_group, TaggedMediaItem},
    media::storage::{MediaMapping, MediaStorageService},
};
use jellyswarrm_catalog::{CatalogQuery, Pagination, ResponseShape, SortPolicy};

use super::{
    fetch::{fetch_catalog, FetchMode},
    library_resolution::{unavailable_source_count, unique_targets},
    postprocessing::FederatedItems,
    read::{Sources, LOOKUP},
    request_policy::CatalogRequestPolicy,
};

struct RequestedItem {
    id: String,
    aggregate: bool,
    library_name: Option<String>,
    members: Vec<MediaMapping>,
}

pub(super) struct RequestedItems(Vec<RequestedItem>);

impl RequestedItems {
    pub(crate) async fn resolve(
        state: &MediaServices,
        request: &OperationRequest,
        query: &CatalogQuery,
    ) -> Result<Option<Self>, ApplicationError> {
        let ids = query
            .parameters()
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("Ids"))
            .flat_map(|(_, value)| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(MediaStorageService::normalize_uuid)
            })
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for id in ids.into_iter().filter(|id| seen.insert(id.clone())) {
            let library = state
                .virtual_library_service
                .resolve(&id, request.context.access_scope())
                .await
                .map_err(ApplicationError::Storage)?;
            if let crate::libraries::service::VirtualLibraryResolution::Resolved(library) = library
            {
                entries.push(RequestedItem {
                    id,
                    aggregate: false,
                    library_name: Some(library.name),
                    members: library
                        .members
                        .into_iter()
                        .map(|member| member.mapping)
                        .collect(),
                });
                continue;
            }
            let group = state
                .media_storage
                .get_media_version_group(&id.as_str().into())
                .await
                .map_err(ApplicationError::Storage)?;
            let aggregate = group.is_some();
            let members = if let Some(group) = group {
                state
                    .media_storage
                    .get_media_version_members(group.id)
                    .await
                    .map_err(ApplicationError::Storage)?
                    .into_iter()
                    .map(|member| member.mapping)
                    .collect::<Vec<_>>()
            } else {
                state
                    .media_storage
                    .get_media_mapping_by_virtual(&id.as_str().into())
                    .await
                    .map_err(ApplicationError::Storage)?
                    .into_iter()
                    .collect()
            };
            let members = members
                .into_iter()
                .filter(|member| {
                    request
                        .context
                        .access_scope()
                        .is_some_and(|scope| scope.allows(member.server_id))
                })
                .collect();
            entries.push(RequestedItem {
                id,
                aggregate,
                library_name: None,
                members,
            });
        }
        Ok((!entries.is_empty()).then_some(Self(entries)))
    }

    /// Reuse only full, authorized client-facing items. Explicit sorts and
    /// queue projections that require new source observations stay upstream.
    pub(super) async fn read(
        mut self,
        state: &MediaServices,
        request: OperationRequest,
        mut query: CatalogQuery,
    ) -> Result<serde_json::Value, ApplicationError> {
        if !state.catalog_snapshots.caching_enabled()
            || request.context.access_scope().is_none()
            || query.parameters().iter().any(|(key, value)| {
                match key.to_ascii_lowercase().as_str() {
                    "ids" | "userid" | "api_key" | "apikey" | "imagetypelimit" | "enableimages"
                    | "enableimagetypes" | "enableuserdata" => false,
                    "fields" => value
                        .split(',')
                        .any(|f| f.trim().eq_ignore_ascii_case("MediaSources")),
                    "recursive" => !value.eq_ignore_ascii_case("true"),
                    _ => true,
                }
            })
        {
            return self.fetch(state, request, &query).await;
        }
        let mut parameters = query
            .parameters()
            .iter()
            .filter(|(key, _)| {
                !key.eq_ignore_ascii_case("Ids") && !key.eq_ignore_ascii_case("Recursive")
            })
            .cloned()
            .collect::<Vec<_>>();
        parameters.push(("Recursive".into(), "true".into()));
        let inventory =
            CatalogQuery::new(query.path().to_owned(), parameters, Pagination::unbounded());
        let targets = unique_targets(
            request
                .context
                .backends()
                .sessions
                .as_deref()
                .unwrap_or_default(),
        )
        .collect::<Vec<_>>();
        let index = Sources::new(
            state,
            &request,
            &targets,
            unavailable_source_count(&request, &targets),
        )
        .await
        .index(inventory, LOOKUP);
        let ids = self
            .0
            .iter()
            .filter(|entry| !entry.members.is_empty())
            .map(|entry| entry.id.clone())
            .collect::<Vec<_>>();
        let mut indexed = index.items(state, &ids).await;
        if indexed.is_empty() {
            return self.fetch(state, request, &query).await;
        }
        self.0
            .retain(|entry| !indexed.contains_key(&entry.id) && !entry.members.is_empty());
        let token = request
            .context
            .authorization()
            .and_then(|a| a.token_ref())
            .map(str::to_owned);
        // Apply the client's window once, after restoring mixed hits and misses.
        let page = std::mem::replace(&mut query.pagination, Pagination::unbounded());
        if !self.0.is_empty() {
            match self.fetch(state, request, &query).await {
                Ok(mut result) => {
                    for item in result["Items"].as_array_mut().into_iter().flatten() {
                        if let Some(id) = item["Id"].as_str() {
                            indexed.insert(id.to_owned(), item.take());
                        }
                    }
                }
                Err(ApplicationError::SourcesFailed(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let total = indexed.len();
        let items = ids
            .iter()
            .filter_map(|id| indexed.remove(id))
            .skip(page.start_index)
            .take(page.limit.unwrap_or(usize::MAX))
            .collect::<Vec<_>>();
        let response = serde_json::json!({"Items":items, "TotalRecordCount":total, "StartIndex":page.start_index});
        if let Some(token) = token {
            state
                .client_sessions
                .cache_media_response(&token, &response)
                .await;
        }
        Ok(response)
    }

    /// The playback refresh path deliberately bypasses indexed user data.
    pub(crate) async fn fetch(
        self,
        state: &MediaServices,
        request: OperationRequest,
        query: &CatalogQuery,
    ) -> Result<serde_json::Value, ApplicationError> {
        let mut policy = CatalogRequestPolicy::from_query(query);
        if !query.has("SortBy") {
            policy.sort = SortPolicy::PreserveUpstream;
        }
        let sessions = request
            .context
            .backends()
            .sessions
            .as_ref()
            .ok_or_else(|| {
                ApplicationError::MissingIdentity("batch lookup sessions")
                    .at(FailureStage::CallerAuthentication)
            })?;
        let source_generation = state
            .media_storage
            .begin_media_reconciliation()
            .await
            .map_err(ApplicationError::Storage)?;
        let mut fetches = Vec::new();
        for target in unique_targets(sessions) {
            let ids = self
                .0
                .iter()
                .flat_map(|entry| &entry.members)
                .filter(|member| member.server_id == target.server.id)
                .map(|member| member.virtual_media_id.as_str())
                .collect::<HashSet<_>>();
            if ids.is_empty() {
                continue;
            }
            let mut ids = ids.into_iter().collect::<Vec<_>>();
            ids.sort();
            let mut upstream_request = request
                .original_request
                .try_clone()
                .ok_or(ApplicationError::MissingIdentity("cloneable batch request"))?;
            remove_query(upstream_request.url_mut(), &["Ids"]);
            upstream_request
                .url_mut()
                .query_pairs_mut()
                .append_pair("Ids", &ids.join(","));
            let policy = &policy;
            fetches.push(async move {
                fetch_catalog(
                    state,
                    &upstream_request,
                    policy,
                    vec![target],
                    FetchMode::Listing,
                    0,
                )
                .await
            });
        }
        let had_targets = !fetches.is_empty();
        if !had_targets && self.0.iter().any(|entry| !entry.members.is_empty()) {
            return Err(ApplicationError::UnavailableOwner);
        }
        let mut successful = false;
        let mut failures = Vec::new();
        let mut fetched = HashMap::new();
        for result in futures_util::future::join_all(fetches).await {
            let catalog = match result {
                Ok(catalog) => catalog,
                Err(error) => {
                    failures.push(error);
                    continue;
                }
            };
            successful = true;
            for source in catalog.server_items {
                let server = source.server_items.server;
                for item in source.server_items.response.into_items() {
                    fetched.insert(
                        item.id.clone(),
                        TaggedMediaItem {
                            item,
                            server: server.clone(),
                        },
                    );
                }
            }
        }
        if had_targets && !successful {
            return Err(ApplicationError::SourcesFailed(failures));
        }
        let mut items: Vec<jellyswarrm_catalog::CatalogItem> = Vec::new();
        for entry in self.0 {
            let mut members = entry
                .members
                .iter()
                .filter_map(|member| fetched.get(member.virtual_media_id.as_str()).cloned())
                .collect::<Vec<_>>();
            if members.is_empty() {
                continue;
            }
            if let Some(name) = entry.library_name {
                items.push(super::library_root::merge_virtual_library_items(
                    members, name, entry.id,
                )?);
            } else if entry.aggregate {
                // Queue clients can select these sources without opening detail.
                // Record positive observations only: Fields/client capabilities
                // can restrict the sources returned by an item lookup.
                for member in &mut members {
                    if let Some(sources) = &mut member.item.media_sources {
                        let mapping = entry
                            .members
                            .iter()
                            .find(|mapping| mapping.virtual_media_id.as_str() == member.item.id)
                            .expect("fetched member belongs to requested item");
                        crate::application::playback::lifecycle::record_playback_sources(
                            &state.media_storage,
                            &entry.id.as_str().into(),
                            &member.server,
                            &mapping.original_media_id,
                            source_generation,
                            sources,
                        )
                        .await?;
                    }
                }
                items.push(merge_media_group(members, &entry.id).into());
            } else {
                items.extend(members.into_iter().map(|member| member.item.into()));
            }
        }
        if let Some(scope) = request.context.access_scope() {
            crate::application::details::sources::preserve_media_parent_groups(
                state,
                items.iter_mut().map(|item| &mut item.item),
                scope.user_id(),
                None,
            )
            .await?;
        }
        let response =
            FederatedItems::from_merged_items(items).into_json(&policy, ResponseShape::Counted)?;
        if let Some(token) = request
            .context
            .authorization()
            .and_then(|auth| auth.token_ref())
        {
            state
                .client_sessions
                .cache_media_response(token, &response)
                .await;
        }
        Ok(response)
    }
}
