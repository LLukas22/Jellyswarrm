//! Client library/playback API routes and their adapters, shared by production and
//! HTTP contract tests. Each handler extracts caller input, calls one application
//! workflow, and renders the result; status policy lives in `http::error`.
use super::{
    extractors::{CatalogInput, LiveInput, OperationInput, RequirePrimaryUser},
    forwarding, quick_connect,
    state::AppState,
};
use crate::{
    application::{
        accounts::{self, AuthenticationService},
        catalog, details,
        error::ApplicationError,
        media_services::MediaServices,
        playback::{
            live::{self, LiveStreamActionResult},
            negotiation, resources,
        },
    },
    domain::user_id::UserId,
    http::assets::JELLYFIN_UI_VERSION,
    protocol::models::{
        AuthenticateRequest, ChangePasswordRequest, PlaybackResponse, PublicServerInfo, PublicUser,
        ServerInfo, User,
    },
    upstream::delivery::{DeliveryBody, DeliveryResponse},
};
use axum::{
    body::{to_bytes, Body},
    extract::{OriginalUri, Path, Query, Request, State},
    handler::Handler,
    response::{IntoResponse, Response},
    routing::{get, post, MethodRouter},
    Json, Router,
};
use hyper::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::Value;

mod media;
use media::media_get;

#[cfg(test)]
mod tests;

pub(crate) fn router() -> Router<AppState> {
    jellyswarrm_macros::lowercase_routes! {
        Router::new()
            .nest("/Users", Router::new()
                .route("/AuthenticateByName", post(authenticate_by_name))
                .route("/AuthenticateWithQuickConnect", post(quick_connect::authenticate))
                .route("/Password", post(change_password))
                .route("/{user_id}/Password", post(change_password))
                .route("/Public", get(public_users))
                .route("/Me", get(me))
                .route("/{user_id}", get(user_by_id))
                .route("/{user_id}/Views", get(catalog_read))
                .route("/{user_id}/Items", get(catalog_read))
                .route("/{user_id}/Items/Resume", get(catalog_read))
                .route("/{user_id}/Items/Latest", get(catalog_read))
                .route("/{user_id}/Items/{item_id}", get(item))
                .route("/{user_id}/Items/{item_id}/SpecialFeatures", get(item_list)))
            .route("/UserViews", get(catalog_read))
            .route("/Library/MediaFolders", get(media_folders))
            .route("/UserItems/Resume", get(catalog_read))
            .nest("/System", Router::new()
                .route("/Info", get(server_info))
                .route("/Info/Public", get(public_server_info)))
            .nest("/Items", Router::new()
                .route("/", get(catalog_read))
                .route("/Suggestions", get(catalog_read))
                .route("/Latest", get(catalog_read))
                .route("/{item_id}", item_detail_routes())
                .route("/{item_id}/Download", media_get(download))
                .route("/{item_id}/File", media_get(download))
                .route("/Filters", get(filters))
                .route("/Filters2", get(filters))
                .route("/{item_id}/Similar", get(item_list))
                .route("/{item_id}/LocalTrailers", get(item_list))
                .route("/{item_id}/SpecialFeatures", get(item_list))
                .route("/{item_id}/PlaybackInfo", get(playback_info).post(playback_info)))
            .route("/Playback/BitrateTest", get(super::bandwidth::bitrate_test))
            .route("/MediaSegments/{item_id}", get(item_list))
            .nest("/Shows", Router::new()
                .route("/{item_id}/Seasons", get(show_children))
                .route("/{item_id}/Episodes", get(show_children))
                .route("/NextUp", get(catalog_read)))
            .nest("/LiveTv", Router::new()
                .route("/Channels", get(catalog_read))
                .route("/Channels/{item_id}", get(item))
                .route("/Programs", get(live_tv_programs).post(post_live_tv_programs))
                .route("/Programs/Recommended", get(catalog_read))
                .route("/Programs/{item_id}", get(item))
                .route("/Recordings", get(catalog_read))
                .route("/Recordings/Folders", get(catalog_read))
                .route("/Recordings/{item_id}", get(item))
                .route("/LiveRecordings/{recordingId}/stream", media_get(stream))
                .route("/LiveStreamFiles/{streamId}/stream.{container}", media_get(stream)))
            .route("/LiveStreams/Open", post(live_stream_open))
            .route("/LiveStreams/Close", post(live_stream_action))
            .route("/LiveStreams/MediaInfo", post(live_stream_action))
            .route("/Genres", get(catalog_read))
            .route("/Years", get(catalog_read))
            .route("/Studios", get(catalog_read))
            .nest("/Videos", Router::new()
                .route("/{item_id}/AdditionalParts", get(item_list))
                .route("/{stream_id}/Trickplay/{*path}", get(forwarding::forward))
                .route("/{item_id}/stream", media_get(stream))
                .route("/{item_id}/stream.mkv", media_get(stream))
                .route("/{item_id}/stream.mp4", media_get(stream))
                .route("/{item_id}/stream.mov", media_get(stream))
                .route("/{stream_id}/{*path}", media_get(video_resource)))
            .nest("/Audio", Router::new()
                .route("/{item_id}/universal", media_get(stream))
                .route("/{item_id}/stream", media_get(stream))
                .route("/{item_id}/stream.{container}", media_get(stream))
                .route("/{item_id}/master.m3u8", media_get(video_resource))
                .route("/{item_id}/main.m3u8", media_get(video_resource))
                .route("/{item_id}/live.m3u8", media_get(video_resource))
                .route("/{item_id}/hls1/{*path}", media_get(video_resource)))
            .nest("/Persons", Router::new().route("/", get(catalog_read)))
            .nest("/Artists", Router::new().route("/", get(catalog_read)).route("/AlbumArtists", get(catalog_read)))
    }
}

