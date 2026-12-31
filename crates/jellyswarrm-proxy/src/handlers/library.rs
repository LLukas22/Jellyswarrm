//! Browsing: listings come from the background index (`index/`), single items
//! from their backend (`details/`).
use axum::{
    body::{to_bytes, Body},
    extract::{OriginalUri, Path, Request, State},
    handler::Handler,
    response::{IntoResponse, Response},
    Json,
};
use hyper::StatusCode;
use serde_json::Value;

use crate::{
    details::{get_item_detail, get_item_list},
    error::ApplicationError,
    index::{self, CatalogResponse},
    request::{CatalogRequest, ClientRequest},
    services::Services,
};

type Media = State<Services>;
type Listing = Result<CatalogResponse, ApplicationError>;
type JsonResult = Result<Json<Value>, ApplicationError>;

pub(crate) async fn listing(State(state): Media, request: CatalogRequest) -> Listing {
    index::get_catalog(&state, request.0).await
}

pub(crate) async fn user_views(State(state): Media, request: CatalogRequest) -> Listing {
    index::get_user_views(&state, request.0).await
}

pub(crate) async fn show_children(State(state): Media, request: CatalogRequest) -> Listing {
    index::get_show_children(&state, request.0).await
}

pub(crate) async fn media_folders(State(state): Media, request: CatalogRequest) -> Listing {
    index::get_media_folders(&state, request.0).await
}

pub(crate) async fn filters(State(state): Media, request: CatalogRequest) -> JsonResult {
    index::get_filters(&state, request.0).await.map(Json)
}

pub(crate) async fn live_tv_programs(State(state): Media, request: CatalogRequest) -> Listing {
    index::get_live_tv_programs(&state, request.0).await
}

/// One item, with the versions of all its copies.
pub(crate) async fn item(State(state): Media, request: ClientRequest) -> JsonResult {
    get_item_detail(&state, request, true).await.map(Json)
}

/// `/Items/{item_id}`. `/Items/Counts` arrives here in every casing and is an
/// aggregate of its own, not an item.
pub(crate) async fn item_or_counts(
    State(state): Media,
    Path(item_id): Path<String>,
    request: ClientRequest,
) -> JsonResult {
    if item_id.eq_ignore_ascii_case("Counts") {
        index::get_item_counts(&state, request).await.map(Json)
    } else {
        get_item_detail(&state, request, true).await.map(Json)
    }
}

/// Lists that belong to one item: similar items, trailers, special features.
pub(crate) async fn item_list(State(state): Media, request: ClientRequest) -> JsonResult {
    get_item_list(&state, request).await.map(Json)
}

/// Treat the legacy guide DTO and modern query form as the same catalog policy,
/// while preserving POST and its typed body on the upstream wire.
pub(crate) async fn post_live_tv_programs(State(state): Media, request: Request) -> Response {
    match live_tv_body_as_query(request).await {
        Ok(request) => Handler::call(live_tv_programs, request, state).await,
        Err(status) => status.into_response(),
    }
}

async fn live_tv_body_as_query(request: Request) -> Result<Request, StatusCode> {
    let (mut parts, body) = request.into_parts();
    let bytes = to_bytes(body, 2 * 1024 * 1024)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let fields = payload.as_object().ok_or(StatusCode::BAD_REQUEST)?;
    let original_uri = &parts
        .extensions
        .get::<OriginalUri>()
        .ok_or(StatusCode::BAD_REQUEST)?
        .0;
    let mut url = url::Url::parse(&format!("http://localhost{original_uri}"))
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    // Body fields are authoritative for the POST DTO. Mirror them before server
    // selection so access checks, ID partitioning and pagination use one policy.
    let mut pairs = url
        .query_pairs()
        .filter(|(key, _)| !fields.keys().any(|field| field.eq_ignore_ascii_case(key)))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    for (key, value) in fields {
        if value.is_null() {
            continue;
        }
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Bool(_) | Value::Number(_) => value.to_string(),
            Value::Array(values) => values
                .iter()
                .map(|value| value.as_str().ok_or(StatusCode::BAD_REQUEST))
                .collect::<Result<Vec<_>, _>>()?
                .join(","),
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        pairs.push((key.clone(), text));
    }
    url.query_pairs_mut().clear().extend_pairs(pairs);
    parts.uri = url[url::Position::BeforePath..]
        .parse()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    // OriginalUri normally preserves the pre-nest URI. This request now carries
    // the equivalent query policy, including the configured prefix.
    parts.extensions.insert(OriginalUri(parts.uri.clone()));
    Ok(Request::from_parts(parts, Body::from(bytes)))
}
