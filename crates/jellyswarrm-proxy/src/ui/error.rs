//! The one error type of the management handlers.
use std::{borrow::Cow, error::Error};

use axum::response::{Html, IntoResponse, Response};
use hyper::StatusCode;

/// A failed action. htmx only shows the fragment of a successful response, so
/// errors the user should read inside the page are [`UiError::banner`]s.
pub(crate) struct UiError {
    status: StatusCode,
    message: Cow<'static, str>,
}

impl UiError {
    pub(crate) fn new(status: StatusCode, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn invalid(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub(crate) fn not_found(message: &'static str) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    /// For changes that report whether they matched anything.
    pub(crate) fn ensure_found(found: bool, missing: &'static str) -> Result<(), Self> {
        found.then_some(()).ok_or(Self::not_found(missing))
    }

    /// Shown where the form is.
    pub(crate) fn banner(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::OK, message)
    }

    /// For `map_err`: logs the cause and answers with `message` alone.
    pub(crate) fn failed<E: Error + 'static>(message: &'static str) -> impl FnOnce(E) -> Self {
        move |error| {
            tracing::error!(error = &error as &dyn Error, "{message}");
            Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
        }
    }
}

impl From<sqlx::Error> for UiError {
    fn from(error: sqlx::Error) -> Self {
        Self::failed("Database error")(error)
    }
}

impl IntoResponse for UiError {
    fn into_response(self) -> Response {
        let message = html_escape(&self.message);
        let html = if self.status == StatusCode::OK {
            format!("<div style=\"background-color: #e74c3c; color: white; padding: 0.75rem; border-radius: 0.25rem; margin-bottom: 1rem;\">{message}</div>")
        } else {
            format!("<div class=\"alert alert-error\">{message}</div>")
        };
        (self.status, Html(html)).into_response()
    }
}

fn html_escape(text: &str) -> String {
    askama::filters::escape(text, askama::filters::Html)
        .map(|escaped| escaped.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_are_escaped_and_causes_stay_in_the_log() {
        let body = async |error: UiError| {
            let response = error.into_response();
            let bytes = axum::body::to_bytes(response.into_body(), 4096).await;
            String::from_utf8(bytes.unwrap().to_vec()).unwrap()
        };
        let html = body(UiError::banner("no route to <host>")).await;
        assert!(!html.contains("<host>") && html.contains("host"), "{html}");
        let failed = body(sqlx::Error::PoolClosed.into()).await;
        assert_eq!(
            failed,
            "<div class=\"alert alert-error\">Database error</div>"
        );
    }
}
