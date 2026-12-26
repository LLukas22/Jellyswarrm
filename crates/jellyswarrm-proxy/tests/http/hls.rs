//! Playlist references are consumed as a player would: URL authentication only.
use super::*;
use crate::config::AppConfig;
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

#[tokio::test]
async fn playlist_uri_attributes_and_reference_styles() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(0).await;
    let root = format!("/Videos/{original}");
    let token = "ApiKey=backend-token-0&Tag=a%26b&DeviceId=tv";
    let manifest = format!(
        "#EXTM3U\r\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a,b\",URI=\"{root}/audio.m3u8?{token}\"\r\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"{}/Videos/{original}/key?{token}\"\r\n\
         #EXT-X-MAP:URI=\"//{}/Videos/{original}/init.mp4?{token}\",BYTERANGE=\"4@0\"\r\n\
         #EXT-X-SESSION-DATA:DATA-ID=\"external\",URI=\"https://cdn.example/metadata.json?signature=keep\"\r\n\
         #EXTINF:4.0,\r\n  hls1/main/0.ts?Tag=a%26b&DeviceId=tv  \r\n#EXT-X-ENDLIST\r\n",
        f.upstreams[0].uri(), f.upstreams[0].address(),
    );
    Mock::given(method("GET"))
        .and(path(format!("{root}/master.m3u8")))
        .respond_with(move |request: &wiremock::Request| {
            assert_eq!(request.headers["accept-encoding"], "identity");
            for name in ["range", "if-range", "if-none-match", "if-modified-since"] {
                assert!(!request.headers.contains_key(name), "{name}");
            }
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "application/vnd.apple.mpegurl")
                .insert_header("ETag", "\"backend-version\"")
                .insert_header("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT")
                .insert_header("Accept-Ranges", "bytes")
                .set_body_bytes(manifest.as_bytes())
        })
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let response = f
        .request(
            reqwest::Method::GET,
            &format!("/Videos/{}/master.m3u8", f.items[0]),
            &f.user,
            "tv",
        )
        .header("Accept-Encoding", "gzip")
        .header("Range", "bytes=0-100")
        .header("If-Range", "\"old\"")
        .header("If-None-Match", "\"old\"")
        .header("If-Modified-Since", "Wed, 21 Oct 2015 07:28:00 GMT")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["Cache-Control"], "private, no-store");
    for name in [
        "etag",
        "last-modified",
        "accept-ranges",
        "content-range",
        "content-encoding",
    ] {
        assert!(!response.headers().contains_key(name), "{name}");
    }
    let base = response.url().clone();
    let text = response.text().await.unwrap();
    assert!(!text.contains("backend-token"));
    assert!(!text.contains(&original));
    assert!(text.contains("GROUP-ID=\"a,b\""));
    assert!(text.contains("BYTERANGE=\"4@0\""));
    assert!(text.contains("https://cdn.example/metadata.json?signature=keep"));
    assert!(text.ends_with("  \r\n#EXT-X-ENDLIST\r\n"));
    let attributes = regex::Regex::new(r#"URI="([^"]*)""#).unwrap();
    let mut references: Vec<_> = attributes
        .captures_iter(&text)
        .map(|capture| capture[1].to_string())
        .collect();
    references.push(
        text.lines()
            .find(|line| !line.starts_with('#'))
            .unwrap()
            .trim()
            .to_string(),
    );
    for reference in references {
        let url = base.join(&reference).unwrap();
        if url.host_str() == Some("cdn.example") {
            continue;
        }
        assert_eq!(url.origin(), base.origin());
        assert!(url.path().contains(&f.items[0]));
        assert!(url
            .query_pairs()
            .any(|(key, value)| key == "ApiKey" && value == f.user.fixture_token));
        assert!(url
            .query_pairs()
            .any(|(key, value)| key == "Tag" && value == "a&b"));
        let upstream_path = f
            .state
            .services
            .remove_prefix(url.path())
            .replace(&f.items[0], &original);
        let body = if url.path().ends_with(".m3u8") {
            b"#EXTM3U\n#EXT-X-ENDLIST\n".to_vec()
        } else {
            vec![0, 255, 13, 10]
        };
        Mock::given(method("GET"))
            .and(path(upstream_path))
            .and(wiremock::matchers::query_param("ApiKey", "backend-token-0"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "application/octet-stream")
                    .set_body_bytes(body.clone()),
            )
            .expect(1)
            .mount(&f.upstreams[0])
            .await;
        let response = reqwest::get(url.clone()).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{url}: {:?}",
            f.upstreams[0].received_requests().await.unwrap()
        );
        assert_eq!(response.bytes().await.unwrap().as_ref(), body);
    }
    assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
    Mock::given(method("HEAD"))
        .and(path(format!("{root}/master.m3u8")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "application/vnd.apple.mpegurl")
                .insert_header("ETag", "\"unrewritten\"")
                .insert_header("Content-Length", "1000"),
        )
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let response = f
        .request(
            reqwest::Method::HEAD,
            &format!("/Videos/{}/master.m3u8", f.items[0]),
            &f.user,
            "tv",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("etag"));
    assert_ne!(
        response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok()),
        Some("1000")
    );
    assert!(response.bytes().await.unwrap().is_empty());
}

