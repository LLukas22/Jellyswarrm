//! Decide where a catalog read is answered: from the index, or by its fallback.
//! Each operation tries the index once. A miss keeps the client's original
//! request for the fallback, which never consults the same lookup again.
//!
//! A listing read resolves its sources ([`super::sources`]), plans the listing
//! ([`plan`]) and serves it ([`page`]): from an index, else from the listing's
//! snapshot, which [`super::build`] makes when there is none.
//! Projections, named entries and ID lookups only select from indexes
//! ([`index`]).
mod index;
mod page;
mod plan;
#[cfg(test)]
mod tests;
use std::sync::Arc;

use futures_util::future::join_all;
use jellyswarrm_catalog::{
    no_item_counts, CatalogEndpoint, CatalogQuery, Pagination, Projection, ResponseShape,
    MAX_BOUNDED_ROW_LIMIT,
};
use jellyswarrm_index::FIELDS;
use serde_json::{Map, Value};

use crate::{
    details::get_item_detail,
    error::ApplicationError,
    index::{
        build, episode_queue, filters, item_lookup,
        postprocessing::FederatedItems,
        request_policy::CatalogRequestPolicy,
        snapshots::{Snapshot, FEED_WAIT},
        sources::{merged_item, resolve_plan, CatalogPlan, Sources},
        CatalogResponse,
    },
    protocol::url::{
        contains_id, has_query_key, matches_case_insensitive, query_values, remove_query,
        rewrite_query,
    },
    request::{
        route::{IndexRead, NamedListing},
        ClientRequest,
    },
    services::Services,
    upstream::execute_json_request,
};

pub(super) use index::{listing_path, read_projection, LOOKUP};
pub(super) use plan::ListingPlan;
pub(super) use plan::Planner;

/// Answer from the index, or return `None` for the caller's fallback. Access is
/// checked before anything is selected, so a denial is an error, never a miss.
pub(crate) async fn try_index(
    state: &Services,
    request: &ClientRequest,
    read: &IndexRead,
) -> Result<Option<Value>, ApplicationError> {
    let Some(scope) = request.context.access_scope() else {
        return Ok(None);
    };
    if !request.can_reuse_read() || request.context.sessions().is_empty() {
        return Ok(None);
    }
    request.validate_access(state, request.http.url()).await?;
    let query = request.catalog_query();
    Ok(match read {
        IndexRead::Projection(projection) => {
            read_projection(state, request, &query, *projection).await
        }
        IndexRead::Recommendations => index::recommendations(state, request, &query).await,
        // It has a fallback of its own.
        IndexRead::Listing(_) => None,
        IndexRead::Named { directory, name } => {
            index::named_entry(state, request, &query, scope.user_id(), directory, name).await
        }
        IndexRead::UserData { item } => {
            index::user_data(state, request, &query, scope.user_id(), item).await
        }
    })
}

/// `/Trailers` and `/Shows/Upcoming`, which Jellyfin answers like `/Items` with these
/// parameters.
pub(crate) async fn get_named_listing(
    state: &Services,
    mut request: ClientRequest,
    listing: NamedListing,
) -> Result<CatalogResponse, ApplicationError> {
    let url = request.http.url_mut();
    url.set_path(&index::listing_path(state, "Items"));
    remove_query(url, &["Recursive", "IncludeItemTypes"]);
    url.query_pairs_mut().append_pair("Recursive", "true");
    match listing {
        NamedListing::Trailers => {
            url.query_pairs_mut()
                .append_pair("IncludeItemTypes", "Trailer");
        }
        NamedListing::Upcoming => {
            remove_query(url, &["SortBy", "SortOrder", "MinPremiereDate"]);
            // Jellyfin Web asks for it, but only shows have it, and always.
            rewrite_query(url, |key, value| {
                if !key.eq_ignore_ascii_case("Fields") {
                    return Some(value);
                }
                let fields = value.split(',');
                let fields = fields.filter(|field| !field.trim().eq_ignore_ascii_case("AirTime"));
                let fields = fields.collect::<Vec<_>>().join(",");
                (!fields.is_empty()).then_some(fields)
            });
            let yesterday = chrono::Utc::now().date_naive() - chrono::Days::new(1);
            url.query_pairs_mut()
                .append_pair("IncludeItemTypes", "Episode")
                .append_pair("SortBy", "PremiereDate,SortName")
                .append_pair("MinPremiereDate", &format!("{yesterday}T00:00:00Z"));
        }
    }
    request.validate_catalog(state).await?;
    get_catalog(state, request).await
}

