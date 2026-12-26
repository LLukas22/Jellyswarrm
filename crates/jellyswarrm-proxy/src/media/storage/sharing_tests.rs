//! One identity per title for all viewers, whatever each of them may see.
use super::{
    tests::{
        assert_no_foreign_key_violations, copies_of_a_movie, create_test_server_with_url,
        migrated_service, tmdb_movie_observation,
    },
    *,
};
use crate::persistence::MIGRATOR;

const SCOPE: &str = "configured:library";

/// A movie on three servers. Alice may use all of them, Bob the first two, and
/// Carol the last.
struct Shelf {
    pool: SqlitePool,
    service: MediaStorageService,
    copies: Vec<MediaCatalogSnapshot>,
}

impl Shelf {
    async fn new() -> Self {
        let (pool, service) = migrated_service().await;
        let copies = copies_of_a_movie(&pool, &service, &["one", "two", "three"]).await;
        Self {
            pool,
            service,
            copies,
        }
    }

    fn copy(&self, server: usize) -> &VirtualItemId {
        &self.copies[server].observations[0].virtual_media_id
    }

    async fn scan(&self, viewer: &str, copies: &[MediaCatalogSnapshot]) {
        let service = &self.service;
        let generation = service.begin_media_reconciliation().await.unwrap();
        service
            .reconcile_media_catalog(SCOPE, viewer, generation, copies, true)
            .await
            .unwrap();
    }

    /// The ID each copy is listed under for `viewer`.
    async fn listed(&self, viewer: &str) -> HashMap<VirtualItemId, VirtualItemId> {
        self.service.merged_ids(SCOPE, None, viewer).await.unwrap()
    }

    async fn servers(&self, id: &VirtualItemId, viewer: &str) -> Vec<ServerId> {
        let copies = self.service.copies(id, Some(viewer)).await.unwrap();
        let mut servers: Vec<_> = copies.iter().map(|copy| copy.server.id).collect();
        servers.sort_by_key(|server| server.as_i64());
        servers
    }

    async fn count(&self, what: &'static str) -> i64 {
        let count = sqlx::query_scalar(what);
        count.fetch_one(&self.pool).await.unwrap()
    }
}

/// `copies` as the library index has them for everybody with access `audience`.
async fn indexed(
    service: &MediaStorageService,
    copies: &[MediaCatalogSnapshot],
    audience: u64,
) -> Vec<MediaCatalogSnapshot> {
    let as_of = service.begin_media_reconciliation().await.unwrap();
    let mut copies = copies.to_vec();
    for copy in &mut copies {
        let access = Access {
            audience,
            since: None,
        };
        copy.indexed = Some(Indexed { as_of, access });
    }
    copies
}

#[tokio::test]
async fn everybody_gets_the_same_id_but_only_the_copies_they_may_see() {
    let shelf = Shelf::new().await;
    // Carol comes first. A title with one copy keeps the ID of that.
    shelf.scan("carol", &shelf.copies[2..]).await;
    assert!(shelf.listed("carol").await.is_empty());
    shelf.scan("alice", &shelf.copies).await;
    shelf.scan("bob", &shelf.copies[..2]).await;

    let alice = shelf.listed("alice").await;
    let id = &alice[shelf.copy(0)];
    assert_eq!(alice.len(), 3);
    assert!(alice.values().all(|other| other == id));
    let bob = shelf.listed("bob").await;
    assert_eq!(bob.len(), 2);
    assert!(bob.values().all(|other| other == id));
    assert_eq!(
        shelf.listed("carol").await,
        [(shelf.copy(2).clone(), id.clone())].into()
    );

    let server = |index: usize| shelf.copies[index].server_id;
    assert_eq!(shelf.servers(id, "alice").await, [0, 1, 2].map(server));
    assert_eq!(shelf.servers(id, "bob").await, [0, 1].map(server));
    assert_eq!(shelf.servers(id, "carol").await, [server(2)]);
    // Somebody who follows a link never saw any of them. The servers decide.
    assert_eq!(shelf.servers(id, "dave").await.len(), 3);
    assert!(shelf.listed("dave").await.is_empty());

    let parent = async |viewer, copy| {
        let parent = shelf.service.get_media_parent_group_id(copy, viewer, &[]);
        parent.await.unwrap()
    };
    assert_eq!(parent(Some("bob"), shelf.copy(0)).await.as_ref(), Some(id));
    assert_eq!(parent(Some("bob"), shelf.copy(2)).await, None);
    assert_eq!(parent(None, shelf.copy(2)).await.as_ref(), Some(id));
    // One set of rows for all of them.
    let groups = "SELECT COUNT(*) FROM movie_version_groups";
    assert_eq!(shelf.count(groups).await, 1);
    let members = "SELECT COUNT(*) FROM movie_version_members";
    assert_eq!(shelf.count(members).await, 3);
    assert_no_foreign_key_violations(&shelf.pool).await;
}