contract_test!(
    proxied_invalid_playlists_fail_closed,
    invalid_playlists_fail_closed,
    MediaStreamingMode::Proxy
);
contract_test!(
    redirect_mode_invalid_playlists_fail_closed,
    invalid_playlists_fail_closed,
    MediaStreamingMode::Redirect
);

async fn invalid_playlists_fail_closed(mode: MediaStreamingMode) {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    f.set_streaming_mode(0, mode).await;
    let original = f.original(0).await;
    for (name, template, expected) in [
        (
            "invalid",
            ResponseTemplate::new(200).set_body_string("not a playlist"),
            StatusCode::BAD_GATEWAY,
        ),
        (
            "partial",
            ResponseTemplate::new(206).set_body_string("#EXTM3U\nbackend-token"),
            StatusCode::BAD_GATEWAY,
        ),
        (
            "cached",
            ResponseTemplate::new(304),
            StatusCode::BAD_GATEWAY,
        ),
        (
            "compressed",
            ResponseTemplate::new(200)
                .insert_header("Content-Encoding", "gzip")
                .set_body_bytes([0, 1, 2]),
            StatusCode::BAD_GATEWAY,
        ),
        (
            "error",
            ResponseTemplate::new(403).set_body_string("backend-token"),
            StatusCode::FORBIDDEN,
        ),
        (
            "oversized",
            ResponseTemplate::new(200)
                .set_body_string(format!("#EXTM3U\n{}", "x".repeat(8 * 1024 * 1024))),
            StatusCode::BAD_GATEWAY,
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/Videos/{original}/{name}.m3u8")))
            .respond_with(template)
            .expect(1)
            .mount(&f.upstreams[0])
            .await;
        let response = f
            .request(
                reqwest::Method::GET,
                &format!("/Videos/{}/{name}.m3u8", f.items[0]),
                &f.user,
                "tv",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{name}");
        assert!(!response.headers().contains_key("Location"), "{name}");
        assert!(!response.text().await.unwrap().contains("backend-token"));
    }
}

#[tokio::test]
async fn playlist_content_type_is_recognized_without_m3u8_path() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(0).await;
    for (route, mime) in [
        ("Audio/{item}/universal", "audio/x-mpegurl; charset=utf-8"),
        ("Videos/{item}/stream.mp4", "application/x-mpegurl"),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/{}", route.replace("{item}", &original))))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", mime)
                    .set_body_bytes(b"#EXTM3U\nmain.m3u8?ApiKey=backend-token-0&DeviceId=tv\n"),
            )
            .expect(1)
            .mount(&f.upstreams[0])
            .await;
        let response = f
            .request(
                reqwest::Method::GET,
                &format!("/{}", route.replace("{item}", &f.items[0])),
                &f.user,
                "tv",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let base = response.url().clone();
        let text = response.text().await.unwrap();
        assert!(!text.contains("backend-token"));
        let child = base.join(text.lines().nth(1).unwrap()).unwrap();
        assert!(child.path().contains(&f.items[0]));
        assert!(child.path().starts_with("/proxy/"));
        assert!(child
            .query_pairs()
            .any(|(key, value)| key == "ApiKey" && value == f.user.fixture_token));
    }
    assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
}

