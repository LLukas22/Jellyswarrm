//! Federated catalog snapshot regressions through the owning application service.
use crate::{
    index::{
        read::ListingPlan,
        snapshots::SnapshotResponse,
        sources::{Combine, Sources},
    },
    test_support::catalog::{request, setup},
};

#[tokio::test]
async fn a_mutation_fences_inflight_builds_without_invalidating_another_viewer() {
    let (state, _, sessions, _) = setup().await;
    let state = state.services.clone();
    let sources = Sources {
        targets: Vec::new(),
        skipped: 0,
        combine: Combine::Interleave,
    };
    let prepare = |viewer: &str| {
        let mut request = request("/Items?Limit=1", &sessions);
        request.context = crate::request::caller::RequestContext::new(
            &request.http,
            None,
            None,
            None,
            Some(crate::libraries::service::VirtualLibraryAccessScope::new(
                viewer,
                [],
            )),
        );
        request
    };
    let old = prepare("viewer");
    let (old, _) = ListingPlan::prepare(&state, &old, old.catalog_query(), &sources).await;
    let other = prepare("other");
    let (other, _) = ListingPlan::prepare(&state, &other, other.catalog_query(), &sources).await;
    let value = |name: &'static str| SnapshotResponse {
        response:
            serde_json::json!({"Items": [{"Id": name}], "TotalRecordCount": 1, "StartIndex": 0})
                .into(),
        report: crate::index::report::CatalogReport::new(Vec::new(), 0),
        matches: None,
    };
    let _ = other
        .serve(&state, async move { Ok(value("other")) })
        .await
        .unwrap();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let old_build = old.serve(&state, {
        let (started, release) = (started.clone(), release.clone());
        async move {
            started.notify_one();
            release.notified().await;
            Ok(value("old"))
        }
    });
    let mutation = async {
        started.notified().await;
        state.catalog_snapshots.invalidate_viewer("viewer");
        release.notify_one();
    };
    let (old, ()) = tokio::join!(old_build, mutation);
    assert_eq!(old.unwrap().into_json().unwrap()["Items"][0]["Id"], "old");
    let fresh = prepare("viewer");
    let (fresh, _) = ListingPlan::prepare(&state, &fresh, fresh.catalog_query(), &sources).await;
    assert_eq!(
        fresh
            .serve(&state, async move { Ok(value("new")) })
            .await
            .unwrap()
            .into_json()
            .unwrap()["Items"][0]["Id"],
        "new"
    );
    let other = prepare("other");
    let (other, _) = ListingPlan::prepare(&state, &other, other.catalog_query(), &sources).await;
    assert_eq!(
        other
            .serve(&state, async {
                panic!("another viewer's snapshot must survive")
            })
            .await
            .unwrap()
            .into_json()
            .unwrap()["Items"][0]["Id"],
        "other"
    );
}
