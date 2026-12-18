//! HTTP response encoding for playback routes.
use super::AppState;
use axum::{
    extract::Request,
    handler::Handler,
    middleware,
    routing::{get, MethodRouter},
};
use hyper::{header, HeaderMap};
use tower_http::compression::CompressionLayer;

/// Even a short master playlist needs gzip. Never compress a media stream.
pub(super) fn media_get<H, T>(handler: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    let compression =
        CompressionLayer::new().compress_when(|_, _, headers: &HeaderMap, _: &http::Extensions| {
            headers
                .get(header::CONTENT_TYPE)
                .is_some_and(|v| v == "application/vnd.apple.mpegurl")
        });
    get(handler)
        .layer(compression)
        .layer(middleware::map_request(expand_wildcard))
}

// Tower understands gzip, x-gzip and their quality values, but ignores '*',
// even when it is the only encoding offered. Only expand it for an unlisted
// coding, retaining its original weight for Tower to negotiate.
async fn expand_wildcard(mut request: Request) -> Request {
    let mut wildcard = None;
    for entry in request
        .headers()
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|line| line.split(','))
    {
        let coding = entry.split(';').next().unwrap_or_default().trim();
        if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            return request;
        }
        if coding == "*" {
            wildcard = entry.trim().replacen('*', "gzip", 1).parse().ok();
        }
    }
    if let Some(value) = wildcard {
        request.headers_mut().append(header::ACCEPT_ENCODING, value);
    }
    request
}