// Shared with HTTP integration tests so mutations exercise the production route.
pub(crate) fn item_detail_routes() -> MethodRouter<AppState> {
    get(item)
        .post(forwarding::forward)
        .delete(forwarding::forward)
}

type JsonResult<T = Value> = Result<Json<T>, ApplicationError>;
type CatalogResult = Result<catalog::CatalogResponse, ApplicationError>;

/// Cached listing pages are already JSON text and go out as they are.
impl IntoResponse for catalog::CatalogResponse {
    fn into_response(self) -> Response {
        match self {
            Self::Json(value) => Json(value).into_response(),
            Self::Encoded(json) => (
                [(
                    hyper::header::CONTENT_TYPE,
                    hyper::header::HeaderValue::from_static("application/json"),
                )],
                json,
            )
                .into_response(),
        }
    }
}

// --- Users and system -------------------------------------------------------

async fn authenticate_by_name(
    State(state): State<AuthenticationService>,
    headers: HeaderMap,
    Json(payload): Json<AuthenticateRequest>,
) -> Result<crate::http::client_sessions::AuthenticationResponse, ApplicationError> {
    accounts::authenticate_by_name(&state, headers, payload)
        .await
        .map(crate::http::client_sessions::authentication_response)
}

#[derive(Deserialize)]
struct PasswordOwner {
    #[serde(rename = "userId", alias = "UserId")]
    user_id: Option<UserId>,
}

