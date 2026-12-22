//! Convert incoming Axum requests into the buffered request form the application
//! workflows operate on. The caller is identified before the body is read; body
//! claims and backend collection live in `application::request::collect`.
use anyhow::{anyhow, Result};
use axum::{
    body::Body,
    extract::{OriginalUri, Request},
    http,
};
use http_body_util::BodyExt;

use crate::{
    application::{
        accounts::{self, RequestIdentity},
        media_services::MediaServices,
        request::{collect, input::OperationRequest},
    },
    protocol::routes::PlaybackSessionAction,
};

/// Credential parsing reads the query, so give the request URI an absolute form.
pub(crate) fn request_url(uri: &http::Uri) -> Result<url::Url> {
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    Ok(url::Url::parse(&format!(
        "http://localhost{path_and_query}"
    ))?)
}

pub(crate) async fn resolve_request_identity(
    headers: &http::HeaderMap,
    uri: &http::Uri,
    state: &crate::auth::UserAuthorizationService,
) -> Result<RequestIdentity> {
    Ok(accounts::resolve_identity(headers, &request_url(uri)?, state).await?)
}

/// Identify the caller, buffer the body and collect the caller context.
pub(crate) async fn collect_operation(
    req: Request,
    state: &MediaServices,
    playback_session_action: Option<PlaybackSessionAction>,
) -> Result<OperationRequest> {
    let identity =
        resolve_request_identity(req.headers(), req.uri(), &state.user_authorization).await?;
    collect_admitted(req, identity, state, playback_session_action).await
}

/// For a route whose access rule already resolved `identity` from this
/// request's headers and URL, and admitted it before the body was read.
pub(crate) async fn collect_admitted(
    req: Request,
    identity: RequestIdentity,
    state: &MediaServices,
    playback_session_action: Option<PlaybackSessionAction>,
) -> Result<OperationRequest> {
    let (mut request, body) = split_body(req)?;
    // Before the body: the caller can log out while it uploads, and must not get
    // a client session back afterwards.
    if let (Some(user), Some(token)) = (
        identity.user.as_ref(),
        identity.auth.as_ref().and_then(|auth| auth.token_ref()),
    ) {
        state
            .client_sessions
            .ensure(user, token, identity.device.as_ref())
            .await;
    }
    *request.body_mut() = Some(body.collect().await?.to_bytes().into());
    collect::operation(request, identity, state, playback_session_action).await
}

/// Separate a request from its unread body. Restores the full original URI
/// (including the URL prefix, which `Router::nest` strips from `req.uri()`) on a
/// `localhost` base.
fn split_body(req: Request) -> Result<(reqwest::Request, Body)> {
    let original_uri = req
        .extensions()
        .get::<OriginalUri>()
        .ok_or_else(|| anyhow!("missing original request URI"))?;
    let path_and_query = original_uri
        .path_and_query()
        .ok_or_else(|| anyhow!("missing request path and query"))?;

    let uri_with_host = http::uri::Builder::new()
        .scheme("http")
        .authority("localhost")
        .path_and_query(path_and_query.clone())
        .build()?;

    let (parts, body) = req.into_parts();
    let mut head = http::Request::from_parts(parts, reqwest::Body::default());
    *head.uri_mut() = uri_with_host;

    Ok((reqwest::Request::try_from(head)?, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_facts_are_read_without_the_body() {
        let original: http::Uri = "/Proxy/users/U/ITEMS?Ids=b&ids=a&Ids=b&SortBy=%C3%A4+x"
            .parse()
            .unwrap();
        let unread = Body::from_stream(futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<Result<String, std::io::Error>>> {
                panic!("the body was read")
            },
        ));
        let request = Request::builder()
            .method("REPORT")
            // What `Router::nest` leaves of the original.
            .uri("/users/U/ITEMS?Ids=b&ids=a&Ids=b&SortBy=%C3%A4+x")
            .header("Range", "bytes=0-1")
            .header("If-None-Match", "\"one\"")
            .header("If-None-Match", "\"two\"")
            .extension(OriginalUri(original.clone()))
            .body(unread)
            .unwrap();

        let (request, _body) = split_body(request).unwrap();

        assert_eq!(request.method(), "REPORT");
        assert_eq!(
            &request.url()[url::Position::BeforePath..],
            original.to_string()
        );
        assert_eq!(request.headers()["range"], "bytes=0-1");
        let validators = request.headers().get_all("if-none-match");
        assert_eq!(
            validators.iter().collect::<Vec<_>>(),
            ["\"one\"", "\"two\""]
        );
    }
}
