//! Virtual library discovery, grouping, assignment, access-scope, and refresh-generation regressions.
use super::*;
use crate::{persistence::MIGRATOR, servers::storage::ServerStorageService};

#[tokio::test]
async fn viewer_inventories_are_isolated_and_fence_delayed_refreshes() {
    let f = Fixture::new(&[(1, 100), (2, 50)]).await;
    let group = f.configured_group(&[(1, "movies"), (2, "movies")]).await;
    let old = f.service.begin_viewer_inventory().await.unwrap();
    let new = f.service.begin_viewer_inventory().await.unwrap();
    let libraries = [discovered_library(1, "movies", "Movies")];
    f.service
        .record_viewer_libraries("alice", ServerId::new(1), new, true, &[])
        .await
        .unwrap();
    f.service
        .record_viewer_libraries("alice", ServerId::new(1), old, true, &libraries)
        .await
        .unwrap();
    // Another server completing an older request still commits independently.
    f.service
        .record_viewer_libraries(
            "alice",
            ServerId::new(2),
            old,
            true,
            &[DiscoveredLibrary {
                server_id: ServerId::new(2),
                ..libraries[0].clone()
            }],
        )
        .await
        .unwrap();
    f.service
        .record_viewer_libraries("bob", ServerId::new(1), old, true, &libraries)
        .await
        .unwrap();
    // The global discovery cache is additive and not generation-fenced.
    // A late response there must not override a viewer's ordered snapshot.
    f.service
        .track_discovered_libraries(&[DiscoveredLibrary {
            collection_type: "tvshows".into(),
            ..libraries[0].clone()
        }])
        .await
        .unwrap();
    let alice = scope("alice", &[1, 2]);
    let bob = scope("bob", &[1, 2]);
    let id = &group.virtual_id;
    assert_members(&f.service, id, &alice, &[(2, "movies")]).await;
    assert_members(&f.service, id, &bob, &[(1, "movies"), (2, "movies")]).await;
    assert_members(&f.reloaded_service(), id, &alice, &[(2, "movies")]).await;
}

#[tokio::test]
async fn consistency_migration_repairs_empty_groups_and_preserves_populated_groups() {
    let f = Fixture::new(&[(1, 100)]).await;
    MIGRATOR.undo(&f.pool, 20261011000000).await.unwrap();
    let populated = f.service.create_group("Movies").await.unwrap();
    f.assign(&populated, 1, "movies", "movies").await.unwrap();
    let empty = f.service.create_group("Old empty group").await.unwrap();
    sqlx::query("UPDATE library_groups SET collection_type = 'movies' WHERE virtual_id = ?")
        .bind(&empty.virtual_id)
        .execute(&f.pool)
        .await
        .unwrap();
    MIGRATOR.run(&f.pool).await.unwrap();
    assert!(f
        .service
        .get_group(&empty.virtual_id)
        .await
        .unwrap()
        .unwrap()
        .collection_type
        .is_none());
    assert_eq!(
        f.service
            .get_group(&populated.virtual_id)
            .await
            .unwrap()
            .unwrap()
            .collection_type
            .as_deref(),
        Some("movies")
    );
    assert_eq!(
        f.service
            .index()
            .await
            .unwrap()
            .groups
            .iter()
            .find(|(g, _)| g.virtual_id == populated.virtual_id)
            .unwrap()
            .1
            .len(),
        1
    );
}

struct Fixture {
    pool: SqlitePool,
    service: VirtualLibraryService,
}

impl Fixture {
    async fn new(servers: &[(i64, i32)]) -> Self {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        for &(id, priority) in servers {
            sqlx::query(
                "INSERT INTO servers \
                     (id, name, url, priority, media_streaming_mode, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, 'Redirect', datetime('now'), datetime('now'))",
            )
            .bind(id)
            .bind(format!("Server {id}"))
            .bind(format!("http://server-{id}:8096"))
            .bind(priority)
            .execute(&pool)
            .await
            .unwrap();
        }
        let service = VirtualLibraryService::new(
            pool.clone(),
            ServerStorageService::new(pool.clone()),
            MediaStorageService::new(pool.clone()),
        );
        Self { pool, service }
    }

