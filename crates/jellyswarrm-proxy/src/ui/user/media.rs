//! Render user-facing media/version information and access-scoped library details.
use crate::application::library_views::{Folder, MediaCard, ViewError, PAGE_SIZE};
use askama::Template;
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
};

use crate::ui::{
    auth::AuthenticatedUser,
    render,
    state::ManagementState,
    user::{authenticate_user_on_server, require_server},
    UiError, UiResult,
};
use jellyswarrm_media::ServerId;

pub(crate) struct ServerSummary {
    pub(crate) id: ServerId,
    pub(crate) name: String,
    pub(crate) libraries: Option<Vec<Folder>>,
}

#[derive(Template)]
#[template(path = "user/user_media.html")]
pub(crate) struct UserMediaTemplate {
    pub(crate) servers: Vec<ServerSummary>,
    pub(crate) ui_route: String,
}

#[derive(Template)]
#[template(path = "user/server_libraries.html")]
pub(crate) struct ServerLibrariesTemplate {
    pub(crate) server_id: ServerId,
    pub(crate) libraries: Vec<Folder>,
    pub(crate) ui_route: String,
}

#[derive(Template)]
#[template(path = "user/library_items.html")]
pub(crate) struct LibraryItemsTemplate {
    pub(crate) server_id: ServerId,
    pub(crate) library_id: String,
    pub(crate) items: Vec<MediaCard>,
    pub(crate) next_page: Option<i32>,
    pub(crate) ui_route: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct Pagination {
    pub(crate) page: Option<i32>,
}

pub(crate) async fn get_user_media(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
) -> UiResult {
    let servers = state
        .user_authorization
        .get_mapped_servers(&user.id)
        .await?;
    state.library_views.watch(&user.id).await;
    let mut cached = state.library_views.cached_folders(&user.id, &servers).await;
    let servers = servers
        .into_iter()
        .map(|server| ServerSummary {
            id: server.id,
            name: server.name,
            libraries: cached.remove(&server.id),
        })
        .collect();
    Ok(render(UserMediaTemplate {
        servers,
        ui_route: state.paths.ui_route(),
    }))
}

impl From<ViewError> for UiError {
    fn from(error: ViewError) -> Self {
        let (status, message) = match error {
            ViewError::Access => (StatusCode::UNAUTHORIZED, "Failed to authenticate"),
            ViewError::Storage => (StatusCode::INTERNAL_SERVER_ERROR, "Database error"),
            ViewError::Upstream => (StatusCode::BAD_GATEWAY, "Failed to fetch media"),
        };
        Self::new(status, message)
    }
}

pub(crate) async fn get_server_libraries(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(server_id): Path<ServerId>,
) -> UiResult {
    let server = require_server(&state, server_id).await?;
    Ok(render(ServerLibrariesTemplate {
        server_id,
        libraries: state.library_views.folders(&user.id, &server).await?,
        ui_route: state.paths.ui_route(),
    }))
}

pub(crate) async fn get_library_items(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path((server_id, library_id)): Path<(ServerId, String)>,
    Query(pagination): Query<Pagination>,
) -> UiResult {
    let server = require_server(&state, server_id).await?;
    let page = pagination.page.unwrap_or(0);
    let offset = page
        .checked_mul(PAGE_SIZE)
        .filter(|offset| *offset >= 0)
        .ok_or(UiError::invalid("Invalid page"))?;
    let response = state
        .library_views
        .page(&user.id, &server, &library_id, offset)
        .await?;
    let next_page =
        (offset.saturating_add(PAGE_SIZE) < response.total_record_count).then_some(page + 1);
    Ok(render(LibraryItemsTemplate {
        server_id,
        library_id,
        items: response.items,
        next_page,
        ui_route: state.paths.ui_route(),
    }))
}

pub(crate) async fn proxy_media_image(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path((server_id, item_id)): Path<(ServerId, String)>,
) -> UiResult {
    let server = require_server(&state, server_id).await?;
    let authenticated = authenticate_user_on_server(&state, &user, &server)
        .await
        .map_err(|_| ViewError::Access)?;
    let image = async {
        let image = authenticated.client.primary_image(&item_id).await.ok()?;
        let status = image.status();
        let mut headers = HeaderMap::from_iter([
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            ),
            (header::VARY, HeaderValue::from_static("Cookie")),
        ]);
        if let Some(kind) = image.headers().get(header::CONTENT_TYPE) {
            headers.insert(header::CONTENT_TYPE, kind.clone());
        }
        let bytes = image.bytes().await.ok()?;
        Some((status, headers, Body::from(bytes)).into_response())
    }
    .await;
    authenticated.close().await;
    Ok(image.ok_or(ViewError::Upstream)?)
}
