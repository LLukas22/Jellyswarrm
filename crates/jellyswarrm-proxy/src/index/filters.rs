//! Ask the sources for filter options, and each source only for what it has.
use jellyswarrm_catalog::{CatalogEndpoint, CatalogQuery};
use serde_json::{json, Value};

use crate::{
    error::ApplicationError,
    index::{
        request_policy::replace_aggregate_parent_id,
        sources::{resolve_plan, CatalogFetchTarget, CatalogPlan},
    },
    protocol::url::{query_list, remove_query, NAMED_ENTRY_QUERY_TAGS},
    request::ClientRequest,
    services::Services,
};

/// Not every server has every entry. Partition OR lists for each backend instead
/// of sending another server's virtual IDs (or accidentally dropping a filter).
pub(super) async fn restrict_named_ids(
    state: &Services,
    url: &mut url::Url,
    server_id: jellyswarrm_media::ServerId,
) -> Result<bool, ApplicationError> {
    let guide = CatalogEndpoint::from_url(url) == CatalogEndpoint::LiveTvPrograms;
    const FILTERS: &[&str] = &[
        "ArtistIds",
        "AlbumArtistIds",
        "ContributingArtistIds",
        "AlbumId",
        "AlbumIds",
        "ExcludeArtistIds",
    ];
    let keys = NAMED_ENTRY_QUERY_TAGS.iter().chain(FILTERS).copied();
    for key in keys.chain(guide.then_some("ChannelIds")) {
        let ids = query_list(url, key);
        if ids.is_empty() {
            continue;
        }
        let mut selected = Vec::new();
        for id in ids {
            let libraries = &state.virtual_library_service;
            let media_id = id.as_str().into();
            let copy = libraries.copy_on(server_id, &media_id, None).await?;
            if copy.is_some() {
                selected.push(id);
            }
        }
        if selected.is_empty() && key != "ExcludeArtistIds" {
            return Ok(false);
        }
        remove_query(url, &[key]);
        if !selected.is_empty() {
            url.query_pairs_mut().append_pair(key, &selected.join(","));
        }
    }
    Ok(true)
}

/// Filter DTOs contain arrays of options rather than paged BaseItemDto lists.
/// Resolve library members as for browsing, then union their visible options.
pub(super) async fn fetch_filters(
    state: &Services,
    preprocessed: ClientRequest,
    query: &CatalogQuery,
) -> Result<Value, ApplicationError> {
    let targets = match resolve_plan(state, &preprocessed, query, false).await? {
        CatalogPlan::Empty => {
            return Ok(json!({"Genres":[],"Tags":[],"Years":[],"OfficialRatings":[]}))
        }
        CatalogPlan::SingleServer => {
            let selected = preprocessed.select_backend(state).await?;
            vec![CatalogFetchTarget {
                session: selected
                    .session
                    .ok_or(ApplicationError::Unauthenticated("facets"))?,
                server: selected.server,
                parent: None,
            }]
        }
        CatalogPlan::Listing(sources) => {
            let sources = sources.by_library(state, &preprocessed, query);
            sources.await?.targets
        }
    };
    let token = preprocessed.context.token();
    let timeout = std::time::Duration::from_secs(state.config.read().await.timeout.clamp(1, 300));
    let fetches = targets.into_iter().map(|target| {
        let preprocessed = &preprocessed;
        async move {
            let mut request = preprocessed
                .http
                .try_clone()
                .ok_or(ApplicationError::MissingIdentity("cloneable facet request"))?;
            if let Some(parent) = &target.parent {
                *request.url_mut() = replace_aggregate_parent_id(
                    request.url(),
                    parent.requested.as_ref(),
                    &parent.member,
                );
            }
            let authorized = preprocessed.context.target(target.server.id)?;
            let request = state.translation.to_backend(&authorized, &request).await?;
            tokio::time::timeout(
                timeout,
                state
                    .catalog_snapshots
                    .metadata(state, request, &authorized, token),
            )
            .await?
        }
    });
    let mut merged = serde_json::Map::new();
    let mut successful = false;
    let mut failures = Vec::new();
    for result in futures_util::future::join_all(fetches).await {
        let fields = match result {
            Ok(Value::Object(fields)) => fields,
            Ok(_) => {
                failures.push(ApplicationError::InvalidUpstreamPayload(
                    "facet response must be an object",
                ));
                continue;
            }
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        successful = true;
        for (key, value) in fields {
            match value {
                Value::Array(options) => {
                    let genres = key.eq_ignore_ascii_case("Genres");
                    let entry = merged
                        .entry(key)
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(values) = entry.as_array_mut() {
                        for option in options {
                            // Servers can spell the name of an entry differently.
                            let known = |value: &Value| match option.get("Id") {
                                Some(id) => value.get("Id") == Some(id),
                                // Servers ignore the case of a genre to filter by, but
                                // not the punctuation. Other spellings must stay listed.
                                None => match (value.as_str(), option.as_str()) {
                                    (Some(value), Some(option)) if genres => {
                                        value.to_lowercase() == option.to_lowercase()
                                    }
                                    _ => *value == option,
                                },
                            };
                            if !values.iter().any(known) {
                                values.push(option);
                            }
                        }
                    }
                }
                value => {
                    merged.entry(key).or_insert(value);
                }
            }
        }
    }
    if !successful {
        return Err(ApplicationError::SourcesFailed(failures));
    }
    Ok(Value::Object(merged))
}
