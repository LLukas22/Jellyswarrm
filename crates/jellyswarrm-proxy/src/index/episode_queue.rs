//! Proxy-side compatibility for Jellyfin Web's single-episode play queue.
//! Ordinary StartItemId requests retain their inclusive, forward-only semantics.
use jellyswarrm_catalog::{CatalogQuery, ResponseShape};
use jellyswarrm_media::VirtualItemId;
use serde_json::Value;

use crate::{
    error::ApplicationError,
    index::{
        fetch::fetch_items,
        postprocessing::FederatedItems,
        request_policy::CatalogRequestPolicy,
        sources::{CatalogFetchTarget, Sources},
    },
    media::scope::MediaScopeKind,
    protocol::url::remove_query,
    request::ClientRequest,
    services::Services,
};

const QUEUE_LIMIT: usize = 100;

pub(super) struct WebEpisodeQueue {
    anchor: String,
    viewer: String,
    series: VirtualItemId,
}

impl WebEpisodeQueue {
    pub(super) fn from_request(input: &ClientRequest, query: &CatalogQuery) -> Option<Self> {
        if input.context.user().is_none()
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
        let series = crate::protocol::url::contains_id(input.http.url(), "Shows")?;
        let viewer = input.context.access_scope()?.user_id().to_string();
        Some(Self {
            anchor,
            viewer,
            series: series.into(),
        })
    }

    pub(super) fn prepare(&self, url: &mut url::Url) {
        remove_query(url, &["StartItemId", "StartIndex", "Limit"]);
    }

    pub(super) async fn apply(
        &self,
        state: &Services,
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
            let media = &state.media_storage;
            let viewer = Some(self.viewer.as_str());
            let series = media.get_media_version_group(&self.series).await?;
            let scope =
                series.map(|series| MediaScopeKind::Aggregate.key(series.canonical_id.as_str()));
            let anchor = VirtualItemId::from(self.anchor.as_str());
            let mut members = vec![anchor.clone()];
            let copies = media.copies(&anchor, viewer).await?;
            let copies = copies.iter();
            members.extend(copies.map(|copy| copy.mapping.virtual_media_id.clone()));
            if let Some((_, owner)) = media
                .get_media_version_detail_route(&anchor, &self.viewer)
                .await?
            {
                members.push(owner.virtual_media_id);
            }
            for member in members {
                if let Some(group) = media
                    .get_media_parent_group_id(&member, viewer, scope.as_deref())
                    .await?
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
pub(super) async fn complete_show(
    state: &Services,
    input: ClientRequest,
    query: &CatalogQuery,
) -> Result<Value, ApplicationError> {
    let owner = input.resolve_target(state).await?;
    let target = CatalogFetchTarget {
        session: owner
            .session()
            .cloned()
            .ok_or(ApplicationError::Unavailable)?,
        server: owner.server().clone(),
        parent: None,
    };
    let policy = CatalogRequestPolicy::from_query(query);
    let fetched = fetch_items(state, &input.http, &policy, Sources::one(target)).await?;
    let items = fetched.sources.into_iter();
    let items = items.flat_map(|source| source.items.into_items());
    FederatedItems::from_merged_items(items.map(Into::into).collect())
        .into_json(&policy, ResponseShape::Counted)
}
