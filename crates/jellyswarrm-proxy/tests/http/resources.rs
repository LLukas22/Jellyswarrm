//! Media bytes are contracts too: resource ownership, range requests, response
//! headers and bytes must survive, without leaking a proxy key upstream.
use super::*;
use wiremock::{
    matchers::{header, method, path},
    Mock, ResponseTemplate,
};

macro_rules! contracts {
    ($($name:ident: $route:literal;)+) => {
        pub(super) const ROUTES: &[&str] = &[$($route),+];
        $(contract_test!($name, resource_contract, $route);)+
    };
}
contracts! {
    video_direct: "/Videos/{item}/stream.mp4";
    video_matroska: "/Videos/{item}/stream.mkv";
    video_stream: "/Videos/{item}/stream";
    video_master: "/Videos/{item}/master.m3u8";
    video_variant: "/Videos/{item}/main.m3u8";
    video_hls_segment: "/Videos/{item}/hls1/main/0.ts";
    audio_universal: "/Audio/{item}/universal";
    audio_stream: "/Audio/{item}/stream";
    audio_mp3: "/Audio/{item}/stream.mp3";
    audio_master: "/Audio/{item}/master.m3u8";
    audio_variant: "/Audio/{item}/main.m3u8";
    legacy_audio_segment: "/Audio/{item}/hls/playlist/stream.mp3";
    audio_segment: "/Audio/{item}/hls1/main/0.ts";
    subtitle: "/Videos/{item}/{item}/Subtitles/2/Stream.vtt";
    attachment: "/Videos/{item}/{item}/Attachments/0";
    trickplay_manifest: "/Videos/{item}/Trickplay/320/tiles.m3u8";
    trickplay_tile: "/Videos/{item}/Trickplay/320/0.jpg";
    artwork: "/Items/{item}/Images/Primary";
    chapter_artwork: "/Items/{item}/Images/Chapter/0";
    download: "/Items/{item}/Download";
    fallback_font: "/FallbackFont/Fonts/Noto.ttf";
}
async fn resource_contract(route: &str) {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let owner = usize::from(route.contains("{item}"));
    let original = f.original(owner).await;
    let upstream_path = route.replace("{item}", &original);
    let playlist = route.ends_with(".m3u8") && !route.contains("Trickplay");
    let body = if playlist {
        b"#EXTM3U\n#EXT-X-ENDLIST\n".to_vec()
    } else {
        vec![0, 255, 13, 10]
    };
    let mock = Mock::given(method("GET")).and(path(&upstream_path));
    let mock = if playlist {
        mock.respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "application/vnd.apple.mpegurl")
                .set_body_bytes(body.clone()),
        )
    } else {
        mock.and(header("range", "bytes=2-5")).respond_with(
            ResponseTemplate::new(206)
                .insert_header("Content-Type", "application/octet-stream")
                .insert_header("Content-Range", "bytes 2-5/8")
                .insert_header("Accept-Ranges", "bytes")
                .set_body_bytes([0, 255, 13, 10]),
        )
    };
    mock.expect(1).mount(&f.upstreams[owner]).await;
    let response = f
        .request(
            reqwest::Method::GET,
            &route.replace("{item}", &f.items[owner]),
            &f.user,
            "tv",
        )
        .header("Range", "bytes=2-5")
        .header("Accept-Encoding", "gzip, br, zstd, future-encoding")
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        if playlist {
            StatusCode::OK
        } else {
            StatusCode::PARTIAL_CONTENT
        },
        "{route}"
    );
    if playlist {
        assert!(!response.headers().contains_key("Content-Range"));
    } else {
        assert_eq!(response.headers()["Content-Range"], "bytes 2-5/8");
    }
    assert_eq!(response.bytes().await.unwrap().as_ref(), body);
    assert!(
        f.upstreams[1 - owner]
            .received_requests()
            .await
            .unwrap()
            .is_empty(),
        "{route}"
    );
    let requests = f.upstreams[owner].received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let encoding = requests[0].headers["accept-encoding"].to_str().unwrap();
    if route.contains("/Images/")
        || route.contains("/Trickplay/")
        || route.starts_with("/FallbackFont/")
    {
        // Buffered resources use the API client's decoders; media streams
        // retain identity encoding so byte ranges and framing stay intact.
        let encodings: Vec<_> = encoding.split(',').map(str::trim).collect();
        assert!(encodings.contains(&"gzip"));
        assert!(encodings.contains(&"zstd"));
        assert!(!encodings.contains(&"future-encoding"));
    } else {
        assert_eq!(encoding, "identity");
    }
    if playlist {
        assert!(!requests[0].headers.contains_key("range"));
    }
    let headers = format!("{:?}", requests[0].headers);
    assert!(headers.contains(&format!("backend-token-{owner}")));
    assert!(!headers.contains(&f.user.fixture_token));
}

