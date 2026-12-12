//! Proxy overhead benchmark: the time the proxy adds to each kind of request.
//!
//! Each scenario is timed through the proxy and directly against the backend
//! it ends up calling. The backends are in-process servers with prepared
//! answers, so the difference is the proxy's own work plus one loopback hop.
//! Run with:
//! `cargo test --release -p jellyswarrm-proxy proxy_latency -- --ignored --nocapture`
use super::*;
use crate::persistence::epochs::SERVERS;
use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{header, Method},
    response::Response,
    Router,
};
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

const LIBRARY: &str = "11111111111111111111111111111111";
const ITERATIONS: usize = 2000;

fn item(i: usize) -> Value {
    json!({"Id": format!("{:032x}", 0xabc000 + i), "Name": format!("Movie {i}"), "Type": "Movie",
        "MediaType": "Video", "ServerId": "backend",
        "MediaSources": [{"Id": format!("{:032x}", 0xabc000 + i), "Name": "1080p", "MediaStreams": [], "Protocol": "File"}],
        "UserData": {"Played": false, "PlaybackPositionTicks": 0, "PlayCount": 0, "IsFavorite": false, "Key": "k", "ItemId": format!("{:032x}", 0xabc000 + i)},
        "ImageTags": {"Primary": "tag"}})
}

struct Answers {
    views: Bytes,
    library: Bytes,
    item: Bytes,
    listing: Bytes,
    first_page: Bytes,
    playback: Bytes,
    preferences: Bytes,
    image: Bytes,
    chunk: Bytes,
}

fn answers() -> &'static Answers {
    static ANSWERS: OnceLock<Answers> = OnceLock::new();
    ANSWERS.get_or_init(|| {
        let library = json!({"Id": LIBRARY, "Type": "CollectionFolder", "CollectionType": "movies",
            "Name": "Movies", "ChildCount": 40, "ImageTags": {"Primary": "art"}});
        let bytes = |value: Value| Bytes::from(serde_json::to_vec(&value).unwrap());
        Answers {
            views: bytes(json!({"Items": [library], "TotalRecordCount": 1, "StartIndex": 0})),
            library: bytes(library),
            item: bytes(item(1)),
            listing: bytes(json!({"Items": (0..40).map(item).collect::<Vec<_>>(),
                "TotalRecordCount": 40, "StartIndex": 0})),
            first_page: bytes(json!({"Items": (0..20).map(item).collect::<Vec<_>>(),
                "TotalRecordCount": 40, "StartIndex": 0})),
            playback: bytes(json!({"MediaSources": [{"Id": format!("{:032x}", 0xabc001),
                "Name": "1080p", "Protocol": "File", "SupportsDirectStream": true,
                "MediaStreams": []}], "PlaySessionId": "ps1"})),
            preferences: bytes(json!({"Id": "usersettings", "SortBy": "SortName",
                "CustomPrefs": {"homesection0": "smalllibrarytiles"}, "Client": "emby"})),
            image: Bytes::from(vec![7u8; 32 * 1024]),
            chunk: Bytes::from(vec![1u8; 64 * 1024]),
        }
    })
}

