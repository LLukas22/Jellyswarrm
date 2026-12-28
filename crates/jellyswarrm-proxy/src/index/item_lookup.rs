//! `Ids` is a lookup of client-facing identities, not a new deduplication scope.
//! In particular, playback queues must not expand an aggregate into its copies.
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use jellyswarrm_catalog::{CatalogQuery, Pagination, ResponseShape, SortPolicy};
use jellyswarrm_media::MediaKind;

use crate::{
    details::shows::complete_folder,
    error::ApplicationError,
    index::{
        fetch::fetch_items,
        postprocessing::FederatedItems,
        read::{Planner, LOOKUP},
        request_policy::CatalogRequestPolicy,
        sources::{unique_targets, Combine, Sources},
    },
    libraries::service::VirtualLibraryResolution,
    media::{
        grouping::{merge_media_group, TaggedMediaItem},
        storage::{best_per_server, Copies},
    },
    protocol::url::remove_query,
    request::ClientRequest,
    services::Services,
};

struct RequestedItem {
    id: String,
    aggregate: bool,
    /// A genre, studio, person or year, which each server returns by `id`.
    named: bool,
    library_name: Option<String>,
    /// Empty if the caller may use none of them.
    copies: Copies,
}

pub(super) struct RequestedItems(Vec<RequestedItem>);

