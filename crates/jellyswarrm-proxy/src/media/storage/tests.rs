//! Regression coverage for persisted mappings, version groups, and reconciliation evidence.
use std::str::FromStr;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use jellyswarrm_media::{NamedKind, SeriesPosition};

use crate::persistence::MIGRATOR;

use super::{inventory::Evidence, *};
use crate::config::MediaStreamingMode;
use crate::servers::url::ServerUrl;

async fn foreign_key_pool() -> SqlitePool {
    let options = SqliteConnectOptions::from_str("sqlite::memory:")
        .unwrap()
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap()
}

pub(super) async fn migrated_service() -> (SqlitePool, MediaStorageService) {
    let pool = foreign_key_pool().await;
    MIGRATOR.run(&pool).await.unwrap();
    let service = MediaStorageService::new(pool.clone());
    (pool, service)
}

pub(super) fn tmdb_movie_observation(
    virtual_media_id: &str,
    provider_id: &str,
) -> MediaObservation {
    MediaObservation {
        virtual_media_id: virtual_media_id.into(),
        kind: MediaKind::Movie,
        aliases: BTreeSet::from([MediaAlias {
            provider: jellyswarrm_media::MediaProvider::Tmdb,
            kind: jellyswarrm_media::MediaKind::Movie,
            provider_id: provider_id.to_string(),
        }]),
    }
}

pub(super) async fn assert_no_foreign_key_violations(pool: &SqlitePool) {
    let violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(pool)
        .await
        .unwrap();
    assert!(violations.is_empty());
}