    async fn member(&self, server_id: i64, original_id: &str) -> (ServerId, String) {
        let server_id = ServerId::new(server_id);
        let server = self
            .service
            .server_storage
            .get_server_by_id(server_id)
            .await
            .unwrap()
            .unwrap();
        let mapping = self
            .service
            .media_storage
            .get_or_create_media_mapping(&original_id.into(), &server)
            .await
            .unwrap();
        (server_id, mapping.virtual_media_id.into_string())
    }

    async fn automatic_library(&self) -> AutomaticVirtualLibrary {
        self.service
            .get_or_create_automatic_library("movies:anime", "Anime")
            .await
            .unwrap()
    }

    async fn configured_group(&self, members: &[(i64, &str)]) -> LibraryGroup {
        let group = self.service.create_group("Anime").await.unwrap();
        for &(server_id, original_id) in members {
            self.assign(&group, server_id, original_id, "movies")
                .await
                .unwrap();
        }
        group
    }

    /// Assign a library the way the admin board does, after discovering it.
    async fn assign(
        &self,
        group: &LibraryGroup,
        server_id: i64,
        id: &str,
        kind: &str,
    ) -> Result<(), AssignLibraryError> {
        let library = DiscoveredLibrary {
            collection_type: kind.into(),
            ..discovered_library(server_id, id, "Anime")
        };
        self.service
            .track_discovered_libraries(std::slice::from_ref(&library))
            .await?;
        self.service
            .add_member(&group.virtual_id, library.server_id, id, "Anime", kind)
            .await
    }

    async fn group_type(&self, group: &LibraryGroup) -> Option<String> {
        let group = self.service.get_group(&group.virtual_id).await.unwrap();
        group.unwrap().collection_type
    }

    async fn route(
        &self,
        virtual_id: &str,
        scope: &VirtualLibraryAccessScope,
        required_server: Option<ServerId>,
    ) -> MappedMember {
        self.service
            .routing_target(virtual_id, Some(scope), required_server)
            .await
            .unwrap()
            .unwrap()
    }

    async fn publish(&self, user: &str, library: &AutomaticVirtualLibrary) {
        self.service
            .publish_automatic_libraries(user, std::slice::from_ref(&library.virtual_id))
            .await
            .unwrap();
    }

    async fn inventory(&self, user: &str, server: i64, ids: &[&str]) {
        let generation = self.service.begin_viewer_inventory().await.unwrap();
        let folders: Vec<_> = ids
            .iter()
            .map(|id| discovered_library(server, id, "Anime"))
            .collect();
        assert!(self
            .service
            .record_viewer_libraries(user, ServerId::new(server), generation, true, &folders)
            .await
            .unwrap());
    }

    async fn assigned_group_id(&self, server_id: i64, original_id: &str) -> String {
        self.service
            .index()
            .await
            .unwrap()
            .assignment(ServerId::new(server_id), original_id)
            .unwrap()
            .virtual_id
            .clone()
    }

    fn reloaded_service(&self) -> VirtualLibraryService {
        VirtualLibraryService::new(
            self.pool.clone(),
            ServerStorageService::new(self.pool.clone()),
            MediaStorageService::new(self.pool.clone()),
        )
    }
}

async fn assert_members(
    service: &VirtualLibraryService,
    id: &str,
    viewer: &VirtualLibraryAccessScope,
    expected: &[(i64, &str)],
) {
    let resolution = service.resolve(id, Some(viewer)).await.unwrap();
    if expected.is_empty() {
        assert!(matches!(resolution, VirtualLibraryResolution::Empty { .. }));
        return;
    }
    let VirtualLibraryResolution::Resolved(resolved) = resolution else {
        panic!("expected members {expected:?}");
    };
    let mut actual: Vec<_> = resolved
        .members
        .iter()
        .map(|m| (m.server.id.as_i64(), m.mapping.original_media_id.as_str()))
        .collect();
    actual.sort_unstable();
    assert_eq!(actual, expected);
}

fn scope(user_id: &str, server_ids: &[i64]) -> VirtualLibraryAccessScope {
    VirtualLibraryAccessScope::new(user_id, server_ids.iter().copied().map(ServerId::new))
}

fn discovered_library(server_id: i64, id: &str, name: &str) -> DiscoveredLibrary {
    DiscoveredLibrary {
        server_id: ServerId::new(server_id),
        original_library_id: id.to_string(),
        name: name.to_string(),
        collection_type: "movies".to_string(),
    }
}

