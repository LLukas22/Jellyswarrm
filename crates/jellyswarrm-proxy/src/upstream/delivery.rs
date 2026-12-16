//! Redirect or stream media from a selected backend.

use std::{io, pin::Pin};

use futures_util::{Stream, StreamExt};
use hyper::{body::Bytes, header, HeaderMap, StatusCode};

use super::hls;
use crate::upstream::headers::remove_hop_by_hop_headers;

#[derive(thiserror::Error)]
pub(crate) enum DeliveryError {
    #[error("upstream transport failure")]
    Transport(#[source] reqwest::Error),
    #[error("redirect encoding failed")]
    Header(#[source] hyper::header::InvalidHeaderValue),
    #[error("playlist delivery failed")]
    Playlist(#[from] hls::HlsError),
}

impl std::fmt::Debug for DeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// Concrete transport dependencies, with authorization resolved by the caller.
pub(crate) struct DeliveryContext<'a> {
    streaming_client: &'a reqwest::Client,
    hls: hls::HlsContext<'a>,
}

impl<'a> DeliveryContext<'a> {
    pub(crate) fn new(streaming_client: &'a reqwest::Client, hls: hls::HlsContext<'a>) -> Self {
        Self {
            streaming_client,
            hls,
        }
    }
}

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

impl DeliveryResponse {
    pub(crate) fn meter_stream(
        &mut self,
        mut meter: crate::bandwidth::Meter,
        mut backend: crate::bandwidth::BackendMeter,
    ) {
        let mut remaining = self
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let body = std::mem::replace(&mut self.body, DeliveryBody::Empty);
        self.body = match body {
            DeliveryBody::Stream(mut stream) => {
                // Time spent between yielding a chunk and the next poll is
                // downstream backpressure. Pending polls wait on the backend.
                let mut yielded = Some(std::time::Instant::now());
                let mut downstream = std::time::Duration::ZERO;
                DeliveryBody::Stream(Box::pin(futures_util::stream::poll_fn(move |cx| {
                    use std::task::Poll;
                    if let Some(at) = yielded.take() {
                        downstream += at.elapsed();
                    }
                    let next = stream.as_mut().poll_next(cx);
                    match &next {
                        Poll::Ready(Some(Ok(bytes))) => {
                            remaining = remaining.and_then(|n| n.checked_sub(bytes.len() as u64));
                            let last = remaining == Some(0);
                            backend.observe(bytes.len(), last, std::mem::take(&mut downstream));
                            meter.observe(bytes.len(), last);
                            yielded = Some(std::time::Instant::now());
                        }
                        Poll::Ready(None) if remaining.is_none() => {
                            backend.observe(0, true, downstream);
                            meter.observe(0, true);
                        }
                        _ => {}
                    }
                    next
                })))
            }
            other => other,
        };
    }
}

/// Encode a backend-owned temporary redirect using already selected credentials.
pub(crate) fn redirect(
    request: &reqwest::Request,
    backend_token: Option<&str>,
) -> Result<DeliveryResponse, DeliveryError> {
    let mut url = request.url().clone();
    // Redirects cannot carry the upstream Authorization header. Replace any
    // existing query credential with Jellyfin's canonical query token.
    if let Some(token) = backend_token {
        let pairs = url
            .query_pairs()
            .filter(|(key, _)| {
                !crate::protocol::routes::matches_case_insensitive(
                    key,
                    crate::protocol::routes::API_KEY_QUERY_TAGS,
                )
            })
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(pairs)
            .append_pair("ApiKey", token);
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

/// Execute a resolved request without selecting or changing its backend.
/// Binary bodies are never collected; only HLS playlists are buffered.
pub(crate) async fn proxy(
    context: &DeliveryContext<'_>,
    mut request: reqwest::Request,
) -> Result<DeliveryResponse, DeliveryError> {
    let playlist_path = hls::is_playlist_path(request.url());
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
    let response = context
        .streaming_client
        .execute(request)
        .await
        .map_err(|error| DeliveryError::Transport(error.without_url()))?;

    if playlist_path || hls::is_playlist_type(response.headers()) {
        let playlist = hls::response(&context.hls, response, head).await?;
        return Ok(DeliveryResponse {
            status: StatusCode::OK,
            headers: playlist.headers,
            body: if head {
                DeliveryBody::Empty
            } else {
                DeliveryBody::Playlist(playlist.body)
            },
        });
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

    #[test]
    fn redirect_replaces_credentials_and_preserves_resource_query() {
        let request = reqwest::Client::new()
            .get("http://upstream/Videos/item/stream?api_key=old&Range=1&Static=true")
            .build()
            .unwrap();
        let response = redirect(&request, Some("backend-token")).unwrap();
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
    fn redirect_without_token_keeps_original_url() {
        let request = reqwest::Client::new()
            .get("http://upstream/Audio/item/universal?Static=true")
            .build()
            .unwrap();
        let response = redirect(&request, None).unwrap();
        assert_eq!(response.headers[header::LOCATION], request.url().as_str());
    }
}