#[tokio::test]
async fn episode_continuity_parent_uses_persisted_viewer_scoped_unambiguous_identity() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server_with_url(&pool, "http://episodes:8096").await;
    let mut members = Vec::new();
    for original in ["episode-a", "episode-b"] {
        members.push(
            service
                .get_or_create_media_mapping(&original.into(), &server)
                .await
                .unwrap(),
        );
    }
    let mut aggregate = String::new();
    for (scope, viewer, parent) in [
        ("aggregate:one", "alice", "alice-show"),
        ("aggregate:two", "bob", "bob-show"),
    ] {
        let episode = serde_json::from_value(serde_json::json!({
            "Id":"episode", "Type":"Episode", "ParentIndexNumber":1, "IndexNumber":1
        }))
        .unwrap();
        let snapshots = vec![MediaCatalogSnapshot {
            indexed: None,
            source_key: "episodes".into(),
            server_id: server.id,
            complete: false,
            observations: members
                .iter()
                .map(|member| MediaObservation {
                    virtual_media_id: member.virtual_media_id.clone(),
                    kind: MediaKind::Episode,
                    aliases: BTreeSet::from([SeriesPosition::of(&episode).unwrap().alias(parent)]),
                })
                .collect(),
        }];
        let generation = service.begin_media_reconciliation().await.unwrap();
        let groups = service
            .reconcile_media_catalog(scope, viewer, generation, &snapshots, false)
            .await
            .unwrap();
        let id = &groups[&members[0].virtual_media_id].virtual_media_id;
        assert_eq!(
            service
                .get_episode_series_id(id, viewer)
                .await
                .unwrap()
                .as_deref(),
            Some(parent)
        );
        if viewer == "alice" {
            aggregate = id.as_str().to_owned();
        }
    }
    assert_eq!(
        service
            .get_episode_series_id(&members[0].virtual_media_id, "alice")
            .await
            .unwrap()
            .as_deref(),
        Some("alice-show")
    );
    assert_eq!(
        service
            .get_episode_series_id(&aggregate.as_str().into(), "bob")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        service
            .get_episode_series_id(&members[0].virtual_media_id, "unknown")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        service
            .get_episode_series_id(&"missing".into(), "alice")
            .await
            .unwrap(),
        None
    );

    // Another catalog for the same viewer disagrees about this member's show.
    // Do not guess which series should inherit a previous playback's preference.
    let episode = serde_json::from_value(serde_json::json!({
        "Id":"episode", "Type":"Episode", "ParentIndexNumber":1, "IndexNumber":1
    }))
    .unwrap();
    let generation = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog(
            "aggregate:other",
            "alice",
            generation,
            &[MediaCatalogSnapshot {
                indexed: None,
                source_key: "other".into(),
                server_id: server.id,
                complete: false,
                observations: vec![MediaObservation {
                    virtual_media_id: members[0].virtual_media_id.clone(),
                    kind: MediaKind::Episode,
                    aliases: BTreeSet::from([SeriesPosition::of(&episode)
                        .unwrap()
                        .alias("other-show")]),
                }],
            }],
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .get_episode_series_id(&members[0].virtual_media_id, "alice")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn inventory_authority_requires_matching_source_identity_and_nonempty_coverage() {
    let snapshot = || MediaCatalogSnapshot {
        indexed: None,
        source_key: "source".into(),
        server_id: ServerId::new(1),
        complete: true,
        observations: Vec::new(),
    };
    let source = |key: &str, server| InventorySourceEvidence {
        source_key: key.into(),
        server_id: ServerId::new(server),
        status: InventorySourceStatus::Complete,
    };
    let coverage = || MediaKind::ALL.into_iter().collect();
    assert!(InventoryUpdate::validated_inventory(
        vec![snapshot()],
        BTreeSet::new(),
        &[source("source", 1)],
        0
    )
    .is_err());
    assert!(InventoryUpdate::validated_inventory(vec![snapshot()], coverage(), &[], 0).is_err());
    assert!(InventoryUpdate::validated_inventory(
        vec![snapshot()],
        coverage(),
        &[source("other", 1)],
        0
    )
    .is_err());
    assert!(InventoryUpdate::validated_inventory(
        vec![snapshot()],
        coverage(),
        &[source("source", 2)],
        0
    )
    .is_err());
    assert!(InventoryUpdate::validated_inventory(
        vec![snapshot()],
        coverage(),
        &[source("source", 1), source("source", 1)],
        0
    )
    .is_err());
    assert!(InventoryUpdate::validated_inventory(
        vec![snapshot(), snapshot()],
        coverage(),
        &[source("source", 1)],
        0
    )
    .is_err());
    assert!(InventoryUpdate::validated_inventory(
        Vec::new(),
        coverage(),
        &[source("source", 1)],
        0
    )
    .is_err());
}

#[tokio::test]
async fn validated_inventory_keeps_observations_bounded_and_missing_sources_non_authoritative() {
    let (pool, service) = migrated_service().await;
    let servers = [
        create_test_server_with_url(&pool, "http://authority-one:8096").await,
        create_test_server_with_url(&pool, "http://authority-two:8096").await,
    ];
    let mut snapshots = Vec::new();
    for server in &servers {
        let mapping = service
            .get_or_create_media_mapping(&"movie".into(), server)
            .await
            .unwrap();
        snapshots.push(MediaCatalogSnapshot {
            indexed: None,
            source_key: format!("source-{}", server.id),
            server_id: server.id,
            complete: false,
            observations: vec![tmdb_movie_observation(
                mapping.virtual_media_id.as_str(),
                "42",
            )],
        });
    }
    let evidence = |status| {
        snapshots
            .iter()
            .map(|snapshot| InventorySourceEvidence {
                source_key: snapshot.source_key.clone(),
                server_id: snapshot.server_id,
                status,
            })
            .collect::<Vec<_>>()
    };
    let coverage = || MediaKind::ALL.into_iter().collect();
    let generation = service.begin_media_reconciliation().await.unwrap();
    let update = InventoryUpdate::validated_inventory(
        snapshots.clone(),
        coverage(),
        &evidence(InventorySourceStatus::Complete),
        0,
    )
    .unwrap();
    service
        .apply_inventory_update("authority", "viewer", generation, update)
        .await
        .unwrap();
    let empty = snapshots
        .iter()
        .cloned()
        .map(|mut snapshot| {
            snapshot.complete = true; // Cannot grant authority through this old flag.
            snapshot.observations.clear();
            snapshot
        })
        .collect::<Vec<_>>();
    let count = || sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM movie_catalog_sightings");
    assert_eq!(count().fetch_one(&pool).await.unwrap(), 2);
    for status in [
        None,
        Some(InventorySourceStatus::Bounded),
        Some(InventorySourceStatus::Incomplete),
    ] {
        let generation = service.begin_media_reconciliation().await.unwrap();
        let update = match status {
            None => InventoryUpdate::Observations(empty.clone()),
            Some(status) => InventoryUpdate::validated_inventory(
                empty.clone(),
                coverage(),
                &evidence(status),
                0,
            )
            .unwrap(),
        };
        service
            .apply_inventory_update("authority", "viewer", generation, update)
            .await
            .unwrap();
        assert_eq!(count().fetch_one(&pool).await.unwrap(), 2);
    }
    // The successful source may replace its own inventory; an unavailable
    // sibling must not be removed just because it supplied no snapshot.
    let generation = service.begin_media_reconciliation().await.unwrap();
    let update = InventoryUpdate::validated_inventory(
        empty[..1].to_vec(),
        coverage(),
        &evidence(InventorySourceStatus::Complete)[..1],
        1,
    )
    .unwrap();
    service
        .apply_inventory_update("authority", "viewer", generation, update)
        .await
        .unwrap();
    assert_eq!(count().fetch_one(&pool).await.unwrap(), 1);
    let generation = service.begin_media_reconciliation().await.unwrap();
    let update = InventoryUpdate::validated_inventory(
        empty,
        coverage(),
        &evidence(InventorySourceStatus::Complete),
        0,
    )
    .unwrap();
    service
        .apply_inventory_update("authority", "viewer", generation, update)
        .await
        .unwrap();
    assert_eq!(count().fetch_one(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn typed_inventory_removals_fence_old_scans_without_pruning_other_types() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server_with_url(&pool, "http://typed:8096").await;
    let mut observations = Vec::new();
    for kind in MediaKind::ALL {
        let mapping = service
            .get_or_create_media_mapping(&kind.as_str().into(), &server)
            .await
            .unwrap();
        let mut observation = tmdb_movie_observation(mapping.virtual_media_id.as_str(), "42");
        observation.kind = kind;
        observation.aliases = observation
            .aliases
            .into_iter()
            .map(|mut alias| {
                alias.kind = kind;
                alias
            })
            .collect();
        observations.push(observation);
    }
    // A type is known even if the backend supplies no provider IDs.
    let unknown = service
        .get_or_create_media_mapping(&"unidentified-movie".into(), &server)
        .await
        .unwrap();
    observations.push(MediaObservation {
        virtual_media_id: unknown.virtual_media_id,
        kind: MediaKind::Movie,
        aliases: BTreeSet::new(),
    });
    let snapshot = |observations, complete| MediaCatalogSnapshot {
        indexed: None,
        source_key: "library".into(),
        server_id: server.id,
        complete,
        observations,
    };
    let (scope, viewer) = ("configured:library", "viewer");
    let seed = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog(
            scope,
            viewer,
            seed,
            &[snapshot(observations.clone(), true)],
            true,
        )
        .await
        .unwrap();
    let old_full = service.begin_media_reconciliation().await.unwrap();
    let movie_refresh = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_inventory(
            scope,
            viewer,
            movie_refresh,
            Evidence {
                snapshots: &[snapshot(vec![], true)],
                prune_missing_sources: true,
                kinds: &BTreeSet::from([MediaKind::Movie]),
                is_published: false,
            },
        )
        .await
        .unwrap();
    // Neither a delayed full inventory nor a delayed additive observation can
    // resurrect the deleted movies. Other types from that scan remain valid.
    for complete in [false, true] {
        service
            .reconcile_media_catalog(
                scope,
                viewer,
                old_full,
                &[snapshot(observations.clone(), complete)],
                complete,
            )
            .await
            .unwrap();
    }
    let kinds: Vec<(String,)> = sqlx::query_as("SELECT member.media_kind FROM movie_catalog_active active JOIN movie_version_members member USING (scope_id, media_mapping_id) ORDER BY member.media_kind")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(
        kinds,
        [
            "audio",
            "episode",
            "musicalbum",
            "musicartist",
            "season",
            "series"
        ]
        .map(|kind| (kind.to_owned(),))
    );

    // A later positive observation must survive an older empty typed refresh.
    let delayed = service.begin_media_reconciliation().await.unwrap();
    let recovered = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog(
            scope,
            viewer,
            recovered,
            &[snapshot(vec![observations[0].clone()], false)],
            false,
        )
        .await
        .unwrap();
    service
        .reconcile_inventory(
            scope,
            viewer,
            delayed,
            Evidence {
                snapshots: &[snapshot(vec![], true)],
                prune_missing_sources: false,
                kinds: &BTreeSet::from([MediaKind::Movie]),
                is_published: false,
            },
        )
        .await
        .unwrap();
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_sightings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, MediaKind::ALL.len() as i64);
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn typed_inventory_migration_preserves_ids_and_backfills_existing_members() {
    let (pool, service) = migrated_service().await;
    let mut snapshots = copies_of_a_movie(&pool, &service, &["upgrade", "sibling"]).await;
    let generation = service.begin_media_reconciliation().await.unwrap();
    let groups = service
        .reconcile_media_catalog("configured:library", "viewer", generation, &snapshots, true)
        .await
        .unwrap();
    let id = &groups[&snapshots[0].observations[0].virtual_media_id].virtual_media_id;
    MIGRATOR.undo(&pool, 20260926010000).await.unwrap();
    // Exercise the legacy unqualified movie-provider representation as well.
    sqlx::query("UPDATE movie_version_aliases SET provider = 'tmdb'")
        .execute(&pool)
        .await
        .unwrap();
    MIGRATOR.run(&pool).await.unwrap();
    assert_eq!(service.copies(id, None).await.unwrap().len(), 2);
    let kinds: Vec<String> = sqlx::query_scalar("SELECT media_kind FROM movie_version_members")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(kinds, ["movie", "movie"]);
    for snapshot in &mut snapshots {
        snapshot.observations.clear();
    }
    let generation = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_inventory(
            "configured:library",
            "viewer",
            generation,
            Evidence {
                snapshots: &snapshots,
                prune_missing_sources: false,
                kinds: &BTreeSet::from([MediaKind::Movie]),
                is_published: false,
            },
        )
        .await
        .unwrap();
    assert!(service.copies(id, None).await.unwrap().is_empty());
    assert_no_foreign_key_violations(&pool).await;
}

/// One movie on each of `servers`, as their libraries list it.
pub(super) async fn copies_of_a_movie(
    pool: &SqlitePool,
    service: &MediaStorageService,
    servers: &[&str],
) -> Vec<MediaCatalogSnapshot> {
    let mut snapshots = Vec::new();
    for name in servers {
        let server = create_test_server_with_url(pool, &format!("http://{name}:8096")).await;
        let copy = service.virtual_media_id("movie", &server).await.unwrap();
        snapshots.push(MediaCatalogSnapshot {
            indexed: None,
            source_key: (*name).into(),
            server_id: server.id,
            complete: true,
            observations: vec![tmdb_movie_observation(&copy, "42")],
        });
    }
    snapshots
}

async fn create_test_server(pool: &SqlitePool) -> Server {
    create_test_server_with_url(pool, "http://localhost:8096").await
}

pub(super) async fn create_test_server_with_url(pool: &SqlitePool, url: &str) -> Server {
    let now = chrono::Utc::now();
    let result = sqlx::query(
        r#"
        INSERT INTO servers (name, url, priority, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?)
        "#,
    )
    .bind(url)
    .bind(url)
    .bind(100)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();

    Server {
        id: ServerId::new(result.last_insert_rowid()),
        name: "Test Server".to_string(),
        url: ServerUrl::parse(url).unwrap(),
        priority: 100,
        media_streaming_mode: MediaStreamingMode::Redirect,
    }
}

#[tokio::test]
async fn playback_source_observations_preserve_siblings_and_respect_full_refresh_generations() {
    let (pool, service) = migrated_service().await;
    let mut snapshots = copies_of_a_movie(&pool, &service, &["sibling"]).await;
    let server = create_test_server(&pool).await;
    let owner = service
        .get_or_create_media_mapping(&"owner".into(), &server)
        .await
        .unwrap();
    let source_a = service
        .get_or_create_media_mapping(&"source-a".into(), &server)
        .await
        .unwrap();
    let source_b = service
        .get_or_create_media_mapping(&"source-b".into(), &server)
        .await
        .unwrap();
    snapshots.push(MediaCatalogSnapshot {
        indexed: None,
        source_key: "library".into(),
        server_id: server.id,
        complete: true,
        observations: vec![tmdb_movie_observation(
            owner.virtual_media_id.as_str(),
            "42",
        )],
    });
    let initial = service.begin_media_reconciliation().await.unwrap();
    let groups = service
        .reconcile_media_catalog("scope", "viewer", initial, &snapshots, true)
        .await
        .unwrap();
    let group = service
        .get_media_version_group(&groups[&owner.virtual_media_id].virtual_media_id)
        .await
        .unwrap()
        .unwrap();
    let observation = |source: &MediaMapping| MediaVersionSourceObservation {
        member_mapping_id: owner.id,
        source_virtual_id: source.virtual_media_id.clone(),
    };
    assert!(service
        .store_media_version_sources(
            VersionCoverage::Complete,
            group.id,
            initial,
            &[owner.id],
            &[observation(&source_a), observation(&source_b)]
        )
        .await
        .unwrap());
    let playback = service.begin_media_reconciliation().await.unwrap();
    assert!(service
        .store_media_version_sources(
            VersionCoverage::Partial,
            group.id,
            playback,
            &[owner.id],
            &[observation(&source_a)]
        )
        .await
        .unwrap());
    assert!(service
        .get_media_version_source_route(group.id, &source_b.virtual_media_id)
        .await
        .unwrap()
        .is_some());
    let stale = service.begin_media_reconciliation().await.unwrap();
    let refresh = service.begin_media_reconciliation().await.unwrap();
    // A complete detail refresh still removes a deleted source.
    assert!(service
        .store_media_version_sources(
            VersionCoverage::Complete,
            group.id,
            refresh,
            &[owner.id],
            &[observation(&source_a)]
        )
        .await
        .unwrap());
    assert!(service
        .get_media_version_source_route(group.id, &source_b.virtual_media_id)
        .await
        .unwrap()
        .is_none());
    // An older in-flight playback response must not resurrect it.
    assert!(!service
        .store_media_version_sources(
            VersionCoverage::Partial,
            group.id,
            stale,
            &[owner.id],
            &[observation(&source_b)]
        )
        .await
        .unwrap());
    assert!(service
        .get_media_version_source_route(group.id, &source_b.virtual_media_id)
        .await
        .unwrap()
        .is_none());
    let fresh = service.begin_media_reconciliation().await.unwrap();
    assert!(service
        .store_media_version_sources(
            VersionCoverage::Partial,
            group.id,
            fresh,
            &[owner.id],
            &[observation(&source_b)]
        )
        .await
        .unwrap());
    for source in [&source_a, &source_b] {
        assert!(service
            .get_media_version_source_route(group.id, &source.virtual_media_id)
            .await
            .unwrap()
            .is_some());
    }
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn parent_navigation_accepts_filtered_subsets_but_rejects_incomparable_groups() {
    let (pool, service) = migrated_service().await;
    let mut snapshots = Vec::new();
    for index in 0..3 {
        let server =
            create_test_server_with_url(&pool, &format!("http://server-{index}:8096")).await;
        let mapping = service
            .get_or_create_media_mapping(&"series".into(), &server)
            .await
            .unwrap();
        snapshots.push(MediaCatalogSnapshot {
            indexed: None,
            source_key: server.url.to_string(),
            server_id: server.id,
            complete: false,
            observations: vec![MediaObservation {
                virtual_media_id: mapping.virtual_media_id,
                kind: MediaKind::Series,
                aliases: BTreeSet::from([MediaAlias {
                    provider: jellyswarrm_media::MediaProvider::Tmdb,
                    kind: jellyswarrm_media::MediaKind::Series,
                    provider_id: "42".into(),
                }]),
            }],
        });
    }
    let member = &snapshots[0].observations[0].virtual_media_id;
    let generation = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog("search:", "viewer", generation, &snapshots[..2], false)
        .await
        .unwrap();
    let generation = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog(
            "latest:",
            "viewer",
            generation,
            &[snapshots[0].clone(), snapshots[2].clone()],
            false,
        )
        .await
        .unwrap();
    assert!(service
        .get_media_parent_group_id(member, Some("viewer"), &[])
        .await
        .unwrap()
        .is_none());
    let generation = service.begin_media_reconciliation().await.unwrap();
    let groups = service
        .reconcile_media_catalog(
            "configured:library",
            "viewer",
            generation,
            &snapshots,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .get_media_parent_group_id(member, Some("viewer"), &[])
            .await
            .unwrap()
            .as_ref()
            .map(|id| id.as_str()),
        Some(groups[member].virtual_media_id.as_str())
    );
    assert!(service
        .get_media_parent_group_id(member, Some("another-viewer"), &[])
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn test_media_storage_service() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server(&pool).await;

    // Create media mapping
    let mapping = service
        .get_or_create_media_mapping(&"original-media-123".into(), &server)
        .await
        .unwrap();

    assert_eq!(mapping.original_media_id.as_str(), "original-media-123");
    assert_eq!(mapping.server_id, server.id);

    // Get mapping by virtual ID
    let item = service
        .item(&mapping.virtual_media_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.mapping.id, mapping.id);
    assert_eq!(
        item.mapping.original_media_id.as_str(),
        "original-media-123"
    );
    assert_eq!(item.server.url.as_str(), "http://localhost:8096");
}

#[tokio::test]
async fn stored_virtual_ids_are_read_back_verbatim() {
    // Dashed and uppercase: reading a row must not normalize the ID it holds.
    const RAW: &str = "550E8400-E29B-41D4-A716-446655440000";
    let (pool, service) = migrated_service().await;
    let server = create_test_server_with_url(&pool, "http://verbatim:8096").await;
    let original = "original".into();
    service
        .get_or_create_media_mapping(&original, &server)
        .await
        .unwrap();
    sqlx::query("UPDATE media_mappings SET virtual_media_id = ?")
        .bind(RAW)
        .execute(&pool)
        .await
        .unwrap();
    let mapping = service
        .get_media_mapping_by_original(&original, server.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mapping.virtual_media_id.as_str(), RAW);
}

#[tokio::test]
async fn older_full_catalog_merges_after_newer_filtered_catalog() {
    check_older_full_catalog(false).await;
}

#[tokio::test]
async fn a_later_build_from_older_data_keeps_what_was_seen_since() {
    check_older_full_catalog(true).await;
}

async fn check_older_full_catalog(from_index: bool) {
    let (pool, service) = migrated_service().await;
    let server = create_test_server(&pool).await;
    let mut observations = Vec::new();
    for id in ["shared", "full-only", "filtered-only", "removed"] {
        let mapping = service
            .get_or_create_media_mapping(&id.into(), &server)
            .await
            .unwrap();
        observations.push(tmdb_movie_observation(
            mapping.virtual_media_id.as_str(),
            id,
        ));
    }
    let snapshot = |observations, complete| MediaCatalogSnapshot {
        indexed: None,
        source_key: "source".to_string(),
        server_id: server.id,
        complete,
        observations,
    };
    let initial = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog(
            "scope",
            "viewer",
            initial,
            &[snapshot(vec![observations[3].clone()], true)],
            true,
        )
        .await
        .unwrap();
    let older = service.begin_media_reconciliation().await.unwrap();
    let newer = service.begin_media_reconciliation().await.unwrap();
    let mut changed = observations[0].clone();
    changed.aliases.clear();
    service
        .reconcile_media_catalog(
            "scope",
            "viewer",
            newer,
            &[snapshot(vec![changed, observations[2].clone()], false)],
            false,
        )
        .await
        .unwrap();

    let mut full = snapshot(observations[..2].to_vec(), true);
    let mut build = older;
    if from_index {
        let as_of = older;
        let access = Access {
            audience: 7,
            since: None,
        };
        full.indexed = Some(Indexed { as_of, access });
        build = service.begin_media_reconciliation().await.unwrap();
    }
    let merged = service
        .reconcile_media_catalog("scope", "viewer", build, &[full], true)
        .await
        .unwrap();
    assert!(
        !merged.contains_key(&observations[0].virtual_media_id),
        "older aliases must not replace newer empty aliases"
    );
    assert!(merged.contains_key(&observations[1].virtual_media_id));
    assert!(
        merged.contains_key(&observations[2].virtual_media_id),
        "older full inventory must preserve newer sightings it omits"
    );
    assert!(!merged.contains_key(&observations[3].virtual_media_id));
    let generations: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT mapping.original_media_id, MAX(sighting.generation), member.aliases_generation FROM movie_catalog_sightings sighting JOIN media_mappings mapping ON mapping.id = sighting.media_mapping_id JOIN movie_version_members member ON member.media_mapping_id = sighting.media_mapping_id GROUP BY mapping.id ORDER BY mapping.original_media_id",
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(
        generations,
        vec![
            ("filtered-only".to_string(), newer.as_i64(), newer.as_i64()),
            ("full-only".to_string(), older.as_i64(), older.as_i64()),
            ("shared".to_string(), newer.as_i64(), newer.as_i64())
        ]
    );
    let watermarks: (i64, i64) = sqlx::query_as("SELECT viewer.sources_generation, MAX(listed.committed_generation) FROM movie_catalog_viewers viewer JOIN movie_catalog_viewer_sources reads ON reads.viewer_id = viewer.id JOIN movie_catalog_type_generations listed USING (source_id)").fetch_one(&pool).await.unwrap();
    assert_eq!(watermarks, (build.as_i64(), older.as_i64()));
}

#[tokio::test]
async fn stale_catalogs_cannot_revive_newer_full_removals() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server(&pool).await;
    let mapping = service
        .get_or_create_media_mapping(&"removed".into(), &server)
        .await
        .unwrap();
    let mut snapshot = MediaCatalogSnapshot {
        indexed: None,
        source_key: "source".to_string(),
        server_id: server.id,
        complete: true,
        observations: vec![tmdb_movie_observation(
            mapping.virtual_media_id.as_str(),
            "42",
        )],
    };
    let initial = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog("scope", "viewer", initial, &[snapshot.clone()], true)
        .await
        .unwrap();
    let older = service.begin_media_reconciliation().await.unwrap();
    let newer = service.begin_media_reconciliation().await.unwrap();
    let empty = MediaCatalogSnapshot {
        indexed: None,
        observations: vec![],
        ..snapshot.clone()
    };
    service
        .reconcile_media_catalog("scope", "viewer", newer, &[empty], true)
        .await
        .unwrap();
    for complete in [true, false] {
        snapshot.complete = complete;
        let groups = service
            .reconcile_media_catalog("scope", "viewer", older, &[snapshot.clone()], false)
            .await
            .unwrap();
        assert!(groups.is_empty());
    }
    let member_generation: (i64,) = sqlx::query_as(
        "SELECT aliases_generation FROM movie_version_members WHERE media_mapping_id = ?",
    )
    .bind(mapping.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(member_generation.0, initial.as_i64());
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_sightings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count.0, 0);
}

#[tokio::test]
async fn overlapping_catalog_sources_have_independent_freshness() {
    let (pool, service) = migrated_service().await;
    let mut snapshots = Vec::new();
    for url in ["http://primary.example:8096", "http://sibling.example:8096"] {
        let server = create_test_server_with_url(&pool, url).await;
        let mapping = service
            .get_or_create_media_mapping(&"movie".into(), &server)
            .await
            .unwrap();
        snapshots.push(MediaCatalogSnapshot {
            indexed: None,
            source_key: server.id.to_string(),
            server_id: server.id,
            complete: true,
            observations: vec![tmdb_movie_observation(
                mapping.virtual_media_id.as_str(),
                "42",
            )],
        });
    }
    let older = service.begin_media_reconciliation().await.unwrap();
    let middle = service.begin_media_reconciliation().await.unwrap();
    let newer = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog("scope", "viewer", newer, &snapshots[1..], false)
        .await
        .unwrap();
    let merged = service
        .reconcile_media_catalog("scope", "viewer", older, &snapshots[..1], true)
        .await
        .unwrap();
    assert_eq!(merged.len(), 2);
    assert!(merged
        .values()
        .all(|group| group.published && group.active_member_count == 2));

    // A different source may add a sighting, but cannot roll back shared aliases.
    let mut alternate = snapshots[1].clone();
    alternate.source_key = "alternate".to_string();
    alternate.observations[0].aliases.clear();
    let merged = service
        .reconcile_media_catalog("scope", "viewer", middle, &[alternate], false)
        .await
        .unwrap();
    assert_eq!(merged.len(), 2);
    let source_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_sources")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(source_count.0, 3);
    let stale = service.begin_media_reconciliation().await.unwrap();
    let prune = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog("scope", "viewer", prune, &snapshots[..1], true)
        .await
        .unwrap();
    let merged = service
        .reconcile_media_catalog("scope", "viewer", stale, &snapshots, true)
        .await
        .unwrap();
    assert_eq!(merged.len(), 1);
    assert!(merged.contains_key(&snapshots[0].observations[0].virtual_media_id));
    let source_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_sources")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(source_count.0, 1);
}

#[tokio::test]
async fn detail_routes_require_equivalent_viewer_scopes() {
    let (pool, service) = migrated_service().await;
    let primary = create_test_server_with_url(&pool, "http://primary.example:8096").await;
    let sibling = create_test_server_with_url(&pool, "http://sibling.example:8096").await;
    let owner = service
        .get_or_create_media_mapping(&"owner".into(), &sibling)
        .await
        .unwrap();
    let source = service
        .get_or_create_media_mapping(&"source".into(), &sibling)
        .await
        .unwrap();
    let mut snapshots = Vec::new();
    for server in [&primary, &sibling] {
        let mapping = service
            .get_or_create_media_mapping(&"owner".into(), server)
            .await
            .unwrap();
        snapshots.push(MediaCatalogSnapshot {
            indexed: None,
            source_key: server.url.to_string(),
            server_id: server.id,
            complete: true,
            observations: vec![tmdb_movie_observation(
                mapping.virtual_media_id.as_str(),
                "42",
            )],
        });
    }
    let mut first_viewer_group_id = None;
    #[derive(PartialEq)]
    enum Phase {
        OtherViewer,
        FirstViewerScope,
        EquivalentViewerScope,
    }
    for (phase, scope, viewer) in [
        (Phase::OtherViewer, "configured:library", "other"),
        (Phase::FirstViewerScope, "automatic:library", "viewer"),
        (Phase::EquivalentViewerScope, "latest:", "viewer"),
    ] {
        let generation = service.begin_media_reconciliation().await.unwrap();
        let assignments = service
            .reconcile_media_catalog(scope, viewer, generation, &snapshots, true)
            .await
            .unwrap();
        let group = service
            .get_media_version_group(&assignments[&owner.virtual_media_id].virtual_media_id)
            .await
            .unwrap()
            .unwrap();
        if phase == Phase::FirstViewerScope {
            first_viewer_group_id = Some(group.id);
            // Membership alone must not expose another viewer's routes.
            assert!(service
                .get_media_version_detail_route(&owner.virtual_media_id, "viewer")
                .await
                .unwrap()
                .is_none());
        }
        let generation = service.begin_media_reconciliation().await.unwrap();
        assert!(service
            .store_media_version_sources(
                VersionCoverage::Complete,
                group.id,
                generation,
                &[owner.id],
                &[MediaVersionSourceObservation {
                    member_mapping_id: owner.id,
                    source_virtual_id: source.virtual_media_id.clone(),
                }]
            )
            .await
            .unwrap());
        for id in [&owner.virtual_media_id, &source.virtual_media_id] {
            let route = service
                .get_media_version_detail_route(id, "viewer")
                .await
                .unwrap();
            if phase != Phase::OtherViewer {
                let (resolved_group, resolved_owner) = route.unwrap();
                assert_eq!(resolved_group.id, first_viewer_group_id.unwrap());
                assert_eq!(resolved_owner.id, owner.id);
            } else {
                assert!(route.is_none());
            }
            assert!(service.get_media_version_group(id).await.unwrap().is_none());
            assert!(service
                .get_media_version_detail_route(id, "view%")
                .await
                .unwrap()
                .is_none());
        }
        if phase == Phase::FirstViewerScope {
            for published in [false, true] {
                sqlx::query("UPDATE movie_version_groups SET published = ? WHERE id = ?")
                    .bind(published)
                    .bind(group.id)
                    .execute(&pool)
                    .await
                    .unwrap();
                crate::persistence::epochs::MEDIA_VERSIONS.bump();
                let route = service
                    .get_media_version_detail_route(&source.virtual_media_id, "viewer")
                    .await
                    .unwrap();
                assert_eq!(route.is_some(), published);
            }
        }
        if phase == Phase::EquivalentViewerScope {
            // A subset is not equivalent: do not combine scopes or choose
            // the larger group merely because it was encountered first.
            sqlx::query(
                "DELETE FROM movie_catalog_sightings WHERE media_mapping_id != ?2
                 AND source_id IN (SELECT source.id FROM movie_catalog_sources source
                    JOIN movie_version_groups g ON g.scope_id = source.scope_id WHERE g.id = ?1)",
            )
            .bind(group.id)
            .bind(owner.id)
            .execute(&pool)
            .await
            .unwrap();
            crate::persistence::epochs::MEDIA_VERSIONS.bump();
            for id in [&owner.virtual_media_id, &source.virtual_media_id] {
                assert!(service
                    .get_media_version_detail_route(id, "viewer")
                    .await
                    .unwrap()
                    .is_none());
            }

            // A different owner for the same source must also be refused.
            let other_owner = service
                .get_or_create_media_mapping(&"other-owner".into(), &sibling)
                .await
                .unwrap();
            snapshots[1].observations[0].virtual_media_id = other_owner.virtual_media_id.clone();
            let generation = service.begin_media_reconciliation().await.unwrap();
            let assignments = service
                .reconcile_media_catalog(scope, viewer, generation, &snapshots, true)
                .await
                .unwrap();
            let other_group = service
                .get_media_version_group(
                    &assignments[&other_owner.virtual_media_id].virtual_media_id,
                )
                .await
                .unwrap()
                .unwrap();
            let generation = service.begin_media_reconciliation().await.unwrap();
            assert!(service
                .store_media_version_sources(
                    VersionCoverage::Complete,
                    other_group.id,
                    generation,
                    &[other_owner.id],
                    &[MediaVersionSourceObservation {
                        member_mapping_id: other_owner.id,
                        source_virtual_id: source.virtual_media_id.clone(),
                    }]
                )
                .await
                .unwrap());
            assert!(service
                .get_media_version_detail_route(&source.virtual_media_id, "viewer")
                .await
                .unwrap()
                .is_none());
        }
    }
}

#[tokio::test]
async fn media_groups_have_stable_ids_and_exact_source_routes() {
    let (pool, service) = migrated_service().await;
    let primary = create_test_server_with_url(&pool, "http://primary.example:8096").await;
    let sibling = create_test_server_with_url(&pool, "http://sibling.example:8096").await;

    let primary_mapping = service
        .get_or_create_media_mapping(&"media-1".into(), &primary)
        .await
        .unwrap();
    let sibling_mapping = service
        .get_or_create_media_mapping(&"media-1".into(), &sibling)
        .await
        .unwrap();

    let primary_observation =
        tmdb_movie_observation(primary_mapping.virtual_media_id.as_str(), "42");
    let sibling_observation =
        tmdb_movie_observation(sibling_mapping.virtual_media_id.as_str(), "42");
    let generation = service.begin_media_reconciliation().await.unwrap();
    let assignments = service
        .reconcile_media_catalog(
            "configured:library",
            "user",
            generation,
            &[
                MediaCatalogSnapshot {
                    indexed: None,
                    source_key: "primary:library".to_string(),
                    server_id: primary.id,
                    complete: true,
                    observations: vec![primary_observation.clone()],
                },
                MediaCatalogSnapshot {
                    indexed: None,
                    source_key: "sibling:library".to_string(),
                    server_id: sibling.id,
                    complete: true,
                    observations: vec![sibling_observation.clone()],
                },
            ],
            true,
        )
        .await
        .unwrap();
    let assignment = assignments
        .get(&primary_mapping.virtual_media_id)
        .unwrap()
        .clone();
    let aggregate_id = assignment.virtual_media_id;
    assert_eq!(assignment.active_member_count, 2);
    assert!(assignment.published);
    assert!(!assignment.ambiguous);

    // Parent navigation does not require playback source routes, and must
    // not borrow an aggregate from another viewer's catalog.
    assert_eq!(
        service
            .get_media_parent_group_id(&primary_mapping.virtual_media_id, Some("user"), &[])
            .await
            .unwrap(),
        Some(aggregate_id.clone())
    );
    assert_eq!(
        service
            .get_media_parent_group_id(&sibling_mapping.virtual_media_id, Some("user"), &[])
            .await
            .unwrap(),
        Some(aggregate_id.clone())
    );
    assert!(service
        .get_media_parent_group_id(&primary_mapping.virtual_media_id, Some("other"), &[])
        .await
        .unwrap()
        .is_none());

    let group = service
        .get_media_version_group(&aggregate_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        service
            .get_media_version_members(group.id, None)
            .await
            .unwrap()
            .len(),
        2
    );

    let source_mapping = service
        .get_or_create_media_mapping(&"source-1".into(), &sibling)
        .await
        .unwrap();
    let source_generation = service.begin_media_reconciliation().await.unwrap();
    service
        .store_media_version_sources(
            VersionCoverage::Complete,
            group.id,
            source_generation,
            &[sibling_mapping.id],
            &[MediaVersionSourceObservation {
                member_mapping_id: sibling_mapping.id,
                source_virtual_id: source_mapping.virtual_media_id.clone(),
            }],
        )
        .await
        .unwrap();
    let route = service
        .get_media_version_source_route(group.id, &source_mapping.virtual_media_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(route.id, sibling_mapping.id);

    let same_server_copy = service
        .get_or_create_media_mapping(&"media-copy".into(), &sibling)
        .await
        .unwrap();
    let copy_observation = tmdb_movie_observation(same_server_copy.virtual_media_id.as_str(), "42");
    let ambiguous_generation = service.begin_media_reconciliation().await.unwrap();
    let assignments = service
        .reconcile_media_catalog(
            "configured:library",
            "user",
            ambiguous_generation,
            &[MediaCatalogSnapshot {
                indexed: None,
                source_key: "sibling:library".to_string(),
                server_id: sibling.id,
                complete: false,
                observations: vec![sibling_observation.clone(), copy_observation],
            }],
            false,
        )
        .await
        .unwrap();
    assert!(assignments[&sibling_mapping.virtual_media_id].ambiguous);

    let recovery_generation = service.begin_media_reconciliation().await.unwrap();
    let recovered = service
        .reconcile_media_catalog(
            "configured:library",
            "user",
            recovery_generation,
            &[MediaCatalogSnapshot {
                indexed: None,
                source_key: "sibling:library".to_string(),
                server_id: sibling.id,
                complete: true,
                observations: vec![sibling_observation.clone()],
            }],
            false,
        )
        .await
        .unwrap();
    let recovered = &recovered[&sibling_mapping.virtual_media_id];
    assert!(!recovered.ambiguous);
    assert_eq!(recovered.virtual_media_id, aggregate_id);

    let stale_generation = service.begin_media_reconciliation().await.unwrap();
    let fresh_generation = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog(
            "configured:library",
            "user",
            fresh_generation,
            &[MediaCatalogSnapshot {
                indexed: None,
                source_key: "sibling:library".to_string(),
                server_id: sibling.id,
                complete: true,
                observations: Vec::new(),
            }],
            false,
        )
        .await
        .unwrap();
    let stale = service
        .reconcile_media_catalog(
            "configured:library",
            "user",
            stale_generation,
            &[MediaCatalogSnapshot {
                indexed: None,
                source_key: "sibling:library".to_string(),
                server_id: sibling.id,
                complete: true,
                observations: vec![sibling_observation],
            }],
            false,
        )
        .await
        .unwrap();
    assert!(!stale.contains_key(&sibling_mapping.virtual_media_id));

    let replacement_primary = service
        .get_or_create_media_mapping(&"replacement-primary".into(), &primary)
        .await
        .unwrap();
    let replacement_sibling = service
        .get_or_create_media_mapping(&"replacement-sibling".into(), &sibling)
        .await
        .unwrap();
    let replacement_generation = service.begin_media_reconciliation().await.unwrap();
    let replacements = service
        .reconcile_media_catalog(
            "configured:library",
            "user",
            replacement_generation,
            &[
                MediaCatalogSnapshot {
                    indexed: None,
                    source_key: "primary:library".to_string(),
                    server_id: primary.id,
                    complete: true,
                    observations: vec![tmdb_movie_observation(
                        replacement_primary.virtual_media_id.as_str(),
                        "42",
                    )],
                },
                MediaCatalogSnapshot {
                    indexed: None,
                    source_key: "sibling:library".to_string(),
                    server_id: sibling.id,
                    complete: true,
                    observations: vec![tmdb_movie_observation(
                        replacement_sibling.virtual_media_id.as_str(),
                        "42",
                    )],
                },
            ],
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        replacements[&replacement_primary.virtual_media_id].virtual_media_id,
        aggregate_id
    );

    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn scoped_media_migration_preserves_legacy_aggregate_routes() {
    let pool = foreign_key_pool().await;
    sqlx::raw_sql(
        r#"
        CREATE TABLE servers (id INTEGER PRIMARY KEY);
        CREATE TABLE media_mappings (
            id INTEGER PRIMARY KEY,
            virtual_media_id TEXT NOT NULL UNIQUE,
            original_media_id TEXT NOT NULL,
            server_id INTEGER NOT NULL,
            server_url TEXT NOT NULL,
            created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
        );
        INSERT INTO servers (id) VALUES (1), (2);
        INSERT INTO media_mappings (
            id, virtual_media_id, original_media_id, server_id, server_url
        ) VALUES
            (1, 'member-a', 'media-a', 1, 'http://a'),
            (2, 'member-b', 'media-b', 2, 'http://b'),
            (3, 'source-b', 'source-b', 2, 'http://b');
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../migrations/20260827130000_movie_versions.up.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(
        r#"
        INSERT INTO movie_version_groups (
            id, virtual_media_id, provider, provider_id, ambiguous
        ) VALUES (7, 'aggregate-7', 'tmdb', '42', 0);
        INSERT INTO movie_version_members (
            group_id, media_mapping_id, server_id
        ) VALUES (7, 1, 1), (7, 2, 2);
        INSERT INTO movie_version_sources (
            group_id, member_mapping_id, source_mapping_id
        ) VALUES (7, 2, 3);
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::raw_sql(include_str!(
        "../../../migrations/20260827140000_scoped_movie_versions.up.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();

    let migrated_group: (i64, String, bool) = sqlx::query_as(
        r#"
        SELECT version_group.id, group_id.virtual_media_id, version_group.published
        FROM movie_version_groups version_group
        JOIN movie_version_group_ids group_id ON group_id.group_id = version_group.id
        WHERE version_group.id = 7 AND group_id.canonical = 1
        "#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(migrated_group, (7, "aggregate-7".to_string(), true));
    let route_count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM movie_version_sources WHERE group_id = 7")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(route_count.0, 1);
    assert_no_foreign_key_violations(&pool).await;

    sqlx::raw_sql(include_str!(
        "../../../migrations/20260827140000_scoped_movie_versions.down.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let restored: (String, String, String) = sqlx::query_as(
        "SELECT virtual_media_id, provider, provider_id FROM movie_version_groups WHERE id = 7",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        restored,
        (
            "aggregate-7".to_string(),
            "tmdb".to_string(),
            "42".to_string()
        )
    );
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn removing_provider_ids_deletes_recorded_sources_only_in_the_current_scope() {
    let (pool, service) = migrated_service().await;
    let sibling = copies_of_a_movie(&pool, &service, &["sibling"]).await;
    let server = create_test_server(&pool).await;
    let mapping = service
        .get_or_create_media_mapping(&"member".into(), &server)
        .await
        .unwrap();
    let source = service
        .get_or_create_media_mapping(&"source".into(), &server)
        .await
        .unwrap();
    let mut snapshots = vec![MediaCatalogSnapshot {
        indexed: None,
        source_key: "library".to_string(),
        server_id: server.id,
        complete: true,
        observations: vec![tmdb_movie_observation(
            mapping.virtual_media_id.as_str(),
            "42",
        )],
    }];
    snapshots.extend(sibling);
    let mut groups = Vec::new();
    for scope in ["scope-a", "scope-b"] {
        let generation = service.begin_media_reconciliation().await.unwrap();
        let assignments = service
            .reconcile_media_catalog(scope, "viewer", generation, &snapshots, true)
            .await
            .unwrap();
        let group = service
            .get_media_version_group(&assignments[&mapping.virtual_media_id].virtual_media_id)
            .await
            .unwrap()
            .unwrap();
        let generation = service.begin_media_reconciliation().await.unwrap();
        assert!(service
            .store_media_version_sources(
                VersionCoverage::Complete,
                group.id,
                generation,
                &[mapping.id],
                &[MediaVersionSourceObservation {
                    member_mapping_id: mapping.id,
                    source_virtual_id: source.virtual_media_id.clone(),
                }],
            )
            .await
            .unwrap());
        assert!(service
            .get_media_version_source_route(group.id, &source.virtual_media_id)
            .await
            .unwrap()
            .is_some());
        groups.push(group);
    }

    snapshots[0].observations[0].aliases.clear();
    let generation = service.begin_media_reconciliation().await.unwrap();
    let assignments = service
        .reconcile_media_catalog("scope-a", "viewer", generation, &snapshots, true)
        .await
        .unwrap();
    assert!(!assignments.contains_key(&mapping.virtual_media_id));
    let (group_id,): (Option<i64>,) = sqlx::query_as(
        "SELECT group_id FROM movie_version_members WHERE media_mapping_id = ?2
         AND scope_id = (SELECT scope_id FROM movie_version_groups WHERE id = ?1)",
    )
    .bind(groups[0].id)
    .bind(mapping.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(group_id, None);
    let (source_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM movie_version_sources WHERE scope_id = (SELECT scope_id FROM movie_version_groups WHERE id = ?)")
            .bind(groups[0].id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(source_count, 0);
    assert!(service
        .get_media_version_source_route(groups[1].id, &source.virtual_media_id)
        .await
        .unwrap()
        .is_some());
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn rebuilding_one_scope_does_not_move_another_scopes_source_routes() {
    let (pool, service) = migrated_service().await;
    let primary = create_test_server_with_url(&pool, "http://scope-a.example:8096").await;
    let sibling = create_test_server_with_url(&pool, "http://scope-b.example:8096").await;
    let primary_mapping = service
        .get_or_create_media_mapping(&"media-primary".into(), &primary)
        .await
        .unwrap();
    let sibling_mapping = service
        .get_or_create_media_mapping(&"media-sibling".into(), &sibling)
        .await
        .unwrap();
    let source_mapping = service
        .get_or_create_media_mapping(&"source-sibling".into(), &sibling)
        .await
        .unwrap();
    let snapshots = || {
        vec![
            MediaCatalogSnapshot {
                indexed: None,
                source_key: "primary:library".to_string(),
                server_id: primary.id,
                complete: true,
                observations: vec![tmdb_movie_observation(
                    primary_mapping.virtual_media_id.as_str(),
                    "42",
                )],
            },
            MediaCatalogSnapshot {
                indexed: None,
                source_key: "sibling:library".to_string(),
                server_id: sibling.id,
                complete: true,
                observations: vec![tmdb_movie_observation(
                    sibling_mapping.virtual_media_id.as_str(),
                    "42",
                )],
            },
        ]
    };
    let mut groups = Vec::new();
    for scope in ["configured:library-a", "configured:library-b"] {
        let generation = service.begin_media_reconciliation().await.unwrap();
        let assignments = service
            .reconcile_media_catalog(scope, "viewer", generation, &snapshots(), true)
            .await
            .unwrap();
        let group = service
            .get_media_version_group(
                &assignments[&sibling_mapping.virtual_media_id].virtual_media_id,
            )
            .await
            .unwrap()
            .unwrap();
        let source_generation = service.begin_media_reconciliation().await.unwrap();
        assert!(service
            .store_media_version_sources(
                VersionCoverage::Complete,
                group.id,
                source_generation,
                &[sibling_mapping.id],
                &[MediaVersionSourceObservation {
                    member_mapping_id: sibling_mapping.id,
                    source_virtual_id: source_mapping.virtual_media_id.clone(),
                }],
            )
            .await
            .unwrap());
        groups.push(group);
    }

    let split_generation = service.begin_media_reconciliation().await.unwrap();
    let mut split_snapshots = snapshots();
    split_snapshots[1].observations[0].aliases = BTreeSet::from([MediaAlias {
        provider: jellyswarrm_media::MediaProvider::Tmdb,
        kind: jellyswarrm_media::MediaKind::Movie,
        provider_id: "99".to_string(),
    }]);
    service
        .reconcile_media_catalog(
            "configured:library-a",
            "viewer",
            split_generation,
            &split_snapshots,
            true,
        )
        .await
        .unwrap();

    assert!(service
        .get_media_version_source_route(groups[1].id, &source_mapping.virtual_media_id)
        .await
        .unwrap()
        .is_some());
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn batched_mappings_match_single_mappings_and_skip_existing_ones() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server(&pool).await;
    let existing = service
        .get_or_create_media_mapping(&"00000000000000000000000000000001".into(), &server)
        .await
        .unwrap();
    // Hyphenated and simple spellings are one ID.
    let ids = [
        "00000000-0000-0000-0000-000000000001",
        "00000000000000000000000000000002",
        "00000000000000000000000000000003",
    ];
    let wanted = || {
        ids.map(|id| (jellyswarrm_media::normalize_media_id(id), None))
            .into()
    };
    let found = service.virtual_media_ids(wanted(), &server).await.unwrap();
    assert_eq!(
        found.created.iter().collect::<Vec<_>>(),
        [
            "00000000000000000000000000000002",
            "00000000000000000000000000000003"
        ]
    );
    assert_eq!(found.get(ids[0]), Some(existing.virtual_media_id.as_str()));
    // Another process sees the same mappings.
    let other = MediaStorageService::new(pool.clone());
    let again = other.virtual_media_ids(wanted(), &server).await.unwrap();
    assert!(again.created.is_empty());
    for id in ids {
        assert_eq!(again.get(id), found.get(id));
    }
    for id in ids {
        let cached = service
            .get_or_create_media_mapping(&id.into(), &server)
            .await
            .unwrap();
        let stored = service
            .get_media_mapping_by_original(&id.into(), server.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cached.virtual_media_id, stored.virtual_media_id);
    }
    assert_eq!(
        service
            .get_or_create_media_mapping(&ids[0].into(), &server)
            .await
            .unwrap()
            .virtual_media_id,
        existing.virtual_media_id
    );
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM media_mappings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 3);
    // A page of a scan must not displace the IDs clients ask for.
    let page = (0..=500).map(|id| (format!("scan-{id}"), None)).collect();
    other.virtual_media_ids(page, &server).await.unwrap();
    other.virtual_ids.run_pending_tasks().await;
    assert_eq!(other.virtual_ids.entry_count(), 3);
}

/// Look up what `server` calls these entries, as translation does.
async fn named(
    service: &MediaStorageService,
    server: &Server,
    entries: &[(&str, NamedKind, &str)],
) -> Vec<String> {
    let wanted = entries
        .iter()
        .map(|(id, kind, name)| ((*id).to_owned(), NamedEntry::new(*kind, name)));
    let found = service.virtual_media_ids(wanted.collect(), server).await;
    let found = found.unwrap();
    let ids = entries.iter().map(|(id, ..)| found.get(id).unwrap());
    ids.map(str::to_owned).collect()
}

#[tokio::test]
async fn an_entry_has_one_id_for_all_spellings_and_servers() {
    use NamedKind::*;
    let (pool, service) = migrated_service().await;
    let first = create_test_server_with_url(&pool, "http://first:8096").await;
    let second = create_test_server_with_url(&pool, "http://second:8096").await;
    let entries = [
        ("drama", Genre, "Drama"),
        ("music", MusicGenre, "Drama"),
        ("comedy", Genre, "Comédie"),
        ("warner", Studio, "Warner Bros."),
    ];
    let ids = named(&service, &first, &entries).await;
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 4);
    let others = [
        ("d1", Genre, "drama"),
        ("d2", Genre, "DRAMA."),
        ("c", Genre, "COMÉDIE"),
        ("w", Studio, "Warner Bros"),
    ];
    let same = named(&service, &second, &others).await;
    assert_eq!(same, [&ids[0], &ids[0], &ids[2], &ids[3]].map(Clone::clone));

    // Every copy also keeps its own ID, which stands for nothing else.
    let shared = VirtualItemId::from(ids[0].as_str());
    assert!(service.item(&shared).await.unwrap().is_none());
    let copies = service.copies(&shared, None).await.unwrap();
    assert_eq!(copies.len(), 3);
    for copy in copies.iter() {
        let own = &copy.mapping.virtual_media_id;
        assert_ne!(own, &shared);
        assert_eq!(service.copies(own, None).await.unwrap().len(), 1);
        assert!(service.named_entry(own).await.unwrap().is_empty());
    }
    assert_eq!(best_per_server(&copies).len(), 2);

    // The ID outlives the servers.
    for server in [&first, &second] {
        let delete = sqlx::query("DELETE FROM servers WHERE id = ?");
        let delete = delete.bind(server.id.as_i64()).execute(&pool);
        delete.await.unwrap();
        crate::persistence::epochs::SERVERS.bump();
    }
    assert!(service.copies(&shared, None).await.unwrap().is_empty());
    let third = create_test_server_with_url(&pool, "http://third:8096").await;
    assert_eq!(named(&service, &third, &entries).await, ids);
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn an_item_is_linked_once_when_a_document_first_names_it() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server(&pool).await;
    let own = service.virtual_media_id("genre", &server).await.unwrap();
    assert!(service
        .named_entry(&own.as_str().into())
        .await
        .unwrap()
        .is_empty());
    let entry = [("genre", NamedKind::Genre, "Drama")];
    let shared = named(&service, &server, &entry).await;
    assert_ne!(shared[0], own);
    // Also for a document that does not name it, and in another process.
    let other = MediaStorageService::new(pool.clone());
    for service in [&service, &other] {
        let known = service.virtual_media_id("genre", &server).await.unwrap();
        assert_eq!(shared, [known]);
    }
    let copies = service.copies(&own.as_str().into(), None).await.unwrap();
    assert_eq!(copies[0].mapping.virtual_media_id.as_str(), own);

    // Known entries need no write, nor the database at all once they are cached.
    let changes = "SELECT total_changes()";
    let before: i64 = sqlx::query_scalar(changes).fetch_one(&pool).await.unwrap();
    let renamed = [("genre", NamedKind::Genre, "Tragedy")];
    let fresh = MediaStorageService::new(pool.clone());
    assert_eq!(named(&fresh, &server, &renamed).await, shared);
    let after: i64 = sqlx::query_scalar(changes).fetch_one(&pool).await.unwrap();
    assert_eq!(before, after);
    pool.close().await;
    assert_eq!(named(&fresh, &server, &entry).await, shared);
}

#[tokio::test]
async fn a_cached_id_follows_a_link_from_a_scan_or_a_slower_lookup() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server(&pool).await;
    let own = service.virtual_media_id("genre", &server).await.unwrap();
    let key = format!("genre|{}", server.id);
    let stale = service.virtual_ids.get(&key).await.unwrap();
    assert_eq!(stale.id, own);
    let mut page: NamedIds = (0..=500).map(|id| (format!("scan-{id}"), None)).collect();
    page.insert("genre".into(), NamedEntry::new(NamedKind::Genre, "Drama"));
    let found = service.virtual_media_ids(page, &server).await.unwrap();
    let shared = found.get("genre").unwrap();
    assert_ne!(shared, own);
    let known = || service.virtual_media_id("genre", &server);
    assert_eq!(known().await.unwrap(), shared);
    service.remember_virtual_id("genre", &server, &stale).await;
    assert_eq!(known().await.unwrap(), shared);
}

#[tokio::test]
async fn the_mapping_table_is_rebuilt_without_losing_what_refers_to_it() {
    let (pool, service) = migrated_service().await;
    let snapshots = copies_of_a_movie(&pool, &service, &["one", "two"]).await;
    let generation = service.begin_media_reconciliation().await.unwrap();
    let groups = service
        .reconcile_media_catalog("configured:library", "viewer", generation, &snapshots, true)
        .await
        .unwrap();
    let id = &groups[&snapshots[0].observations[0].virtual_media_id].virtual_media_id;
    let server = create_test_server(&pool).await;
    let gone = service.virtual_media_id("gone", &server).await.unwrap();
    let delete = sqlx::query("DELETE FROM media_mappings WHERE virtual_media_id = ?");
    delete.bind(gone).execute(&pool).await.unwrap();
    let newest = service.newest_item().await.unwrap();
    let rows = "SELECT id, virtual_media_id, original_media_id, server_id, named_entry_id
        FROM media_mappings ORDER BY id";
    type Row = (i64, String, String, i64, Option<i64>);
    let before: Vec<Row> = sqlx::query_as(rows).fetch_all(&pool).await.unwrap();

    MIGRATOR.undo(&pool, 20261226000000).await.unwrap();
    MIGRATOR.run(&pool).await.unwrap();

    let after: Vec<Row> = sqlx::query_as(rows).fetch_all(&pool).await.unwrap();
    assert_eq!(before, after);
    assert_eq!(service.newest_item().await.unwrap(), newest);
    let fresh = MediaStorageService::new(pool.clone());
    assert_eq!(fresh.copies(id, None).await.unwrap().len(), 2);
    let indexes = "SELECT name FROM pragma_index_list('media_mappings') ORDER BY name";
    let indexes: Vec<String> = sqlx::query_scalar(indexes).fetch_all(&pool).await.unwrap();
    let expected = [
        "idx_media_mappings_named_entry",
        "idx_media_mappings_server_original",
        "sqlite_autoindex_media_mappings_1",
    ];
    assert_eq!(indexes, expected);
    let checks: bool = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(checks);
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn servers_that_name_an_entry_at_the_same_time_share_it() {
    let dir = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("test.db"))
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new().connect_with(options).await;
    let pool = pool.unwrap();
    MIGRATOR.run(&pool).await.unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..8 {
        let server = create_test_server_with_url(&pool, &format!("http://s{n}:8096")).await;
        for _ in 0..2 {
            let (server, service) = (server.clone(), MediaStorageService::new(pool.clone()));
            tasks.spawn(async move {
                named(&service, &server, &[("p", NamedKind::Person, "An Actor")]).await
            });
        }
    }
    let ids: HashSet<_> = tasks.join_all().await.into_iter().collect();
    assert_eq!(ids.len(), 1);
    let service = MediaStorageService::new(pool);
    let shared = ids.into_iter().next().unwrap().remove(0);
    let copies = service.copies(&shared.into(), None).await.unwrap();
    assert_eq!(copies.len(), 8);
}

#[tokio::test]
async fn repeat_inventory_writes_only_watermarks_and_changed_groups() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server(&pool).await;
    let mut snapshot = MediaCatalogSnapshot {
        indexed: None,
        source_key: "source".into(),
        server_id: server.id,
        complete: true,
        observations: Vec::new(),
    };
    for i in 0..501 {
        let id = i.to_string();
        let mapping = service
            .get_or_create_media_mapping(&id.as_str().into(), &server)
            .await
            .unwrap();
        snapshot.observations.push(tmdb_movie_observation(
            mapping.virtual_media_id.as_str(),
            &id,
        ));
    }
    let changes = || sqlx::query_scalar::<_, i64>("SELECT total_changes()");
    let mut previous = HashMap::new();
    for pass in 0..3 {
        if pass == 2 {
            snapshot.observations[0].aliases.clear();
        }
        let generation = service.begin_media_reconciliation().await.unwrap();
        let before = changes().fetch_one(&pool).await.unwrap();
        let groups = service
            .reconcile_media_catalog(
                "scope",
                "viewer",
                generation,
                std::slice::from_ref(&snapshot),
                true,
            )
            .await
            .unwrap();
        let writes = changes().fetch_one(&pool).await.unwrap() - before;
        assert_eq!(groups.len(), if pass == 2 { 500 } else { 501 });
        if pass > 0 {
            assert!(writes < 20, "refresh changed {writes} rows");
            for (id, group) in &groups {
                assert_eq!(previous.get(id), Some(&group.virtual_media_id));
            }
        }
        previous = groups
            .into_iter()
            .map(|(id, group)| (id, group.virtual_media_id))
            .collect();
    }
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn unchanged_inventory_fences_late_aliases_from_a_recreated_source() {
    let (pool, service) = migrated_service().await;
    let server = create_test_server(&pool).await;
    let mapping = service
        .get_or_create_media_mapping(&"movie".into(), &server)
        .await
        .unwrap();
    let snapshot = MediaCatalogSnapshot {
        indexed: None,
        source_key: "primary".into(),
        server_id: server.id,
        complete: true,
        observations: vec![tmdb_movie_observation(
            mapping.virtual_media_id.as_str(),
            "42",
        )],
    };
    let initial = service.begin_media_reconciliation().await.unwrap();
    let late = service.begin_media_reconciliation().await.unwrap();
    let refresh = service.begin_media_reconciliation().await.unwrap();
    let partial = service.begin_media_reconciliation().await.unwrap();
    let mut alternate = snapshot.clone();
    alternate.source_key = "alternate".into();
    service
        .reconcile_media_catalog(
            "scope",
            "viewer",
            initial,
            &[snapshot.clone(), alternate.clone()],
            true,
        )
        .await
        .unwrap();
    service
        .reconcile_media_catalog("scope", "viewer", refresh, &[snapshot], true)
        .await
        .unwrap();
    // The alternate source comes back without observing this particular item.
    alternate.complete = false;
    service
        .reconcile_media_catalog(
            "scope",
            "viewer",
            partial,
            &[MediaCatalogSnapshot {
                indexed: None,
                observations: vec![],
                ..alternate.clone()
            }],
            false,
        )
        .await
        .unwrap();
    alternate.observations[0].aliases.clear();
    let groups = service
        .reconcile_media_catalog("scope", "viewer", late, &[alternate], false)
        .await
        .unwrap();
    assert!(groups.contains_key(&mapping.virtual_media_id));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM movie_catalog_sightings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

async fn wal_inventory(
    size: usize,
) -> (
    tempfile::TempDir,
    MediaStorageService,
    SqlitePool,
    MediaCatalogSnapshot,
) {
    let dir = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("catalog.db"))
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(30));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    MIGRATOR.run(&pool).await.unwrap();
    let server = create_test_server(&pool).await;
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < ?)
        INSERT INTO media_mappings(original_media_id, virtual_media_id, server_id, server_url)
        SELECT 'item'||i, 'virtual'||i, ?, ? FROM n",
    )
    .bind(size as i64)
    .bind(server.id.as_i64())
    .bind(server.url.as_str())
    .execute(&pool)
    .await
    .unwrap();
    let peer = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let snapshot = MediaCatalogSnapshot {
        indexed: None,
        source_key: "source".into(),
        server_id: server.id,
        complete: true,
        observations: (1..=size)
            .map(|i| tmdb_movie_observation(&format!("virtual{i}"), &i.to_string()))
            .collect(),
    };
    (dir, MediaStorageService::new(pool), peer, snapshot)
}

#[tokio::test]
async fn planning_allows_writes_and_retries_after_a_competing_inventory() {
    let (_dir, service, peer, snapshot) = wal_inventory(501).await;
    let initial = service.begin_media_reconciliation().await.unwrap();
    let older = service.begin_media_reconciliation().await.unwrap();
    let newer = service.begin_media_reconciliation().await.unwrap();
    let seed = service
        .reconcile_media_catalog(
            "scope",
            "viewer",
            initial,
            std::slice::from_ref(&snapshot),
            true,
        )
        .await
        .unwrap();
    assert_eq!(seed.len(), 501);

    // Pause SQLite during the member scan, after it has established its WAL
    // snapshot. An unrelated writer and a competing inventory must both commit.
    let (ready, paused) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    let mut signal = Some(ready);
    service
        .pool
        .acquire()
        .await
        .unwrap()
        .lock_handle()
        .await
        .unwrap()
        .set_progress_handler(1000, move || {
            if let Some(tx) = signal.take() {
                tx.send(()).unwrap();
                return wait.recv_timeout(Duration::from_secs(10)).is_ok();
            }
            true
        });
    let scan = tokio::spawn(async move {
        service
            .reconcile_media_catalog("scope", "viewer", older, &[snapshot], true)
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), paused)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("PRAGMA busy_timeout=1000")
        .execute(&peer)
        .await
        .unwrap();
    sqlx::query("UPDATE servers SET priority=99")
        .execute(&peer)
        .await
        .unwrap();
    let competing = MediaStorageService::new(peer.clone());
    competing
        .reconcile_media_catalog("scope", "viewer", newer, &[], true)
        .await
        .unwrap();
    resume.send(()).unwrap();
    assert!(scan.await.unwrap().is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM movie_catalog_sightings")
            .fetch_one(&peer)
            .await
            .unwrap(),
        0
    );
    assert_no_foreign_key_violations(&peer).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "file-backed 100k-item SQLite write contention benchmark"]
async fn large_inventory_writer_latency() {
    let (_dir, service, peer, mut snapshot) = wal_inventory(100_000).await;
    for pass in 0..3 {
        if pass == 2 {
            snapshot.observations[0].aliases.clear();
        }
        let generation = service.begin_media_reconciliation().await.unwrap();
        let start = std::time::Instant::now();
        let (done, mut completed) = tokio::sync::oneshot::channel();
        let writer = tokio::spawn({
            let peer = peer.clone();
            async move {
                let mut worst = Duration::ZERO;
                let mut writes = 0;
                loop {
                    tokio::select! {
                        _ = &mut completed => break,
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                    let before = std::time::Instant::now();
                    sqlx::query("UPDATE servers SET priority = priority + 1")
                        .execute(&peer)
                        .await
                        .unwrap();
                    worst = worst.max(before.elapsed());
                    writes += 1;
                }
                (writes, worst)
            }
        });
        let groups = service
            .reconcile_media_catalog(
                "scope",
                "viewer",
                generation,
                std::slice::from_ref(&snapshot),
                true,
            )
            .await
            .unwrap();
        done.send(()).unwrap();
        let (writes, worst) = writer.await.unwrap();
        eprintln!(
            "pass {pass}, total {:?}, {writes} writes, worst {worst:?}",
            start.elapsed()
        );
        assert_eq!(groups.len(), if pass == 2 { 99_999 } else { 100_000 });
    }
}

#[tokio::test]
async fn returning_backend_joins_existing_groups_across_batches() {
    let (_dir, service, peer, first) = wal_inventory(501).await;
    let initial = service.begin_media_reconciliation().await.unwrap();
    service
        .reconcile_media_catalog(
            "scope",
            "viewer",
            initial,
            std::slice::from_ref(&first),
            true,
        )
        .await
        .unwrap();
    let groups = || sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM movie_version_groups");
    // A title with a single copy needs no ID besides that of the copy.
    assert_eq!(groups().fetch_one(&peer).await.unwrap(), 0);
    let other = create_test_server_with_url(&peer, "http://other.test").await;
    sqlx::query("INSERT INTO media_mappings(original_media_id, virtual_media_id, server_id, server_url)
        SELECT original_media_id, 'other'||virtual_media_id, ?, ? FROM media_mappings WHERE server_id = ?")
        .bind(other.id.as_i64()).bind(other.url.as_str()).bind(first.server_id.as_i64())
        .execute(&peer).await.unwrap();
    let mut second = first.clone();
    second.server_id = other.id;
    second.source_key = "other".into();
    for obs in &mut second.observations {
        obs.virtual_media_id = format!("other{}", obs.virtual_media_id.as_str()).into();
        let mut alias = obs.aliases.first().unwrap().clone();
        alias.provider = jellyswarrm_media::MediaProvider::Imdb;
        obs.aliases.insert(alias);
    }
    let mut joined = HashMap::new();
    for present in [
        vec![first.clone(), second.clone()],
        vec![first.clone()],
        vec![first.clone(), second],
    ] {
        let generation = service.begin_media_reconciliation().await.unwrap();
        let copies = present.len();
        let listed = service
            .reconcile_media_catalog("scope", "viewer", generation, &present, true)
            .await
            .unwrap();
        assert_eq!(listed.len(), copies * 501);
        for observation in &first.observations {
            let id = &observation.virtual_media_id;
            let current = &listed[id];
            assert!(current.published && !current.ambiguous);
            assert_eq!(current.active_member_count, copies);
            let shown_as = &current.virtual_media_id;
            assert_eq!(
                joined.entry(id.clone()).or_insert(shown_as.clone()),
                shown_as
            );
            if copies > 1 {
                let sibling = format!("other{}", id.as_str()).into();
                assert_eq!(&listed[&sibling].virtual_media_id, shown_as);
            }
        }
    }
    let counts: (i64, i64) =
        sqlx::query_as("SELECT COUNT(*),COUNT(DISTINCT group_id) FROM movie_version_group_aliases")
            .fetch_one(&peer)
            .await
            .unwrap();
    assert_eq!(counts, (1002, 501));
    assert_no_foreign_key_violations(&peer).await;
}
