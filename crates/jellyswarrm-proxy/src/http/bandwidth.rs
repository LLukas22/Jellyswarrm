//! Jellyfin speed test and optional client-timed backend observations.
use super::extractors::OperationInput;
use crate::{
    application::{
        error::ApplicationError, forwarding, media_services::MediaServices,
        request::context::Principal,
    },
    bandwidth::Signal,
    domain::ids::ServerId,
    protocol::body::payload_from_request,
    translation::response_processor::ResponseProcessingProfile,
};
use axum::{
    body::Body,
    extract::State,
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use std::convert::Infallible;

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
        state.bandwidth.probe(session, size);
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

    let mut meter = state.bandwidth.test_meter(&session, size);
    let (mut parts, mut body) = response.into_parts();
    parts
        .headers
        .insert(header::CONTENT_LENGTH, body.len().into());
    // Small slices make the timing follow the client's reads.
    let stream = stream::poll_fn(move |_| {
        let chunk = body.split_to(body.len().min(65536));
        std::task::Poll::Ready((!chunk.is_empty()).then(|| {
            meter.observe(chunk.len(), body.is_empty());
            Ok::<_, Infallible>(chunk)
        }))
    });
    Ok(Response::from_parts(parts, Body::from_stream(stream)))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Report {
    server_id: ServerId,
    bytes: i64,
    elapsed_ms: i64,
}

pub(crate) async fn report(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> Result<StatusCode, StatusCode> {
    if input.context.principal() != Principal::ProxyUser {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let report: Report =
        payload_from_request(&input.original_request).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !(100_000..=100_000_000).contains(&report.bytes)
        || !(10..=120_000).contains(&report.elapsed_ms)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let target = input
        .context
        .target(report.server_id)
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let session = target.session().ok_or(StatusCode::FORBIDDEN)?;
    state.bandwidth.record(
        session,
        Some(target.server()),
        Signal::ClientTest,
        report.bytes * 8000 / report.elapsed_ms,
    );
    Ok(StatusCode::ACCEPTED)
}