#[tokio::test]
async fn an_id_from_elsewhere_has_to_stand_for_all_copies() {
    let shelf = Shelf::new().await;
    let scan = async |scope, copies| {
        let generation = shelf.service.begin_media_reconciliation().await.unwrap();
        let service = &shelf.service;
        let scan = service.reconcile_media_catalog(scope, "alice", generation, copies, true);
        scan.await.unwrap();
    };
    let ids = async |scope, home| {
        let ids = shelf.service.merged_ids(scope, home, "alice").await;
        ids.unwrap().into_values().collect::<HashSet<_>>()
    };
    scan("aggregate:show", &shelf.copies).await;
    let own = ids("aggregate:show", None).await;
    // The library does not know the third copy yet.
    scan(SCOPE, &shelf.copies[..2]).await;
    assert_eq!(ids("aggregate:show", Some(SCOPE)).await, own);
    scan(SCOPE, &shelf.copies).await;
    let library = ids(SCOPE, None).await;
    assert_ne!(library, own);
    assert_eq!(ids("aggregate:show", Some(SCOPE)).await, library);
}

#[tokio::test]
async fn whoever_has_the_same_access_adopts_what_is_stored() {
    let shelf = Shelf::new().await;
    let copies = indexed(&shelf.service, &shelf.copies, 7).await;
    let adopt = async |copies: &[MediaCatalogSnapshot]| {
        let generation = shelf.service.begin_media_reconciliation();
        let (generation, published) = (generation.await.unwrap(), complete(copies).published());
        let service = &shelf.service;
        let adopted = service.adopt_inventory(SCOPE, "bob", generation, &published);
        adopted.await.unwrap()
    };
    assert!(!adopt(&copies).await, "nothing is stored yet");
    assert!(shelf.listed("bob").await.is_empty());

    let generation = shelf.service.begin_media_reconciliation().await.unwrap();
    let service = &shelf.service;
    let stored = service.apply_inventory_update(SCOPE, "alice", generation, complete(&copies));
    stored.await.unwrap();
    let sightings = "SELECT COUNT(*) FROM movie_catalog_sightings";
    assert_eq!(shelf.count(sightings).await, 3);
    assert!(adopt(&copies).await);
    assert_eq!(shelf.listed("bob").await, shelf.listed("alice").await);
    assert_eq!(shelf.listed("bob").await.len(), 3);
    assert_eq!(shelf.count(sightings).await, 3, "bob adds no items");

    // Alice's list of the titles says nothing about another access.
    let other = indexed(&shelf.service, &shelf.copies, 8).await;
    assert!(!adopt(&other).await);
    assert_no_foreign_key_violations(&shelf.pool).await;
}

/// `copies` as all movies of their sources.
fn complete(copies: &[MediaCatalogSnapshot]) -> InventoryUpdate {
    let evidence = copies.iter().map(|copy| InventorySourceEvidence {
        source_key: copy.source_key.clone(),
        server_id: copy.server_id,
        status: InventorySourceStatus::Complete,
    });
    let evidence: Vec<_> = evidence.collect();
    let kinds = [MediaKind::Movie].into();
    InventoryUpdate::validated_inventory(copies.to_vec(), kinds, &evidence, 0).unwrap()
}

