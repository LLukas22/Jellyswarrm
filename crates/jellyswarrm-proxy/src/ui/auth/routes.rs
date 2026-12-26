//! Handle management UI login/logout and authenticated-session redirects.
use askama::Template;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Form, Router,
};
use serde::Deserialize;
use tower_sessions::Session;
use tracing::info;

use crate::ui::{
    auth::{AuthSession, Credentials},
    render,
    state::ManagementState,
};

const FLASH: &str = "login.flash";

#[derive(Template)]
#[template(path = "login.html")]
struct LoginTemplate {
    message: Option<String>,
    next: Option<String>,
    ui_route: String,
}

/// The page to open after the login.
#[derive(Debug, Deserialize)]
struct NextUrl {
    next: Option<String>,
}

pub(crate) fn router() -> Router<ManagementState> {
    Router::new()
        .route("/login", get(login_page).post(login))
        .route("/logout", get(logout))
}

async fn login_page(
    State(state): State<ManagementState>,
    session: Session,
    Query(NextUrl { next }): Query<NextUrl>,
) -> Response {
    let ui_route = state.paths.ui_route();
    info!("Rendering login page, base={ui_route:?}");
    render(LoginTemplate {
        message: session.remove(FLASH).await.unwrap_or_default(),
        next,
        ui_route,
    })
}

async fn login(
    State(state): State<ManagementState>,
    auth_session: AuthSession,
    session: Session,
    Form(credentials): Form<Credentials>,
) -> Result<Redirect, StatusCode> {
    let home = format!("/{}", state.paths.ui_route());
    let next = credentials.next.clone().unwrap_or_else(|| home.clone());
    let user = auth_session.authenticate(credentials).await;
    let user = user.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let Some(user) = user else {
        session.insert(FLASH, "Invalid credentials").await.ok();
        return Ok(Redirect::to(&format!("{home}/login?next={next}")));
    };
    let signed_in = auth_session.login(&user).await;
    signed_in.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let message = format!("Successfully logged in as {}", user.username);
    session.insert(FLASH, message).await.ok();
    Ok(Redirect::to(&next))
}

async fn logout(State(state): State<ManagementState>, auth_session: AuthSession) -> Response {
    match auth_session.logout().await {
        Ok(_) => Redirect::to(&format!("/{}/login", state.paths.ui_route())).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
