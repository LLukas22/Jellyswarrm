use std::time::Duration;

use crate::{
    index::{
        report::{FetchOutcome, SourceOutcome},
        snapshots::*,
    },
    indexer::scan::PartialReason,
    media::storage::{Access, Indexed},
};

fn wanted(cache: &CatalogSnapshots, key: &str, user_data_revision: u64) -> Wanted {
    Wanted {
        key: key.into(),
        keys: None,
        user_data_revision,
        matches: 0,
        current_user_data: false,
        windowed: false,
        freshness: cache.listing_freshness(),
        follows: None,
        only_indexed: false,
        current: false,
    }
}

impl CatalogSnapshots {
    async fn materialize(
        self: &Arc<Self>,
        key: &str,
        user_data_revision: u64,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> Result<Arc<Snapshot>, ApplicationError> {
        let wanted = wanted(self, key, user_data_revision);
        self.get_or_build(&wanted, build).await
    }
}

#[tokio::test]
async fn coalesced_build_failure_preserves_its_storage_cause() {
    let snapshots = Arc::new(CatalogSnapshots::default());
    let error = match snapshots
        .materialize("failed", 0, async {
            Err(ApplicationError::Storage(sqlx::Error::RowNotFound))
        })
        .await
    {
        Ok(_) => panic!("failed builds cannot be cached"),
        Err(error) => error,
    };
    let mut cause: &(dyn std::error::Error + 'static) = &error;
    while !cause.is::<sqlx::Error>() {
        cause = cause
            .source()
            .expect("storage cause must survive shared cache errors");
    }

    assert!(snapshots
        .materialize("failed", 0, async { Ok(result(FetchOutcome::Complete)) })
        .await
        .is_ok());
}

fn result(outcome: FetchOutcome) -> SnapshotResponse {
    reported(outcome, 0)
}

fn reported(outcome: FetchOutcome, unavailable: usize) -> SnapshotResponse {
    SnapshotResponse {
        response: serde_json::json!({"Items": [{"Id": "a", "Future": {"kept": true}}, {"Id": "b"}], "TotalRecordCount": 2, "FutureEnvelope": 42}).into(),
        report: crate::index::report::CatalogReport::new(
            vec![SourceOutcome {
                server_id: jellyswarrm_media::ServerId::new(1),
                parent_id: Some("library".into()),
                outcome,
            }],
            unavailable,
        ),
        matches: None,
    }
}

#[tokio::test]
async fn degraded_outcomes_survive_materialization_but_are_not_cached() {
    let cache = Arc::new(CatalogSnapshots::default());
    for outcome in [
        FetchOutcome::Partial(PartialReason::Deadline),
        FetchOutcome::BoundedFeed,
    ] {
        let response = cache
            .materialize("query", 0, async move { Ok(result(outcome)) })
            .await
            .unwrap();
        assert_eq!(response.report.outcomes()[0].outcome, outcome);
        assert!(cache.cached("query").is_none());
    }
    cache
        .materialize("query", 0, async { Ok(result(FetchOutcome::Complete)) })
        .await
        .unwrap();
    let hit = cache
        .materialize("query", 0, async {
            panic!("complete result should be reused")
        })
        .await
        .unwrap();
    let page = hit.listing.page(Pagination {
        start_index: 0,
        limit: Some(1),
    });
    assert_eq!(page["Items"][0]["Future"]["kept"], true);
    assert_eq!(page["FutureEnvelope"], 42);
    assert_eq!(page["TotalRecordCount"], 2);
    assert_eq!(hit.report.outcomes()[0].outcome, FetchOutcome::Complete);
}

#[tokio::test]
async fn a_failed_outage_refresh_stays_due_until_a_successful_retry() {
    let cache = Arc::new(CatalogSnapshots::default());
    let build = || {
        cache.materialize("outage", 0, async {
            Ok(reported(FetchOutcome::Complete, 1))
        })
    };
    let old = build().await.unwrap();
    cache.age();
    assert!(cache
        .materialize("outage", 0, async {
            Err(ApplicationError::Storage(sqlx::Error::RowNotFound))
        })
        .await
        .is_err());
    let retry = build().await.unwrap();
    assert!(!Arc::ptr_eq(&old, &retry));
    let hit = cache
        .materialize("outage", 0, async {
            panic!("a successful retry should be reused")
        })
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&retry, &hit));
}

#[tokio::test]
async fn stale_snapshots_are_served_while_one_rebuild_runs() {
    let cache = Arc::new(CatalogSnapshots::default());
    cache
        .materialize("query", 0, async { Ok(result(FetchOutcome::Complete)) })
        .await
        .unwrap();
    cache.age();
    let release = Arc::new(tokio::sync::Notify::new());
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for _ in 0..3 {
        let (release, builds) = (release.clone(), builds.clone());
        let stale = cache
            .materialize("query", 0, async move {
                builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                release.notified().await;
                let mut fresh = result(FetchOutcome::Complete);
                let SnapshotBody::Json(response) = &mut fresh.response else {
                    unreachable!("test listings are JSON")
                };
                response["FutureEnvelope"] = 43.into();
                Ok(fresh)
            })
            .await
            .unwrap();
        assert_eq!(
            stale.listing.page(Pagination::unbounded())["FutureEnvelope"],
            42
        );
    }
    tokio::task::yield_now().await;
    assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 1);
    release.notify_one();
    cache.settle().await;
    let fresh = cache
        .materialize("query", 0, async { panic!("fresh snapshot is reused") })
        .await
        .unwrap();
    assert_eq!(
        fresh.listing.page(Pagination::unbounded())["FutureEnvelope"],
        43
    );
}

