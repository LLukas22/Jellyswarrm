//! Only playlists are buffered; media segments retain the streaming byte path.
//!
//! Every playlist reference is rewritten by role. Playlists, keys and other
//! control resources always point back at the proxy. Media segments and
//! initialization maps point back at the proxy too, unless the caller allowed
//! direct backend links (Redirect mode). Then they go straight to the selected
//! backend, so heavy traffic bypasses the proxy without any HTTP redirect.
use futures_util::StreamExt;
use hyper::StatusCode;
use std::{sync::LazyLock, time::Duration};

use crate::{
    servers::Server,
    translation::url_processor::{HlsLink, UrlProcessor},
    upstream::{
        delivery::{DeliveryBody, DeliveryResponse},
        headers::{mime_type, remove_hop_by_hop_headers},
    },
};

#[derive(thiserror::Error)]
pub(crate) enum HlsError {
    #[error("unexpected playlist response status")]
    Status(StatusCode),
    #[error("invalid upstream playlist")]
    InvalidPayload(&'static str),
    #[error("playlist transport failed")]
    Transport(#[source] reqwest::Error),
    #[error("playlist decoding failed")]
    Encoding(#[source] std::string::FromUtf8Error),
    #[error("playlist deadline exceeded")]
    Deadline(#[source] tokio::time::error::Elapsed),
    #[error("playlist URL translation failed")]
    Translation(#[source] anyhow::Error),
}

crate::domain::debug_as_display!(HlsError);

/// Already-authorized dependencies for rewriting a selected backend's playlist.
/// The caller resolves the server, credential and viewer; transport never looks
/// up authorization or selects a playback session.
pub(crate) struct HlsContext<'a> {
    urls: &'a UrlProcessor,
    server: &'a Server,
    proxy_api_key: Option<&'a str>,
    viewer: Option<&'a str>,
    timeout: Duration,
    media: HlsLink<'a>,
}

impl<'a> HlsContext<'a> {
    pub(crate) fn new(
        urls: &'a UrlProcessor,
        server: &'a Server,
        proxy_api_key: Option<&'a str>,
        viewer: Option<&'a str>,
        timeout_seconds: u64,
    ) -> Self {
        Self {
            urls,
            server,
            proxy_api_key,
            viewer,
            timeout: Duration::from_secs(timeout_seconds.clamp(1, 300)),
            media: HlsLink::Proxy,
        }
    }

    pub(crate) fn direct_media(mut self, backend_token: Option<&'a str>) -> Self {
        self.media = HlsLink::Direct { backend_token };
        self
    }

    async fn translate(
        &self,
        playlist: &url::Url,
        reference: &str,
        link: HlsLink<'_>,
    ) -> Result<String, HlsError> {
        self.urls
            .server_to_client_hls_url(
                reference,
                playlist,
                self.server,
                self.proxy_api_key,
                link,
                self.viewer,
            )
            .await
            .map_err(HlsError::Translation)
    }
}

const MAX_PLAYLIST_BYTES: usize = 8 * 1024 * 1024;
// Consume every quoted attribute, so a comma/URI= inside another quoted value
// cannot be mistaken for a new attribute.
static QUOTED_ATTRIBUTE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#"(?:^|[:,])\s*([A-Z0-9-]+)="([^"]*)""#).unwrap());

pub(crate) fn is_playlist_type(headers: &hyper::HeaderMap) -> bool {
    mime_type(headers).is_some_and(|mime| {
        matches!(
            mime.as_str(),
            "application/vnd.apple.mpegurl"
                | "application/x-mpegurl"
                | "audio/mpegurl"
                | "audio/x-mpegurl"
        )
    })
}

/// Validate and rewrite a complete playlist into the response a player receives.
pub(crate) async fn response(
    context: &HlsContext<'_>,
    upstream: reqwest::Response,
    head: bool,
) -> Result<DeliveryResponse, HlsError> {
    // Do not leak partial, cached, compressed, or error-page playlist bodies.
    if upstream.status() != StatusCode::OK {
        return Err(HlsError::Status(upstream.status()));
    }
    if upstream
        .headers()
        .get(hyper::header::CONTENT_ENCODING)
        .is_some_and(|value| value != "identity")
    {
        return Err(HlsError::InvalidPayload("compressed HLS playlist"));
    }
    let playlist = upstream.url().clone();
    let mut headers = upstream.headers().clone();
    remove_hop_by_hop_headers(&mut headers);
    for header in [
        "content-length",
        "content-encoding",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
        "content-md5",
        "digest",
    ] {
        headers.remove(header);
    }
    headers.insert(
        hyper::header::CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("private, no-store"),
    );
    // Apple §10.4: one canonical type, whichever alias the backend used.
    headers.insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/vnd.apple.mpegurl"),
    );
    let body = if head {
        DeliveryBody::Empty
    } else {
        let text = tokio::time::timeout(context.timeout, async {
            let mut bytes = Vec::new();
            let mut stream = upstream.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|error| HlsError::Transport(error.without_url()))?;
                if chunk.len() > MAX_PLAYLIST_BYTES.saturating_sub(bytes.len()) {
                    return Err(HlsError::InvalidPayload(
                        "HLS playlist exceeds buffer limit",
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            String::from_utf8(bytes).map_err(HlsError::Encoding)
        })
        .await
        .map_err(HlsError::Deadline)??;
        DeliveryBody::Playlist(rewrite(context, &playlist, &text).await?)
    };
    Ok(DeliveryResponse {
        status: StatusCode::OK,
        headers,
        body,
    })
}

async fn rewrite(
    context: &HlsContext<'_>,
    playlist: &url::Url,
    text: &str,
) -> Result<String, HlsError> {
    if !text.trim_start_matches('\u{feff}').starts_with("#EXTM3U") {
        return Err(HlsError::InvalidPayload("invalid HLS playlist signature"));
    }
    let mut output = String::with_capacity(text.len());
    // A URI line after EXT-X-STREAM-INF names a variant playlist, otherwise a
    // media segment. Tags and comments in between do not change that.
    let mut variant_pending = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT") {
            let tag = trimmed.split(':').next().unwrap_or(trimmed);
            if tag == "#EXT-X-STREAM-INF" {
                variant_pending = true;
            }
            let link = match tag {
                "#EXT-X-MAP" | "#EXT-X-PART" | "#EXT-X-PRELOAD-HINT" => context.media,
                _ => HlsLink::Proxy,
            };
            let mut end = 0;
            for attribute in QUOTED_ATTRIBUTE.captures_iter(line) {
                if &attribute[1] != "URI" {
                    continue;
                }
                let uri = attribute.get(2).expect("quoted attribute value");
                output.push_str(&line[end..uri.start()]);
                output.push_str(&context.translate(playlist, uri.as_str(), link).await?);
                end = uri.end();
            }
            output.push_str(&line[end..]);
        } else if trimmed.is_empty() || trimmed.starts_with('#') {
            output.push_str(line);
        } else {
            let link = if std::mem::take(&mut variant_pending) {
                HlsLink::Proxy
            } else {
                context.media
            };
            let start = line.len() - line.trim_start().len();
            output.push_str(&line[..start]);
            output.push_str(&context.translate(playlist, trimmed, link).await?);
            output.push_str(&line[start + trimmed.len()..]);
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::{
        auth::service::UserAuthorizationService,
        config::{AppConfig, MediaStreamingMode},
        libraries::service::VirtualLibraryService,
        media::storage::MediaStorageService,
        persistence::MIGRATOR,
        playback::PlaybackRegistry,
        servers::storage::ServerStorageService,
    };

    async fn dependencies() -> (UrlProcessor, Server) {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let servers = ServerStorageService::new(pool.clone());
        let id = servers
            .add_server(
                "Backend",
                "http://backend.example/base",
                1,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let server = servers.get_server_by_id(id).await.unwrap().unwrap();
        let media = MediaStorageService::new(pool.clone());
        let libraries = VirtualLibraryService::new(pool.clone(), servers, media.clone());
        let processor = UrlProcessor::new(
            Arc::new(media),
            Arc::new(libraries),
            Arc::new(PlaybackRegistry::new()),
            Arc::new(UserAuthorizationService::new(pool)),
            crate::config::SettingsView::new(Arc::new(tokio::sync::RwLock::new(
                AppConfig::default(),
            ))),
        );
        (processor, server)
    }

    #[tokio::test]
    async fn explicit_context_rewrites_uri_attributes_without_authorization_lookup() {
        let (processor, server) = dependencies().await;
        // Deliberately not a stored authorization token: transport uses only
        // the already-resolved caller identity and credential supplied here.
        let context = HlsContext::new(&processor, &server, Some("proxy-token"), Some("viewer"), 5);
        let playlist = "http://backend.example/base/hls/master.m3u8"
            .parse()
            .unwrap();
        let input = concat!(
            "#EXTM3U\r\n",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"key?value=a%2Fb\"\r\n",
            "#EXT-X-MEDIA:NAME=\"text,URI=not-a-reference\",URI=\"child.m3u8\"\r\n",
            "  segment.ts?value=x%20y  \r\n",
            "https://external.example/segment.ts?api_key=external\n",
        );
        let output = rewrite(&context, &playlist, input).await.unwrap();
        assert!(output.contains("URI=\"/hls/key?value=a%2Fb&ApiKey=proxy-token\"\r\n"));
        assert!(output.contains(
            "NAME=\"text,URI=not-a-reference\",URI=\"/hls/child.m3u8?ApiKey=proxy-token\""
        ));
        assert!(output.contains("  /hls/segment.ts?value=x+y&ApiKey=proxy-token  \r\n"));
        assert!(output.ends_with("https://external.example/segment.ts?api_key=external\n"));
    }

    #[tokio::test]
    async fn direct_media_links_bypass_the_proxy_only_for_media_roles() {
        let (processor, mut server) = dependencies().await;
        server.url = crate::servers::url::ServerUrl::parse("https://backend.example/base").unwrap();
        server.media_streaming_mode = MediaStreamingMode::Redirect;
        let context = HlsContext::new(&processor, &server, Some("proxy-token"), Some("viewer"), 5)
            .direct_media(Some("backend-token"));
        let playlist = "https://backend.example/base/Videos/item/main.m3u8?api_key=old"
            .parse()
            .unwrap();
        let input = concat!(
            "#EXTM3U\n",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n",
            "#EXT-X-MAP:URI=\"hls1/main/-1.mp4?x=1&sig=a%2fb\",BYTERANGE=\"4@0\"\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",URI=\"audio.m3u8\"\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=1\n",
            "# comment between tag and URI\n",
            "variant/hls1/main/0.ts\n",
            "#EXTINF:4.0,\n",
            "  hls1/main/0.ts?Tag=a%26b&Signature=x%20y  \r\n",
            "#EXT-X-PART:DURATION=1,URI=\"hls1/main/1.0.mp4?sig=part\"\n",
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"hls1/main/1.1.mp4?sig=hint\"\n",
            "#EXT-X-RENDITION-REPORT:URI=\"other.m3u8\"\n",
            "#EXTINF:4.0,\n",
            "https://cdn.example/segment.ts?signature=a%2Fb\n",
            "#EXTINF:4.0,\n",
            "next.m3u8\n",
        );
        let output = rewrite(&context, &playlist, input).await.unwrap();
        assert!(output.contains("x%20y  \r\n"), "line endings preserved");
        let lines = output.lines().collect::<Vec<_>>();
        let direct = "https://backend.example/base/Videos/item";
        // Control references stay on the proxy.
        assert_eq!(
            lines[1],
            "#EXT-X-KEY:METHOD=AES-128,URI=\"/Videos/item/key.bin?ApiKey=proxy-token\""
        );
        assert!(lines[3].ends_with("URI=\"/Videos/item/audio.m3u8?ApiKey=proxy-token\""));
        assert_eq!(
            lines[6],
            "/Videos/item/variant/hls1/main/0.ts?ApiKey=proxy-token"
        );
        assert!(lines[11].ends_with("URI=\"/Videos/item/other.m3u8?ApiKey=proxy-token\""));
        assert_eq!(lines[15], "/Videos/item/next.m3u8?ApiKey=proxy-token");
        // Media goes straight to the backend with its original signature.
        assert_eq!(
            lines[2],
            format!("#EXT-X-MAP:URI=\"{direct}/hls1/main/-1.mp4?x=1&sig=a%2fb\",BYTERANGE=\"4@0\"")
        );
        assert_eq!(
            lines[8],
            format!("  {direct}/hls1/main/0.ts?Tag=a%26b&Signature=x%20y  ")
        );
        assert!(lines[9].contains(&format!("URI=\"{direct}/hls1/main/1.0.mp4?sig=part\"")));
        assert!(lines[10].contains(&format!("URI=\"{direct}/hls1/main/1.1.mp4?sig=hint\"")));
        // External, out-of-prefix, userinfo and non-media references never
        // receive the backend credential.
        assert_eq!(lines[13], "https://cdn.example/segment.ts?signature=a%2Fb");
        for path in [
            "hls1/main/key.bin?sig=x",
            "hls1/main/bad%2Fname.mp4",
            "hls1/main/",
            "hls1//segment.ts",
            "/base/Audio/item/universal",
            "/base/LiveTv/LiveStreamFiles/live/stream.ts",
            "https://backend.example/base2/Videos/item/hls1/main/0.ts?sig=x",
            "https://user@backend.example/base/Videos/item/hls1/main/0.ts?sig=x",
            "/base/System/Info",
        ] {
            assert!(
                context
                    .translate(&playlist, path, context.media)
                    .await
                    .is_err(),
                "{path}"
            );
        }
        let audio = context
            .translate(
                &playlist,
                "/base/Audio/item/hls1/main/part-01.opus?ApiKey=stale&tag=a%20b",
                context.media,
            )
            .await
            .unwrap();
        assert_eq!(audio, "https://backend.example/base/Audio/item/hls1/main/part-01.opus?tag=a%20b&ApiKey=backend-token");
        let ranges = rewrite(
            &context,
            &playlist,
            "#EXTM3U\n#EXT-X-BYTERANGE:256@0\nstream.mp4?token=private\n",
        )
        .await
        .unwrap();
        assert_eq!(
            ranges.lines().last().unwrap(),
            "https://backend.example/base/Videos/item/stream.mp4?ApiKey=backend-token"
        );

        server.media_streaming_mode = MediaStreamingMode::Proxy;
        let proxied = HlsContext::new(&processor, &server, Some("proxy-token"), None, 5);
        let output = rewrite(&proxied, &playlist, input).await.unwrap();
        assert!(!output.contains("backend-token"));
        assert!(output.contains(
            "\n  /Videos/item/hls1/main/0.ts?Tag=a%26b&Signature=x+y&ApiKey=proxy-token  \r\n"
        ));
    }

    #[tokio::test]
    async fn proxied_links_translate_every_query_field_once() {
        let (processor, server) = dependencies().await;
        let playlist = "http://backend.example/base/Videos/item/main.m3u8"
            .parse()
            .unwrap();
        let source = "0123456789abcdef0123456789abcdef";
        let reference = format!(
            "next.m3u8?api_key=old&Token=old&MediaSourceId={source}&LiveStreamId=live&Tag=a%26b&Tag=2"
        );
        let link = async |key, viewer| {
            let context = HlsContext::new(&processor, &server, key, viewer, 5);
            let link = context.translate(&playlist, &reference, HlsLink::Proxy);
            let url = url::Url::parse("http://proxy.example").unwrap();
            let url = url.join(&link.await.unwrap()).unwrap();
            assert_eq!(url.path(), "/Videos/item/next.m3u8");
            url.query_pairs().into_owned().collect::<Vec<_>>()
        };
        let named = link(Some("proxy-token"), Some("viewer")).await;
        let names: Vec<_> = named.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            ["api_key", "MediaSourceId", "LiveStreamId", "Tag", "Tag"]
        );
        assert_eq!(named[0].1, "proxy-token");
        assert_ne!(named[1].1, source);
        assert_ne!(named[2].1, "live");
        assert_eq!((&*named[3].1, &*named[4].1), ("a&b", "2"));
        // The same references resolve to the same proxy identities, and an
        // unidentified caller gets neither a credential nor a live alias.
        assert_eq!(link(Some("proxy-token"), Some("viewer")).await, named);
        let anonymous = link(None, None).await;
        assert_eq!(anonymous, [&named[1..2], &named[3..]].concat());
    }

    #[tokio::test]
    async fn explicit_context_bounds_timeout_and_rejects_non_playlists() {
        let (processor, server) = dependencies().await;
        for (configured, bounded) in [(0, 1), (5, 5), (u64::MAX, 300)] {
            let context = HlsContext::new(&processor, &server, None, None, configured);
            assert_eq!(context.timeout, Duration::from_secs(bounded));
            assert!(matches!(
                rewrite(&context, &server.url, "not a playlist").await,
                Err(HlsError::InvalidPayload("invalid HLS playlist signature"))
            ));
        }
    }
}