/// A backend answering from memory: the baseline every scenario subtracts.
async fn backend(request: Request) -> Response {
    let answers = answers();
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or_default().to_owned();
    if std::env::var_os("BENCH_LOG").is_some() {
        eprintln!("backend {} {path}?{query}", request.method());
    }
    let json = |body: &Bytes| {
        Response::builder()
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(body.clone()))
            .unwrap()
    };
    let binary = |body: Body| {
        Response::builder()
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(body)
            .unwrap()
    };
    let playlist = |body: &'static str| {
        Response::builder()
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .body(Body::from(body))
            .unwrap()
    };
    if request.method() == Method::POST {
        if path.ends_with("/PlaybackInfo") {
            return json(&answers.playback);
        }
        return Response::builder().status(204).body(Body::empty()).unwrap();
    }
    if path.contains("/Images/") {
        return binary(Body::from(answers.image.clone()));
    }
    if path.contains("/stream") || path.ends_with(".ts") {
        // `chunks=N` asks for N × 64 KiB, for the throughput run.
        let chunks = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("chunks="))
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(1);
        let chunk = answers.chunk.clone();
        let stream = futures_util::stream::iter(
            (0..chunks).map(move |_| Ok::<_, std::io::Error>(chunk.clone())),
        );
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, chunks * answers.chunk.len())
            .body(Body::from_stream(stream))
            .unwrap();
    }
    if path.ends_with("master.m3u8") {
        return playlist(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nmain.m3u8?ApiKey=backend-token-0\n",
        );
    }
    if path.ends_with("main.m3u8") {
        return playlist(
            "#EXTM3U\n#EXTINF:4.0,\nhls1/main/0.ts?ApiKey=backend-token-0\n#EXTINF:4.0,\nhls1/main/1.ts?ApiKey=backend-token-0\n#EXT-X-ENDLIST\n",
        );
    }
    if path.ends_with("/UserViews") || path.ends_with("/Views") {
        return json(&answers.views);
    }
    if path == "/System/Info/Public" {
        return json(&Bytes::from_static(br#"{"ServerName":"Backend"}"#));
    }
    if path.starts_with("/DisplayPreferences") {
        return json(&answers.preferences);
    }
    if path == format!("/Items/{LIBRARY}") {
        return json(&answers.library);
    }
    let segments = path.split('/').filter(|s| !s.is_empty()).count();
    if (path.starts_with("/Items/") && segments == 2)
        || (path.starts_with("/Users/") && path.contains("/Items/") && segments == 4)
    {
        return json(&answers.item);
    }
    if path.contains("Items") {
        if query.split('&').any(|pair| pair == "Limit=20") {
            return json(&answers.first_page);
        }
        return json(&answers.listing);
    }
    json(&Bytes::from_static(b"{}"))
}

async fn start_backend() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let listener = axum::serve::ListenerExt::tap_io(listener, |stream| {
        let _ = stream.set_nodelay(true);
    });
    tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(backend))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

#[derive(Default)]
struct Samples(Vec<Duration>);

impl Samples {
    fn percentile(&mut self, p: f64) -> Duration {
        self.0.sort_unstable();
        let index = ((self.0.len() as f64 - 1.0) * p).round() as usize;
        self.0[index]
    }
}