/// Whether the answer of the server that gets `request` can hold more than the
/// caller may see. It does not know that they are limited to some of its libraries.
pub(crate) async fn exceeds_limits(
    state: &Services,
    request: &ClientRequest,
) -> Result<bool, ApplicationError> {
    let scope = request.context.access_scope();
    if !scope.is_some_and(|scope| scope.is_limited()) {
        return Ok(false);
    }
    let server = request.select_backend(state).await?.server;
    if scope.is_none_or(|scope| scope.limit_on(server.id).is_none()) {
        return Ok(false);
    }
    // Jellyfin answers only these from the library that is named.
    let is_limitable = matches!(
        request.route.index,
        Some(IndexRead::Projection(_) | IndexRead::Listing(_))
    );
    let query = request.catalog_query();
    Ok(!is_limitable
        || query.parent_id().is_none()
        || matches!(
            resolve_plan(state, request, &query, false).await?,
            CatalogPlan::Empty
        ))
}

/// `/Items/Counts`: how many items of each kind the viewer has. Copies of a
/// title count once.
pub(crate) async fn get_item_counts(
    state: &Services,
    request: ClientRequest,
) -> Result<Value, ApplicationError> {
    let counts = Projection::Counts;
    if let Some(counts) = try_index(state, &request, &IndexRead::Projection(counts)).await? {
        return Ok(counts);
    }
    let query = request.catalog_query();
    if !request.can_reuse_read() || counts.criteria(&query, None).is_none() {
        // Jellyfin has no other options. One server can tell what they mean.
        return get_item_detail(state, request, false).await;
    }
    count_on_servers(state, &request).await
}

/// What the caller's servers count together, with every copy of a title.
async fn count_on_servers(
    state: &Services,
    request: &ClientRequest,
) -> Result<Value, ApplicationError> {
    // Limited servers would count what the viewer may not see as well.
    let scope = request.context.access_scope();
    let limited = |id| scope.is_some_and(|scope| scope.limit_on(id).is_some());
    let servers = request.context.some_sessions()?.iter();
    let servers = servers.filter(|(_, server)| !limited(server.id));
    let counts = servers.map(|(_, server)| async move {
        let target = request.context.target(server.id)?;
        let request = state.translation.to_backend(&target, &request.http).await?;
        let counts = execute_json_request::<Map<String, Value>>(&state.reqwest_client, request);
        counts.await
    });
    let mut total = Map::new();
    let mut failures = Vec::new();
    let answers = join_all(counts).await;
    let all = answers.len();
    for counts in answers {
        match counts {
            Ok(counts) => {
                for (kind, count) in counts {
                    let sum = total.get(&kind).and_then(Value::as_u64).unwrap_or_default();
                    let count = count.as_u64().unwrap_or_default();
                    total.insert(kind, (sum + count).into());
                }
            }
            Err(error) => failures.push(error),
        }
    }
    if all == 0 {
        return Ok(no_item_counts());
    }
    if failures.len() == all {
        return Err(ApplicationError::SourcesFailed(failures));
    }
    Ok(Value::Object(total))
}

/// `/Items/Filters` and `/Items/Filters2`: the options of the covered
/// inventory, else the union of the sources' own.
pub(crate) async fn get_filters(
    state: &Services,
    request: ClientRequest,
) -> Result<Value, ApplicationError> {
    let modern = request
        .http
        .url()
        .path_segments()
        .and_then(Iterator::last)
        .is_some_and(|s| s.eq_ignore_ascii_case("Filters2"));
    let projection = if modern {
        Projection::Filters2
    } else {
        Projection::Filters
    };
    let query = request.catalog_query();
    if let Some(value) = read_projection(state, &request, &query, projection).await {
        return Ok(value);
    }
    filters::fetch_filters(state, request, &query).await
}