/// The backend's answer decides, not the requested protocol or the path: a
/// playlist is rewritten and a file is streamed or redirected, after one
/// upstream request either way.
#[tokio::test]
async fn universal_audio_follows_the_negotiated_representation_in_both_modes() {
    const QUERY: &str = "TranscodingProtocol=HLS&DeviceId=tv";
    let player = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for mode in [MediaStreamingMode::Proxy, MediaStreamingMode::Redirect] {
        let f = Fixture::for_scenario(Scenario::NormalServers).await;
        f.healthy().await;
        f.set_streaming_mode(0, mode).await;
        let original = f.original(0).await;
        let backend = url::Url::parse(&f.upstreams[0].uri()).unwrap();
        let proxy = url::Url::parse(&f.url).unwrap();
        let universal = format!("/Audio/{original}/universal");
        let get = || {
            player
                .get(format!("{}/Audio/{}/universal?{QUERY}", f.url, f.items[0]))
                .header("Authorization", auth(&f.user, "tv"))
        };

        Mock::given(path(&universal))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin?DeviceId=tv\"\n\
                 #EXTINF:4,\nhls1/main/0.aac?DeviceId=tv\n",
                "application/x-mpegURL",
            ))
            .expect(1)
            .mount(&f.upstreams[0])
            .await;
        let response = get().send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{mode}");
        assert_eq!(
            response.headers()["Content-Type"],
            "application/vnd.apple.mpegurl"
        );
        assert_eq!(response.headers()["Cache-Control"], "private, no-store");
        let base = response.url().clone();
        let text = response.text().await.unwrap();
        let key = text.split('"').nth(1).unwrap();
        let segment = text.lines().last().unwrap();
        for (reference, direct) in [
            (key, false),
            (segment, mode == MediaStreamingMode::Redirect),
        ] {
            let url = base.join(reference).unwrap();
            let (origin, id, token) = if direct {
                (backend.origin(), &original, "backend-token-0")
            } else {
                (proxy.origin(), &f.items[0], f.user.fixture_token.as_str())
            };
            assert_eq!(url.origin(), origin, "{mode}: {url}");
            assert!(url.path().contains(id.as_str()), "{mode}: {url}");
            let credentials: Vec<_> = url
                .query_pairs()
                .filter(|(name, _)| name == "ApiKey")
                .map(|(_, value)| value.into_owned())
                .collect();
            assert_eq!(credentials, [token], "{mode}: {url}");
        }
        f.upstreams[0].verify().await;

        f.upstreams[0].reset().await;
        Mock::given(path(&universal))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", "bytes 0-2/8")
                    .set_body_raw(vec![1, 2, 3], "audio/mpeg"),
            )
            .expect(1)
            .mount(&f.upstreams[0])
            .await;
        let response = get().header("Range", "bytes=0-2").send().await.unwrap();
        if mode == MediaStreamingMode::Redirect {
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
            assert_eq!(response.headers()["Referrer-Policy"], "no-referrer");
            assert_eq!(
                response.headers()["Location"].to_str().unwrap(),
                format!("{backend}Audio/{original}/universal?{QUERY}&ApiKey=backend-token-0")
            );
            assert!(!response.headers().contains_key("Content-Range"));
            assert!(response.bytes().await.unwrap().is_empty());
        } else {
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.headers()["Content-Range"], "bytes 0-2/8");
            assert_eq!(response.bytes().await.unwrap().as_ref(), [1, 2, 3]);
        }
        f.upstreams[0].verify().await;
        assert!(f.upstreams[1].received_requests().await.unwrap().is_empty());
    }
}