#[tokio::test]
async fn a_slow_rebuild_goes_on_and_only_its_first_reader_waits() {
    let state = crate::test_support::MediaFixture::in_memory().await;
    let as_of = state.media_storage.begin_media_reconciliation().await;
    let indexed = FetchOutcome::Indexed(Indexed {
        as_of: as_of.unwrap(),
        access: Access {
            audience: 0,
            since: None,
        },
    });
    let kinds = [
        (indexed, 0, REBUILT_WITHIN),
        (FetchOutcome::Complete, 1, FEED_WAIT),
    ];
    let checks = kinds.map(|(outcome, unavailable, patience)| async move {
        let cache = Arc::new(CatalogSnapshots::default());
        let old = cache.materialize(
            "query",
            0,
            async move { Ok(reported(outcome, unavailable)) },
        );
        let old = old.await.unwrap();
        cache.age();
        let release = Arc::new(tokio::sync::Notify::new());
        let began = Instant::now();
        for _ in 0..2 {
            let release = release.clone();
            let rebuild = async move {
                release.notified().await;
                Ok(reported(outcome, unavailable))
            };
            let served = cache.materialize("query", 0, rebuild).await.unwrap();
            assert!(Arc::ptr_eq(&old, &served));
        }
        let waited = began.elapsed();
        assert!(
            waited >= patience && waited < patience * 3 / 2,
            "{waited:?}"
        );
        release.notify_one();
        cache.settle().await;
        let new = cache
            .materialize("query", 0, async { panic!("the rebuild is reused") })
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
    });
    futures_util::future::join_all(checks).await;
}