#[tokio::test]
async fn copies_on_one_server_are_apart_only_for_those_who_see_both() {
    let mut shelf = Shelf::new().await;
    let server = shelf.service.item(shelf.copy(1)).await.unwrap().unwrap();
    let second = shelf.service.virtual_media_id("4k", &server.server).await;
    let mut other_library = shelf.copies[1].clone();
    other_library.source_key = "4k".into();
    other_library.observations = vec![tmdb_movie_observation(&second.unwrap(), "42")];
    shelf.copies[2] = other_library;

    shelf.scan("bob", &shelf.copies[..2]).await;
    let bob = shelf.listed("bob").await;
    assert_eq!(bob.len(), 2);
    shelf.scan("alice", &shelf.copies).await;
    assert!(shelf.listed("alice").await.is_empty());
    assert_eq!(shelf.listed("bob").await, bob);
    let id = &bob[shelf.copy(0)];
    assert_eq!(shelf.servers(id, "bob").await.len(), 2);
}

#[tokio::test]
async fn a_narrower_view_removes_nothing_for_others() {
    let shelf = Shelf::new().await;
    shelf.scan("alice", &shelf.copies).await;
    let before = shelf.listed("alice").await;
    // Bob's account does not see the movie on the second server.
    let mut hidden = shelf.copies[..2].to_vec();
    hidden[1].observations.clear();
    shelf.scan("bob", &hidden).await;
    assert_eq!(shelf.listed("alice").await, before);
    assert_eq!(shelf.listed("bob").await.len(), 1);
    // Gone for Alice too, but not for Carol.
    shelf.scan("carol", &shelf.copies[1..]).await;
    shelf.scan("alice", &hidden).await;
    assert_eq!(shelf.listed("alice").await.len(), 1);
    assert_eq!(shelf.listed("carol").await.len(), 2);
}

#[tokio::test]
async fn viewers_with_the_same_access_share_what_the_index_lists() {
    let shelf = Shelf::new().await;
    let listing = indexed(&shelf.service, &shelf.copies, 7).await;
    shelf.scan("alice", &listing).await;
    let rows = "SELECT (SELECT COUNT(*) FROM movie_catalog_sources)
        + (SELECT COUNT(*) FROM movie_catalog_sightings)";
    assert_eq!(shelf.count(rows).await, 6);
    shelf.scan("bob", &listing).await;
    shelf.scan("alice", &listing).await;
    assert_eq!(shelf.count(rows).await, 6);
    assert_eq!(shelf.listed("bob").await, shelf.listed("alice").await);

    // Somebody with other access gets their own.
    let other = indexed(&shelf.service, &shelf.copies[..1], 8).await;
    shelf.scan("carol", &other).await;
    assert_eq!(shelf.count(rows).await, 8);

    // The list lives as long as somebody reads it.
    let forget = async |viewer: &'static str| {
        let forget = sqlx::query("DELETE FROM movie_catalog_viewers WHERE viewer = ?");
        forget.bind(viewer).execute(&shelf.pool).await.unwrap();
    };
    forget("alice").await;
    assert_eq!(shelf.count(rows).await, 8);
    forget("bob").await;
    assert_eq!(shelf.count(rows).await, 2);
    assert_no_foreign_key_violations(&shelf.pool).await;
}

#[tokio::test]
async fn deleting_a_user_forgets_what_only_they_saw() {
    let shelf = Shelf::new().await;
    sqlx::query(
        "INSERT INTO users (id, virtual_key, original_username, original_password_hash)
         VALUES ('bob', 'key', 'bob', 'hash')",
    )
    .execute(&shelf.pool)
    .await
    .unwrap();
    shelf.scan("alice", &shelf.copies[..1]).await;
    shelf.scan("bob", &shelf.copies).await;
    let users = sqlx::query("DELETE FROM users WHERE id = 'bob'");
    users.execute(&shelf.pool).await.unwrap();
    let sources = "SELECT COUNT(*) FROM movie_catalog_sources";
    assert_eq!(shelf.count(sources).await, 1);
    assert_no_foreign_key_violations(&shelf.pool).await;
}