#[tokio::test]
async fn discovery_follows_renames_and_type_changes() {
    let f = Fixture::new(&[(1, 100)]).await;
    for (name, reported, stored) in [
        ("Movies", "movies", "movies"),
        ("Renamed", " TVShows ", "tvshows"),
        // Recreating a folder as mixed keeps its ID but drops the type.
        ("Renamed", " \t ", ""),
    ] {
        let library = DiscoveredLibrary {
            collection_type: reported.into(),
            ..discovered_library(1, "library", name)
        };
        f.service
            .track_discovered_libraries(std::slice::from_ref(&library))
            .await
            .unwrap();
        assert_eq!(
            f.service.list_discovered_libraries().await.unwrap(),
            vec![DiscoveredLibrary {
                collection_type: stored.into(),
                ..library
            }]
        );
    }
}

#[tokio::test]
async fn authoritative_discovery_replaces_only_its_server() {
    let fixture = Fixture::new(&[(1, 100), (2, 200)]).await;
    fixture
        .service
        .track_discovered_libraries(&[
            discovered_library(1, "stale", "Stale"),
            discovered_library(2, "other", "Other"),
        ])
        .await
        .unwrap();

    fixture
        .service
        .replace_discovered_libraries(
            ServerId::new(1),
            &[discovered_library(1, "current", "Current")],
        )
        .await
        .unwrap();

    assert_eq!(
        fixture.service.list_discovered_libraries().await.unwrap(),
        vec![
            discovered_library(1, "current", "Current"),
            discovered_library(2, "other", "Other"),
        ]
    );
}

