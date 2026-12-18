//! Redirect or stream media from a selected backend.
//!
//! Only progressive media is ever redirected. Apple's HLS authoring
//! specification (§8.18) forbids redirects for HLS media requests, so playlists
//! and every other HLS resource are answered with a 200/206 from here.

use std::{io, io::Write, pin::Pin};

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
    /// A playlist already encoded for the client, e.g. gzip.
    Encoded(Bytes),
}

pub(crate) struct DeliveryResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: DeliveryBody,
}

/// How a Redirect-mode server delivers a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaResource {
    /// A whole progressive file or stream: a 307 to the backend is allowed.
    Progressive,
    /// A playlist, segment, subtitle, key or other HLS-reachable resource,
    /// or a response that may turn out to be a playlist: never redirected.
    Hls,
}

pub(crate) const HLS_MARKER: &str = "_jellyswarrm_hls";

impl MediaResource {
    /// This hint can only disable a redirect. Never forward it upstream.
    pub(crate) fn take_from(url: &mut url::Url) -> Self {
        if url.query_pairs().any(|(name, _)| name == HLS_MARKER) {
            let query = url
                .query()
                .unwrap_or_default()
                .split('&')
                .filter(|field| {
                    !url::form_urlencoded::parse(field.as_bytes()).any(|(key, _)| key == HLS_MARKER)
                })
                .collect::<Vec<_>>()
                .join("&");
            url.set_query((!query.is_empty()).then_some(&query));
            return Self::Hls;
        }
        Self::of(url)
    }

    /// Classify a backend-bound request URL. Unknown shapes count as HLS so
    /// that nothing a playlist can reference is ever answered with a 3xx.
    pub(crate) fn of(url: &url::Url) -> Self {
        if hls::is_playlist_path(url) {
            return Self::Hls;
        }
        let segments = url.path_segments().into_iter().flatten();
        // Ignore a configured backend path prefix: only the API path counts.
        let api = segments
            .skip_while(|segment| {
                !["Videos", "Audio", "LiveTv"]
                    .iter()
                    .any(|tag| segment.eq_ignore_ascii_case(tag))
            })
            .collect::<Vec<_>>();
        // Segments, and side files a playlist may reference (subtitles are
        // served as `.../Subtitles/<n>/<ticks>/Stream.vtt`).
        if api.iter().any(|segment| {
            ["hls", "hls1", "Subtitles", "Attachments"]
                .iter()
                .any(|tag| segment.eq_ignore_ascii_case(tag))
        }) {
            return Self::Hls;
        }
        let stem = api.last().map(|last| {
            last.split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase()
        });
        match stem.as_deref() {
            Some("stream") => Self::Progressive,
            // Jellyfin answers universal audio with a master playlist when the
            // client asked for HLS transcoding.
            Some("universal") if !requests_hls(url) => Self::Progressive,
            _ => Self::Hls,
        }
    }
}

fn requests_hls(url: &url::Url) -> bool {
    url.query_pairs().any(|(key, value)| {
        key.eq_ignore_ascii_case("TranscodingProtocol") && value.eq_ignore_ascii_case("hls")
    })
}

/// Give a backend URL the backend credential as Jellyfin's canonical query
/// token, replacing any other query credential. Clients following a redirect
/// cannot attach the upstream Authorization header.
pub(super) fn with_backend_credential(url: &mut url::Url, token: &str) {
    // Filter by decoded name, but keep the exact bytes of all other fields.
    let mut pairs = url
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|field| !field.is_empty())
        .filter(|field| {
            !url::form_urlencoded::parse(field.as_bytes()).any(|(key, _)| {
                matches!(
                    key.to_ascii_lowercase().as_str(),
                    "token" | "access_token" | "x-emby-token" | "x-mediabrowser-token"
                ) || crate::protocol::routes::matches_case_insensitive(
                    &key,
                    crate::protocol::routes::API_KEY_QUERY_TAGS,
                )
            })
        })
        .collect::<Vec<_>>()
        .join("&");
    if !pairs.is_empty() {
        pairs.push('&');
    }
    pairs.push_str(
        &url::form_urlencoded::Serializer::new(String::new())
            .append_pair("ApiKey", token)
            .finish(),
    );
    url.set_query(Some(&pairs));
}

/// Encode a backend-owned temporary redirect using already selected credentials.
/// Used for progressive playback and file downloads, never playlist links.
pub(crate) fn redirect(
    request: &reqwest::Request,
    backend_token: Option<&str>,
) -> Result<DeliveryResponse, DeliveryError> {
    redirect_url(request.url().clone(), backend_token)
}

