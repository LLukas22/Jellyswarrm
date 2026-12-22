//! Redirect or stream media from a selected backend.
//!
//! Only progressive media is ever redirected. Apple's HLS authoring
//! specification (§8.18) forbids redirects for HLS media requests, so playlists
//! and every other HLS resource are answered with a 200/206 from here.

use std::{io, pin::Pin};

use futures_util::{Stream, StreamExt};
use hyper::{body::Bytes, header, HeaderMap, StatusCode};

use super::hls;
use crate::protocol::media::{is_playlist_path, set_backend_credential};
use crate::upstream::headers::{mime_type, remove_hop_by_hop_headers};

#[derive(thiserror::Error)]
pub(crate) enum DeliveryError {
    #[error("upstream transport failure")]
    Transport(#[source] reqwest::Error),
    #[error("redirect encoding failed")]
    Header(#[source] hyper::header::InvalidHeaderValue),
    #[error("playlist delivery failed")]
    Playlist(#[from] hls::HlsError),
}

crate::domain::debug_as_display!(DeliveryError);

pub(crate) type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>;

pub(crate) enum DeliveryBody {
    Empty,
    Stream(ByteStream),
    Playlist(String),
}

pub(crate) struct DeliveryResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: DeliveryBody,
}

/// Encode a backend-owned temporary redirect using already selected credentials.
/// Used for progressive playback and file downloads, never playlist links.
pub(crate) fn redirect(
    mut url: url::Url,
    backend_token: Option<&str>,
) -> Result<DeliveryResponse, DeliveryError> {
    if let Some(token) = backend_token {
        set_backend_credential(&mut url, token);
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        header::HeaderValue::from_str(url.as_ref()).map_err(DeliveryError::Header)?,
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    Ok(DeliveryResponse {
        status: StatusCode::TEMPORARY_REDIRECT,
        headers,
        body: DeliveryBody::Empty,
    })
}

/// Keep audio and video off generic response paths in Redirect mode.
pub(crate) fn is_media_body(headers: &HeaderMap) -> bool {
    mime_type(headers).is_some_and(|mime| {
        mime.starts_with("audio/") || mime.starts_with("video/") || mime == "application/mp4"
    })
}

/// Execute a resolved request without selecting or changing its backend.
/// Binary bodies are never collected; only HLS playlists are buffered.
pub(crate) async fn proxy(
    client: &reqwest::Client,
    hls: &hls::HlsContext<'_>,
    mut request: reqwest::Request,
) -> Result<DeliveryResponse, DeliveryError> {
    let playlist_path = is_playlist_path(request.url());
    let head = request.method() == reqwest::Method::HEAD;
    request.headers_mut().insert(
        header::ACCEPT_ENCODING,
        header::HeaderValue::from_static("identity"),
    );
    if playlist_path {
        // Never serve a partial playlist or revalidate a pre-rewrite version.
        for header in [
            header::RANGE,
            header::IF_RANGE,
            header::IF_NONE_MATCH,
            header::IF_MODIFIED_SINCE,
        ] {
            request.headers_mut().remove(header);
        }
    }
    let response = client
        .execute(request)
        .await
        .map_err(|error| DeliveryError::Transport(error.without_url()))?;

    if response.status().is_redirection() && response.status() != StatusCode::NOT_MODIFIED {
        return Err(hls::HlsError::InvalidPayload("unexpected upstream media redirect").into());
    }
    if playlist_path || hls::is_playlist_type(response.headers()) {
        return Ok(hls::response(hls, response, head).await?);
    }

    let status = response.status();
    let mut headers = response.headers().clone();
    remove_hop_by_hop_headers(&mut headers);
    let stream = response
        .bytes_stream()
        .map(|result| result.map_err(|error| io::Error::other(error.without_url())));
    Ok(DeliveryResponse {
        status,
        headers,
        body: DeliveryBody::Stream(Box::pin(stream)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> url::Url {
        value.parse().unwrap()
    }

    #[test]
    fn redirect_replaces_credentials_and_preserves_resource_query() {
        let request = reqwest::Client::new()
            .get("http://upstream/Videos/item/stream?api_key=old&Range=1&Static=true")
            .build()
            .unwrap();
        let response = redirect(request.url().clone(), Some("backend-token")).unwrap();
        assert_eq!(response.status, StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(response.headers[header::REFERRER_POLICY], "no-referrer");
        assert!(matches!(response.body, DeliveryBody::Empty));
        let url = url::Url::parse(response.headers[header::LOCATION].to_str().unwrap()).unwrap();
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            vec![
                ("Range".into(), "1".into()),
                ("Static".into(), "true".into()),
                ("ApiKey".into(), "backend-token".into()),
            ]
        );
    }

    #[test]
    fn credential_replacement_preserves_opaque_query_fields() {
        let mut target = url("https://example.test/stream?x=a%20b&x=%2f&flag&Api%4Bey=stale");
        set_backend_credential(&mut target, "new&token");
        assert_eq!(
            target.query(),
            Some("x=a%20b&x=%2f&flag&ApiKey=new%26token")
        );
    }

    #[test]
    fn redirect_without_token_keeps_original_url() {
        let request = reqwest::Client::new()
            .get("http://upstream/Audio/item/universal?Static=true")
            .build()
            .unwrap();
        let response = redirect(request.url().clone(), None).unwrap();
        assert_eq!(response.headers[header::LOCATION], request.url().as_str());
    }
}
