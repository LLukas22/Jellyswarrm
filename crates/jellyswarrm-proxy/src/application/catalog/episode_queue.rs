//! Proxy-side compatibility for Jellyfin Web's single-episode play queue.
//! Ordinary StartItemId requests retain their inclusive, forward-only semantics.
use super::{
    fetch::{fetch_catalog, FetchMode},
    library_resolution::CatalogFetchTarget,
    postprocessing::FederatedItems,
    request_policy::CatalogRequestPolicy,
};
use crate::protocol::url::remove_query;
use crate::{
    application::{
        details::get_item_detail,
        error::ApplicationError,
        media_services::MediaServices,
        request::{context::Principal, input::OperationRequest},
    },
    media::scope::{MediaCatalogScope, MediaScopeKind},
};
use jellyswarrm_catalog::{CatalogQuery, ResponseShape};
use jellyswarrm_media::VirtualItemId;
use serde_json::Value;

const QUEUE_LIMIT: usize = 100;

pub(super) struct WebEpisodeQueue {
    anchor: String,
    viewer: String,
    scope: String,
}

impl WebEpisodeQueue {
    pub(super) fn from_request(input: &OperationRequest, query: &CatalogQuery) -> Option<Self> {
        if input.context.principal() != Principal::ProxyUser
            || !input
                .context
                .device()?
                .client
                .eq_ignore_ascii_case("Jellyfin Web")
        {
            return None;
        }
        let anchor = query.episode_start_id()?;
        if query.pagination.start_index != 0 || query.pagination.limit != Some(QUEUE_LIMIT) {
            return None;
        }
        // Recognize the stock web playback request, not season browsing,
        // explicitly sorted queries, or another client's anchored pagination.
        if !query.has_value("IsMissing", "false")
            || !query.has_value("IsVirtualUnaired", "false")
            || !["Chapters", "MediaSources", "Trickplay"]
                .iter()
                .all(|field| query.has_value("Fields", field))
            || ["SeasonId", "SortBy", "SortOrder"]
                .iter()
                .any(|name| query.has(name))
        {
            return None;
        }
        let series = crate::protocol::url::contains_id(input.original_request.url(), "Shows")?;
        let viewer = input.context.access_scope()?.user_id().to_string();
        let scope = MediaCatalogScope {
            kind: MediaScopeKind::Aggregate,
            viewer: &viewer,
            resource_id: &series,
        }
        .to_string();
        Some(Self {
            anchor,
            viewer,
            scope,
        })
    }

    pub(super) fn prepare(&self, url: &mut url::Url) {
        remove_query(url, &["StartItemId", "StartIndex", "Limit"]);
    }

    pub(super) async fn apply(
        &self,
        state: &MediaServices,
        mut response: Value,
    ) -> Result<Value, ApplicationError> {
        let items = response
            .get_mut("Items")
            .and_then(Value::as_array_mut)
            .ok_or(ApplicationError::InvalidUpstreamPayload(
                "episode queue Items must be an array",
            ))?;
        let exact = items
            .iter()
            .position(|item| item["Id"].as_str() == Some(&self.anchor));
        let mut selected = exact;
        if selected.is_none() {
            let anchor = VirtualItemId::from(self.anchor.as_str());
            let mut members = vec![anchor.clone()];
            members.extend(
                state
                    .media_storage
                    .get_media_version_members_by_virtual_id(&anchor)
                    .await
                    .map_err(ApplicationError::Storage)?
                    .into_iter()
                    .map(|member| member.mapping.virtual_media_id),
            );
            if let Some((_, owner)) = state
                .media_storage
                .get_media_version_detail_route(&anchor, &self.viewer)
                .await
                .map_err(ApplicationError::Storage)?
            {
                members.push(owner.virtual_media_id);
            }
            for member in members {
                if let Some(group) = state
                    .media_storage
                    .get_media_parent_group_id_for_scope(&member, &self.viewer, Some(&self.scope))
                    .await
                    .map_err(ApplicationError::Storage)?
                {
                    selected = items
                        .iter()
                        .position(|item| item["Id"].as_str() == Some(group.as_str()));
                    if selected.is_some() {
                        break;
                    }
                }
            }
        }
        let total = items.len();
        let start = match (exact, selected) {
            (Some(index), _) => index
                .saturating_sub(QUEUE_LIMIT / 2)
                .min(total.saturating_sub(QUEUE_LIMIT)),
            // Web falls back to index zero when an alternate's Id is absent.
            // Keep its primary first so it cannot play an earlier episode with
            // the selected alternate's MediaSourceId.
            (None, Some(index)) => index,
            (None, None) => total,
        };
        let window = items
            .drain(start..(start + QUEUE_LIMIT).min(total))
            .collect();
        *items = window;
        response["StartIndex"] = serde_json::json!(if exact.is_some() { start } else { 0 });
        response["TotalRecordCount"] = serde_json::json!(if exact.is_some() {
            total
        } else {
            total - start
        });
        Ok(response)
    }
}

/// Queue compatibility needs a complete ordered list even when the series lives
/// only on one backend. Reuse the catalog scanner's capped-page and failure rules
/// rather than sending an unbounded request or querying unrelated servers.
pub(super) async fn single_show_children(
    state: &MediaServices,
    input: OperationRequest,
    query: &CatalogQuery,
    scan_queue: bool,
) -> Result<Value, ApplicationError> {
    if !scan_queue {
        return get_item_detail(state, input, false).await;
    }
    let target = input.resolve_target(state).await?.target;
    let server = target.server().clone();
    let session = target
        .session()
        .cloned()
        .ok_or(ApplicationError::UnavailableOwner)?;
    let policy = CatalogRequestPolicy::from_query(query);
    let fetched = fetch_catalog(
        state,
        &input.original_request,
        &policy,
        vec![CatalogFetchTarget {
            session,
            server,
            parent: None,
        }],
        FetchMode::Show,
        0,
    )
    .await?;
    let items = fetched
        .server_items
        .into_iter()
        .flat_map(|source| source.server_items.response.into_items())
        .map(Into::into)
        .collect();
    FederatedItems::from_merged_items(items).into_json(&policy, ResponseShape::Counted)
}