#[tokio::test]
async fn an_indexed_listing_replaces_a_viewers_own_but_not_what_they_saw_since() {
    let shelf = Shelf::new().await;
    shelf.scan("alice", &shelf.copies[..1]).await;
    let mut listing = indexed(&shelf.service, &shelf.copies[..1], 7).await;
    listing[0].observations.clear();
    // A film the index has not heard of yet.
    let server = shelf.service.item(shelf.copy(0)).await.unwrap().unwrap();
    let news = shelf.service.virtual_media_id("news", &server.server).await;
    let news = tmdb_movie_observation(&news.unwrap(), "43");
    let mut partial = shelf.copies[0].clone();
    partial.complete = false;
    partial.observations = vec![news.clone()];
    let service = &shelf.service;
    let generation = service.begin_media_reconciliation().await.unwrap();
    let update = InventoryUpdate::Observations(vec![partial]);
    service
        .apply_inventory_update(SCOPE, "alice", generation, update)
        .await
        .unwrap();

    let generation = service.begin_media_reconciliation().await.unwrap();
    let seen = service
        .reconcile_media_catalog(SCOPE, "alice", generation, &listing, true)
        .await
        .unwrap();
    let seen: Vec<_> = seen.into_keys().collect();
    assert_eq!(seen, [news.virtual_media_id]);
    // Their own source is left with nothing but the news.
    let sightings = "SELECT COUNT(*) FROM movie_catalog_sightings";
    assert_eq!(shelf.count(sightings).await, 1);
}