#[tokio::test]
async fn degraded_rebuilds_keep_the_stale_complete_snapshot() {
    let cache = Arc::new(CatalogSnapshots::default());
    cache
        .materialize("query", 0, async { Ok(result(FetchOutcome::Complete)) })
        .await
        .unwrap();
    cache.age();
    cache
        .materialize("query", 0, async {
            Ok(result(FetchOutcome::Partial(PartialReason::Deadline)))
        })
        .await
        .unwrap();
    cache.settle().await;
    let kept = cache.cached("query").unwrap();
    assert_eq!(kept.report.outcomes()[0].outcome, FetchOutcome::Complete);
    // A backend that keeps failing must not cost a full scan per request:
    // the next attempt waits another freshness period.
    cache
        .materialize("query", 0, async {
            panic!("rebuilds are not retried on every request")
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_panicking_build_does_not_poison_its_query() {
    let cache = Arc::new(CatalogSnapshots::default());
    let panicked = cache
        .materialize("query", 0, async {
            if true {
                panic!("build bug");
            }
            Ok(result(FetchOutcome::Complete))
        })
        .await;
    assert!(panicked.is_err());
    cache
        .materialize("query", 0, async { Ok(result(FetchOutcome::Complete)) })
        .await
        .expect("the next request builds again");
}

#[tokio::test]
async fn a_cache_without_room_still_coalesces_but_keeps_nothing() {
    let cache = Arc::new(CatalogSnapshots::new(CatalogCacheSettings {
        max_bytes: 0,
        ..CatalogCacheSettings::default()
    }));
    cache
        .materialize("query", 0, async { Ok(result(FetchOutcome::Complete)) })
        .await
        .unwrap();
    assert!(cache.cached("query").is_none());
}

fn listing(ids: impl Iterator<Item = usize>) -> SnapshotResponse {
    let items = ids
        .map(|id| serde_json::json!({"Id": id.to_string(), "Overview": "x".repeat(200)}))
        .collect::<Vec<_>>();
    let mut complete = result(FetchOutcome::Complete);
    complete.response = serde_json::json!({"TotalRecordCount": items.len(), "Items": items}).into();
    complete
}

async fn build(cache: &Arc<CatalogSnapshots>, key: &str, response: SnapshotResponse) {
    cache
        .materialize(key, 0, async move { Ok(response) })
        .await
        .unwrap();
}

#[tokio::test]
async fn shared_items_are_charged_once_and_least_recently_used_listings_go_first() {
    let probe = Arc::new(CatalogSnapshots::default());
    build(&probe, "probe", listing(0..100)).await;
    let one = probe.retained_bytes();
    drop(probe);

    let budget = |factor: usize| {
        Arc::new(CatalogSnapshots::new(CatalogCacheSettings {
            max_bytes: (one * factor / 4) as u64,
            ..CatalogCacheSettings::default()
        }))
    };

    // Another order of the same items costs only its own entry list.
    let cache = budget(7);
    build(&cache, "by-name", listing(0..100)).await;
    build(&cache, "reversed", listing((0..100).rev())).await;
    assert!(cache.cached("by-name").is_some());
    assert!(cache.cached("reversed").is_some());
    assert_eq!(cache.store_stats().records, 100);
    assert!(cache.retained_bytes() < one * 5 / 4);
    // Evicting "reversed" frees only its entry list, so eviction goes on
    // until the shared records are released too.
    build(&cache, "other", listing(100..200)).await;
    assert!(cache.cached("reversed").is_none());
    assert!(cache.cached("by-name").is_none());
    assert!(cache.cached("other").is_some());
    assert_eq!(cache.store_stats().records, 100);
    assert!(cache.retained_bytes() <= one * 7 / 4);

    // Distinct listings: the least recently used one goes first.
    let cache = budget(10);
    build(&cache, "a", listing(0..100)).await;
    build(&cache, "b", listing(100..200)).await;
    assert!(cache.cached("a").is_some());
    build(&cache, "c", listing(200..300)).await;
    assert!(cache.cached("b").is_none());
    assert!(cache.cached("a").is_some());
    assert!(cache.cached("c").is_some());

    // A listing larger than the whole budget is served but flushes nothing.
    // Leave enough rows to exceed it even after dictionary compression.
    let oversized = cache
        .materialize("oversized", 0, async { Ok(listing(300..1_300)) })
        .await
        .unwrap();
    assert_eq!(oversized.listing.len(), 1_000);
    assert!(oversized.listing.standalone_bytes() > one * 10 / 4);
    assert!(cache.cached("oversized").is_none());
    assert!(cache.is_oversized("oversized"));
    assert!(cache.cached("a").is_some());
    assert!(cache.cached("c").is_some());
    // Records held by an uncached reader or a scan in progress are not
    // charged, so admitting a small listing evicts nothing.
    assert!(cache.store_stats().bytes > (one * 10 / 4));
    build(&cache, "d", listing(1_300..1_310)).await;
    assert!(cache.cached("a").is_some());
    assert!(cache.cached("c").is_some());
    assert!(cache.cached("d").is_some());
    drop(oversized);
    assert_eq!(cache.store_stats().records, 210);

    // A rebuild that outgrew the budget retires the listing it replaces.
    cache.age();
    cache
        .materialize("d", 0, async { Ok(listing(2_000..3_000)) })
        .await
        .unwrap();
    cache.settle().await;
    assert!(cache.cached("d").is_none());
    assert_eq!(cache.store_stats().records, 200);

    cache.invalidate_all();
    assert_eq!(cache.store_stats(), Default::default());
    assert_eq!(cache.retained_bytes(), 0);
}

#[tokio::test]
async fn an_older_build_never_replaces_a_listing_with_newer_user_data() {
    let cache = Arc::new(CatalogSnapshots::default());
    let release = Arc::new(tokio::sync::Notify::new());
    let older = {
        let (cache, release) = (cache.clone(), release.clone());
        tokio::spawn(async move {
            cache
                .materialize("query", 0, async move {
                    release.notified().await;
                    Ok(listing(0..1))
                })
                .await
                .map(|_| ())
        })
    };
    tokio::task::yield_now().await;
    // A caller that needs revision 1 does not join the revision 0 build.
    cache
        .get_or_build(
            &Wanted {
                current_user_data: true,
                ..wanted(&cache, "query", 1)
            },
            async { Ok(listing(0..2)) },
        )
        .await
        .unwrap();
    release.notify_one();
    older.await.unwrap().unwrap();
    cache.settle().await;
    let kept = cache.cached("query").unwrap();
    assert_eq!((kept.user_data_revision, kept.listing.len()), (1, 2));
}

#[tokio::test]
async fn expired_listings_release_their_items() {
    let cache = Arc::new(CatalogSnapshots::new(CatalogCacheSettings {
        fresh_for: Duration::from_millis(5),
        max_age: Duration::from_millis(20),
        ..CatalogCacheSettings::default()
    }));
    build(&cache, "query", listing(0..10)).await;
    assert_eq!(cache.store_stats().records, 10);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(cache.cached("query").is_none());
    assert_eq!(cache.store_stats(), Default::default());
}

#[tokio::test]
async fn a_reader_keeps_an_evicted_listing_readable() {
    let cache = Arc::new(CatalogSnapshots::default());
    build(&cache, "query", listing(0..10)).await;
    let reader = cache.cached("query").unwrap();
    cache.invalidate_all();
    assert_eq!(cache.store_stats().records, 10);
    assert_eq!(
        reader.listing.page(Pagination::unbounded())["Items"][9]["Id"],
        "9"
    );
    drop(reader);
    assert_eq!(cache.store_stats(), Default::default());
}

#[tokio::test]
async fn abandoned_builds_still_complete_and_are_cached() {
    let cache = Arc::new(CatalogSnapshots::default());
    let abandoned = tokio::time::timeout(
        Duration::from_millis(10),
        cache.materialize("query", 0, async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(result(FetchOutcome::Complete))
        }),
    )
    .await;
    assert!(abandoned.is_err(), "the client gave up first");
    cache.settle().await;
    assert!(cache.cached("query").is_some());
}
