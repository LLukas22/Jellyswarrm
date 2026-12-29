//! Memory and request-count measurements for large catalogs.
//!
//! Items follow an episode captured from the development Jellyfin servers as
//! requested by Jellyfin web's Episodes view. Run alone, because allocation
//! counts are process-wide:
//!
//! ```text
//! cargo test -p jellyswarrm-proxy --lib scale_listing_memory -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `SCALE_EPISODES_PER_SERVER` sets the size of each of the two catalogs
//! (22,000 by default). Set `SCALE_SINGLE_SCAN=1` to measure a cold scan
//! without retaining mock response bodies or priming the mapping caches.
//!
//! Run `scale_shared_copy` alone to measure one shared scan in 500-item pages
//! without HTTP or ID translation. It uses the same item count setting.
//!
//! For 64 HTTP servers, run `cargo test -p jellyswarrm-proxy --lib scale_home_rows -- --ignored --nocapture`.
//! `SCALE_SHOWS_PER_SERVER` defaults to 320 groups of 100 items per server.
//! Set `SCALE_DEDUPLICATE=1` to reconcile the inventory. Add `SCALE_PAIRED=1`
//! to give adjacent servers matched series and episodes.
use std::time::Instant;

use serde_json::json;
use wiremock::{
    matchers::{method, path},
    Mock, ResponseTemplate,
};

use crate::{
    index::{as_json::get_catalog, *},
    test_support::{alloc, catalog::request},
};

/// Episodes on each of the two backends.
fn episodes_per_server() -> usize {
    static EPISODES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *EPISODES.get_or_init(|| {
        std::env::var("SCALE_EPISODES_PER_SERVER")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(22_000)
    })
}
const EPISODES_PER_SEASON: usize = 11;
const SEASONS_PER_SERIES: usize = 10;

fn hex_id(kind: usize, server: usize, index: usize) -> String {
    format!("{kind:08x}{server:08x}{index:016x}")
}

/// One episode shaped like the development servers' response. Series and
/// season fields repeat across episodes. Personal state depends on the viewer.
fn episode(server: usize, index: usize, second_viewer: bool) -> serde_json::Value {
    let season = index / EPISODES_PER_SEASON;
    let series = season / SEASONS_PER_SERIES;
    let number = index % EPISODES_PER_SEASON + 1;
    let id = hex_id(1, server, index);
    let series_id = hex_id(2, server, series);
    let season_id = hex_id(3, server, season);
    let primary_tag = hex_id(4, server, index);
    let series_tag = hex_id(5, server, series);
    let season_tag = hex_id(6, server, season);
    let backdrop_tag = hex_id(7, server, series);
    // A realistic viewer has watched some episodes and is in the middle of a few.
    let watched = (index + usize::from(second_viewer) * 7).is_multiple_of(10);
    let in_progress = (index + usize::from(second_viewer) * 3).is_multiple_of(33);
    let mut user_data = json!({
        "PlaybackPositionTicks": if in_progress { 600_000_000 } else { 0 },
        "PlayCount": u32::from(watched),
        "IsFavorite": false,
        "Played": watched,
        "Key": format!("{}{:03}{:03}", 100_000 + series, season % SEASONS_PER_SERIES + 1, number),
        "ItemId": id,
    });
    if watched {
        user_data["LastPlayedDate"] = json!("2026-10-01T20:15:00.0000000Z");
    }
    json!({
        "Name": format!("Episode title {index:05}"),
        "ServerId": format!("{server:032x}"),
        "Id": id,
        "HasSubtitles": true,
        "Container": "mov,mp4,m4a,3gp,3g2,mj2",
        "PremiereDate": format!("{}-01-08T00:00:00.0000000Z", 1950 + index % 70),
        "ChannelId": null,
        "RunTimeTicks": 1_200_195_330u64 + index as u64,
        "ProductionYear": 1950 + index % 70,
        "IndexNumber": number,
        "ParentIndexNumber": season % SEASONS_PER_SERIES + 1,
        "IsFolder": false,
        "Type": "Episode",
        "ParentBackdropItemId": series_id,
        "ParentBackdropImageTags": [backdrop_tag],
        "UserData": user_data,
        "SeriesName": format!("Series {series:04}"),
        "SeriesId": series_id,
        "SeasonId": season_id,
        "PrimaryImageAspectRatio": 1.3333333333333333,
        "SeriesPrimaryImageTag": series_tag,
        "SeasonName": format!("Season {}", season % SEASONS_PER_SERIES + 1),
        "VideoType": "VideoFile",
        "ImageTags": {"Primary": primary_tag},
        "BackdropImageTags": [],
        "ImageBlurHashes": {
            "Primary": {
                primary_tag: "V01Ci{RjWUWBxbkAj[t7ofWBM{j[t7j[Rjxuj[Rjaft7",
                series_tag: "dNH1oD={9a-o58E2NGt70LIpR-oz?Gj[t6oLShxZ%0ad",
                season_tag.clone(): "dNH1oD={9a-o58E2NGt70LIpR-oz?Gj[t6oLShxZ%0ad"
            },
            "Backdrop": {
                backdrop_tag: "WBC?$J_LBUISFZJ%4m9YIT%gr^MxI;%NVYIqv~xa.8RQRPM{tSIn"
            }
        },
        "ParentPrimaryImageItemId": season_id,
        "ParentPrimaryImageTag": season_tag,
        "LocationType": "FileSystem",
        "MediaType": "Video"
    })
}

