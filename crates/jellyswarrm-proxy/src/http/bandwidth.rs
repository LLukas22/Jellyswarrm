//! Jellyfin's speed test for clients.
use super::extractors::OperationInput;
use crate::{
    application::{
        error::ApplicationError, forwarding, media_services::MediaServices,
        request::context::Principal,
    },
    translation::response_processor::ResponseProcessingProfile,
};
use axum::{
    body::Body,
    extract::State,
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
};

/// Clients derive their automatic quality from this test. The backend has to
/// answer it, or a slow backend behind a fast proxy would get requests for
/// bitrates it cannot deliver. Only the reply to the client is timed here.
pub(crate) async fn bitrate_test(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> Result<Response, ApplicationError> {
    if input.context.principal() != Principal::ProxyUser {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    }
    let request = &input.original_request;
    let get = request.method() == Method::GET;
    let size = request
        .url()
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("size"))
        .and_then(|(_, value)| value.parse().ok());
    let session = input
        .context
        .backends()
        .sessions
        .as_ref()
        .and_then(|sessions| sessions.first())
        .map(|(session, _)| session.clone());
    // The previous reply ended when this request arrived, not when the backend
    // has answered it.
    if let Some(session) = &session {
        state.bandwidth.test_requested(session, size);
    }
    let response = forwarding::forward(
        &state,
        input,
        None,
        ResponseProcessingProfile::BestEffortMedia,
    )
    .await?;
    let Some(session) = session.filter(|_| get && response.status().is_success()) else {
        return Ok(response.map(Body::from).into_response());
    };

    let (mut parts, body) = response.into_parts();
    parts
        .headers
        .insert(header::CONTENT_LENGTH, body.len().into());
    let body = state.bandwidth.test_reply(session, size, body);
    Ok(Response::from_parts(parts, Body::from_stream(body)))
}
