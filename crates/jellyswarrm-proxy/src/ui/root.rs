//! Render the management UI landing page and its common layout context.
use askama::Template;
use axum::{extract::State, response::IntoResponse};
use tracing::info;

use crate::{
    http::assets::JellyfinUiVersion,
    ui::{
        auth::{AuthenticatedUser, UserRole},
        state::ManagementState,
    },
};

/// Short commit hash set by `build.rs`; absent when built without git metadata.
const BUILD_HASH: Option<&str> = option_env!("JELLYSWARRM_BUILD_HASH");

#[derive(Template)]
#[template(path = "user/index.html")]
pub(crate) struct UserIndexTemplate {
    pub(crate) version: Option<String>,
    pub(crate) build_hash: Option<&'static str>,
    pub(crate) ui_route: String,
    pub(crate) root: Option<String>,
    pub(crate) jellyfin_ui_version: Option<JellyfinUiVersion>,
}

#[derive(Template)]
#[template(path = "admin/index.html")]
pub(crate) struct AdminIndexTemplate {
    pub(crate) version: Option<String>,
    pub(crate) build_hash: Option<&'static str>,
    pub(crate) ui_route: String,
    pub(crate) root: Option<String>,
    pub(crate) jellyfin_ui_version: Option<JellyfinUiVersion>,
}

/// Root/home page
pub(crate) async fn index(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
) -> impl IntoResponse {
    if user.role == UserRole::User {
        let template = UserIndexTemplate {
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            build_hash: BUILD_HASH,
            ui_route: state.paths.ui_route(),
            root: state.paths.url_prefix(),
            jellyfin_ui_version: state.jellyfin_ui_version,
        };

        crate::ui::render(template)
    } else {
        info!("Rendering admin dashboard for {}", user.username);
        let template = AdminIndexTemplate {
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            build_hash: BUILD_HASH,
            ui_route: state.paths.ui_route(),
            root: state.paths.url_prefix(),
            jellyfin_ui_version: state.jellyfin_ui_version,
        };

        crate::ui::render(template)
    }
}