/// Shape `item` the way Jellyfin does for the request: `Etag` only when
/// asked for, and with images disabled no image tags and only part of the
/// blur hashes.
fn shape_for(request: &wiremock::Request, mut item: serde_json::Value) -> serde_json::Value {
    let fields = query_value(request, "Fields").unwrap_or_default();
    let object = item.as_object_mut().unwrap();
    if fields.split(',').any(|field| field == "Etag") {
        let etag = format!("{:032x}", object["RunTimeTicks"].as_u64().unwrap());
        object.insert("Etag".into(), etag.into());
    }
    if query_value(request, "EnableImages").as_deref() == Some("false") {
        for key in [
            "ImageTags",
            "BackdropImageTags",
            "ParentBackdropImageTags",
            "ParentBackdropItemId",
            "ParentPrimaryImageItemId",
            "ParentPrimaryImageTag",
        ] {
            object.remove(key);
        }
        object["ImageBlurHashes"]
            .as_object_mut()
            .unwrap()
            .remove("Backdrop");
    }
    if !fields.contains("PrimaryImageAspectRatio") {
        object.remove("PrimaryImageAspectRatio");
    }
    item
}

fn query_value(request: &wiremock::Request, name: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.into_owned())
}

fn mib(bytes: isize) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "builds two large catalogs and measures memory"]
async fn scale_listing_memory() {
    // A database file with the production settings: WAL and a pool of
    // connections, so ID lookups of parallel pages do not queue on one.
    let database = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(database.path().join("scale.db"))
                .create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
                .foreign_keys(true)
                .busy_timeout(std::time::Duration::from_secs(30)),
        )
        .await
        .unwrap();
    let (mut state, _, sessions, upstreams) =
        crate::test_support::catalog::setup_with_pool(pool).await;
    // A budget large enough that every measured listing stays cached.
    state.services.catalog_snapshots = std::sync::Arc::new(snapshots::CatalogSnapshots::new(
        crate::config::CatalogCacheSettings {
            max_bytes: 8 << 30,
            ..crate::config::CatalogCacheSettings::default()
        },
    ));
    let single_scan = std::env::var("SCALE_SINGLE_SCAN").as_deref() == Ok("1");
    let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for (server, upstream) in upstreams.iter().enumerate() {
        let sent = std::sync::Arc::clone(&sent);
        // A real backend answers while the proxy works, so responses are
        // built once and replayed: the timings measure the proxy, not this
        // mock building JSON in the same process.
        let built = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
            String,
            Vec<u8>,
        >::new()));
        Mock::given(method("GET"))
            .and(path("/Items"))
            .respond_with(move |request: &wiremock::Request| {
                let second_viewer = request.headers.values().any(|value| {
                    value
                        .to_str()
                        .is_ok_and(|value| value.contains("upstream-token-2"))
                });
                let key = format!("{second_viewer}{}", request.url);
                if let Some(body) = built.lock().unwrap().get(&key) {
                    sent.fetch_add(body.len(), std::sync::atomic::Ordering::Relaxed);
                    return ResponseTemplate::new(200)
                        .set_body_raw(body.clone(), "application/json");
                }
                let start: usize = query_value(request, "StartIndex")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                let limit: usize = query_value(request, "Limit")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(episodes_per_server());
                // Batch lookups name their items, as user-data refreshes do.
                let items = match query_value(request, "Ids") {
                    Some(ids) => ids
                        .split(',')
                        .filter_map(|id| usize::from_str_radix(id.get(16..)?, 16).ok())
                        .filter(|index| *index < episodes_per_server())
                        .map(|index| shape_for(request, episode(server, index, second_viewer)))
                        .collect::<Vec<_>>(),
                    None => (start..episodes_per_server().min(start + limit))
                        .map(|index| shape_for(request, episode(server, index, second_viewer)))
                        .collect::<Vec<_>>(),
                };
                let body = serde_json::to_vec(&json!({
                    "Items": items,
                    "TotalRecordCount": episodes_per_server(),
                    "StartIndex": start
                }))
                .unwrap();
                sent.fetch_add(body.len(), std::sync::atomic::Ordering::Relaxed);
                if !single_scan {
                    built.lock().unwrap().insert(key, body.clone());
                }
                ResponseTemplate::new(200).set_body_raw(body, "application/json")
            })
            .mount(upstream)
            .await;
    }
    let second_sessions = sessions
        .iter()
        .map(|(session, server)| {
            let mut session = session.clone();
            session.user_id = "viewer-2".into();
            session.jellyfin_token = "upstream-token-2".into();
            session.original_user_id = "backend-user-2".into();
            (session, server.clone())
        })
        .collect::<Vec<_>>();
    let as_second_viewer = |mut operation: crate::request::ClientRequest| {
        operation.context = crate::request::caller::RequestContext::new(
            &operation.http,
            None,
            None,
            Some(second_sessions.clone()),
            Some(crate::libraries::service::VirtualLibraryAccessScope::new(
                "viewer-2",
                second_sessions.iter().map(|(_, server)| server.id),
            )),
        );
        operation
    };

    let base = "/Items?Recursive=true&IncludeItemTypes=Episode&Fields=PrimaryImageAspectRatio,MediaSourceCount&Limit=20";
    let make_listings = || -> Vec<(&str, crate::request::ClientRequest)> {
        vec![
            (
                "first listing",
                request(&format!("{base}&SortBy=SortName"), &sessions),
            ),
            (
                "second sort, same viewer",
                request(&format!("{base}&SortBy=PremiereDate,SortName"), &sessions),
            ),
            ("second device, same viewer", {
                let mut operation = request(&format!("{base}&SortBy=SortName"), &sessions);
                operation
                    .http
                    .headers_mut()
                    .insert("User-Agent", "second-device".parse().unwrap());
                operation
            }),
            (
                "second viewer, different watched state",
                as_second_viewer(request(&format!("{base}&SortBy=SortName"), &sessions)),
            ),
        ]
    };

    // Warm up mapping storage so that the measured builds only add listings.
    let began = Instant::now();
    let initial = alloc::live_bytes();
    let warmup = get_catalog(
        &state.services,
        request(&format!("{base}&SortBy=Name"), &sessions),
    )
    .await
    .unwrap();
    assert_eq!(warmup["TotalRecordCount"], 2 * episodes_per_server());
    eprintln!(
        "first build, creating every ID mapping: {:?}",
        began.elapsed()
    );
    drop(warmup);
    if single_scan {
        let retained = alloc::live_bytes() - initial;
        let stats = state.catalog_snapshots.store_stats();
        eprintln!(
            "cold scan retained {}, including {} in records, peak above baseline {}",
            mib(retained),
            mib(stats.bytes as isize),
            mib(alloc::peak_bytes() - initial)
        );
        let began = Instant::now();
        let before = sent.load(std::sync::atomic::Ordering::Relaxed);
        for start in [
            0,
            episodes_per_server(),
            (2 * episodes_per_server()).saturating_sub(20),
        ] {
            let page = get_catalog(
                &state.services,
                request(&format!("{base}&SortBy=Name&StartIndex={start}"), &sessions),
            )
            .await
            .unwrap();
            assert_eq!(page["StartIndex"], start);
        }
        assert_eq!(sent.load(std::sync::atomic::Ordering::Relaxed), before);
        eprintln!("3 warm pages: {:?}", began.elapsed());
        return;
    }

    // Prime the mock with every response the measured listings request, on
    // a cache of their own, then seed fresh shared item data as the warm-up
    // did.
    let fresh = || {
        std::sync::Arc::new(snapshots::CatalogSnapshots::new(
            crate::config::CatalogCacheSettings {
                max_bytes: 8 << 30,
                ..crate::config::CatalogCacheSettings::default()
            },
        ))
    };
    for _ in 0..2 {
        state.services.catalog_snapshots = fresh();
        get_catalog(
            &state.services,
            request(&format!("{base}&SortBy=Name"), &sessions),
        )
        .await
        .unwrap();
    }
    for (_, operation) in make_listings() {
        get_catalog(&state.services, operation).await.unwrap();
    }
    state.catalog_snapshots.settle().await;
    // And the full pages of a build without shared item data.
    state.services.catalog_snapshots = fresh();
    get_catalog(
        &state.services,
        request(&format!("{base}&SortBy=SortName"), &sessions),
    )
    .await
    .unwrap();
    state.services.catalog_snapshots = fresh();
    get_catalog(
        &state.services,
        request(&format!("{base}&SortBy=Name"), &sessions),
    )
    .await
    .unwrap();
    state.catalog_snapshots.expire();
    tokio::task::yield_now().await;

    let start = alloc::live_bytes();
    eprintln!("baseline live heap: {}", mib(start));
    let mut previous = start;
    let mut requests_before = 0;
    for upstream in &upstreams {
        requests_before += upstream.received_requests().await.unwrap().len();
    }
    for (label, operation) in make_listings() {
        let sent_before = sent.load(std::sync::atomic::Ordering::Relaxed);
        let began = Instant::now();
        let page = get_catalog(&state.services, operation).await.unwrap();
        let elapsed = began.elapsed();
        assert_eq!(page["TotalRecordCount"], 2 * episodes_per_server());
        assert_eq!(page["Items"].as_array().unwrap().len(), 20);
        drop(page);
        let live = alloc::live_bytes();
        eprintln!(
            "{label:<40} retained +{:>10}  process peak so far +{:>10}  first page {:>10.1?}  backends sent {:>10}",
            mib(live - previous),
            mib(alloc::peak_bytes() - start),
            elapsed,
            mib((sent.load(std::sync::atomic::Ordering::Relaxed) - sent_before) as isize),
        );
        previous = live;
    }
    let mut requests_after = 0;
    for upstream in &upstreams {
        requests_after += upstream.received_requests().await.unwrap().len();
    }
    eprintln!(
        "upstream requests for the 4 listings: {}",
        requests_after - requests_before
    );

    // Warm deep pages must be served from the retained listing.
    let began = Instant::now();
    let total = 2 * episodes_per_server();
    for start in [0, total / 2, total - 20] {
        let page = get_catalog(
            &state.services,
            request(
                &format!("{base}&SortBy=SortName&StartIndex={start}"),
                &sessions,
            ),
        )
        .await
        .unwrap();
        assert_eq!(page["StartIndex"], start);
    }
    eprintln!("3 warm pages: {:?}", began.elapsed());
    let mut requests_warm = 0;
    for upstream in &upstreams {
        requests_warm += upstream.received_requests().await.unwrap().len();
    }
    assert_eq!(requests_warm, requests_after, "warm pages must not scan");

    eprintln!("total retained by 4 listings: {}", mib(previous - start));
    let stats = state.catalog_snapshots.store_stats();
    eprintln!(
        "registry: {} records, {} in all",
        stats.records,
        mib(stats.bytes as isize)
    );

    state.catalog_snapshots.settle().await;
    state.catalog_snapshots.expire();
    tokio::task::yield_now().await;
    eprintln!(
        "after dropping every listing: {} above baseline",
        mib(alloc::live_bytes() - start)
    );
}