#[tokio::test]
async fn episodes_follow_a_show_that_was_merged_into_another() {
    let (pool, service) = migrated_service().await;
    let alias = |provider, kind, id: &str| MediaAlias {
        provider,
        kind,
        provider_id: id.into(),
    };
    use jellyswarrm_media::MediaProvider::{SeriesGroup, Tmdb, Tvdb};
    let tmdb = alias(Tmdb, MediaKind::Series, "1");
    let tvdb = alias(Tvdb, MediaKind::Series, "2");
    let mut shows = Vec::new();
    let mut episodes = Vec::new();
    for name in ["one", "two", "three", "four"] {
        let server = create_test_server_with_url(&pool, &format!("http://{name}:8096")).await;
        let snapshot = |id: String, kind| MediaCatalogSnapshot {
            indexed: None,
            source_key: name.into(),
            server_id: server.id,
            complete: false,
            observations: vec![MediaObservation {
                virtual_media_id: id.into(),
                kind,
                aliases: BTreeSet::new(),
            }],
        };
        let show = service.virtual_media_id("show", &server).await.unwrap();
        shows.push(snapshot(show, MediaKind::Series));
        let episode = service.virtual_media_id("episode", &server).await.unwrap();
        episodes.push(snapshot(episode, MediaKind::Episode));
    }
    let observe = async |snapshots: &[MediaCatalogSnapshot]| {
        let generation = service.begin_media_reconciliation().await.unwrap();
        service
            .reconcile_media_catalog(SCOPE, "viewer", generation, snapshots, false)
            .await
            .unwrap()
    };
    // Two servers know the show by one ID, two by another.
    for (index, show) in shows.iter_mut().enumerate() {
        let known = if index < 2 { &tmdb } else { &tvdb };
        show.observations[0].aliases = [known.clone()].into();
    }
    let groups = observe(&shows).await;
    let show = |index: usize| &shows[index].observations[0].virtual_media_id;
    let ids = [0, 2].map(|index| groups[show(index)].virtual_media_id.clone());
    assert_ne!(ids[0], ids[1]);
    for (index, episode) in episodes.iter_mut().enumerate() {
        let place = format!("{}:season:1:episode:1", ids[index / 2].as_str());
        let place = alias(SeriesGroup, MediaKind::Episode, &place);
        episode.observations[0].aliases = [place].into();
    }
    let groups = observe(&episodes).await;
    let episode = |index: usize| &episodes[index].observations[0].virtual_media_id;
    let first = groups[episode(0)].virtual_media_id.clone();
    let other = groups[episode(2)].virtual_media_id.clone();
    assert_ne!(first, other);

    // They turn out to be the same show. The episodes are not listed again.
    let mut both = shows[2].clone();
    both.observations[0].aliases = [tmdb, tvdb].into();
    observe(&[both]).await;
    let groups = observe(&shows[..1]).await;
    for index in 0..4 {
        assert_eq!(groups[show(index)].virtual_media_id, ids[0]);
        assert_eq!(groups[episode(index)].virtual_media_id, first);
    }
    for id in [&first, &other] {
        assert_eq!(service.copies(id, Some("viewer")).await.unwrap().len(), 4);
    }
    let places: Vec<String> = sqlx::query_scalar(
        "SELECT provider_id FROM movie_version_aliases WHERE provider LIKE 'series-group:%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let place = format!("{}:season:1:episode:1", ids[0].as_str());
    assert_eq!(places, vec![place; 4]);
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn an_episode_is_identified_by_its_show_also_if_that_is_matched_later() {
    let (pool, service) = migrated_service().await;
    let mut episodes = Vec::new();
    for name in ["one", "two"] {
        let server = create_test_server_with_url(&pool, &format!("http://{name}:8096")).await;
        let episode = service.virtual_media_id("episode", &server).await.unwrap();
        episodes.push(MediaCatalogSnapshot {
            indexed: None,
            source_key: name.into(),
            server_id: server.id,
            complete: true,
            observations: vec![MediaObservation {
                virtual_media_id: episode.into(),
                kind: MediaKind::Episode,
                aliases: BTreeSet::new(),
            }],
        });
    }
    let before = indexed(&service, &episodes, 1).await;
    // The library index did not change since.
    let mut after = before.clone();
    for episode in &mut after {
        episode.observations[0].aliases = [MediaAlias {
            provider: jellyswarrm_media::MediaProvider::SeriesGroup,
            kind: MediaKind::Episode,
            provider_id: "show:season:1:episode:1".into(),
        }]
        .into();
    }
    // Also not if a listing from before ends late.
    for (listed, merged) in [(&before, 0), (&after, 2), (&before, 2)] {
        let generation = service.begin_media_reconciliation().await.unwrap();
        service
            .reconcile_media_catalog(SCOPE, "viewer", generation, listed, true)
            .await
            .unwrap();
        let ids = service.merged_ids(SCOPE, None, "viewer").await.unwrap();
        assert_eq!(ids.len(), merged);
    }
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn a_row_from_before_a_show_was_matched_does_not_keep_its_seasons_apart() {
    let (pool, service) = migrated_service().await;
    let mut library = Vec::new();
    for name in ["one", "two"] {
        let server = create_test_server_with_url(&pool, &format!("http://{name}:8096")).await;
        let season = service.virtual_media_id("season", &server).await.unwrap();
        library.push(MediaCatalogSnapshot {
            indexed: None,
            source_key: name.into(),
            server_id: server.id,
            complete: true,
            observations: vec![MediaObservation {
                virtual_media_id: season.into(),
                kind: MediaKind::Season,
                aliases: [MediaAlias {
                    provider: jellyswarrm_media::MediaProvider::SeriesGroup,
                    kind: MediaKind::Season,
                    provider_id: "show:season:1".into(),
                }]
                .into(),
            }],
        });
    }
    let library = indexed(&service, &library, 1).await;
    // Latest of the first server is newer than the index. It does not know the
    // show, or only by what other libraries call it.
    let mut unknown = library[..1].to_vec();
    unknown[0].indexed = None;
    unknown[0].complete = false;
    let mut elsewhere = unknown.clone();
    unknown[0].observations[0].aliases.clear();
    elsewhere[0].observations[0].aliases = [MediaAlias {
        provider: jellyswarrm_media::MediaProvider::SeriesGroup,
        kind: MediaKind::Season,
        provider_id: "elsewhere:season:1".into(),
    }]
    .into();
    for (listed, merged) in [
        (&unknown, 0),
        (&elsewhere, 0),
        (&library, 2),
        (&elsewhere, 2),
        (&unknown, 2),
    ] {
        let generation = service.begin_media_reconciliation().await.unwrap();
        service
            .reconcile_media_catalog(SCOPE, "viewer", generation, listed, false)
            .await
            .unwrap();
        let ids = service.merged_ids(SCOPE, None, "viewer").await.unwrap();
        assert_eq!(ids.len(), merged);
    }
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn an_upgrade_lets_later_rows_replace_what_only_rows_listed() {
    let shelf = Shelf::new().await;
    let mut seasons = shelf.copies[..1].to_vec();
    seasons[0].observations[0].kind = MediaKind::Season;
    for complete in [true, false] {
        seasons[0].complete = complete;
        let generation = shelf.service.begin_media_reconciliation().await.unwrap();
        let scope = if complete { SCOPE } else { "row" };
        shelf
            .service
            .reconcile_media_catalog(scope, "viewer", generation, &seasons, false)
            .await
            .unwrap();
    }
    MIGRATOR.undo(&shelf.pool, 20261225000000).await.unwrap();
    let earlier = "UPDATE movie_version_members SET aliases_generation = 9";
    sqlx::query(earlier).execute(&shelf.pool).await.unwrap();
    MIGRATOR.run(&shelf.pool).await.unwrap();
    let stored = "SELECT scope_key, aliases_generation FROM movie_version_members
        JOIN movie_catalog_scopes scope ON scope.id = scope_id ORDER BY scope_key";
    let stored: Vec<(String, i64)> = sqlx::query_as(stored).fetch_all(&shelf.pool).await.unwrap();
    assert_eq!(stored, [(SCOPE.into(), 9), ("row".into(), 0)]);
}

#[tokio::test]
async fn ids_from_when_every_user_had_their_own_still_work() {
    let (pool, service) = migrated_service().await;
    let mut episodes = Vec::new();
    for name in ["one", "two"] {
        let server = create_test_server_with_url(&pool, &format!("http://{name}:8096")).await;
        service.virtual_media_id("show", &server).await.unwrap();
        let episode = service.virtual_media_id("episode", &server).await.unwrap();
        episodes.push(MediaCatalogSnapshot {
            indexed: None,
            source_key: name.into(),
            server_id: server.id,
            complete: true,
            observations: vec![MediaObservation {
                virtual_media_id: episode.into(),
                kind: MediaKind::Episode,
                aliases: [MediaAlias {
                    provider: jellyswarrm_media::MediaProvider::SeriesGroup,
                    kind: MediaKind::Episode,
                    provider_id: "show-alice:season:1:episode:1".into(),
                }]
                .into(),
            }],
        });
    }
    MIGRATOR.undo(&pool, 20261222000000).await.unwrap();
    sqlx::raw_sql(
        "CREATE TEMP TABLE viewers AS SELECT 'alice' AS viewer, 10 AS n UNION SELECT 'bob', 20;
        CREATE TEMP TABLE views AS
        SELECT n + 1 AS id, viewer, 'show' AS item, 'series' AS kind,
               'configured:library:' || viewer AS scope_key,
               'tmdb:series' AS provider, '42' AS provider_id
        FROM viewers
        UNION
        SELECT n + 2, viewer, 'episode', 'episode', 'aggregate:show-' || viewer || ':' || viewer,
               'series-group:episode', 'show-' || viewer || ':season:1:episode:1'
        FROM viewers;
        CREATE TEMP TABLE copies AS
        SELECT views.*, media.id AS copy, media.server_id
        FROM views JOIN media_mappings media ON media.original_media_id = views.item;

        INSERT INTO movie_catalog_scopes (id, scope_key) SELECT id, scope_key FROM views;
        INSERT INTO movie_version_groups (id, scope_id, published) SELECT id, id, 1 FROM views;
        INSERT INTO movie_version_group_ids (virtual_media_id, group_id)
        SELECT item || '-' || viewer, id FROM views;
        INSERT INTO movie_version_group_aliases SELECT id, id, provider, provider_id FROM views;
        INSERT INTO movie_version_members
            (scope_id, media_mapping_id, group_id, aliases_generation, media_kind)
        SELECT id, copy, id, id, kind FROM copies;
        INSERT INTO movie_version_aliases SELECT id, copy, provider, provider_id FROM copies;
        INSERT INTO movie_catalog_sources (id, scope_id, source_key, server_id)
        SELECT id * 100 + server_id, id, 'library-' || server_id, server_id FROM copies;
        INSERT INTO movie_catalog_sightings (source_id, scope_id, media_mapping_id, generation)
        SELECT id * 100 + server_id, id, copy, 1 FROM copies;

        -- Alice also opened the show under IDs it had before, and every time
        -- it had other contents.
        INSERT INTO movie_version_group_ids (virtual_media_id, group_id, canonical)
        VALUES ('show-first', 11, 0), ('show-second', 11, 0);
        INSERT INTO movie_catalog_scopes (id, scope_key)
        VALUES (13, 'aggregate:show-first:alice'), (14, 'aggregate:show-second:alice');
        INSERT INTO movie_catalog_sources (id, scope_id, source_key, server_id)
        SELECT scope.id * 100 + server_id, scope.id, 'library-' || server_id, server_id
        FROM copies JOIN movie_catalog_scopes scope ON scope.id IN (13, 14)
        WHERE copies.id = 11;
        INSERT INTO movie_version_members (scope_id, media_mapping_id, media_kind)
        SELECT 14, copy, kind FROM copies WHERE id = 11;
        INSERT INTO movie_catalog_sightings (source_id, scope_id, media_mapping_id, generation)
        SELECT 1400 + server_id, 14, copy, 1 FROM copies WHERE id = 11;

        DROP TABLE copies;
        DROP TABLE views;
        DROP TABLE viewers;",
    )
    .execute(&pool)
    .await
    .unwrap();
    MIGRATOR.run(&pool).await.unwrap();

    let group = async |id: &str| {
        let group = service.get_media_version_group(&id.into()).await;
        group.unwrap().unwrap()
    };
    for item in ["show", "episode"] {
        for viewer in ["alice", "bob"] {
            let group = group(&format!("{item}-{viewer}")).await;
            assert_eq!(group.canonical_id.as_str(), format!("{item}-alice"));
            let copies = service.get_media_version_members(group.id, Some(viewer));
            assert_eq!(copies.await.unwrap().len(), 2);
        }
    }
    let scopes = "SELECT scope_key FROM movie_catalog_scopes ORDER BY scope_key";
    let scopes: Vec<String> = sqlx::query_scalar(scopes).fetch_all(&pool).await.unwrap();
    assert_eq!(scopes, ["aggregate:show-alice", SCOPE, "legacy"]);

    // What was known of the episodes still names Bob's show. They keep their ID.
    let generation = service.begin_media_reconciliation().await.unwrap();
    let scope = "aggregate:show-alice";
    let listed = service
        .reconcile_media_catalog(scope, "alice", generation, &episodes[..1], false)
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
    for episode in listed.values() {
        assert_eq!(episode.virtual_media_id.as_str(), "episode-alice");
    }
    assert_no_foreign_key_violations(&pool).await;
    // The way back leaves every user one list of each library.
    MIGRATOR.undo(&pool, 20261222000000).await.unwrap();
    assert_no_foreign_key_violations(&pool).await;
}

#[tokio::test]
async fn lost_access_counts_even_if_the_other_list_is_older() {
    let shelf = Shelf::new().await;
    let mut restricted = indexed(&shelf.service, &shelf.copies, 8).await;
    restricted[2].observations.clear();
    let full = indexed(&shelf.service, &shelf.copies, 7).await;
    shelf.scan("alice", &full).await;
    shelf.scan("bob", &restricted).await;
    assert_eq!(shelf.listed("bob").await.len(), 2);
    assert_eq!(shelf.listed("alice").await.len(), 3);
    shelf.scan("alice", &restricted).await;
    assert_eq!(shelf.listed("alice").await, shelf.listed("bob").await);
}

#[tokio::test]
async fn what_the_backend_tells_one_viewer_is_not_for_the_others() {
    let shelf = Shelf::new().await;
    let mut restricted = indexed(&shelf.service, &shelf.copies, 8).await;
    restricted[2].observations.clear();
    shelf.scan("alice", &restricted).await;
    shelf.scan("bob", &restricted).await;
    assert_eq!(shelf.listed("bob").await.len(), 2);
    let generation = shelf.service.begin_media_reconciliation().await.unwrap();
    // Only Alice gained access and received a new direct result.
    let update = InventoryUpdate::Observations(shelf.copies[2..].to_vec());
    shelf
        .service
        .apply_inventory_update(SCOPE, "alice", generation, update)
        .await
        .unwrap();
    assert_eq!(shelf.listed("alice").await.len(), 3);
    assert_eq!(shelf.listed("bob").await.len(), 2);

    // Neither is it once the index lists something for both.
    let mut partial = restricted[..1].to_vec();
    partial[0].complete = false;
    shelf.scan("alice", &partial).await;
    assert_eq!(shelf.listed("alice").await.len(), 3);
    assert_eq!(shelf.listed("bob").await.len(), 2);
    // Until the index knows what Alice may see, too.
    let full = indexed(&shelf.service, &shelf.copies, 7).await;
    shelf.scan("alice", &full).await;
    assert_eq!(shelf.listed("alice").await.len(), 3);
    let own = "SELECT COUNT(*) FROM movie_catalog_sources WHERE audience LIKE 'viewer:%'";
    assert_eq!(shelf.count(own).await, 0);
}

#[tokio::test]
async fn an_older_index_brings_nothing_back() {
    let shelf = Shelf::new().await;
    let old = indexed(&shelf.service, &shelf.copies, 7).await;
    shelf.scan("bob", &old).await;
    let mut now = shelf.copies.clone();
    now[2].observations.clear();
    shelf.scan("alice", &now).await;
    assert_eq!(shelf.listed("alice").await.len(), 2);
    shelf.scan("alice", &old).await;
    assert_eq!(shelf.listed("alice").await.len(), 2);
}

#[tokio::test]
async fn what_a_viewer_saw_before_their_access_changed_does_not_count() {
    let shelf = Shelf::new().await;
    let mut restricted = indexed(&shelf.service, &shelf.copies, 8).await;
    restricted[2].observations.clear();
    // The backend itself told them more, and later.
    shelf.scan("alice", &shelf.copies).await;
    shelf.scan("alice", &restricted).await;
    assert_eq!(shelf.listed("alice").await.len(), 3);
    let since = shelf.service.begin_media_reconciliation().await.unwrap();
    for copy in &mut restricted {
        copy.indexed.as_mut().unwrap().access.since = Some(since);
    }
    shelf.scan("alice", &restricted).await;
    assert_eq!(shelf.listed("alice").await.len(), 2);
}

#[tokio::test]
async fn lost_access_counts_even_if_the_index_lists_only_a_part() {
    let shelf = Shelf::new().await;
    let full = indexed(&shelf.service, &shelf.copies, 7).await;
    shelf.scan("alice", &full).await;
    assert_eq!(shelf.listed("alice").await.len(), 3);
    let mut restricted = indexed(&shelf.service, &shelf.copies[..2], 8).await;
    let mut third = indexed(&shelf.service, &shelf.copies[2..], 8).await;
    let server = shelf.service.item(shelf.copy(2)).await.unwrap().unwrap();
    let other = shelf.service.virtual_media_id("other", &server.server);
    third[0].observations = vec![tmdb_movie_observation(&other.await.unwrap(), "43")];
    restricted.append(&mut third);
    let generation = shelf.service.begin_media_reconciliation().await.unwrap();
    let update = InventoryUpdate::Observations(restricted);
    shelf
        .service
        .apply_inventory_update(SCOPE, "alice", generation, update)
        .await
        .unwrap();
    assert_eq!(shelf.listed("alice").await.len(), 2);
}