/// A backend that sends its headers but never finishes the playlist.
#[tokio::test]
async fn stalled_playlist_ends_at_the_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        while socket.read_u8().await.unwrap() != b'\n' {}
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n#EXTM3U\n")
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    let f = Fixture::with_config(AppConfig {
        timeout: 1,
        ..Default::default()
    })
    .await;
    f.healthy().await;
    sqlx::query("UPDATE servers SET url = ?1 WHERE id = 1")
        .bind(backend)
        .execute(&f.pool)
        .await
        .unwrap();
    crate::persistence::epochs::SERVERS.bump();
    let response = f
        .request(
            reqwest::Method::GET,
            &format!("/Videos/{}/main.m3u8", f.items[0]),
            &f.user,
            "tv",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(response.bytes().await.unwrap().is_empty());
    upstream.abort();
}

#[tokio::test]
async fn upstream_hls_redirects_are_neither_followed_nor_forwarded() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(0).await;
    let destination = format!("{}/unexpected", f.upstreams[1].uri());
    Mock::given(path("/unexpected"))
        .respond_with(ResponseTemplate::new(200).set_body_string("#EXTM3U\n"))
        .expect(0)
        .mount(&f.upstreams[1])
        .await;
    for (resource, code) in [("master.m3u8", 302), ("hls1/main/0.ts", 307)] {
        Mock::given(path(format!("/Videos/{original}/{resource}")))
            .respond_with(
                ResponseTemplate::new(code).insert_header("Location", destination.as_str()),
            )
            .expect(1)
            .mount(&f.upstreams[0])
            .await;
        let response = f
            .request(
                reqwest::Method::GET,
                &format!("/Videos/{}/{resource}", f.items[0]),
                &f.user,
                "tv",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(!response.headers().contains_key("Location"));
    }
    f.upstreams[1].verify().await;
}

