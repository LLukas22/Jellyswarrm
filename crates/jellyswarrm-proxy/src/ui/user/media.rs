//! Render user-facing media/version information and access-scoped library details.
use crate::application::library_views::{Folder, MediaCard, ViewError, PAGE_SIZE};
use askama::Template;
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
};
use tracing::error;

use crate::{
    domain::ids::ServerId,
    http::state::ManagementState,
    ui::{auth::AuthenticatedUser, user::authenticate_user_on_server},
};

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
) -> impl IntoResponse {
    let servers = match state.user_authorization.get_mapped_servers(&user.id).await {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to list mapped servers: {}", e);
            return (StatusCode::INTERNAL_SERVER_ERROR, "Database error").into_response();
        }
    };

    state.library_views.watch(&user.id).await;
    let mut cached = state.library_views.cached_folders(&user.id, &servers).await;
    let server_infos = servers
        .into_iter()
        .map(|s| ServerSummary {
            id: s.id,
            name: s.name,
            libraries: cached.remove(&s.id),
        })
        .collect();

    let template = UserMediaTemplate {
        servers: server_infos,
        ui_route: state.paths.ui_route(),
    };
    render(template)
}

pub(crate) async fn get_server_libraries(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(server_id): Path<ServerId>,
) -> impl IntoResponse {
    let server = match state.server_storage.get_server_by_id(server_id).await {
        Ok(Some(s)) => s,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    let libraries = match state.library_views.folders(&user.id, &server).await {
        Ok(folders) => folders,
        Err(error) => return view_error(error),
    };
    render(ServerLibrariesTemplate {
        server_id,
        libraries,
        ui_route: state.paths.ui_route(),
    })
}

fn view_error(error: ViewError) -> Response {
    match error {
        ViewError::Access => (StatusCode::UNAUTHORIZED, "Failed to authenticate"),
        ViewError::Storage => (StatusCode::INTERNAL_SERVER_ERROR, "Database error"),
        ViewError::Upstream => (StatusCode::BAD_GATEWAY, "Failed to fetch media"),
    }
    .into_response()
}

fn render(template: impl Template) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            error!(%e,"Failed to render media template");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template error").into_response()
        }
    }
}

pub(crate) async fn get_library_items(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path((server_id, library_id)): Path<(ServerId, String)>,
    Query(pagination): Query<Pagination>,
) -> impl IntoResponse {
    let server = match state.server_storage.get_server_by_id(server_id).await {
        Ok(Some(s)) => s,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    let page = pagination.page.unwrap_or(0);
    let Some(offset) = page.checked_mul(PAGE_SIZE).filter(|n| *n >= 0) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let response = match state
        .library_views
        .page(&user.id, &server, &library_id, offset)
        .await
    {
        Ok(response) => response,
        Err(error) => return view_error(error),
    };
    let next_page =
        (offset.saturating_add(PAGE_SIZE) < response.total_record_count).then_some(page + 1);
    render(LibraryItemsTemplate {
        server_id,
        library_id,
        items: response.items,
        next_page,
        ui_route: state.paths.ui_route(),
    })
}

pub(crate) async fn proxy_media_image(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path((server_id, item_id)): Path<(ServerId, String)>,
) -> impl IntoResponse {
    let server = match state.server_storage.get_server_by_id(server_id).await {
        Ok(Some(s)) => s,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    let authenticated = match authenticate_user_on_server(&state, &user, &server).await {
        Ok(res) => res,
        Err(_) => return StatusCode::UNAUTHORIZED.into_response(),
    };

    let response = match authenticated.client.primary_image(&item_id).await {
        Ok(resp) => {
            let mut response = Response::builder()
                .status(resp.status())
                .header(header::CACHE_CONTROL, "private, max-age=3600")
                .header(header::VARY, "Cookie");
            if let Some(ct) = resp.headers().get(header::CONTENT_TYPE) {
                response = response.header(header::CONTENT_TYPE, ct);
            }
            match resp.bytes().await {
                Ok(bytes) => response
                    .body(Body::from(bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
                Err(_) => StatusCode::BAD_GATEWAY.into_response(),
            }
        }
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    };
    authenticated.close().await;
    response
}