/// Select a feed, season or episode listing from the item inventory.
/// Unlike [`try_index`] this checks no access: listing routes already did when
/// they collected the request.
async fn read_derived(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
) -> Option<Value> {
    let projection = match query.endpoint() {
        CatalogEndpoint::NextUp => Projection::NextUp,
        CatalogEndpoint::Latest => Projection::Latest,
        CatalogEndpoint::Resume => Projection::Resume,
        CatalogEndpoint::ShowSeasons => Projection::Seasons,
        CatalogEndpoint::ShowEpisodes => Projection::Episodes,
        _ => return None,
    };
    match read_projection(state, request, query, projection).await {
        None if projection == Projection::NextUp => next_up_details(state, request, query).await,
        answer => answer,
    }
}

/// Next Up for a client that wants fields which the index does not have. It still
/// tells which episodes are next, and the servers are only asked for these.
async fn next_up_details(
    state: &Services,
    request: &ClientRequest,
    query: &CatalogQuery,
) -> Option<Value> {
    // A single server knows itself what is next.
    if request.context.sessions().len() < 2 {
        return None;
    }
    let is_fields = |(key, _): &&(String, String)| key.eq_ignore_ascii_case("Fields");
    let (fields, others): (Vec<_>, Vec<_>) = query.parameters().iter().partition(is_fields);
    let mut fields = fields.iter().flat_map(|(_, fields)| fields.split(','));
    let is_held = |field: &str| {
        FIELDS
            .split(',')
            .any(|held| held.eq_ignore_ascii_case(field))
    };
    if fields.all(|field| is_held(field.trim())) {
        return None;
    }
    let others = others.into_iter().cloned().collect();
    let next = CatalogQuery::new(query.path().to_owned(), others, query.pagination);
    let mut answer = read_projection(state, request, &next, Projection::NextUp).await?;
    let ids = answer["Items"].as_array()?.iter();
    let ids: Vec<_> = ids.filter_map(|item| item["Id"].as_str()).collect();
    if ids.is_empty() {
        return Some(answer);
    }
    // Longer addresses do not reach every server.
    if ids.len() > MAX_BOUNDED_ROW_LIMIT {
        return None;
    }

    let mut http = request.http.try_clone()?;
    let url = http.url_mut();
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .pop()
        .pop()
        .push("Items");
    let kept = [
        "UserId",
        "Fields",
        "EnableImages",
        "EnableImageTypes",
        "ImageTypeLimit",
        "EnableUserData",
    ];
    rewrite_query(url, |key, value| {
        matches_case_insensitive(key, &kept).then_some(value)
    });
    url.query_pairs_mut().append_pair("Ids", &ids.join(","));
    let lookup = ClientRequest::new(http, request.context.clone());
    let query = lookup.catalog_query();
    let items = item_lookup::RequestedItems::resolve(state, &lookup, &query).await;
    let items = items.ok()??.fetch(state, lookup, &query, FEED_WAIT);
    let found = items.await.ok()?["Items"].take();
    // Otherwise a server did not answer that has the only copy.
    if found.as_array()?.len() != ids.len() {
        return None;
    }
    answer["Items"] = found;
    Some(answer)
}

/// Series detail and single-channel guides identify one upstream item.
/// Query only its owning server so unrelated programs cannot enter the result.
pub(crate) async fn get_live_tv_programs(
    state: &Services,
    preprocessed: ClientRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let url = preprocessed.http.url();
    let one_channel = url.query_pairs().any(|(key, value)| {
        key.eq_ignore_ascii_case("ChannelIds")
            && value.split(',').filter(|id| !id.trim().is_empty()).count() == 1
    });
    if has_query_key(url, &["LibrarySeriesId"]) || one_channel {
        owner_answer(state, preprocessed).await
    } else {
        get_catalog(state, preprocessed).await
    }
}

/// Read seasons and episodes locally when covered. Web playback queues
/// require a complete ordered list before selecting the anchor window.
pub(crate) async fn get_show_children(
    state: &Services,
    mut preprocessed: ClientRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let query = preprocessed.catalog_query();
    let Some(queue) = episode_queue::WebEpisodeQueue::from_request(&preprocessed, &query) else {
        if let Some(value) = read_derived(state, &preprocessed, &query).await {
            return Ok(value.into());
        }
        return get_show_children_catalog(state, preprocessed, query, false).await;
    };

    // Validate the client's anchor before removing it from the upstream URL.
    preprocessed
        .validate_access(state, preprocessed.http.url())
        .await?;
    queue.prepare(preprocessed.http.url_mut());
    let token = preprocessed.context.token().map(str::to_string);
    let query = preprocessed.catalog_query();
    let response = get_show_children_catalog(state, preprocessed, query, true).await?;
    let response = queue.apply(state, response.into_json()?).await?;
    if let Some(token) = token {
        state
            .client_sessions
            .cache_media_response(&token, &response)
            .await;
    }
    Ok(response.into())
}

