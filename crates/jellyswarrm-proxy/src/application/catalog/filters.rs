//! Apply access-scoped catalog filters and translate named or requested media IDs.
use crate::application::error::{ApplicationError, FailureStage};
use serde_json::{json, Value};

use super::{
    library_resolution::{resolve_catalog_plan, CatalogFetchTarget, CatalogPlan},
    query::CatalogEndpoint,
    request_policy::replace_aggregate_parent_id,
};
use crate::application::media_services::MediaServices;
use crate::application::request::input::OperationRequest;

/// Facet IDs remain source-owned. Partition OR lists for each backend instead
/// of sending another server's virtual IDs (or accidentally dropping a filter).
pub(super) async fn restrict_named_ids(
    state: &MediaServices,
    url: &mut url::Url,
    server_id: crate::domain::ids::ServerId,
) -> Result<bool, ApplicationError> {
    let guide = CatalogEndpoint::from_url(url) == CatalogEndpoint::LiveTvPrograms;
    const FILTERS: &[&str] = &[
        "GenreIds",
        "StudioIds",
        "ArtistIds",
        "AlbumArtistIds",
        "ContributingArtistIds",
        "AlbumId",
        "AlbumIds",
        "ExcludeArtistIds",
    ];
    let mut filters = std::collections::BTreeMap::<&str, Vec<String>>::new();
    for (name, value) in url.query_pairs() {
        let Some(key) = FILTERS
            .iter()
            .copied()
            .chain(guide.then_some("ChannelIds"))
            .find(|key| name.eq_ignore_ascii_case(key))
        else {
            continue;
        };
        for id in value.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            filters.entry(key).or_default().push(id.to_owned());
        }
    }
    for (key, ids) in filters {
        let mut selected = Vec::new();
        for id in ids {
            if state
                .translation
                .url_processor
                .mapping_on_server(&id.as_str().into(), None, server_id)
                .await
                .map_err(ApplicationError::Storage)?
                .is_some()
            {
                selected.push(id);
            }
        }
        if selected.is_empty() && key != "ExcludeArtistIds" {
            return Ok(false);
        }
        let pairs = url
            .query_pairs()
            .filter(|(name, _)| !name.eq_ignore_ascii_case(key))
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        url.query_pairs_mut().clear().extend_pairs(pairs);
        if !selected.is_empty() {
            url.query_pairs_mut().append_pair(key, &selected.join(","));
        }
    }
    Ok(true)
}

/// Filter DTOs contain arrays of options rather than paged BaseItemDto lists.
/// Resolve library members as for browsing, then union their visible options.
pub(crate) async fn get_filters(
    state: &MediaServices,
    preprocessed: OperationRequest,
) -> Result<Value, ApplicationError> {
    let context = preprocessed.context.clone();
    let result = read_filters(state, preprocessed).await;
    super::report_rejected_login(state, &context, result).await
}

async fn read_filters(
    state: &MediaServices,
    preprocessed: OperationRequest,
) -> Result<Value, ApplicationError> {
    let modern = preprocessed
        .original_request
        .url()
        .path_segments()
        .and_then(Iterator::last)
        .is_some_and(|s| s.eq_ignore_ascii_case("Filters2"));
    let projection = if modern {
        super::derived::Projection::Filters2
    } else {
        super::derived::Projection::Filters
    };
    if let Some(value) = super::derived::read(state, &preprocessed, projection).await {
        return Ok(value);
    }
    let targets = match resolve_catalog_plan(state, &preprocessed).await? {
        CatalogPlan::EmptyVirtual => {
            return Ok(json!({"Genres":[],"Tags":[],"Years":[],"OfficialRatings":[]}))
        }
        CatalogPlan::SingleServer => {
            let (server, session, _) = crate::application::request::routing::resolve_server(
                &preprocessed.context.backends().sessions,
                &preprocessed.body_analysis,
                state,
                &preprocessed.original_request,
                preprocessed.context.access_scope(),
            )
            .await
            .map_err(ApplicationError::from)?;
            vec![CatalogFetchTarget {
                session: session.ok_or_else(|| {
                    ApplicationError::MissingIdentity("facet session")
                        .at(FailureStage::CallerAuthentication)
                })?,
                server,
                parent: None,
            }]
        }
        CatalogPlan::Virtual { targets, .. } | CatalogPlan::Interleaved(targets) => targets,
    };
    let token = preprocessed
        .context
        .authorization()
        .and_then(|auth| auth.token_ref());
    let timeout = std::time::Duration::from_secs(state.config.read().await.timeout.clamp(1, 300));
    let fetches = targets.into_iter().map(|target| {
        let preprocessed = &preprocessed;
        async move {
            let mut request = preprocessed
                .original_request
                .try_clone()
                .ok_or(ApplicationError::MissingIdentity("cloneable facet request"))?;
            if let Some(parent) = &target.parent {
                *request.url_mut() =
                    replace_aggregate_parent_id(request.url(), &parent.requested, &parent.member);
            }
            let authorized = preprocessed
                .context
                .target(target.server.id)
                .map_err(ApplicationError::TargetSelection)?;
            let request = state.request_builder().build(&authorized, &request).await?;
            tokio::time::timeout(
                timeout,
                state
                    .catalog_snapshots
                    .metadata(state, request, &authorized, token),
            )
            .await
            .map_err(|error| {
                ApplicationError::Internal(error.into()).at(FailureStage::CatalogDeadline)
            })?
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
                    let entry = merged
                        .entry(key)
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(values) = entry.as_array_mut() {
                        for option in options {
                            if !values.contains(&option) {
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
