//! Standard Jellyfin speed test and optional client-timed backend observations.
use super::extractors::OperationInput;
use crate::{
    application::{media_services::MediaServices, request::context::Principal},
    domain::ids::ServerId,
    protocol::body::payload_from_request,
};
use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{header, StatusCode},
    response::Response,
};
use futures_util::stream;
use rand::Rng;
use std::convert::Infallible;

pub(crate) async fn test_bytes(
    State(state): State<MediaServices>,
    OperationInput(input): OperationInput,
) -> Result<Response, StatusCode> {
    if input.context.principal() != Principal::ProxyUser {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut size = None;
    for (key, value) in input.original_request.url().query_pairs() {
        if key.eq_ignore_ascii_case("size") {
            if size.is_some() {
                return Err(StatusCode::BAD_REQUEST);
            }
            size = Some(
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=100_000_000).contains(n))
                    .ok_or(StatusCode::BAD_REQUEST)?,
            );
        }
    }
    let size = size.unwrap_or(102_400);
    let mut meter = input
        .context
        .backends()
        .sessions
        .as_ref()
        .and_then(|sessions| sessions.first())
        .map(|(session, _)| state.bandwidth.probe(session, size));
    // Reuse a random block larger than the gzip window, independent of requested size.
    let mut block = vec![0u8; size.min(65536)];
    rand::rng().fill(block.as_mut_slice());
    let block = Bytes::from(block);
    let mut remaining = size;
    let stream = stream::poll_fn(move |_| {
        let n = remaining.min(block.len());
        std::task::Poll::Ready((n > 0).then(|| {
            remaining -= n;
            if let Some(meter) = &mut meter {
                meter.observe(n, remaining == 0);
            }
            Ok::<_, Infallible>(block.slice(..n))
        }))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, size)
        .header(header::CACHE_CONTROL, "no-store, no-transform")
        .body(Body::from_stream(stream))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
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
        "Client test",
        report.bytes * 8000 / report.elapsed_ms,
    );
    Ok(StatusCode::ACCEPTED)
}