impl RequestedItems {
    pub(crate) async fn resolve(
        state: &Services,
        request: &ClientRequest,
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
                    .map(jellyswarrm_media::normalize_media_id)
            })
            .collect::<Vec<_>>();
        let media = &state.media_storage;
        let viewer = Some(request.context.viewer_key());
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for id in ids.into_iter().filter(|id| seen.insert(id.clone())) {
            let library = state
                .virtual_library_service
                .resolve(&id, request.context.access_scope())
                .await?;
            let mut named = false;
            let (mut copies, library_name) = match library {
                VirtualLibraryResolution::Resolved(library) => {
                    (library.members, Some(library.name))
                }
                _ => {
                    let entry = media.named_entry(&id.as_str().into()).await?;
                    named = !entry.is_empty();
                    let copies = match named {
                        true => best_per_server(&entry),
                        false => media.copies(&id.as_str().into(), viewer).await?,
                    };
                    (copies, None)
                }
            };
            let scope = request.context.access_scope();
            if library_name.is_none() && !named {
                if let Some(scope) = scope {
                    let mut allowed = Vec::with_capacity(copies.len());
                    for copy in copies.iter() {
                        let lib_id = copy.mapping.original_media_id.as_str();
                        let is_library = state
                            .virtual_library_service
                            .is_known_library(copy.server.id, lib_id)
                            .await?;
                        if is_library
                            && !state
                                .virtual_library_service
                                .is_library_allowed_for_user(
                                    scope.user_id(),
                                    copy.server.id,
                                    lib_id,
                                )
                                .await?
                        {
                            continue;
                        }
                        allowed.push(copy.clone());
                    }
                    copies = allowed.into();
                }
            }
            let visible = scope.is_some_and(|scope| {
                let mut copies = copies.iter();
                copies.any(|copy| scope.allows(copy.server.id))
            });
            let group = media.get_media_version_group(&id.as_str().into()).await?;
            entries.push(RequestedItem {
                aggregate: library_name.is_none() && group.is_some(),
                library_name,
                named,
                copies: if visible { copies } else { Copies::default() },
                id,
            });
        }
        Ok((!entries.is_empty()).then_some(Self(entries)))
    }

    /// Reuse only full, authorized client-facing items. Explicit sorts and
    /// queue projections that require new source observations stay upstream.
    pub(super) async fn read(
        mut self,
        state: &Services,
        request: ClientRequest,
        mut query: CatalogQuery,
    ) -> Result<serde_json::Value, ApplicationError> {
        if request.context.access_scope().is_none()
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
            return self.fetch(state, request, &query, Duration::MAX).await;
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
        let sources = Sources::all(&request, Combine::Interleave);
        let index = Planner::new(state, &request, &sources, &query)
            .await
            .index(inventory, LOOKUP);
        let ids = self
            .0
            .iter()
            .filter(|entry| !entry.copies.is_empty())
            .map(|entry| entry.id.clone())
            .collect::<Vec<_>>();
        let mut indexed = index.items(state, &request, &ids).await;
        if indexed.is_empty() {
            return self.fetch(state, request, &query, Duration::MAX).await;
        }
        self.0
            .retain(|entry| !indexed.contains_key(&entry.id) && !entry.copies.is_empty());
        let token = request.context.token().map(str::to_owned);
        // Apply the client's window once, after restoring mixed hits and misses.
        let page = std::mem::replace(&mut query.pagination, Pagination::unbounded());
        if !self.0.is_empty() {
            match self.fetch(state, request, &query, Duration::MAX).await {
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
    /// A server that does not answer `within` this time counts as failed.
    pub(crate) async fn fetch(
        self,
        state: &Services,
        request: ClientRequest,
        query: &CatalogQuery,
        within: Duration,
    ) -> Result<serde_json::Value, ApplicationError> {
        let mut policy = CatalogRequestPolicy::from_query(query);
        if !query.has("SortBy") {
            policy.sort = SortPolicy::PreserveUpstream;
        }
        let sessions = request.context.some_sessions()?;
        let source_generation = state.media_storage.begin_media_reconciliation().await?;
        let mut fetches = Vec::new();
        for target in unique_targets(sessions) {
            let ids = self
                .0
                .iter()
                .flat_map(|entry| entry.copies.iter())
                .filter(|member| member.server.id == target.server.id)
                .map(|member| member.mapping.virtual_media_id.as_str())
                .collect::<HashSet<_>>();
            if ids.is_empty() {
                continue;
            }
            let mut ids = ids.into_iter().collect::<Vec<_>>();
            ids.sort();
            let mut upstream_request = request
                .http
                .try_clone()
                .ok_or(ApplicationError::MissingIdentity("cloneable batch request"))?;
            remove_query(upstream_request.url_mut(), &["Ids"]);
            upstream_request
                .url_mut()
                .query_pairs_mut()
                .append_pair("Ids", &ids.join(","));
            let policy = &policy;
            fetches.push(async move {
                let fetch = fetch_items(state, &upstream_request, policy, Sources::one(target));
                let fetched = tokio::time::timeout(within, fetch).await;
                fetched.unwrap_or(Err(ApplicationError::Unavailable))
            });
        }
        let had_targets = !fetches.is_empty();
        if !had_targets && self.0.iter().any(|entry| !entry.copies.is_empty()) {
            return Err(ApplicationError::Unavailable);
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
            for source in catalog.sources {
                for item in source.items.into_items() {
                    let server = source.server.clone();
                    let key = (server.id, item.id.clone());
                    fetched.insert(key, TaggedMediaItem { item, server });
                }
            }
        }
        if had_targets && !successful {
            return Err(ApplicationError::SourcesFailed(failures));
        }
        let mut items: Vec<jellyswarrm_catalog::CatalogItem> = Vec::new();
        for entry in self.0 {
            let mut members = entry
                .copies
                .iter()
                .filter_map(|member| {
                    let id = match entry.named {
                        true => &entry.id,
                        false => member.mapping.virtual_media_id.as_str(),
                    };
                    fetched.get(&(member.server.id, id.to_owned())).cloned()
                })
                .collect::<Vec<_>>();
            if members.is_empty() {
                continue;
            }
            if entry.named {
                // Copies come in order of preference.
                items.push(members.swap_remove(0).item.into());
            } else if let Some(name) = entry.library_name {
                items.push(crate::index::library_root::merge_virtual_library_items(
                    members, name, entry.id,
                )?);
            } else if entry.aggregate {
                // Queue clients can select these sources without opening detail.
                // Record positive observations only: Fields/client capabilities
                // can restrict the sources returned by an item lookup.
                for member in &mut members {
                    if let Some(sources) = &mut member.item.media_sources {
                        let mut copies = entry.copies.iter().map(|copy| &copy.mapping);
                        let mapping = copies
                            .find(|mapping| mapping.virtual_media_id.as_str() == member.item.id)
                            .expect("fetched member belongs to requested item");
                        crate::details::sources::record_playback_sources(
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
                let mut item = merge_media_group(members, &entry.id).0;
                let kind = MediaKind::from_item_kind(&item.item_type);
                if !kind.is_some_and(MediaKind::has_media_sources) {
                    complete_folder(state, &request.context, &entry.copies, &mut item).await;
                }
                items.push(item.into());
            } else {
                items.extend(members.into_iter().map(|member| member.item.into()));
            }
        }
        if let Some(scope) = request.context.access_scope() {
            crate::details::sources::preserve_media_parent_groups(
                state,
                items.iter_mut().map(|item| &mut item.item),
                scope.user_id(),
                &[],
            )
            .await?;
        }
        let response =
            FederatedItems::from_merged_items(items).into_json(&policy, ResponseShape::Counted)?;
        if let Some(token) = request.context.token() {
            state
                .client_sessions
                .cache_media_response(token, &response)
                .await;
        }
        Ok(response)
    }
}
