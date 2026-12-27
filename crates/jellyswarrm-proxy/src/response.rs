//! Step 3 of every client request: how results become HTTP responses.
//!
//! Handlers return data or an [`ApplicationError`]. This is the only module that
//! picks a status code for an error and writes headers for a body.
use axum::{
    body::Body,
    extract::Request,
    handler::Handler,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, MethodRouter},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hyper::{
    body::Bytes,
    header::{self, HeaderValue},
    HeaderMap, StatusCode,
};
use tower_http::compression::CompressionLayer;

use crate::{
    error::{diagnostic, ApplicationError},
    index::CatalogResponse,
    protocol::models::AuthenticateResponse,
    services::Services,
    upstream::delivery::{DeliveryBody, DeliveryResponse},
};

/// JSON the proxy answers itself. Forwarded responses keep the backend's headers.
pub(crate) fn json_response<B>(json: B) -> Response<B> {
    let mut response = Response::new(json);
    let content_type = HeaderValue::from_static("application/json");
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response
}

impl IntoResponse for CatalogResponse {
    fn into_response(self) -> Response {
        match self {
            Self::Json(value) => Json(value).into_response(),
            Self::Encoded(json) => json_response::<Bytes>(json).map(Body::from),
        }
    }
}

impl IntoResponse for DeliveryResponse {
    fn into_response(self) -> Response {
        let body = match self.body {
            DeliveryBody::Empty => Body::empty(),
            DeliveryBody::Stream(stream) => Body::from_stream(stream),
            DeliveryBody::Playlist(text) => Body::from(text),
        };
        let mut response = Response::new(body);
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers;
        response
    }
}

pub(crate) type AuthenticationResponse = (HeaderMap, Json<AuthenticateResponse>);

/// A successful login. The same-origin cookie is an identity hint, never an authentication token.
pub(crate) fn authentication_response(response: AuthenticateResponse) -> AuthenticationResponse {
    let session = &response.session_info;
    let metadata = ["Client", "DeviceName", "DeviceId", "ApplicationVersion"].map(|key| {
        session
            .extra
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Unknown")
    });
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&metadata).expect("string array"));
    let mut headers = HeaderMap::new();
    if let Ok(value) =
        format!("jellyswarrm_device={encoded}; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000")
            .parse()
    {
        headers.insert(header::SET_COOKIE, value);
    }
    (headers, Json(response))
}

/// Even a short master playlist needs gzip. Never compress a media stream.
pub(crate) fn media_get<H, T>(handler: H) -> MethodRouter<Services>
where
    H: Handler<T, Services>,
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

/// The answer to clients until the library index is read.
pub(crate) fn starting() -> Response {
    let message = "Jellyswarrm is starting and reads the libraries of its servers.";
    let retry = [(header::RETRY_AFTER, "5")];
    (StatusCode::SERVICE_UNAVAILABLE, retry, message).into_response()
}

impl IntoResponse for ApplicationError {
    fn into_response(self) -> Response {
        match self {
            Self::Unsupported(message) => (StatusCode::BAD_REQUEST, message).into_response(),
            _ => StatusCode::from(self).into_response(),
        }
    }
}

impl From<ApplicationError> for StatusCode {
    fn from(error: ApplicationError) -> Self {
        let status = status(&error);
        // A local failure: the client gets no details, so the log has to have them.
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(cause = %diagnostic(&error), "Request failed");
        }
        status
    }
}

pub(crate) fn status(error: &ApplicationError) -> StatusCode {
    use ApplicationError::*;
    match error {
        Shared(cause) => status(cause),
        UpstreamStatus(status) => *status,
        InvalidInput(_) | Unsupported(_) | InvalidRequest(_) | InvalidRequestJson(_) => {
            StatusCode::BAD_REQUEST
        }
        Unauthenticated(_) => StatusCode::UNAUTHORIZED,
        AccessDenied => StatusCode::FORBIDDEN,
        NotFound(_) => StatusCode::NOT_FOUND,
        Conflict(_) => StatusCode::CONFLICT,
        UpstreamTransport(_)
        | InvalidUpstreamJson(_)
        | InvalidUpstreamPayload(_)
        | InvalidPlaylist(_) => StatusCode::BAD_GATEWAY,
        Deadline(_) => StatusCode::GATEWAY_TIMEOUT,
        // Clients sign in again on 401 but keep retrying on 503.
        _ if error.is_rejected_login() => StatusCode::UNAUTHORIZED,
        Unavailable | NotIndexed | SourcesFailed(_) | IncompleteCatalog { .. } => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        MissingIdentity(_)
        | InvalidProcessedJson { .. }
        | Storage(_)
        | Serialization(_)
        | Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_failure_policy_and_upstream_status_preservation_belong_to_the_adapter() {
        let json_error = || serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        for (error, expected) in [
            (
                ApplicationError::InvalidInput("missing JSON body"),
                StatusCode::BAD_REQUEST,
            ),
            (
                ApplicationError::InvalidRequestJson(json_error()),
                StatusCode::BAD_REQUEST,
            ),
            (
                ApplicationError::InvalidUpstreamJson(json_error()),
                StatusCode::BAD_GATEWAY,
            ),
            (
                ApplicationError::InvalidProcessedJson {
                    path: "Items[0]".into(),
                    cause: json_error(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(status(&error), expected);
        }
        for expected in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(
                status(&ApplicationError::UpstreamStatus(expected)),
                expected
            );
        }
    }

    #[test]
    fn routing_policy_distinguishes_storage_denial_availability_and_input() {
        for (error, expected) in [
            (
                ApplicationError::Storage(sqlx::Error::PoolClosed),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (ApplicationError::AccessDenied, StatusCode::FORBIDDEN),
            (
                ApplicationError::Unavailable,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                ApplicationError::invalid(anyhow::anyhow!("conflicting source IDs")),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            assert_eq!(status(&error), expected);
        }
    }

    #[test]
    fn detail_policy_does_not_confuse_upstream_forbidden_with_local_denial() {
        let upstream = ApplicationError::UpstreamStatus(StatusCode::FORBIDDEN);
        let local = ApplicationError::AccessDenied;
        assert_eq!(status(&upstream), status(&local));
        assert!(upstream.allows_detail_fallback());
        assert!(!local.allows_detail_fallback());
    }

    #[test]
    fn delivery_to_a_player_distinguishes_absence_from_overload() {
        use crate::client_sessions::connections::SendError;
        let encoding = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        for (error, expected) in [
            (SendError::Disconnected, StatusCode::CONFLICT),
            (SendError::Backpressure, StatusCode::SERVICE_UNAVAILABLE),
            (
                SendError::Encoding(encoding),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(status(&error.into()), expected);
        }
    }
}