fn home_item(server: usize, i: usize, paired: bool) -> serde_json::Value {
    let show = i / 100;
    let n = i % 100;
    let series = hex_id(2, server, show);
    let id = if n == 0 {
        series.clone()
    } else {
        hex_id(1, server, i)
    };
    let date = format!("2026-01-{:02}T00:00:00Z", 1 + show % 28);
    let watched = (1..=2).contains(&n);
    let mut data = json!({
        "Played": watched, "PlayCount": u32::from(watched),
        "PlaybackPositionTicks": if n == 3 { 50_000_000 } else { 0 },
        "IsFavorite": false, "Key": id, "ItemId": id
    });
    if n == 0 {
        let mut series = json!({"Id":id, "Name":format!("Series {server}-{show}"),
            "Type":"Series", "IsFolder":true, "UserData":data});
        if paired {
            series["ProviderIds"] = json!({"Tmdb":format!("{}-{show}",server/2)});
        }
        return series;
    }
    if n <= 3 {
        data["LastPlayedDate"] = json!(date);
    }
    json!({
        "Id": id, "Name": format!("Episode {server}-{i}"), "Type": "Episode",
        "MediaType": "Video", "SeriesId": series, "IndexNumber": n,
        "ParentIndexNumber": 1, "DateCreated": date, "UserData": data
    })
}

