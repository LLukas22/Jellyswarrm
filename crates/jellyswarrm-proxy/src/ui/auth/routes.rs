//! Handle management UI login/logout and authenticated-session redirects.
use askama::Template;
use axum::{
    extract::Query,
    http::StatusCode,
    response::{Html, IntoResponse, Redirect},
    routing::{get, post},
    Form, Router,
};
use serde::Deserialize;
use tower_sessions::Session;

use crate::ui::{
    auth::{AuthSession, Credentials},
    state::ManagementState,
};

const FLASH: &str = "login.flash";

#[derive(Template)]
#[template(path = "login.html")]
pub(crate) struct LoginTemplate {
    message: Option<String>,
    next: Option<String>,
    ui_route: String,
}

// This allows us to extract the "next" field from the query string. We use this
// to redirect after log in.
#[derive(Debug, Deserialize)]
pub(crate) struct NextUrl {
    next: Option<String>,
}

pub(crate) fn router() -> axum::Router<ManagementState> {
    Router::new()
        .route("/login", post(self::post::login))
        .route("/login", get(self::get::login))
        .route("/logout", get(self::get::logout))
}

mod post {

    use axum::extract::State;

    use super::*;

    pub(crate) async fn login(
        State(state): axum::extract::State<ManagementState>,
        auth_session: AuthSession,
        session: Session,
        Form(creds): Form<Credentials>,
    ) -> impl IntoResponse {
        let user = match auth_session.authenticate(creds.clone()).await {
            Ok(Some(user)) => user,
            Ok(None) => {
                session.insert(FLASH, "Invalid credentials").await.ok();

                let mut login_url = format!("/{}/login", state.paths.ui_route());
                if let Some(next) = creds.next {
                    login_url = format!("{login_url}?next={next}");
                } else {
                    login_url = format!("{login_url}?next=/{}", state.paths.ui_route());
                }

                return Redirect::to(&login_url).into_response();
            }
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };

        if auth_session.login(&user).await.is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }

        session
            .insert(
                FLASH,
                format!("Successfully logged in as {}", user.username),
            )
            .await
            .ok();

        if let Some(ref next) = creds.next {
            Redirect::to(next)
        } else {
            Redirect::to(&format!("/{}", state.paths.ui_route()))
        }
        .into_response()
    }
}

mod get {
    use axum::extract::State;
    use tracing::info;

    use super::*;

    pub(crate) async fn login(
        State(state): axum::extract::State<ManagementState>,
        session: Session,
        Query(NextUrl { next }): Query<NextUrl>,
    ) -> Html<String> {
        info!("Rendering login page, base={:?}", state.paths.ui_route());
        Html(
            LoginTemplate {
                message: session.remove(FLASH).await.unwrap_or_default(),
                next,
                ui_route: state.paths.ui_route(),
            }
            .render()
            .unwrap(),
        )
    }

    pub(crate) async fn logout(
        State(state): axum::extract::State<ManagementState>,
        auth_session: AuthSession,
    ) -> impl IntoResponse {
        match auth_session.logout().await {
            Ok(_) => Redirect::to(&format!("/{}/login", state.paths.ui_route())).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}
