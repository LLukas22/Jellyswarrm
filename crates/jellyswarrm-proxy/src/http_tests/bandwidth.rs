use super::*;
use reqwest::Method;
use std::time::Duration;
use wiremock::{matchers::path, Mock, ResponseTemplate};

/// A stored observation. Production code only sees the estimates made from them.
#[derive(sqlx::FromRow)]
struct Observation {
    device: String,
    destination: String,
    mode: String,
    signal: String,
    bps: i64,
    samples: i64,
}

async fn observations(f: &Fixture) -> Vec<Observation> {
    sqlx::query_as(
        "SELECT b.device, coalesce(s.name, 'Jellyswarrm') AS destination, b.mode, b.signal,
                b.bps, b.samples
         FROM bandwidth_profiles b LEFT JOIN servers s ON s.id = b.server_id
         WHERE b.user_id = ?",
    )
    .bind(&f.user.id)
    .fetch_all(&f.pool)
    .await
    .unwrap()
}

async fn wait_for(f: &Fixture, signal: &str, samples: i64) -> Observation {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let found = observations(f)
                .await
                .into_iter()
                .find(|row| row.signal == signal && row.samples == samples);
            if let Some(row) = found {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

/// Changes every server, or one, behind the registry's back.
async fn set_mode(f: &Fixture, mode: &str, server: Option<i64>) {
    sqlx::query("UPDATE servers SET media_streaming_mode = ?1 WHERE id = ifnull(?2, id)")
        .bind(mode)
        .bind(server)
        .execute(&f.pool)
        .await
        .unwrap();
    crate::persistence::epochs::SERVERS.bump();
}

// Real Jellyfin servers may pad the last block of a bitrate test.
fn padded_size(size: usize) -> usize {
    match size {
        500_000 | 1_000_000 | 4_000_000 => size.next_multiple_of(65_536),
        _ => size,
    }
}

async fn speed_tests(f: &Fixture, delay: Duration) {
    for upstream in &f.upstreams {
        Mock::given(path("/Playback/BitrateTest"))
            .respond_with(move |request: &wiremock::Request| {
                let (_, size) = request.url.query_pairs().next().unwrap();
                match size.parse() {
                    Ok(size) => ResponseTemplate::new(200)
                        .set_body_bytes(vec![7; padded_size(size)])
                        .set_delay(delay),
                    Err(_) => ResponseTemplate::new(400),
                }
            })
            .mount(upstream)
            .await;
    }
}

#[tokio::test]
async fn client_speed_test_includes_the_backend_but_the_estimate_does_not() {
    let f = Fixture::new().await;
    f.healthy().await;
    let delay = Duration::from_secs(2);
    speed_tests(&f, delay).await;
    let route = "/Playback/BitrateTest";
    let response = reqwest::get(format!("{}{route}", f.url)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    f.no_upstream_requests().await;
    let get = |query: &str| {
        f.request(Method::GET, &format!("{route}?{query}"), &f.user, "tv")
            .send()
    };
    let response = get("Size=abc").await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Clients pick their automatic quality from this, so it has to be as slow
    // as the backend.
    let start = std::time::Instant::now();
    let response = get("sIzE=16000000").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(start.elapsed() >= delay);
    assert_eq!(response.headers()["content-length"], "16000000");
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(response.bytes().await.unwrap().len(), 16_000_000);
    let sample = wait_for(&f, "Test send", 1).await;
    assert_eq!(sample.destination, "Jellyswarrm");
    assert!(sample.mode.is_empty());
    // Counting the backend's two seconds would cap this at 64 Mbps.
    assert!(sample.bps > 64_000_000, "{}", sample.bps);
}

#[tokio::test]
async fn proxy_bytes_survive_a_slow_reader_and_are_attributed_to_the_owner() {
    let f = Fixture::new().await;
    f.healthy().await;
    Mock::given(path(format!("/Videos/{}/stream.mp4", f.original(1).await)))
        .respond_with(ResponseTemplate::new(206).set_body_bytes(vec![83; 16_000_000]))
        .mount(&f.upstreams[1])
        .await;
    let response = f
        .request(
            Method::GET,
            &format!("/Videos/{}/stream.mp4", f.items[1]),
            &f.user,
            "tv",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        vec![83; 16_000_000].as_slice()
    );
    let row = wait_for(&f, "Proxy send", 1).await;
    assert_eq!(row.destination, "Server 1");
    assert_eq!(row.mode, "Proxy");
    // Waiting for the reader should not create a backend speed measurement.
    assert!(f.state.bandwidth.backends().await.unwrap().is_empty());
}

#[tokio::test]
async fn redirect_limits_and_reported_rates_stay_separate() {
    let f = Fixture::new().await;
    let server = f
        .state
        .server_storage
        .list_servers()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.name == "Server 1")
        .unwrap();
    f.state
        .server_storage
        .update_server_media_streaming_mode(server.id, MediaStreamingMode::Redirect)
        .await
        .unwrap();
    f.healthy().await;
    let item = f.original(1).await;
    Mock::given(path(format!("/Items/{item}/PlaybackInfo")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "PlaySessionId":"play", "MediaSources":[{"Id":item,"Protocol":"File","MediaStreams":[]}]
        })))
        .mount(&f.upstreams[1])
        .await;
    for (index, query) in ["", "?maxStreamingBitrate=12000000"].iter().enumerate() {
        let response = f
            .request(
                Method::POST,
                &format!("/Items/{}/PlaybackInfo{query}", f.items[1]),
                &f.user,
                "tv",
            )
            .json(&json!({"DeviceProfile":{},"MaxStreamingBitrate":8000000}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let row = wait_for(&f, "Client limit", index as i64 + 1).await;
        assert_eq!(row.bps, [8_000_000, 12_000_000][index]);
        assert_eq!(row.destination, "Server 1");
        assert_eq!(row.mode, "Redirect");
    }
    let requests = f.upstreams[1].received_requests().await.unwrap();
    assert_eq!(
        requests[1].body_json::<Value>().unwrap()["MaxStreamingBitrate"],
        8000000
    );
    assert!(requests[1]
        .url
        .query()
        .unwrap()
        .contains("maxStreamingBitrate=12000000"));
    let route = "/Playback/BandwidthReport";
    for (id, ms, status) in [
        (99999, 500, StatusCode::FORBIDDEN),
        (server.id.as_i64(), 0, StatusCode::BAD_REQUEST),
        (server.id.as_i64(), 500, StatusCode::ACCEPTED),
    ] {
        let response = f
            .request(Method::POST, route, &f.user, "tv")
            .json(&json!({"ServerId":id,"Bytes":1000000,"ElapsedMs":ms}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    let row = wait_for(&f, "Client test", 1).await;
    assert_eq!(row.bps, 16_000_000);
    assert_eq!(row.device, "Device tv");
    assert_eq!(observations(&f).await.len(), 2);
    // Any part of the application can look up what a device achieved.
    let devices = f.state.bandwidth.devices(&f.user.id).await.unwrap();
    assert_eq!(devices["tv"].direct[&server.id].rate.bps, 16_000_000);
    assert_eq!(devices["tv"].proxy, None);
    let client = admin_client(&f).await;
    let html = panel_html(&f, &client, f.user.id.as_str()).await;
    assert_eq!(html.matches("class=\"bw-direct\"").count(), 1);
    assert!(
        !html.contains("12.0 Mbps") && html.contains("16.0 Mbps") && html.contains("Redirect"),
        "{html}"
    );
    assert!(!html.contains("backend-token"));
    sqlx::query("UPDATE bandwidth_profiles SET updated = unixepoch() - 86401")
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(f
        .state
        .bandwidth
        .devices(&f.user.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn bandwidth_intervals_match_requested_sizes_with_padded_responses() {
    let f = Fixture::new().await;
    f.healthy().await;
    speed_tests(&f, Duration::from_secs(1)).await;
    for size in [500_000, 3_000_000, 500_000, 1_000_000] {
        let body = f
            .request(
                Method::GET,
                &format!("/Playback/BitrateTest?Size={size}"),
                &f.user,
                "tv",
            )
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(body.len(), padded_size(size));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let row = wait_for(&f, "Test interval", 1).await;
    assert_eq!(row.destination, "Jellyswarrm");
    // At least the 50 ms pause, but not the backend's second.
    assert!((4_000_000..=80_000_000).contains(&row.bps), "{}", row.bps);
}

/// Diagnostic for platform-dependent socket buffering. Run with
/// cargo test -p jellyswarrm-proxy --lib bandwidth_paced_reader -- --ignored --nocapture
#[tokio::test]
#[ignore = "real-time paced loopback experiment"]
async fn bandwidth_paced_reader() {
    let f = Fixture::new().await;
    f.healthy().await;
    speed_tests(&f, Duration::ZERO).await;
    // Jellyfin Web's three probe sizes, then a larger control transfer.
    for size in [500_000, 1_000_000, 3_000_000, 16_000_000] {
        let mut response = f
            .request(
                Method::GET,
                &format!("/Playback/BitrateTest?Size={size}"),
                &f.user,
                "tv",
            )
            .send()
            .await
            .unwrap();
        let start = tokio::time::Instant::now();
        let mut bytes = 0;
        while let Some(chunk) = response.chunk().await.unwrap() {
            bytes += chunk.len();
            // Schedule from the original start so timer precision doesn't accumulate.
            tokio::time::sleep_until(start + Duration::from_secs_f64(bytes as f64 / 2_000_000.0))
                .await;
        }
        assert_eq!(bytes, size);
        let reader = bytes as f64 * 8.0 / start.elapsed().as_secs_f64() / 1e6;
        println!("{size} bytes, reader {reader:.2} Mbps");
        for row in observations(&f).await {
            println!(
                "  Latest {} = {:.2} Mbps ({} samples)",
                row.signal,
                row.bps as f64 / 1e6,
                row.samples
            );
        }
    }
    wait_for(&f, "Test interval", 2).await;
}

async fn admin_client(f: &Fixture) -> reqwest::Client {
    ui_client(f, "admin", "jellyswarrm").await
}

async fn ui_client(f: &Fixture, username: &str, password: &str) -> reqwest::Client {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let panel = format!("{}/ui/servers/bandwidth", f.url);
    assert!(client
        .get(&panel)
        .send()
        .await
        .unwrap()
        .status()
        .is_redirection());
    let login = client
        .post(format!("{}/ui/login", f.url))
        .form(&[("username", username), ("password", password)])
        .send()
        .await
        .unwrap();
    let cookie = login
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|value| value.to_str().unwrap().split(';').next().unwrap())
        .collect::<Vec<_>>()
        .join("; ");
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::COOKIE, cookie.parse().unwrap());
    reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap()
}

async fn panel_html(f: &Fixture, client: &reqwest::Client, user: &str) -> String {
    let response = client
        .get(format!("{}/ui/servers/bandwidth", f.url))
        .query(&[("user", user)])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.text().await.unwrap()
}

#[tokio::test]
async fn bandwidth_graph_keeps_proxy_and_direct_links_separate() {
    let f = Fixture::new().await;
    let client = admin_client(&f).await;
    assert!(panel_html(&f, &client, "").await.contains("bw-overview"));
    let page = client
        .get(format!("{}/ui/servers", f.url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        page.contains("/proxy/ui/servers/bandwidth")
            && page.contains("bandwidth-user")
            && page.contains("<details class=\"bandwidth-panel\">")
            && page.contains(">alice</option>")
            && page.contains(">bob</option>")
    );
    set_mode(&f, "Redirect", Some(1)).await;
    sqlx::query(
        "INSERT INTO backend_bandwidth(server_id, bps, updated)
        VALUES (1, 96000000, unixepoch()-60), (2, 75000000, unixepoch()-86401)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let empty = panel_html(&f, &client, "").await;
    assert_eq!(empty.matches("class=\"bw-server\"").count(), 2);
    assert!(empty.contains("96.0 Mbps") && !empty.contains("75.0 Mbps"));
    sqlx::query(
        "INSERT INTO bandwidth_profiles
        (user_id,device_id,device,server_id,mode,signal,bps,updated)
        VALUES
        (?1,'tv','Living room',1,'Redirect','Client limit',25000000,unixepoch()-120),
        (?1,'tv','Living room',NULL,'','Test interval',42000000,unixepoch()),
        (?1,'tv','Living room',NULL,'','Test send',80000000,unixepoch()),
        (?1,'tv','Living room',2,'Proxy','Proxy send',18500000,unixepoch()-180),
        (?1,'tv','Living room',2,'Proxy','Client limit',30000000,unixepoch()),
        (?1,'mobile','Phone',2,'Proxy','Proxy send',9350000,unixepoch()),
        (?2,'tv','Living room',1,'Redirect','Client test',14000000,unixepoch()),
        (?2,'tv2','Living room',1,'Redirect','Client test',9000000,unixepoch()-600),
        (?2,'tv2','Living room',1,'Redirect','Buffer growth',7000000,unixepoch())",
    )
    .bind(f.user.id.as_str())
    .bind(f.other.id.as_str())
    .execute(&f.pool)
    .await
    .unwrap();
    let overview = panel_html(&f, &client, "").await;
    assert!(
        !overview.contains("bw-device")
            && !overview.contains("Devices")
            && !overview.contains("alice")
    );
    assert!(overview.contains("96.0 Mbps") && !overview.contains("42.0 Mbps"));
    let alice = panel_html(&f, &client, f.user.id.as_str()).await;
    assert_eq!(alice.matches("class=\"bw-device\"").count(), 2);
    assert!(!alice.contains("bw-direct") && !alice.contains("bob"));
    assert!(alice.contains("42.0 Mbps") && !alice.contains("80.0 Mbps"));
    assert!(!alice.contains("25.0 Mbps") && !alice.contains("30.0 Mbps"));
    let bob = panel_html(&f, &client, f.other.id.as_str()).await;
    assert!(bob.contains("Living room (2)") && !bob.contains("tv2"));
    assert_eq!(bob.matches("class=\"bw-direct\"").count(), 2);
    assert!(bob.contains("14.0 Mbps") && bob.contains("7.0 Mbps"));
    assert!(bob.contains("how fast the player buffers") && !bob.contains("9.0 Mbps"));
    assert!(!bob.contains("alice") && !bob.contains("42.0 Mbps"));
    assert!(panel_html(&f, &client, "unknown")
        .await
        .contains("No recent devices"));
    set_mode(&f, "Proxy", None).await;
    assert!(!panel_html(&f, &client, f.other.id.as_str())
        .await
        .contains("bw-direct"));
}

#[tokio::test]
async fn bandwidth_graph_times_backend_reads_independently() {
    use axum::{
        body::{Body, Bytes},
        Router,
    };
    use futures_util::stream;
    let f = Fixture::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/System/Info/Public",
            axum::routing::get(|| async { axum::Json(json!({"ServerName":"Backend"})) }),
        )
        .fallback(|| async {
            let stream = stream::unfold(0, |i| async move {
                if i == 5 {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(55)).await;
                Some((
                    Ok::<_, std::io::Error>(Bytes::from(vec![12; 250_000])),
                    i + 1,
                ))
            });
            Body::from_stream(stream)
        });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    sqlx::query("UPDATE servers SET url = ? WHERE id = 2")
        .bind(url)
        .execute(&f.pool)
        .await
        .unwrap();
    crate::persistence::epochs::SERVERS.bump();
    f.healthy().await;
    let response = f
        .request(
            Method::GET,
            &format!("/Videos/{}/stream.mp4", f.items[1]),
            &f.user,
            "tv",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().len(), 1_250_000);
    wait_for(&f, "Proxy send", 1).await;
    let backends = f.state.bandwidth.backends().await.unwrap();
    assert_eq!(backends.len(), 1);
    let bps = backends[&crate::domain::ids::ServerId::new(2)].bps;
    assert!(bps > 0 && bps < 60_000_000, "{bps}");
    task.abort();
}

/// Uses the URLs and report bodies of Jellyfin Web: no play session in the
/// direct play URL and fractional, lowercase buffer ranges.
#[tokio::test]
async fn redirected_playback_is_estimated_from_client_reports() {
    // 2.5 s of media arrives per second.
    let (direct, transcode, buffered) = tokio::join!(
        watch_redirected("DirectPlay", "Buffer growth"),
        watch_redirected("Transcode", "Transcode floor"),
        watch_redirected("DirectPlay", "Buffered playback"),
    );
    let (bps, html) = buffered;
    assert!((7_500_000..=8_000_000).contains(&bps), "{bps}");
    assert!(
        html.contains("Mbps played")
            && html.contains("Network speed unknown")
            && !html.contains("≥")
    );
    let (bps, html) = direct;
    assert!((18_000_000..22_000_000).contains(&bps), "{bps}");
    assert!(html.contains("how fast the player buffers") && !html.contains("≥"));
    let (bps, html) = transcode;
    assert!((6_700_000..8_300_000).contains(&bps), "{bps}");
    assert!(html.contains("≥ ") && html.contains("target bitrate"));
}

/// Returns the stored rate and the graph of the watching user.
async fn watch_redirected(method: &str, signal: &str) -> (i64, String) {
    let f = Fixture::new().await;
    set_mode(&f, "Redirect", None).await;
    f.healthy().await;
    let item = f.original(1).await;
    let transcoding_url = format!(
        "/videos/{item}/master.m3u8?MediaSourceId={item}&PlaySessionId=play\
         &ApiKey=backend-token-1&VideoBitrate=2808000&AudioBitrate=192000"
    );
    Mock::given(path(format!("/Items/{item}/PlaybackInfo")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "PlaySessionId": "play",
            "MediaSources": [{
                "Id": item, "Protocol": "File", "Bitrate": 8_000_000, "MediaStreams": [],
                "TranscodingUrl": transcoding_url,
            }]
        })))
        .mount(&f.upstreams[1])
        .await;
    Mock::given(path("/Sessions/Playing/Progress"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&f.upstreams[1])
        .await;
    let info: Value = f
        .request(
            Method::POST,
            &format!("/Items/{}/PlaybackInfo?IsPlayback=true", f.items[1]),
            &f.user,
            "tv",
        )
        .json(&json!({"DeviceProfile":{}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let source = &info["MediaSources"][0];
    let report = |wall: f64| {
        let end = if signal == "Buffered playback" {
            120.0 * 1e7
        } else {
            wall * 2.5 * 1e7 + 10_000_000.5
        };
        let request = f
            .request(Method::POST, "/Sessions/Playing/Progress", &f.user, "tv")
            .json(&json!({
                "ItemId": f.items[1], "MediaSourceId": source["Id"],
                "PlaySessionId": info["PlaySessionId"], "PlayMethod": method,
                "IsPaused": false, "PlaybackRate": 1, "PositionTicks": (wall * 1e7) as i64,
                "BufferedRanges": [{"start": 0, "end": end}],
            }));
        async move {
            let status = request.send().await.unwrap().status();
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
    };
    let start = std::time::Instant::now();
    // Without a redirect there is no transfer to estimate.
    report(0.0).await;
    let url = match method {
        "Transcode" => {
            let url = source["TranscodingUrl"].as_str().unwrap();
            format!("{}/{}", f.url, url.trim_start_matches('/'))
        }
        _ => format!(
            "{}/Videos/{}/stream.mp4?Static=true&mediaSourceId={}&deviceId=tv&ApiKey={}",
            f.url,
            f.items[1],
            source["Id"].as_str().unwrap(),
            f.user.fixture_token
        ),
    };
    let redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(&url)
        .send()
        .await
        .unwrap();
    assert!(redirect.status().is_redirection(), "{url}");
    for tick in 0..4 {
        let due = Duration::from_millis(5200 * tick);
        tokio::time::sleep(due.saturating_sub(start.elapsed())).await;
        report(start.elapsed().as_secs_f64()).await;
    }
    let row = wait_for(&f, signal, 1).await;
    assert_eq!(row.destination, "Server 1");
    assert_eq!(row.mode, "Redirect");
    let client = admin_client(&f).await;
    (row.bps, panel_html(&f, &client, f.user.id.as_str()).await)
}

#[tokio::test]
async fn opening_the_graph_accepts_padded_backend_tests_and_reuses_rates() {
    let f = Fixture::new().await;
    f.healthy().await;
    speed_tests(&f, Duration::ZERO).await;
    sqlx::query("INSERT INTO backend_bandwidth(server_id, bps) VALUES (1, 96000000)")
        .execute(&f.pool)
        .await
        .unwrap();
    let client = admin_client(&f).await;
    let html = panel_html(&f, &client, "").await;
    assert!(html.contains("96.0 Mbps"));
    assert!(html.contains("data-pending") && html.contains("Testing…"));
    let html = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let html = panel_html(&f, &client, "").await;
            if !html.contains("data-pending") {
                break html;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(html.matches("class=\"bw-rate\"").count(), 2, "{html}");
    panel_html(&f, &client, f.user.id.as_str()).await;
    // A recent rate is reused, and a tested backend is not tested again.
    assert!(f.upstreams[0].received_requests().await.unwrap().is_empty());
    let requests = f.upstreams[1].received_requests().await.unwrap();
    assert!((1..=2).contains(&requests.len()));
    assert!(requests[0].headers["authorization"]
        .to_str()
        .unwrap()
        .contains("Token="));
}

#[tokio::test]
async fn users_see_only_their_own_devices_and_connected_servers() {
    let f = Fixture::new().await;
    set_mode(&f, "Redirect", None).await;
    sqlx::query(
        "INSERT INTO backend_bandwidth(server_id, bps) VALUES (1, 96000000), (2, 75000000)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO bandwidth_profiles (user_id,device_id,device,server_id,mode,signal,bps) VALUES
        (?1,'tv','Living room',1,'Redirect','Buffer growth',28000000),
        (?1,'tv','Living room',2,'Redirect','Buffer growth',33000000),
        (?2,'pc','Laptop',1,'Redirect','Buffer growth',14000000)",
    )
    .bind(f.user.id.as_str())
    .bind(f.other.id.as_str())
    .execute(&f.pool)
    .await
    .unwrap();
    let mappings = f
        .state
        .user_authorization
        .list_server_mappings(f.user.id.as_str())
        .await
        .unwrap();
    let second = mappings.iter().find(|m| m.server_id.as_i64() == 2).unwrap();
    f.state
        .user_authorization
        .delete_server_mapping(second.id)
        .await
        .unwrap();

    let alice = ui_client(&f, "alice", "password").await;
    let get =
        |client: &reqwest::Client, path: &str| client.get(format!("{}/ui/{path}", f.url)).send();
    let page = get(&alice, "user/servers").await.unwrap();
    let page = page.text().await.unwrap();
    assert!(page.contains("/proxy/ui/user/servers/bandwidth") && !page.contains("<select"));
    // Naming another user changes nothing.
    for query in ["", &format!("?user={}", f.other.id.as_str())] {
        let response = get(&alice, &format!("user/servers/bandwidth{query}"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = response.text().await.unwrap();
        assert!(html.contains("Living room") && html.contains("28.0 Mbps"));
        assert!(!html.contains("Laptop") && !html.contains("14.0 Mbps"));
        assert!(html.contains("Server 0") && html.contains("96.0 Mbps"));
        assert!(!html.contains("Server 1") && !html.contains("75.0 Mbps"));
        assert!(!html.contains("33.0 Mbps"));
    }
    let response = get(&alice, "servers/bandwidth").await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    // Without connected servers there is nothing to show, or to speed test.
    let bob = ui_client(&f, "bob", "password").await;
    let html = get(&bob, "user/servers/bandwidth").await.unwrap();
    let html = html.text().await.unwrap();
    assert!(!html.contains("class=\"bw-server\"") && !html.contains("Living room"));
}