/// Separate mock servers page the inventory over HTTP. One series and 99
/// episodes per group, with contiguous history and a partially watched third
/// episode. No prebuilt response bodies or materialized mock catalogs.
#[tokio::test(flavor = "multi_thread", worker_threads = 12)]
#[ignore = "64 HTTP backends, 2,048,000 items, requires several GiB of RAM and disk"]
async fn scale_home_rows() {
    const SERVERS: usize = 64;
    let groups =
        std::env::var("SCALE_SHOWS_PER_SERVER").map_or(320, |v| v.parse::<usize>().unwrap());
    let count = groups * 100;
    let paired = std::env::var("SCALE_PAIRED").as_deref() == Ok("1");
    let database = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(database.path().join("home.db"))
                .create_if_missing(true)
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
                .busy_timeout(std::time::Duration::from_secs(120)),
        )
        .await
        .unwrap();
    let (mut state, _, sessions, servers) =
        crate::test_support::catalog::setup_servers(pool, SERVERS).await;
    let reconcile = std::env::var("SCALE_DEDUPLICATE").as_deref() == Ok("1");
    {
        let mut config = state.config.write().await;
        config.deduplicate_media = reconcile;
        config.merge_libraries = reconcile;
    }
    state.services.catalog_snapshots = std::sync::Arc::new(snapshots::CatalogSnapshots::new(
        crate::config::CatalogCacheSettings {
            max_bytes: 4 << 30,
            ..Default::default()
        },
    ));
    for (server, upstream) in servers.iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/Items"))
            .respond_with(move |req: &wiremock::Request| {
                let start: usize = query_value(req, "StartIndex")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let limit: usize = query_value(req, "Limit").unwrap().parse().unwrap();
                let items = (start..count.min(start + limit))
                    .map(|i| home_item(server, i, paired))
                    .collect::<Vec<_>>();
                ResponseTemplate::new(200).set_body_json(json!({
                    "Items": items, "TotalRecordCount": count, "StartIndex": start
                }))
            })
            .mount(upstream)
            .await;
    }
    let before = alloc::live_bytes();
    let start = Instant::now();
    let inventory = get_catalog(
        &state.services,
        request(
            "/Items?Recursive=true&Fields=DateCreated&Limit=1",
            &sessions,
        ),
    )
    .await
    .unwrap();
    let distinct_servers = if paired && reconcile {
        SERVERS / 2
    } else {
        SERVERS
    };
    assert_eq!(inventory["TotalRecordCount"], distinct_servers * count);
    eprintln!(
        "{SERVERS} servers, deduplication {reconcile}, paired {paired}, {} items, inventory {:?}, retained {}, peak {}",
        SERVERS * count,
        start.elapsed(),
        mib(alloc::live_bytes() - before),
        mib(alloc::peak_bytes() - before)
    );
    let requests =
        futures_util::future::join_all(servers.iter().map(|s| s.received_requests())).await;
    let counts: Vec<_> = requests.into_iter().map(|r| r.unwrap().len()).collect();
    assert!(counts.iter().all(|n| *n > 0));
    for pass in 0..=5 {
        let start = Instant::now();
        let read = |path: &'static str| {
            let response = get_catalog(&state.services, request(path, &sessions));
            async move {
                let began = Instant::now();
                let result = response.await;
                (result, began.elapsed())
            }
        };
        let ((latest, t_latest), (resume, t_resume), (next, t_next)) = tokio::join!(
            read("/Items/Latest?IncludeItemTypes=Episode&Limit=16"),
            read("/UserItems/Resume?MediaTypes=Video&Limit=12"),
            read("/Shows/NextUp?Limit=12")
        );
        let elapsed = start.elapsed();
        let (latest, resume, next) = (latest.unwrap(), resume.unwrap(), next.unwrap());
        assert_eq!(latest.as_array().unwrap().len(), 16);
        assert!(latest
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["Type"] == "Series"));
        for row in [resume, next] {
            assert_eq!(row["TotalRecordCount"], groups * distinct_servers);
            assert_eq!(row["Items"].as_array().unwrap().len(), 12);
            assert!(row["Items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["IndexNumber"] == 3));
        }
        eprintln!(
            "home pass {pass}: {elapsed:?} latest {t_latest:?} resume {t_resume:?} next {t_next:?}"
        );
    }
    for (s, n) in servers.iter().zip(counts) {
        assert_eq!(
            s.received_requests().await.unwrap().len(),
            n,
            "home rows must stay local"
        );
    }
    // Wiremock verifies on Drop with a synchronous executor. Dropping
    // all 64 in a single async poll can exhaust Tokio's cooperative budget.
    tokio::task::spawn_blocking(move || drop(servers))
        .await
        .unwrap();
}