fn us(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

struct Call {
    method: reqwest::Method,
    url: String,
    body: Option<Value>,
    auth: Option<String>,
}

impl Call {
    async fn send(&self, client: &reqwest::Client) -> (StatusCode, usize) {
        let mut request = client.request(self.method.clone(), &self.url);
        if let Some(auth) = &self.auth {
            request = request.header("Authorization", auth);
        }
        if let Some(body) = &self.body {
            request = request.json(body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.bytes().await.unwrap();
        (status, body.len())
    }

    async fn time(&self, client: &reqwest::Client) -> Samples {
        for _ in 0..50 {
            self.send(client).await;
        }
        let mut samples = Samples::default();
        for _ in 0..ITERATIONS {
            let start = Instant::now();
            self.send(client).await;
            samples.0.push(start.elapsed());
        }
        samples
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark; run in release with --nocapture"]
async fn proxy_latency() {
    // The production default filter, so per-request log events cost what they cost there.
    // `BENCH_LOG=1` shows the events instead.
    let show = std::env::var_os("BENCH_LOG").is_some();
    let _ = tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_env_filter("jellyswarrm_proxy=info,jellyfin_api=info")
            .with_writer(move || -> Box<dyn std::io::Write> {
                if show {
                    Box::new(std::io::stderr())
                } else {
                    Box::new(std::io::sink())
                }
            })
            .finish(),
    );
    let f = Fixture::new().await;
    let backends = [start_backend().await, start_backend().await];
    for (server, url) in f
        .state
        .server_storage
        .list_servers()
        .await
        .unwrap()
        .iter()
        .zip(&backends)
    {
        sqlx::query("UPDATE servers SET url = ? WHERE id = ?")
            .bind(url)
            .bind(server.id.as_i64())
            .execute(&f.pool)
            .await
            .unwrap();
    }
    SERVERS.bump();
    f.state.server_storage.check_servers_health().await;
    let group = f
        .state
        .virtual_library_service
        .create_group("My Movies")
        .await
        .unwrap();
    for server in f.state.server_storage.list_servers().await.unwrap() {
        f.state
            .virtual_library_service
            .add_member(&group.virtual_id, server.id, LIBRARY, "Movies", "movies")
            .await
            .unwrap();
    }

    let client = reqwest::Client::builder()
        .tcp_nodelay(true)
        .no_gzip()
        .build()
        .unwrap();
    let auth = auth(&f.user, "tv");
    let proxy = |method: reqwest::Method, path: String, body: Option<Value>| Call {
        method,
        url: format!("{}{path}", f.url),
        body,
        auth: Some(auth.clone()),
    };
    let direct = |method: reqwest::Method, path: String, body: Option<Value>| Call {
        method,
        url: format!("{}{path}", backends[0]),
        body,
        auth: Some("MediaBrowser Token=\"backend-token-0\"".into()),
    };

    // Discover virtual IDs the way a client does.
    let listing_path = format!("/Items?ParentId={}&SortBy=SortName&Recursive=true&IncludeItemTypes=Movie&StartIndex=0&Limit=20&Fields=PrimaryImageAspectRatio", group.virtual_id);
    let get = reqwest::Method::GET;
    let post = reqwest::Method::POST;
    let (status, _) = proxy(get.clone(), "/UserViews".into(), None)
        .send(&client)
        .await;
    assert_eq!(status, StatusCode::OK);
    let listing: Value = client
        .get(format!("{}{listing_path}", f.url))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listing["Items"].as_array().unwrap().len(), 20);
    let id = listing["Items"][3]["Id"].as_str().unwrap().to_owned();
    let info: Value = client
        .post(format!(
            "{}/Items/{id}/PlaybackInfo?UserId={}",
            f.url, f.user.id
        ))
        .header("Authorization", &auth)
        .json(&json!({"DeviceProfile": {}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let source = info["MediaSources"][0]["Id"].as_str().unwrap().to_owned();
    let original = format!("{:032x}", 0xabc003);

    let report = json!({"ItemId": id, "MediaSourceId": source, "PlaySessionId": "ps1", "PositionTicks": 1000});
    let direct_report = json!({"ItemId": original, "MediaSourceId": original, "PlaySessionId": "ps1", "PositionTicks": 1000});
    const LISTING: &str = "Library listing (cached)";
    const SEGMENT: &str = "HLS segment (64 KiB)";
    let scenarios: Vec<(&str, Call, Call)> = vec![
        (
            "UserViews (2 backends)",
            proxy(get.clone(), "/UserViews".into(), None),
            direct(get.clone(), "/UserViews".into(), None),
        ),
        (
            LISTING,
            proxy(get.clone(), listing_path.clone(), None),
            direct(
                get.clone(),
                format!("/Items?ParentId={LIBRARY}&Limit=20"),
                None,
            ),
        ),
        (
            "Item detail",
            proxy(
                get.clone(),
                format!("/Items/{id}?UserId={}", f.user.id),
                None,
            ),
            direct(get.clone(), format!("/Items/{original}"), None),
        ),
        (
            "Poster image (32 KiB)",
            proxy(
                get.clone(),
                format!("/Items/{id}/Images/Primary?tag=tag&maxHeight=300"),
                None,
            ),
            direct(
                get.clone(),
                format!("/Items/{original}/Images/Primary?tag=tag&maxHeight=300"),
                None,
            ),
        ),
        (
            "PlaybackInfo",
            proxy(
                post.clone(),
                format!("/Items/{id}/PlaybackInfo?UserId={}", f.user.id),
                Some(json!({"DeviceProfile": {}})),
            ),
            direct(
                post.clone(),
                format!("/Items/{original}/PlaybackInfo"),
                Some(json!({"DeviceProfile": {}})),
            ),
        ),
        (
            "Direct stream (64 KiB)",
            proxy(
                get.clone(),
                format!("/Videos/{id}/stream?static=true&MediaSourceId={source}"),
                None,
            ),
            direct(
                get.clone(),
                format!("/Videos/{original}/stream?static=true&MediaSourceId={original}"),
                None,
            ),
        ),
        (
            "HLS master playlist",
            proxy(
                get.clone(),
                format!("/Videos/{id}/master.m3u8?MediaSourceId={source}&PlaySessionId=ps1"),
                None,
            ),
            direct(
                get.clone(),
                format!("/Videos/{original}/master.m3u8?MediaSourceId={original}"),
                None,
            ),
        ),
        (
            "HLS variant playlist",
            proxy(
                get.clone(),
                format!("/Videos/{id}/main.m3u8?MediaSourceId={source}&PlaySessionId=ps1"),
                None,
            ),
            direct(
                get.clone(),
                format!("/Videos/{original}/main.m3u8?MediaSourceId={original}"),
                None,
            ),
        ),
        (
            SEGMENT,
            proxy(
                get.clone(),
                format!("/Videos/{id}/hls1/main/0.ts?MediaSourceId={source}&PlaySessionId=ps1"),
                None,
            ),
            direct(
                get.clone(),
                format!("/Videos/{original}/hls1/main/0.ts?MediaSourceId={original}"),
                None,
            ),
        ),
        (
            "Playback progress report",
            proxy(
                post.clone(),
                "/Sessions/Playing/Progress".into(),
                Some(report),
            ),
            direct(
                post.clone(),
                "/Sessions/Playing/Progress".into(),
                Some(direct_report),
            ),
        ),
        (
            "Generic forward (DisplayPreferences)",
            proxy(
                get.clone(),
                "/DisplayPreferences/usersettings?client=emby".into(),
                None,
            ),
            direct(
                get.clone(),
                "/DisplayPreferences/usersettings?client=emby".into(),
                None,
            ),
        ),
    ];

    // `BENCH_PHASE=load` runs only the concurrent phase (for profiling).
    let phase = std::env::var("BENCH_PHASE").unwrap_or_default();
    let all_phases = phase.is_empty();
    if all_phases {
        println!(
            "\n{:<38} {:>9} {:>9} {:>9} {:>9} {:>10}",
            "request", "proxy p50", "p99", "direct", "p99", "added p50"
        );
        for (label, through, around) in &scenarios {
            let (status, _) = through.send(&client).await;
            assert!(status.is_success(), "{label}: {status}");
            let mut proxied = through.time(&client).await;
            let mut baseline = around.time(&client).await;
            let (p50, p99) = (proxied.percentile(0.5), proxied.percentile(0.99));
            let (b50, b99) = (baseline.percentile(0.5), baseline.percentile(0.99));
            println!(
                "{label:<38} {:>7.0}µs {:>7.0}µs {:>7.0}µs {:>7.0}µs {:>8.0}µs",
                us(p50),
                us(p99),
                us(b50),
                us(b99),
                us(p50) - us(b50)
            );
        }

        // Throughput of one long stream: 1 GiB.
        let chunks = 16 * 1024;
        for (label, url) in [
            (
                "proxy",
                format!(
                    "{}/Videos/{id}/stream?static=true&MediaSourceId={source}&chunks={chunks}",
                    f.url
                ),
            ),
            (
                "direct",
                format!(
                    "{}/Videos/{original}/stream?static=true&chunks={chunks}",
                    backends[0]
                ),
            ),
        ] {
            let start = Instant::now();
            let mut response = client
                .get(&url)
                .header("Authorization", &auth)
                .send()
                .await
                .unwrap();
            let mut total = 0usize;
            while let Some(chunk) = response.chunk().await.unwrap() {
                total += chunk.len();
            }
            assert_eq!(total, chunks * 64 * 1024);
            let elapsed = start.elapsed();
            println!(
                "1 GiB stream {label:<6} {:>6.0} MiB/s",
                total as f64 / 1048576.0 / elapsed.as_secs_f64()
            );
        }
    }

    // Concurrent segment fetches: 64 clients, 200 requests each.
    let rounds: usize = std::env::var("BENCH_ROUNDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    // `BENCH_LOAD=listing` loads the cached library listing instead.
    let kind = if std::env::var("BENCH_LOAD").as_deref() == Ok("listing") {
        LISTING
    } else {
        SEGMENT
    };
    let (_, through, around) = scenarios.iter().find(|(name, _, _)| *name == kind).unwrap();
    for (label, call) in [("proxy", through), ("direct", around)] {
        let start = Instant::now();
        let tasks: Vec<_> = (0..64)
            .map(|_| {
                let url = call.url.clone();
                let token = call.auth.clone().unwrap();
                tokio::spawn(async move {
                    let client = reqwest::Client::builder()
                        .tcp_nodelay(true)
                        .build()
                        .unwrap();
                    let mut samples = Samples::default();
                    for _ in 0..rounds {
                        let start = Instant::now();
                        let response = client
                            .get(&url)
                            .header("Authorization", &token)
                            .send()
                            .await
                            .unwrap();
                        assert!(response.status().is_success());
                        response.bytes().await.unwrap();
                        samples.0.push(start.elapsed());
                    }
                    samples
                })
            })
            .collect();
        let mut all = Samples::default();
        for task in tasks {
            all.0.extend(task.await.unwrap().0);
        }
        let elapsed = start.elapsed();
        println!(
            "64 concurrent {kind} clients {label:<6} {:>7.0} req/s  p50 {:>6.0}µs  p99 {:>6.0}µs",
            all.0.len() as f64 / elapsed.as_secs_f64(),
            us(all.percentile(0.5)),
            us(all.percentile(0.99))
        );
    }
}