pub(crate) fn redirect_url(
    mut url: url::Url,
    backend_token: Option<&str>,
) -> Result<DeliveryResponse, DeliveryError> {
    if let Some(token) = backend_token {
        with_backend_credential(&mut url, token);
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
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let mime = value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            mime.starts_with("audio/") || mime.starts_with("video/") || mime == "application/mp4"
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

    if response.status().is_redirection() && response.status() != StatusCode::NOT_MODIFIED {
        return Err(hls::HlsError::InvalidPayload("unexpected upstream media redirect").into());
    }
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

/// Apple's HLS authoring specification (§10.1) requires gzip for playlists.
/// Compress a rewritten playlist when the client accepts gzip. Media bytes
/// are never touched.
pub(crate) fn negotiate_encoding(
    mut response: DeliveryResponse,
    request_headers: &HeaderMap,
) -> DeliveryResponse {
    let DeliveryBody::Playlist(text) = &response.body else {
        return response;
    };
    if !accepts_gzip(request_headers) {
        return response;
    }
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(text.len() / 4),
        flate2::Compression::default(),
    );
    let Ok(encoded) = encoder
        .write_all(text.as_bytes())
        .and_then(|()| encoder.finish())
    else {
        return response;
    };
    response.headers.insert(
        header::CONTENT_ENCODING,
        header::HeaderValue::from_static("gzip"),
    );
    response.headers.remove(header::CONTENT_LENGTH);
    response.body = DeliveryBody::Encoded(Bytes::from(encoded));
    response
}

/// RFC 9110 content negotiation for gzip: an explicit `gzip` (or `x-gzip`)
/// entry wins over `*`; `q=0` refuses it.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let (mut gzip, mut any) = (None, None);
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else { continue };
        for entry in value.split(',') {
            let mut parts = entry.split(';');
            let coding = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
            let quality = parts
                .find_map(|parameter| {
                    let (name, value) = parameter.split_once('=')?;
                    name.trim()
                        .eq_ignore_ascii_case("q")
                        .then(|| value.trim().parse::<f32>().ok())?
                })
                .unwrap_or(1.0);
            match coding.as_str() {
                "gzip" | "x-gzip" => gzip = Some(quality),
                "*" => any = Some(quality),
                _ => {}
            }
        }
    }
    gzip.or(any).is_some_and(|quality| quality > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> url::Url {
        value.parse().unwrap()
    }

    #[test]
    fn only_progressive_media_may_redirect() {
        for progressive in [
            "http://backend/Videos/item/stream",
            "http://backend/Videos/item/stream.mkv?Static=true",
            "http://backend/videos/item/STREAM.webm",
            "http://backend/base/hls1/Audio/item/stream.flac",
            "http://backend/Audio/item/universal?Container=flac",
            "http://backend/Audio/item/universal?TranscodingProtocol=http",
            "http://backend/LiveTv/LiveRecordings/rec/stream",
            "http://backend/LiveTv/LiveStreamFiles/live/stream.ts",
        ] {
            assert_eq!(
                MediaResource::of(&url(progressive)),
                MediaResource::Progressive,
                "{progressive}"
            );
        }
        for hls in [
            "http://backend/Videos/item/master.m3u8",
            "http://backend/Videos/item/main.M3U8?x=1",
            "http://backend/Videos/item/hls1/main/0.ts",
            "http://backend/Videos/item/hls1/main/-1.mp4",
            "http://backend/Videos/item/hls/playlist/stream.ts",
            "http://backend/Audio/item/hls1/main/0.aac",
            "http://backend/Audio/item/universal?transcodingprotocol=HLS",
            "http://backend/Videos/item/source/Subtitles/2/0/Stream.vtt",
            "http://backend/Videos/item/source/Subtitles/2/subtitles.m3u8",
            "http://backend/Videos/item/source/Attachments/1",
            "http://backend/LiveTv/LiveStreamFiles/live/stream.m3u8",
        ] {
            assert_eq!(MediaResource::of(&url(hls)), MediaResource::Hls, "{hls}");
        }
    }

    fn playlist_response(body: &str) -> DeliveryResponse {
        DeliveryResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: DeliveryBody::Playlist(body.into()),
        }
    }

    fn accept(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, value.parse().unwrap());
        headers
    }

    #[test]
    fn playlists_are_gzipped_only_when_accepted() {
        use std::io::Read;
        let playlist = format!("#EXTM3U\n{}", "#EXTINF:4.0,\nhls1/main/0.ts\n".repeat(32));
        for (accept_encoding, gzip) in [
            ("gzip", true),
            ("br, gzip;q=0.5", true),
            ("x-gzip", true),
            ("*", true),
            ("gzip;q=0", false),
            ("gzip;q=0, *", false),
            ("*;q=0", false),
            ("br, deflate", false),
            ("identity", false),
        ] {
            let response =
                negotiate_encoding(playlist_response(&playlist), &accept(accept_encoding));
            match response.body {
                DeliveryBody::Encoded(bytes) => {
                    assert!(gzip, "{accept_encoding}");
                    assert_eq!(response.headers[header::CONTENT_ENCODING], "gzip");
                    let mut decoded = String::new();
                    flate2::read::GzDecoder::new(bytes.as_ref())
                        .read_to_string(&mut decoded)
                        .unwrap();
                    assert_eq!(decoded, playlist);
                }
                DeliveryBody::Playlist(text) => {
                    assert!(!gzip, "{accept_encoding}");
                    assert_eq!(text, playlist);
                    assert!(!response.headers.contains_key(header::CONTENT_ENCODING));
                }
                _ => panic!("unexpected body"),
            }
        }
        // No header at all means no negotiation.
        assert!(matches!(
            negotiate_encoding(playlist_response(&playlist), &HeaderMap::new()).body,
            DeliveryBody::Playlist(_)
        ));
        // Small master playlists have the same delivery requirements.
        assert!(matches!(
            negotiate_encoding(playlist_response("#EXTM3U\n"), &accept("gzip")).body,
            DeliveryBody::Encoded(_)
        ));
    }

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
    fn credential_replacement_preserves_opaque_query_fields() {
        let mut target = url("https://example.test/stream?x=a%20b&x=%2f&flag&Api%4Bey=stale");
        with_backend_credential(&mut target, "new&token");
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
        let response = redirect(&request, None).unwrap();
        assert_eq!(response.headers[header::LOCATION], request.url().as_str());
    }
}