/// What the names of the people in movies add to a copy.
#[test]
#[ignore = "process-wide heap measurement, run alone"]
fn scale_movie_credits() {
    use jellyswarrm_index::{BackendIds, Batch, LibraryCopy, PreparedPage, Reach};
    const MOVIES: usize = 20_000;
    let name = |n: usize| {
        let (first, last) = (n * 7919 % 9973, n * 104_729 % 49_999);
        format!("Name{first:x} Family{last:x}")
    };
    let movie = |i: usize, credited: bool| {
        let actors = (0..30).map(|n| (name(i * 31 % 40_000 + n * n), "Actor"));
        let people = actors.chain([(name(i % 9000), "Director")]);
        let people = people.map(|(name, kind)| json!({"Name": name, "Type": kind}));
        let plot = format!("{} meets {} and {}. ", name(i), name(i * 3), name(i * 5));
        let mut item = json!({
            "Id": hex_id(1, 1, i), "Name": format!("Movie {}", i * 7919), "Type": "Movie",
            "MediaType": "Video", "ProductionYear": 1950 + i % 75, "Overview": plot.repeat(4),
            "Genres": ["Drama", "Crime"], "ImageTags": {"Primary": hex_id(5, 1, i)},
            "ProviderIds": {"Tmdb": i.to_string()}
        });
        if credited {
            item["People"] = people.collect();
            item["Studios"] = json!([{"Name": name(i % 500)}]);
        }
        item
    };
    for credited in [false, true] {
        let before = alloc::live_bytes();
        let store = std::sync::Arc::<jellyswarrm_catalog::ItemStore>::default();
        let mut batch = Batch::new(store.clone());
        for start in (0..MOVIES).step_by(500) {
            let items = (start..start + 500).map(|i| {
                let mut item = serde_json::from_value(movie(i, credited)).unwrap();
                jellyswarrm_catalog::shorten_credits(&mut item);
                item
            });
            let items: Vec<_> = items.collect();
            let ids = items.iter().map(BackendIds::of).collect();
            batch.append(ids, PreparedPage::new(&store, items).unwrap());
        }
        let copy = LibraryCopy::new(batch, None);
        let retained = alloc::live_bytes() - before;
        let (read, until) = Default::default();
        let file = copy.save(Reach { read, until }, Vec::new()).unwrap();
        eprintln!(
            "{MOVIES} movies, credits: {credited}, in memory {}, on disk {}",
            mib(retained),
            mib(file.len() as isize)
        );
    }
}