/// Clients name the user in the query, older ones in the path.
async fn change_password(
    State(state): State<AuthenticationService>,
    RequirePrimaryUser(user): RequirePrimaryUser,
    path: Option<Path<UserId>>,
    Query(query): Query<PasswordOwner>,
    Json(payload): Json<ChangePasswordRequest>,
) -> Result<StatusCode, ApplicationError> {
    let owner = path.map(|Path(id)| id).or(query.user_id);
    if owner.is_some_and(|id| id != user.id) {
        return Err(ApplicationError::AccessDenied);
    }
    accounts::change_password(&state, user, payload).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn public_users(State(state): State<AuthenticationService>) -> Json<Vec<PublicUser>> {
    // The login screen must keep working (with manual login) if this lookup fails.
    Json(
        accounts::public_users(&state)
            .await
            .inspect_err(|e| tracing::error!("Failed to list login screen users: {e}"))
            .unwrap_or_default(),
    )
}

async fn me(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> JsonResult<User> {
    accounts::get_me(&state, input).await.map(Json)
}

async fn user_by_id(
    State(state): State<MediaServices>,
    Path(_user_id): Path<String>,
    OperationInput(input): OperationInput,
) -> JsonResult<User> {
    accounts::get_user_by_id(&state, input).await.map(Json)
}

fn ui_version() -> String {
    JELLYFIN_UI_VERSION.clone().unwrap_or_default().version
}

async fn public_server_info(State(state): State<AuthenticationService>) -> Json<PublicServerInfo> {
    Json(accounts::public_server_info(&state, &ui_version()).await)
}

async fn server_info(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> JsonResult<ServerInfo> {
    accounts::server_info(&state, input, &ui_version())
        .await
        .map(Json)
}

// --- Federated catalog ------------------------------------------------------

pub(crate) async fn catalog_read(
    State(state): State<MediaServices>,
    CatalogInput(request): CatalogInput,
) -> CatalogResult {
    catalog::get_catalog(&state, request).await
}

async fn show_children(
    State(state): State<MediaServices>,
    CatalogInput(request): CatalogInput,
) -> CatalogResult {
    catalog::get_show_children(&state, request).await
}

async fn media_folders(
    State(state): State<MediaServices>,
    CatalogInput(request): CatalogInput,
) -> CatalogResult {
    catalog::get_media_folders(&state, request).await
}

async fn filters(
    State(state): State<MediaServices>,
    CatalogInput(request): CatalogInput,
) -> JsonResult {
    catalog::get_filters(&state, request).await.map(Json)
}

async fn live_tv_programs(
    State(state): State<MediaServices>,
    CatalogInput(request): CatalogInput,
) -> CatalogResult {
    catalog::get_live_tv_programs(&state, request).await
}

/// Treat the legacy guide DTO and modern query form as the same catalog policy,
/// while preserving POST and its typed body on the upstream wire.
async fn post_live_tv_programs(State(state): State<MediaServices>, request: Request) -> Response {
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

// --- Item details and playback ----------------------------------------------

/// Item detail with media versions merged into one item.
async fn item(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> JsonResult {
    details::get_item_detail(&state, input, true)
        .await
        .map(Json)
}

/// Item-scoped lists (similar, trailers, special features, …) without version merging.
async fn item_list(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> JsonResult {
    details::get_item_detail(&state, input, false)
        .await
        .map(Json)
}

async fn playback_info(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> JsonResult<PlaybackResponse> {
    negotiation::playback_info(&state, input).await.map(Json)
}

async fn download(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> Result<DeliveryResponse, ApplicationError> {
    resources::get_download(&state, input).await
}

async fn video_resource(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> Result<DeliveryResponse, ApplicationError> {
    resources::get_video_resource(&state, input).await
}

async fn stream(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> Result<DeliveryResponse, ApplicationError> {
    resources::get_stream(&state, input).await
}

async fn live_stream_open(
    State(state): State<MediaServices>,
    LiveInput(input): LiveInput,
) -> JsonResult {
    live::post_livestream_open(&state, input).await.map(Json)
}

async fn live_stream_action(
    State(state): State<MediaServices>,
    LiveInput(input): LiveInput,
) -> Result<LiveStreamActionResult, ApplicationError> {
    live::post_live_stream_action(&state, input).await
}

impl IntoResponse for DeliveryResponse {
    fn into_response(self) -> Response {
        let body = match self.body {
            DeliveryBody::Empty => Body::empty(),
            DeliveryBody::Stream(stream) => Body::from_stream(stream),
            DeliveryBody::Playlist(text) => Body::from(text),
        };
        let mut response = Response::new(body);
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers;
        response
    }
}

impl IntoResponse for LiveStreamActionResult {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::Json(payload) => Json(payload).into_response(),
        }
    }
}
