//! Serve the management UI, composing administrative and authenticated-user routes.
use axum::{
    body::Body,
    extract::Path,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use axum_login::{
    login_required,
    tower_sessions::{Expiry, SessionManagerLayer},
    AuthManagerLayerBuilder,
};
use hyper::StatusCode;
use rust_embed::RustEmbed;
use tower_sessions::cookie::{Key, SameSite};
use tower_sessions_sqlx_store::SqliteStore;

use crate::{
    config::StartupConfig,
    ui::{
        auth::{AuthenticatedUser, Backend, UserRole},
        state::ManagementState,
    },
};

pub(crate) mod admin;
pub(crate) mod auth;
pub(crate) mod bandwidth;
pub(crate) mod error;
pub(crate) mod library_views;
pub(crate) mod release_status;
pub(crate) mod root;
pub(crate) mod server_mappings;
pub(crate) mod server_status;
pub(crate) mod state;
pub(crate) mod user;

#[derive(RustEmbed)]
#[folder = "src/ui/resources/"]
struct Resources;

pub(crate) use error::UiError;

/// What a handler that can fail returns.
pub(crate) type UiResult = Result<Response, UiError>;

/// Have htmx load the management start page.
fn redirect_home(state: &ManagementState) -> Response {
    let home = format!("/{}", state.paths.ui_route());
    ([("HX-Redirect", home)], StatusCode::OK).into_response()
}

/// Standard HTML response for management pages and fragments.
fn render<T: askama::Template>(template: T) -> Response {
    match template.render() {
        Ok(html) => axum::response::Html(html).into_response(),
        Err(error) => {
            tracing::error!(
                template = std::any::type_name::<T>(),
                error = &error as &dyn std::error::Error,
                "Failed to render template"
            );
            (StatusCode::INTERNAL_SERVER_ERROR, "Template error").into_response()
        }
    }
}

async fn require_admin(
    AuthenticatedUser(user): AuthenticatedUser,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> impl IntoResponse {
    if user.role == UserRole::Admin {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

async fn resource_handler(Path(path): Path<String>) -> impl IntoResponse {
    if let Some(file) = Resources::get(&path) {
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        Ok(Response::builder()
            .header("Content-Type", mime.as_ref())
            .body(Body::from(file.data.into_owned()))
            .unwrap())
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

/// The management pages, ready to mount at the configured UI route.
///
/// Only they use cookies, sessions and flash messages. Keeping those layers in
/// here spares every media request their work (and a session-store read when a
/// browser also holds a UI cookie).
pub(crate) fn router(
    state: ManagementState,
    startup: &StartupConfig,
    session_store: SqliteStore,
) -> Router {
    let sessions = SessionManagerLayer::new(session_store)
        .with_secure(false)
        .with_same_site(SameSite::Lax)
        .with_expiry(Expiry::OnInactivity(time::Duration::days(1)))
        .with_signed(Key::from(&startup.session_key));
    let backend = Backend::new(state.credentials.clone(), state.user_authorization.clone());
    routes()
        .layer(AuthManagerLayerBuilder::new(backend, sessions).build())
        .with_state(state)
}

fn routes() -> Router<ManagementState> {
    let admin_routes = Router::new()
        // Users
        .route("/users", get(admin::users::users_page))
        .route("/users", post(admin::users::add_user))
        .route("/users/merge", post(admin::users::merge_create_user))
        .route("/users/list", get(admin::users::get_user_list))
        .route(
            "/users/discovered/{server_id}",
            get(admin::users::get_discovered_users),
        )
        .route("/users/{id}/delete", post(admin::users::delete_user))
        .route(
            "/users/{user_id}/account",
            post(admin::users::update_user_account),
        )
        .route(
            "/users/{user_id}/merge-from",
            post(admin::users::merge_from_user),
        )
        .route("/users/mappings", post(admin::users::add_mapping))
        .route(
            "/users/{user_id}/mappings/{mapping_id}",
            axum::routing::delete(admin::users::delete_mapping),
        )
        .route(
            "/users/{user_id}/mappings/{mapping_id}/delete",
            post(admin::users::delete_mapping_confirmed),
        )
        .route(
            "/users/{user_id}/login-screen",
            axum::routing::patch(admin::users::set_login_screen_visibility),
        )
        .route(
            "/users/{user_id}/sessions",
            axum::routing::delete(admin::users::delete_sessions),
        )
        .route(
            "/users/{user_id}/sessions/reset",
            post(admin::users::delete_sessions_confirmed),
        )
        .route("/servers", get(admin::servers::servers_page))
        .route("/servers", post(admin::servers::add_server))
        .route("/servers/list", get(admin::servers::get_server_list))
        .route("/servers/bandwidth", get(bandwidth::admin_graph))
        .route(
            "/servers/{id}",
            axum::routing::delete(admin::servers::delete_server),
        )
        .route(
            "/servers/{id}/delete",
            post(admin::servers::delete_server_confirmed),
        )
        .route(
            "/servers/{id}/settings",
            post(admin::servers::update_server_settings),
        )
        .route(
            "/servers/{id}/priority",
            axum::routing::patch(admin::servers::update_server_priority),
        )
        .route(
            "/servers/{id}/media-streaming-mode",
            axum::routing::patch(admin::servers::update_server_media_streaming_mode),
        )
        .route(
            "/servers/{id}/admin",
            post(admin::servers::add_server_admin),
        )
        .route(
            "/servers/{id}/admin",
            axum::routing::delete(admin::servers::delete_server_admin),
        )
        .route(
            "/servers/{id}/admin/delete",
            post(admin::servers::delete_server_admin_confirmed),
        )
        .route("/libraries", get(admin::libraries::libraries_page))
        .route(
            "/libraries/access",
            get(admin::library_access::library_access_page),
        )
        .route(
            "/libraries/access/users/{user_id}",
            post(admin::library_access::save_library_access),
        )
        .route("/libraries/check", get(admin::libraries::check_libraries))
        .route(
            "/libraries/list",
            get(admin::libraries::library_groups_list),
        )
        .route(
            "/libraries/merge-libraries",
            axum::routing::patch(admin::libraries::update_merge_libraries),
        )
        .route("/libraries/groups", post(admin::libraries::create_group))
        .route(
            "/libraries/groups/{virtual_id}",
            axum::routing::delete(admin::libraries::delete_group),
        )
        .route("/libraries/assign", post(admin::libraries::assign_library))
        .route(
            "/libraries/groups/{group_virtual_id}/remove",
            post(admin::libraries::remove_member),
        )
        .route(
            "/libraries/groups/{virtual_id}/rename",
            post(admin::libraries::rename_group),
        )
        .route(
            "/statistics",
            get(admin::statistics::page).post(admin::statistics::refresh),
        )
        .route("/statistics/progress", get(admin::statistics::progress))
        .route("/statistics/titles", get(admin::statistics::titles))
        .route(
            "/statistics/titles/results",
            get(admin::statistics::results),
        )
        // Settings
        .route("/settings", get(admin::settings::settings_page))
        .route("/settings/form", get(admin::settings::settings_form))
        .route("/settings/save", post(admin::settings::save_settings))
        .route("/settings/reload", post(admin::settings::reload_config))
        .route_layer(middleware::from_fn(require_admin));

    Router::new()
        // Root
        .route("/", get(root::index))
        .route(
            "/release-status",
            get(release_status::jellyswarrm_release_status),
        )
        .route("/user/servers", get(user::servers::get_user_servers))
        .route("/user/servers/bandwidth", get(bandwidth::user_graph))
        .route(
            "/user/servers/{id}",
            axum::routing::delete(user::servers::delete_server_mapping),
        )
        .route(
            "/user/servers/{id}/connect",
            post(user::servers::connect_server),
        )
        .route(
            "/user/servers/{id}/quick-connect",
            post(user::servers::initiate_quick_connect),
        )
        .route(
            "/user/servers/{id}/quick-connect/{request_id}",
            post(user::servers::finish_quick_connect),
        )
        .route("/user/media", get(user::media::get_user_media))
        .route(
            "/user/media/server/{server_id}/libraries",
            get(user::media::get_server_libraries),
        )
        .route(
            "/user/media/server/{server_id}/library/{library_id}/items",
            get(user::media::get_library_items),
        )
        .route(
            "/user/media/image/{server_id}/{item_id}",
            get(user::media::proxy_media_image),
        )
        .route("/user/profile", get(user::profile::get_user_profile))
        .route(
            "/user/profile/password",
            post(user::profile::post_user_password),
        )
        .route(
            "/user/servers/{id}/status",
            get(user::servers::check_user_server_status),
        )
        .route(
            "/servers/{id}/status",
            get(server_status::check_server_status),
        )
        .merge(admin_routes)
        .route_layer(login_required!(Backend, login_url = "/ui/login"))
        .route("/resources/{*path}", get(resource_handler))
        .merge(auth::router())
}