/// Measure the shared copy separately from HTTP, ID translation and fixture creation.
#[test]
#[ignore = "process-wide heap measurement, run alone"]
fn scale_shared_copy() {
    use jellyswarrm_index::{BackendIds, Batch, LibraryCopy, PreparedPage};
    let count = episodes_per_server();
    let before = alloc::live_bytes();
    let store = std::sync::Arc::<jellyswarrm_catalog::ItemStore>::default();
    let mut batch = Batch::new(store.clone());
    let mut elapsed = std::time::Duration::ZERO;
    for start in (0..count).step_by(500) {
        let items: Vec<_> = (start..count.min(start + 500))
            .map(|i| serde_json::from_value(home_item(1, i, false)).unwrap())
            .collect();
        let now = Instant::now();
        let ids = items.iter().map(BackendIds::of).collect();
        batch.append(ids, PreparedPage::new(&store, items).unwrap());
        elapsed += now.elapsed();
    }
    let pending = alloc::live_bytes() - before;
    let now = Instant::now();
    let copy = LibraryCopy::new(batch, None);
    elapsed += now.elapsed();
    assert_eq!(copy.len(), count);
    eprintln!(
        "{count} items in {elapsed:?}, pending {}, retained {}, peak {}",
        mib(pending),
        mib(alloc::live_bytes() - before),
        mib(alloc::peak_bytes() - before)
    );
}