/// Proxied media keeps the backend's status and validators, and responses that
/// have no body stay empty.
#[tokio::test]
async fn proxied_media_preserves_head_validators_and_range_errors() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(0).await;
    for route in ["Videos/{item}/stream.mp4", "Items/{item}/Download"] {
        for (verb, request_header, status, response_header) in [
            (
                "HEAD",
                ("range", "bytes=0-"),
                206,
                ("content-range", "bytes 0-7/8"),
            ),
            ("HEAD", ("accept", "*/*"), 200, ("content-length", "8")),
            ("GET", ("if-none-match", "\"v1\""), 304, ("etag", "\"v1\"")),
            (
                "GET",
                ("range", "bytes=9-"),
                416,
                ("content-range", "bytes */8"),
            ),
        ] {
            Mock::given(method(verb))
                .and(path(format!("/{}", route.replace("{item}", &original))))
                .and(header(request_header.0, request_header.1))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Connection", "x-hop")
                        .insert_header("x-hop", "backend connection")
                        .insert_header(response_header.0, response_header.1),
                )
                .expect(1)
                .mount(&f.upstreams[0])
                .await;
            let response = f
                .request(
                    verb.parse().unwrap(),
                    &format!("/{}", route.replace("{item}", &f.items[0])),
                    &f.user,
                    "tv",
                )
                .header(request_header.0, request_header.1)
                .send()
                .await
                .unwrap();
            let case = format!("{verb} {route} {request_header:?}");
            assert_eq!(response.status().as_u16(), status, "{case}");
            assert_eq!(
                response.headers()[response_header.0],
                response_header.1,
                "{case}"
            );
            assert!(!response.headers().contains_key("x-hop"), "{case}");
            assert!(response.bytes().await.unwrap().is_empty(), "{case}");
            f.upstreams[0].verify().await;
            f.upstreams[0].reset().await;
        }
    }
}

/// Redirect mode sends players to the backend for progressive media and refuses stale segments.
#[tokio::test]
async fn redirect_mode_redirects_progressive_media_and_refuses_legacy_audio_segments() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    f.set_streaming_mode(1, MediaStreamingMode::Redirect).await;
    let original = f.original(1).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for route in [
        "Videos/{item}/stream.mkv?Static=true&Tag=a%26b",
        "Audio/{item}/universal?Container=flac",
        "Items/{item}/Download?Tag=x",
        "Items/{item}/File?Tag=x",
    ] {
        for verb in [reqwest::Method::GET, reqwest::Method::HEAD] {
            let response = client
                .request(
                    verb.clone(),
                    format!("{}/{}", f.url, route.replace("{item}", &f.items[1])),
                )
                .header("Authorization", auth(&f.user, "tv"))
                .header("Range", "bytes=2-5")
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::TEMPORARY_REDIRECT,
                "{verb} {route}"
            );
            let headers = response.headers();
            assert_eq!(headers["Referrer-Policy"], "no-referrer");
            assert_eq!(
                headers["Location"].to_str().unwrap(),
                format!(
                    "{}/{}&ApiKey=backend-token-1",
                    f.upstreams[1].uri(),
                    route.replace("{item}", &original)
                )
            );
            for name in ["content-range", "accept-ranges", "content-type"] {
                assert!(!headers.contains_key(name), "{verb} {route}: {name}");
            }
            assert!(response.bytes().await.unwrap().is_empty());
        }
    }

    let response = client
        .get(format!(
            "{}/Audio/{}/hls/playlist/stream.mp3",
            f.url, f.items[1]
        ))
        .header("Authorization", auth(&f.user, "tv"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response.headers().get("Location").is_none());
    assert!(response.bytes().await.unwrap().is_empty());
    f.no_upstream_requests().await;
}