async fn get_show_children_catalog(
    state: &Services,
    preprocessed: ClientRequest,
    query: CatalogQuery,
    scan_queue: bool,
) -> Result<CatalogResponse, ApplicationError> {
    let Some(show) = contains_id(preprocessed.http.url(), "Shows") else {
        return owner_answer(state, preprocessed).await;
    };
    if state.deduplicate_media_enabled().await {
        if let Some(sources) = merged_item(state, &preprocessed, &show, true).await? {
            return serve_listing(state, preprocessed, query, sources).await;
        }
    }
    if scan_queue {
        episode_queue::complete_show(state, preprocessed, &query)
            .await
            .map(Into::into)
    } else {
        owner_answer(state, preprocessed).await
    }
}

/// The answer of the one backend that owns what the request names.
async fn owner_answer(
    state: &Services,
    request: ClientRequest,
) -> Result<CatalogResponse, ApplicationError> {
    get_item_detail(state, request, false).await.map(Into::into)
}

pub(crate) async fn get_media_folders(
    state: &Services,
    mut preprocessed: ClientRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let user_id = preprocessed.context.signed_in()?.user_id();
    let path = CatalogEndpoint::media_folders_views_path(preprocessed.http.url().path(), user_id);
    preprocessed.http.url_mut().set_path(&path);

    get_catalog(state, preprocessed).await
}

/// Present the full authorized view before slicing it into the requested page.
pub(crate) async fn get_user_views(
    state: &Services,
    mut request: ClientRequest,
) -> Result<CatalogResponse, ApplicationError> {
    let Some(user) = request.context.user() else {
        return get_catalog(state, request).await;
    };
    let Some(preferences) = state
        .virtual_library_service
        .view_preferences(&user.id)
        .await?
    else {
        return get_catalog(state, request).await;
    };
    let pagination = request.catalog_query().pagination;
    let url = request.http.url_mut();
    let include_hidden = query_values(url, "IncludeHidden")
        .next()
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    // An explicit exclusion list, even an empty one, replaces Jellyfin's Home
    // filter. Ask for all permitted views before applying the viewer's choice.
    if preferences.my_media_excludes.is_some() {
        remove_query(url, &["StartIndex", "Limit", "IncludeHidden"]);
        url.query_pairs_mut().append_pair("IncludeHidden", "true");
    } else {
        remove_query(url, &["StartIndex", "Limit"]);
    }
    let mut result = get_catalog(state, request).await?.into_json()?;
    let items = match &mut result {
        Value::Array(items) => Some(items),
        object => object.get_mut("Items").and_then(Value::as_array_mut),
    };
    if let Some(items) = items {
        preferences.apply(items, include_hidden);
        let count = items.len();
        *items = pagination.apply(std::mem::take(items));
        if result.is_object() {
            result["TotalRecordCount"] = count.into();
            result["StartIndex"] = pagination.start_index.into();
        }
    }
    Ok(result.into())
}

/// The views that the backends leave out of Home. `None` if that is not known:
/// a view of a server that did not answer must not look hidden.
pub(crate) async fn hidden_views(state: &Services, request: &ClientRequest) -> Option<Vec<String>> {
    let user = request.context.user()?;
    let views = async |include_hidden: bool| {
        let mut url = request.http.url().clone();
        url.set_path(&listing_path(state, "UserViews"));
        url.set_query(None);
        url.query_pairs_mut().append_pair("UserId", &user.id);
        if include_hidden {
            url.query_pairs_mut().append_pair("IncludeHidden", "true");
        }
        let http = reqwest::Request::new(reqwest::Method::GET, url);
        let request = ClientRequest::new(http, request.context.clone());
        let snapshot = get_inventory(state, request, true, false).await.ok()?;
        if !snapshot.report.can_cache_window() {
            return None;
        }
        let listing = snapshot.built().listing.page(Pagination::unbounded());
        let ids = listing["Items"].as_array()?.iter();
        let ids = ids.filter_map(|view| view["Id"].as_str().map(str::to_owned));
        Some(ids.collect::<Vec<_>>())
    };
    let both = async { tokio::join!(views(true), views(false)) };
    // A profile does not wait longer for a slow server than a Home row does.
    let (all, home) = tokio::time::timeout(FEED_WAIT, both).await.ok()?;
    let (mut hidden, home) = (all?, home?);
    hidden.retain(|id| !home.contains(id));
    Some(hidden)
}

