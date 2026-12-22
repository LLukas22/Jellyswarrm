//! Catch-all adapter. Check local catalog reads before preparing an upstream request.
use crate::{
    application::{
        self,
        catalog::read::{try_index, IndexRead},
        error::ApplicationError,
        media_services::MediaServices,
        request::input::routing_error,
    },
    protocol::routes::{playback_session_action, PlaybackSessionAction},
    translation::response_processor::ResponseProcessingProfile,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use percent_encoding::percent_decode_str;
use tracing::debug;

#[axum::debug_handler]
pub(crate) async fn forward(
    State(state): State<MediaServices>,
    req: Request,
) -> Result<Response, ApplicationError> {
    // `Router::nest` already stripped the URL prefix from `req.uri()`.
    let path = req.uri().path();
    let action = playback_session_action(req.method(), path);
    if is_unhandled_session_route(path, action) {
        return Ok(StatusCode::NOT_IMPLEMENTED.into_response());
    }
    if let Some(response) = super::assets::serve(&req) {
        return Ok(response.unwrap_or_else(IntoResponse::into_response));
    }
    // Without a token only well-known anonymous endpoints may reach a backend;
    // anything else (scanner probes, unknown paths) is answered locally (#224).
    let caller = super::incoming::resolve_request_identity(
        req.headers(),
        req.uri(),
        &state.user_authorization,
    )
    .await
    .map_err(routing_error)?;
    match super::public_routes::gate(path, &caller) {
        super::public_routes::Gate::Forward => {}
        super::public_routes::Gate::NotFound => {
            debug!(
                path,
                "Rejected unauthenticated request outside the public route list"
            );
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        super::public_routes::Gate::Unauthorized => {
            debug!(path, "Rejected request with an unknown token");
            return Ok(StatusCode::UNAUTHORIZED.into_response());
        }
    }

    let response_profile = ResponseProcessingProfile::for_proxy_request(req.method(), path);
    let index_read = IndexRead::from_path(path);
    let input = super::incoming::collect_admitted(req, caller, &state, action)
        .await
        .map_err(routing_error)?;
    if let Some(read) = index_read {
        if let Some(value) = try_index(&state, &input, read).await? {
            return Ok(Json(value).into_response());
        }
    }
    let response =
        application::forwarding::forward(&state, input, action, response_profile).await?;
    Ok(response.map(Body::from).into_response())
}

/// `/Sessions/*` belongs to the proxy (client sessions, remote control); only
/// playback reports reach a backend. This guard, not the route table, catches
/// percent-encoded and mixed-case spellings that bypass the explicit routes.
fn is_unhandled_session_route(path: &str, action: Option<PlaybackSessionAction>) -> bool {
    let decoded = percent_decode_str(path).decode_utf8_lossy();
    action.is_none()
        && decoded
            .split('/')
            .find(|part| !part.is_empty())
            .is_some_and(|part| part.eq_ignore_ascii_case("sessions"))
}