/// Media that reaches the catch-all is relayed in Proxy mode only. A known
/// segment is refused before the backend is asked for it.
#[tokio::test]
async fn catch_all_never_relays_media_in_redirect_mode() {
    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("media", "audio/mpeg"))
        .mount(&f.upstreams[1])
        .await;
    let segment = format!("/Audio/{}/init.mp4", f.items[1]);
    let unknown = format!("/Plugin/Clip?ItemId={}", f.items[1]);
    let get = |route: &str| f.request(reqwest::Method::GET, route, &f.user, "tv").send();
    for route in [&segment, &unknown] {
        let response = get(route).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        assert_eq!(response.text().await.unwrap(), "media", "{route}");
    }
    f.set_streaming_mode(1, MediaStreamingMode::Redirect).await;
    let before = f.upstreams[1].received_requests().await.unwrap().len();
    for (route, status, requests) in [
        (&segment, StatusCode::NOT_FOUND, 0),
        (&unknown, StatusCode::BAD_GATEWAY, 1),
    ] {
        let response = get(route).await.unwrap();
        assert_eq!(response.status(), status, "{route}");
        assert!(response.text().await.unwrap().is_empty(), "{route}");
        let received = f.upstreams[1].received_requests().await.unwrap().len();
        assert_eq!(received - before, requests, "{route}");
    }
}

#[tokio::test]
async fn download_without_range_streams_before_upstream_finishes() {
    streaming_item_resource("Download").await;
}

#[tokio::test]
async fn original_file_streams_before_upstream_finishes() {
    streaming_item_resource("File").await;
}

async fn streaming_item_resource(resource: &str) {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let f = Fixture::for_scenario(Scenario::NormalServers).await;
    f.healthy().await;
    let original = f.original(1).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        assert!(!String::from_utf8_lossy(&request)
            .to_lowercase()
            .contains("\r\nrange:"));
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=movie.mkv\r\nAccept-Ranges: bytes\r\n\r\n\x00\xff\r\n").await.unwrap();
        // The remaining bytes cannot arrive until the client has received the
        // headers and first chunk. A buffering proxy deadlocks and times out.
        let _ = wait.await;
        socket.write_all(b"done").await.unwrap();
    });
    Mock::given(method("GET"))
        .and(path(format!("/Items/{original}/{resource}")))
        .and(header("accept-encoding", "identity"))
        .respond_with(
            ResponseTemplate::new(307).insert_header("Location", format!("http://{address}/file")),
        )
        .expect(1)
        .mount(&f.upstreams[1])
        .await;

    let mut response = tokio::time::timeout(
        Duration::from_secs(5),
        f.request(
            reqwest::Method::GET,
            &format!("/Items/{}/{resource}", f.items[1]),
            &f.user,
            "tv",
        )
        .send(),
    )
    .await
    .expect("download headers must arrive before the upstream body completes")
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["Content-Length"], "8");
    assert_eq!(response.headers()["Accept-Ranges"], "bytes");
    assert_eq!(
        response.headers()["Content-Disposition"],
        "attachment; filename=movie.mkv"
    );
    let first = tokio::time::timeout(Duration::from_secs(5), response.chunk())
        .await
        .expect("initial bytes must stream immediately")
        .unwrap()
        .unwrap();
    assert_eq!(first.as_ref(), b"\x00\xff\r\n");
    release.send(()).unwrap();
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"done");
    upstream.await.unwrap();
    assert!(f.upstreams[0].received_requests().await.unwrap().is_empty());
}