/// Live playlist refreshes must return the new window. A range inside an HLS
/// playlist can target the same stream.mp4 endpoint as progressive playback.
#[tokio::test]
async fn redirect_live_reload_keeps_playlists_local_and_seeks_directly() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let f = Fixture::new().await;
    f.healthy().await;
    let original = f.original(0).await;
    f.set_streaming_mode(0, MediaStreamingMode::Redirect).await;
    let seq = AtomicUsize::new(0);
    Mock::given(path(format!("/Videos/{original}/live.m3u8")))
        .respond_with(move |_: &wiremock::Request| {
            let n = seq.fetch_add(1,Ordering::Relaxed);
            ResponseTemplate::new(200).set_body_raw(format!(
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:{n}\n#EXTINF:4,\n#EXT-X-BYTERANGE:4@{}\nstream.mp4?DeviceId=tv\n", n*4),
                "application/vnd.apple.mpegurl")
        }).expect(2).mount(&f.upstreams[0]).await;
    Mock::given(path(format!("/Videos/{original}/stream.mp4")))
        .and(wiremock::matchers::header("range", "bytes=4-7"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("Content-Range", "bytes 4-7/8")
                .set_body_bytes([4, 5, 6, 7]),
        )
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let playlist = format!("{}/Videos/{}/live.m3u8", f.url, f.items[0]);
    for n in 0..2 {
        let response = client
            .get(&playlist)
            .header("Authorization", auth(&f.user, "tv"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let base = response.url().clone();
        let body = response.text().await.unwrap();
        assert!(body.contains(&format!("#EXT-X-MEDIA-SEQUENCE:{n}\n")));
        assert!(body.contains(&format!("#EXT-X-BYTERANGE:4@{}\n", n * 4)));
        if n == 1 {
            let segment = base.join(body.lines().last().unwrap()).unwrap();
            assert_eq!(
                segment.origin(),
                url::Url::parse(&f.upstreams[0].uri()).unwrap().origin()
            );
            assert!(segment
                .query_pairs()
                .any(|(key, value)| key == "ApiKey" && value == "backend-token-0"));
            let response = client
                .get(segment)
                .header("Range", "bytes=4-7")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.headers()["Content-Range"], "bytes 4-7/8");
            assert_eq!(response.bytes().await.unwrap().as_ref(), [4, 5, 6, 7]);
        }
    }
}

#[tokio::test]
async fn redirect_downloads_go_direct_and_unexpected_media_is_never_relayed() {
    let f = Fixture::new().await;
    f.healthy().await;
    let original = f.original(0).await;
    f.set_streaming_mode(0, MediaStreamingMode::Redirect).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for file in ["File", "Download"] {
        let response = client
            .get(format!("{}/Items/{}/{file}", f.url, f.items[0]))
            .header("Authorization", auth(&f.user, "tv"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let location: url::Url = response.headers()["Location"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(location.path(), format!("/Items/{original}/{file}"));
        assert_eq!(
            location.origin(),
            url::Url::parse(&f.upstreams[0].uri()).unwrap().origin()
        );
        assert!(location
            .query_pairs()
            .any(|(key, value)| key == "ApiKey" && value == "backend-token-0"));
        assert!(response.bytes().await.unwrap().is_empty());
    }
    f.no_upstream_requests().await;
    Mock::given(path(format!("/Audio/{original}/universal")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1, 2, 3], "audio/mpeg"))
        .expect(1)
        .mount(&f.upstreams[0])
        .await;
    let response = client
        .get(format!(
            "{}/Audio/{}/universal?TranscodingProtocol=hls",
            f.url, f.items[0]
        ))
        .header("Authorization", auth(&f.user, "tv"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    let location: url::Url = response.headers()["Location"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(location.path(), format!("/Audio/{original}/universal"));
    assert!(response.bytes().await.unwrap().is_empty());
    for (resource, mime) in [
        ("key.bin", "video/mp4"),
        ("unknown", "application/octet-stream"),
    ] {
        Mock::given(path(format!("/Videos/{original}/{resource}")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1, 2, 3], mime))
            .mount(&f.upstreams[0])
            .await;
        let response = client
            .get(format!("{}/Videos/{}/{resource}", f.url, f.items[0]))
            .header("Authorization", auth(&f.user, "tv"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.bytes().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn short_playlist_negotiates_gzip_on_the_wire() {
    use std::io::Read;
    let f = Fixture::new().await;
    f.healthy().await;
    let original = f.original(0).await;
    const PLAYLIST: &str = "#EXTM3U\n#EXT-X-ENDLIST\n";
    Mock::given(path(format!("/Videos/{original}/master.m3u8")))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(PLAYLIST, "application/vnd.apple.mpegurl"),
        )
        .mount(&f.upstreams[0])
        .await;
    let client = reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .build()
        .unwrap();
    for (accept, compressed) in [
        ("gzip", true),
        ("br, gzip;q=0.5", true),
        ("x-gzip", true),
        ("*", true),
        ("*;q=0.7", true),
        ("gzip;q=0", false),
        ("gzip;q=0, *", false),
        ("*, x-gzip;q=0", false),
        ("*;q=0", false),
        ("br, deflate", false),
        ("identity", false),
        ("", false),
    ] {
        let mut request = client
            .get(format!("{}/Videos/{}/master.m3u8", f.url, f.items[0]))
            .header("Authorization", auth(&f.user, "tv"));
        if !accept.is_empty() {
            request = request.header("Accept-Encoding", accept);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let encoding = response
            .headers()
            .get("Content-Encoding")
            .map(|v| v.to_str().unwrap());
        assert_eq!(encoding, compressed.then_some("gzip"), "{accept}");
        let bytes = response.bytes().await.unwrap();
        if compressed {
            let mut decoded = String::new();
            flate2::read::GzDecoder::new(bytes.as_ref())
                .read_to_string(&mut decoded)
                .unwrap();
            assert_eq!(decoded, PLAYLIST);
        } else {
            assert_eq!(bytes.as_ref(), PLAYLIST.as_bytes());
        }
    }
}