/// Cause-preserving catalog service boundary. Only HTTP adapters reduce errors
/// to the endpoint's established status contract.
pub(crate) async fn get_catalog(
    state: &Services,
    mut preprocessed: ClientRequest,
) -> Result<CatalogResponse, ApplicationError> {
    if let Some(path) = preprocessed
        .context
        .user()
        .and_then(|user| CatalogEndpoint::root_items_views_path(preprocessed.http.url(), &user.id))
    {
        preprocessed.http.url_mut().set_path(&path);
    }
    let query = preprocessed.catalog_query();
    if let Some(value) = read_derived(state, &preprocessed, &query).await {
        return Ok(value.into());
    }
    // A concrete series restricts these listings to its owner. A merged
    // series uses the ordinary aggregate plan on an index miss.
    if let Some(id) = query.restricted_series() {
        if state
            .media_storage
            .get_media_version_group(&id.into())
            .await?
            .is_none()
        {
            return owner_answer(state, preprocessed).await;
        }
    }
    if query.is_batch_lookup() {
        if let Some(lookup) =
            item_lookup::RequestedItems::resolve(state, &preprocessed, &query).await?
        {
            return lookup
                .read(state, preprocessed, query)
                .await
                .map(Into::into);
        }
    }
    get_listing(state, preprocessed, query).await
}

/// The listing for [`super::inventory`].
pub(super) async fn get_inventory(
    state: &Services,
    request: ClientRequest,
    separate_copies: bool,
    current: bool,
) -> Result<Arc<Snapshot>, ApplicationError> {
    let query = request.catalog_query();
    let plan = resolve_plan(state, &request, &query, !separate_copies).await?;
    let CatalogPlan::Listing(sources) = plan else {
        return Err(ApplicationError::NotIndexed);
    };
    let (plan, policy) = ListingPlan::prepare(state, &request, query, &sources).await;
    let request = plan.build_request(request);
    let build_state = state.clone();
    plan.snapshot(state, current, async move {
        build::listing(&build_state, request, sources, policy).await
    })
    .await
}

pub(super) async fn get_listing(
    state: &Services,
    preprocessed: ClientRequest,
    query: CatalogQuery,
) -> Result<CatalogResponse, ApplicationError> {
    let plan = resolve_plan(state, &preprocessed, &query, false).await?;
    let one_item = match &plan {
        CatalogPlan::Empty => false,
        CatalogPlan::SingleServer => true,
        CatalogPlan::Listing(sources) => sources.scope().starts_with("aggregate:"),
    };
    if one_item && query.endpoint() == CatalogEndpoint::Items && query.parent_id().is_some() {
        if let Some(value) = read_projection(state, &preprocessed, &query, Projection::Tracks).await
        {
            return Ok(value.into());
        }
    }
    match plan {
        CatalogPlan::Empty => {
            let shape = if query.endpoint() == CatalogEndpoint::Latest {
                ResponseShape::Bare
            } else {
                ResponseShape::Counted
            };
            FederatedItems::default()
                .into_json(&CatalogRequestPolicy::from_query(&query), shape)
                .map(Into::into)
        }
        CatalogPlan::SingleServer => owner_answer(state, preprocessed).await,
        CatalogPlan::Listing(sources) => serve_listing(state, preprocessed, query, sources).await,
    }
}

/// Serve the listing of `sources` from an index, else from its snapshot, which
/// is built if there is none.
pub(super) async fn serve_listing(
    state: &Services,
    request: ClientRequest,
    query: CatalogQuery,
    sources: Sources,
) -> Result<CatalogResponse, ApplicationError> {
    let (mut plan, policy) = ListingPlan::prepare(state, &request, query, &sources).await;
    if let Some(page) = plan.index.page(state, &request).await {
        return page.deliver(state, plan.index.token.as_deref()).await;
    }
    let request = plan.build_request(request);
    let build_state = state.clone();
    plan.serve(state, async move {
        build::listing(&build_state, request, sources, policy).await
    })
    .await
}