#[tokio::test]
async fn first_and_last_assignment_set_and_clear_group_type() {
    let f = Fixture::new(&[(1, 100)]).await;
    let id = "abc-def-1234-5678-901234567890";
    let group = f.configured_group(&[(1, id)]).await;
    let index = f.service.index().await.unwrap();
    let assigned = index.assignment(ServerId::new(1), id).unwrap();
    assert_eq!(assigned.name, "Anime");
    assert_eq!(assigned.collection_type.as_deref(), Some("movies"));

    f.service
        .remove_member(&group.virtual_id, ServerId::new(1), id)
        .await
        .unwrap();
    let empty = f
        .service
        .get_group(&group.virtual_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(empty.collection_type, None);
    let resolution = f.service.resolve(&group.virtual_id, None).await.unwrap();
    assert!(matches!(resolution, VirtualLibraryResolution::Empty { name } if name == "Anime"));
}

#[tokio::test]
async fn incompatible_member_is_rejected_without_moving_existing_assignment() {
    let f = Fixture::new(&[(1, 100)]).await;
    let music = f.service.create_group("Music").await.unwrap();
    f.assign(&music, 1, "songs", "music").await.unwrap();
    let shows = f.service.create_group("Shows").await.unwrap();
    f.assign(&shows, 1, "shows", "tvshows").await.unwrap();

    for (group, id, kind) in [(&shows, "songs", "music"), (&music, "untyped", "")] {
        assert!(matches!(
            f.assign(group, 1, id, kind).await,
            Err(AssignLibraryError::CollectionTypeMismatch { .. })
        ));
    }
    assert_eq!(f.assigned_group_id(1, "songs").await, music.virtual_id);
}

#[tokio::test]
async fn video_libraries_combine_in_any_order_and_follow_the_remaining_members() {
    let members = [("movies", "movies"), ("shows", "tvshows"), ("untyped", "")];
    for first in 0..members.len() {
        let f = Fixture::new(&[(1, 100)]).await;
        let group = f.service.create_group("Anime").await.unwrap();
        for offset in 0..members.len() {
            let (id, kind) = members[(first + offset) % members.len()];
            f.assign(&group, 1, id, kind).await.unwrap();
        }
        assert_eq!(f.group_type(&group).await.as_deref(), Some("mixed"));
        assert_members(
            &f.service,
            &group.virtual_id,
            &scope("alice", &[1]),
            &[(1, "movies"), (1, "shows"), (1, "untyped")],
        )
        .await;

        for id in ["untyped", "movies"] {
            f.service
                .remove_member(&group.virtual_id, ServerId::new(1), id)
                .await
                .unwrap();
        }
        assert_eq!(f.group_type(&group).await.as_deref(), Some("tvshows"));
    }
}

#[tokio::test]
async fn configured_access_follows_the_viewer_inventory_and_not_the_type() {
    let f = Fixture::new(&[(1, 100)]).await;
    let group = f.configured_group(&[(1, "library")]).await;
    let viewer = scope("alice", &[1]);
    let untyped = DiscoveredLibrary {
        collection_type: String::new(),
        ..discovered_library(1, "library", "Anime")
    };
    for (inventory, expected) in [(vec![untyped], &[(1, "library")][..]), (vec![], &[][..])] {
        let generation = f.service.begin_viewer_inventory().await.unwrap();
        f.service
            .record_viewer_libraries("alice", ServerId::new(1), generation, true, &inventory)
            .await
            .unwrap();
        assert_members(&f.service, &group.virtual_id, &viewer, expected).await;
    }
}

#[tokio::test]
async fn reassigning_last_member_moves_assignment_and_clears_previous_type() {
    let f = Fixture::new(&[(1, 100)]).await;
    let first = f.configured_group(&[(1, "library")]).await;
    let second = f.service.create_group("Movies").await.unwrap();
    f.service
        .add_member(
            &second.virtual_id,
            ServerId::new(1),
            "library",
            "Movies",
            "movies",
        )
        .await
        .unwrap();
    assert_eq!(f.assigned_group_id(1, "library").await, second.virtual_id);
    let previous = f
        .service
        .get_group(&first.virtual_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(previous.collection_type, None);
}

#[tokio::test]
async fn failed_reassignment_preserves_existing_assignment() {
    let fixture = Fixture::new(&[(1, 100)]).await;
    let service = &fixture.service;
    let group = fixture.configured_group(&[(1, "library")]).await;
    let result = service
        .add_member(
            "missing-group",
            ServerId::new(1),
            "library",
            "Anime",
            "movies",
        )
        .await;

    assert!(result.is_err());
    assert_eq!(
        fixture.assigned_group_id(1, "library").await,
        group.virtual_id
    );
}

#[tokio::test]
async fn automatic_virtual_library_keeps_id_and_refreshes_name() {
    let fixture = Fixture::new(&[]).await;
    let service = &fixture.service;
    let original = service
        .get_or_create_automatic_library("movies:anime", "Anime")
        .await
        .unwrap();

    let updated = service
        .get_or_create_automatic_library("movies:anime", "Animation")
        .await
        .unwrap();

    assert_eq!(
        (updated.virtual_id, updated.collection_type, updated.name),
        (
            original.virtual_id,
            "movies:anime".to_string(),
            "Animation".to_string()
        )
    );
}

#[tokio::test]
async fn configured_routing_prefers_highest_authorized_priority() {
    let f = Fixture::new(&[(1, 100), (2, 200)]).await;
    let group = f
        .configured_group(&[(1, "library-a"), (2, "library-b")])
        .await;
    for (allowed, server, original) in [(&[1, 2][..], 2, "library-b"), (&[1][..], 1, "library-a")] {
        let target = f
            .route(&group.virtual_id, &scope("user", allowed), None)
            .await;
        assert_eq!(target.server.id, ServerId::new(server));
        assert_eq!(target.mapping.original_media_id.as_str(), original);
    }
}

#[tokio::test]
async fn automatic_routes_follow_authorized_servers_after_restart() {
    let f = Fixture::new(&[(1, 100), (2, 200), (3, 300)]).await;
    let library = f.automatic_library().await;
    f.publish("user", &library).await;
    f.inventory("user", 1, &["member-a"]).await;
    f.inventory("user", 2, &["member-b"]).await;
    let reloaded = f.reloaded_service();
    let id = &library.virtual_id;
    assert_members(
        &reloaded,
        id,
        &scope("user", &[1, 2]),
        &[(1, "member-a"), (2, "member-b")],
    )
    .await;
    assert_members(&reloaded, id, &scope("user", &[2, 3]), &[(2, "member-b")]).await;
}

#[tokio::test]
async fn manual_assignment_temporarily_excludes_only_its_automatic_member() {
    let f = Fixture::new(&[(1, 100), (2, 200)]).await;
    let library = f.automatic_library().await;
    let viewer = scope("user", &[1, 2]);
    f.publish("user", &library).await;
    f.inventory("user", 1, &["a"]).await;
    f.inventory("user", 2, &["b"]).await;
    let group = f.configured_group(&[(1, "a")]).await;
    let id = &library.virtual_id;
    assert_members(&f.service, id, &viewer, &[(2, "b")]).await;
    f.service
        .remove_member(&group.virtual_id, ServerId::new(1), "a")
        .await
        .unwrap();
    assert_members(&f.service, id, &viewer, &[(1, "a"), (2, "b")]).await;
}

#[tokio::test]
async fn automatic_routes_honor_required_server_and_preserve_mapped_ids() {
    let f = Fixture::new(&[(1, 100), (2, 200)]).await;
    let library = f.automatic_library().await;
    let viewer = scope("user", &[1, 2]);
    f.publish("user", &library).await;
    let first = f.member(1, "library-a").await;
    let second = f.member(2, "library-b").await;
    f.inventory("user", 1, &["library-a"]).await;
    f.inventory("user", 2, &["library-b"]).await;
    f.service.create_group("Unrelated").await.unwrap();
    let VirtualLibraryResolution::Resolved(resolved) = f
        .service
        .resolve(&library.virtual_id, Some(&viewer))
        .await
        .unwrap()
    else {
        panic!("expected automatic library")
    };
    assert_eq!(resolved.name, library.name);
    for (required, expected) in [(None, &second), (Some(first.0), &first)] {
        let route = f.route(&library.virtual_id, &viewer, required).await;
        assert_eq!(route.server.id, expected.0);
        assert_eq!(route.mapping.virtual_media_id.as_str(), expected.1);
    }
}

#[tokio::test]
async fn automatic_library_does_not_fall_back_to_legacy_members() {
    let fixture = Fixture::new(&[(1, 100)]).await;
    let service = &fixture.service;
    let library = fixture.automatic_library().await;
    sqlx::query(
        "INSERT INTO merged_library_members \
             (merged_virtual_id, server_url, virtual_library_id) VALUES (?, ?, ?)",
    )
    .bind(&library.virtual_id)
    .bind("http://server-1:8096")
    .bind("legacy-member")
    .execute(&fixture.pool)
    .await
    .unwrap();
    assert_members(service, &library.virtual_id, &scope("user", &[1]), &[]).await;
}

#[tokio::test]
async fn unchanged_home_refresh_keeps_members_and_fences_older_results() {
    let fixture = Fixture::new(&[(1, 100)]).await;
    let library = fixture.automatic_library().await;
    let scope = scope("user", &[1]);
    fixture.publish("user", &library).await;
    fixture.inventory("user", 1, &["movies", "shows"]).await;
    let old = fixture.service.begin_viewer_inventory().await.unwrap();
    // An identical refresh must not remove and recreate the same routes.
    sqlx::query(
        "CREATE TRIGGER forbid_member_churn BEFORE DELETE ON library_viewer_members
                 BEGIN SELECT RAISE(ABORT, 'unexpected member removal'); END",
    )
    .execute(&fixture.pool)
    .await
    .unwrap();
    fixture.inventory("user", 1, &["shows", "movies"]).await;
    assert!(!fixture
        .service
        .record_viewer_libraries(scope.user_id(), ServerId::new(1), old, true, &[])
        .await
        .unwrap());
    assert_members(
        &fixture.service,
        &library.virtual_id,
        &scope,
        &[(1, "movies"), (1, "shows")],
    )
    .await;
}

#[tokio::test]
async fn refresh_replaces_only_the_reporting_servers_members() {
    let f = Fixture::new(&[(1, 100), (2, 200)]).await;
    let library = f.automatic_library().await;
    let viewer = scope("user", &[1, 2]);
    f.publish("user", &library).await;
    f.inventory("user", 1, &["stale"]).await;
    f.inventory("user", 2, &["offline"]).await;
    f.inventory("user", 1, &["replacement"]).await;
    assert_members(
        &f.service,
        &library.virtual_id,
        &viewer,
        &[(1, "replacement"), (2, "offline")],
    )
    .await;
    f.inventory("user", 1, &[]).await;
    assert_members(&f.service, &library.virtual_id, &viewer, &[(2, "offline")]).await;
}

#[tokio::test]
async fn only_successful_refreshes_supersede_older_generations() {
    let f = Fixture::new(&[(1, 100)]).await;
    let service = &f.service;
    let library = f.automatic_library().await;
    f.publish("user", &library).await;
    let stale = service.begin_viewer_inventory().await.unwrap();
    let current = service.begin_viewer_inventory().await.unwrap();
    let _failed = service.begin_viewer_inventory().await.unwrap();
    for (generation, id, applied) in [(current, "current", true), (stale, "stale", false)] {
        let result = service
            .record_viewer_libraries(
                "user",
                ServerId::new(1),
                generation,
                true,
                &[discovered_library(1, id, "Anime")],
            )
            .await
            .unwrap();
        assert_eq!(result, applied, "{id}");
    }
    assert_members(
        service,
        &library.virtual_id,
        &scope("user", &[1]),
        &[(1, "current")],
    )
    .await;
}

fn assert_virtual_ids(resolution: VirtualLibraryResolution, expected: &[&str]) {
    let VirtualLibraryResolution::Resolved(resolved) = resolution else {
        panic!("expected resolved virtual library");
    };
    let mut actual = resolved
        .members
        .into_iter()
        .map(|member| member.mapping.virtual_media_id.into_string())
        .collect::<Vec<_>>();
    let mut expected = expected.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn empty_refresh_clears_only_the_viewers_automatic_members() {
    let f = Fixture::new(&[(1, 100)]).await;
    let library = f.automatic_library().await;
    let id = &library.virtual_id;
    for user in ["alice", "bob"] {
        f.publish(user, &library).await;
        f.inventory(user, 1, &[user]).await;
    }
    let alice = scope("alice", &[1]);
    let bob = scope("bob", &[1]);
    assert_members(&f.service, id, &alice, &[(1, "alice")]).await;
    assert_members(&f.service, id, &bob, &[(1, "bob")]).await;
    f.inventory("alice", 1, &[]).await;
    assert_members(&f.service, id, &alice, &[]).await;
    assert_members(&f.service, id, &bob, &[(1, "bob")]).await;
}

#[tokio::test]
async fn renamed_folder_moves_between_published_ids_without_another_merge() {
    let f = Fixture::new(&[(1, 100)]).await;
    let anime = f.automatic_library().await;
    let films = f
        .service
        .get_or_create_automatic_library("movies:films", "Films")
        .await
        .unwrap();
    let viewer = scope("user", &[1]);
    let member = f.member(1, "same-id").await;
    f.publish("user", &anime).await;
    f.inventory("user", 1, &["same-id"]).await;
    f.publish("user", &films).await;
    assert_members(&f.service, &films.virtual_id, &viewer, &[]).await;
    let delayed = f.service.begin_viewer_inventory().await.unwrap();
    let generation = f.service.begin_viewer_inventory().await.unwrap();
    f.service
        .record_viewer_libraries(
            "user",
            member.0,
            generation,
            true,
            &[discovered_library(1, "same-id", "Films")],
        )
        .await
        .unwrap();
    // A delayed filtered response must not restore the old name.
    assert!(!f
        .service
        .record_viewer_libraries(
            "user",
            member.0,
            delayed,
            false,
            &[discovered_library(1, "same-id", "Anime")]
        )
        .await
        .unwrap());
    assert_members(&f.service, &anime.virtual_id, &viewer, &[]).await;
    assert_virtual_ids(
        f.service
            .resolve(&films.virtual_id, Some(&viewer))
            .await
            .unwrap(),
        &[&member.1],
    );
}

#[tokio::test]
async fn upgrading_automatic_routes_respects_complete_and_missing_inventories() {
    let f = Fixture::new(&[(1, 100)]).await;
    let library = f.automatic_library().await;
    let kept = f.member(1, "kept").await;
    let removed = f.member(1, "removed").await;
    MIGRATOR.undo(&f.pool, 20261212000000).await.unwrap();
    sqlx::query("INSERT INTO library_viewer_inventories VALUES ('alice', 1, 1)")
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO library_viewer_members VALUES ('alice', 1, 'kept', 'movies')")
        .execute(&f.pool)
        .await
        .unwrap();
    for user in ["alice", "bob"] {
        sqlx::query(
            "INSERT INTO automatic_library_snapshots(automatic_virtual_id, user_id) VALUES (?, ?)",
        )
        .bind(&library.virtual_id)
        .bind(user)
        .execute(&f.pool)
        .await
        .unwrap();
        for id in [&kept.1, &removed.1] {
            sqlx::query("INSERT INTO automatic_library_members VALUES (?, ?, 1, ?)")
                .bind(&library.virtual_id)
                .bind(user)
                .bind(id)
                .execute(&f.pool)
                .await
                .unwrap();
        }
    }
    MIGRATOR.run(&f.pool).await.unwrap();
    let resolve = async |user: &str| {
        f.service
            .resolve(&library.virtual_id, Some(&scope(user, &[1])))
            .await
            .unwrap()
    };
    assert_virtual_ids(resolve("alice").await, &[&kept.1]);
    assert_virtual_ids(resolve("bob").await, &[&kept.1, &removed.1]);
    MIGRATOR.undo(&f.pool, 20261212000000).await.unwrap();
    let restored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM automatic_library_members")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(restored, 3);
}

#[tokio::test]
async fn per_user_per_server_library_access_scales_across_three_servers() {
    let f = Fixture::new(&[(1, 100), (2, 50), (3, 10)]).await;
    sqlx::query("INSERT INTO users(id, virtual_key, original_username, original_password_hash) VALUES ('dave', 'vk', 'dave', 'h')")
        .execute(&f.pool)
        .await
        .unwrap();

    f.service
        .track_discovered_libraries(&[
            DiscoveredLibrary {
                server_id: ServerId::new(1),
                original_library_id: "anime-s1".into(),
                name: "Anime".into(),
                collection_type: "mixed".into(),
            },
            DiscoveredLibrary {
                server_id: ServerId::new(1),
                original_library_id: "music-s1".into(),
                name: "Music".into(),
                collection_type: "music".into(),
            },
            DiscoveredLibrary {
                server_id: ServerId::new(2),
                original_library_id: "anime-s2".into(),
                name: "Anime".into(),
                collection_type: "mixed".into(),
            },
            DiscoveredLibrary {
                server_id: ServerId::new(2),
                original_library_id: "music-s2".into(),
                name: "Music".into(),
                collection_type: "music".into(),
            },
            DiscoveredLibrary {
                server_id: ServerId::new(3),
                original_library_id: "movies-s3".into(),
                name: "Movies".into(),
                collection_type: "movies".into(),
            },
        ])
        .await
        .unwrap();

    let anime_group = f.service.create_group("Anime").await.unwrap();
    f.service
        .add_member(
            &anime_group.virtual_id,
            ServerId::new(1),
            "anime-s1",
            "Anime",
            "mixed",
        )
        .await
        .unwrap();
    f.service
        .add_member(
            &anime_group.virtual_id,
            ServerId::new(2),
            "anime-s2",
            "Anime",
            "mixed",
        )
        .await
        .unwrap();

    assert!(f
        .service
        .is_library_allowed_for_user("dave", ServerId::new(1), "anime-s1")
        .await
        .unwrap());
    assert!(f
        .service
        .is_library_allowed_for_user("dave", ServerId::new(2), "music-s2")
        .await
        .unwrap());

    f.service
        .set_user_server_library_policy("dave", ServerId::new(1), false, &["music-s1".into()])
        .await
        .unwrap();
    f.service
        .set_user_server_library_policy("dave", ServerId::new(2), false, &["anime-s2".into()])
        .await
        .unwrap();

    assert!(!f
        .service
        .is_library_allowed_for_user("dave", ServerId::new(1), "anime-s1")
        .await
        .unwrap());
    assert!(f
        .service
        .is_library_allowed_for_user("dave", ServerId::new(1), "music-s1")
        .await
        .unwrap());
    assert!(f
        .service
        .is_library_allowed_for_user("dave", ServerId::new(2), "anime-s2")
        .await
        .unwrap());
    assert!(!f
        .service
        .is_library_allowed_for_user("dave", ServerId::new(2), "music-s2")
        .await
        .unwrap());
    assert!(f
        .service
        .is_library_allowed_for_user("dave", ServerId::new(3), "movies-s3")
        .await
        .unwrap());

    let viewer = scope("dave", &[1, 2, 3]);
    let resolved = f
        .service
        .resolve(&anime_group.virtual_id, Some(&viewer))
        .await
        .unwrap();
    match resolved {
        VirtualLibraryResolution::Resolved(res) => {
            assert_eq!(res.members.len(), 1);
            assert_eq!(res.members[0].server.id, ServerId::new(2));
            assert_eq!(
                res.members[0].mapping.original_media_id.as_str(),
                "anime-s2"
            );
        }
        other => panic!("expected resolved Anime group, got {other:?}"),
    }

    assert_eq!(
        f.service
            .allowed_library_ids_for_user_server("dave", ServerId::new(1))
            .await
            .unwrap(),
        Some(vec!["music-s1".to_string()])
    );
    assert_eq!(
        f.service
            .allowed_library_ids_for_user_server("dave", ServerId::new(3))
            .await
            .unwrap(),
        None
    );
}
