//! The rules that identify copies of a title: by its own IDs, by its show and by
//! what each server's playback feed leaves out.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use futures_util::{future::join_all, StreamExt};
use jellyswarrm_catalog::{CatalogEndpoint, CatalogItem, Pagination};
use jellyswarrm_media::{BaseItemKind, ServerId, VirtualItemId};

use crate::{
    domain::ids::BackendItemId,
    error::ApplicationError,
    index::{
        fetch::{fetch_page, FetchedSource},
        merge::{RowReader, Rows},
        report::{CatalogReport, FetchOutcome},
        request_policy::{normalize_upstream_pagination, CatalogRequestPolicy},
        sources::CatalogFetchTarget,
    },
    media::storage::{
        InventorySourceEvidence, InventorySourceStatus, InventoryUpdate, MediaCatalogSnapshot,
    },
    protocol::url::{has_query_key, query_values},
    request::ClientRequest,
    services::Services,
};

pub(super) fn series_parent(item: &jellyswarrm_media::MediaItem) -> Option<&str> {
    match item.item_type {
        BaseItemKind::Season => item.series_id.as_deref().or(item.parent_id.as_deref()),
        BaseItemKind::Episode => item.series_id.as_deref(),
        _ => None,
    }
}

/// Lookups of copies that are in flight at the same time.
const CONCURRENT_LOOKUPS: usize = 4;

/// Groups from a broader inventory cannot widen a library-specific read.
pub(super) fn is_narrowed(url: &url::Url) -> bool {
    has_query_key(url, &["ParentId", "SeriesId"])
}

/// A completed copy disappears from Resume, and a show's furthest episode
/// may fall outside another server's Next Up page. Check only known siblings
/// of visible entries, then run the ordinary merge once.
pub(super) async fn complete_playback_window(
    state: &Services,
    request: &ClientRequest,
    reader: &RowReader,
    sources: &mut [FetchedSource<Rows>],
    report: &mut CatalogReport,
) -> Result<(), ApplicationError> {
    let ClientRequest {
        http: request,
        context,
        ..
    } = request;
    let policy = &reader.policy;
    let url = request.url();
    let Some(scope) = context.access_scope().filter(|_| !is_narrowed(url)) else {
        return Ok(());
    };
    let shows = policy.endpoint() == CatalogEndpoint::NextUp;
    let resume_path = policy.endpoint().resume_listing_path(url.path());
    let mut listed = HashSet::new();
    for source in sources.iter() {
        source.items.listed(shows, &mut listed);
    }
    let storage = &state.media_storage;
    let viewer = Some(scope.user_id());
    let groups = storage
        .media_parent_groups(listed.clone(), viewer, &[])
        .await?;
    let mut copies = HashMap::<_, Vec<String>>::new();
    for group in groups.into_values().collect::<HashSet<_>>() {
        for copy in storage.copies(&group, viewer).await?.iter() {
            let id = &copy.mapping.virtual_media_id;
            if !listed.contains(&id.normalized()) {
                let missing = copies.entry(copy.server.id).or_default();
                missing.push(id.as_str().to_owned());
            }
        }
    }

    let mut checks = Vec::new();
    let mut targets = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let server = &source.server;
        let Some(ids) = copies.remove(&server.id) else {
            continue;
        };
        let (session, _) = context
            .session_on(server.id)
            .ok_or(ApplicationError::Unavailable)?;
        let target = CatalogFetchTarget {
            session: session.clone(),
            server: server.clone(),
            parent: None,
        };
        targets.push(async move {
            let ids = match shows {
                true => started_shows(state, request, &target, ids).await,
                false => Ok(ids),
            };
            (index, target, ids)
        });
    }
    for (index, target, ids) in join_all(targets).await {
        let target = Arc::new(target);
        let Ok(ids) = ids else {
            report.incomplete_source(target.server.id);
            continue;
        };
        // Jellyfin accepts several item IDs, but only one SeriesId for Next Up.
        let (key, size) = if shows { ("SeriesId", 1) } else { ("Ids", 100) };
        for ids in ids.chunks(size) {
            let mut lookup = request
                .try_clone()
                .ok_or(ApplicationError::MissingIdentity("cloneable feed request"))?;
            let url = lookup.url_mut();
            url.set_path(resume_path.as_deref().unwrap_or(request.url().path()));
            url.query_pairs_mut().append_pair(key, &ids.join(","));
            // Keeps the client's fields, but drops its playback filters.
            policy.prepare_upstream(url, true);
            let page = Pagination {
                start_index: 0,
                limit: Some(ids.len()),
            };
            normalize_upstream_pagination(url, page);
            let target = Arc::clone(&target);
            checks.push(async move { (index, fetch_page(state, &lookup, &target).await) });
        }
    }
    let mut checks = futures_util::stream::iter(checks).buffered(CONCURRENT_LOOKUPS);
    while let Some((index, found)) = checks.next().await {
        let FetchedSource { server, items, .. } = &mut sources[index];
        match found {
            Ok(found) => {
                let store = state.catalog_snapshots.store.clone();
                items.extend(reader.read(&store, &server.name, found.into_items())?);
            }
            Err(_) => report.incomplete_source(server.id),
        }
    }
    Ok(())
}

/// The shows among `ids` that the viewer has watched something of on `target`.
/// Asked for the next episode of any other, Jellyfin returns its first one, which
/// says nothing about where the viewer is in the show.
async fn started_shows(
    state: &Services,
    request: &reqwest::Request,
    target: &CatalogFetchTarget,
    ids: Vec<String>,
) -> Result<Vec<String>, ApplicationError> {
    let mut started = HashSet::new();
    for ids in ids.chunks(100) {
        let mut lookup = request
            .try_clone()
            .ok_or(ApplicationError::MissingIdentity("cloneable feed request"))?;
        let url = lookup.url_mut();
        url.set_path("/Items");
        let user = query_values(request.url(), "UserId").next();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(user.map(|user| ("UserId", user)))
            .append_pair("Ids", &ids.join(","))
            .append_pair("Fields", "RecursiveItemCount")
            .append_pair("EnableImages", "false")
            .append_pair("EnableTotalRecordCount", "false");
        let found = fetch_page(state, &lookup, target).await?;
        let found = found.into_items().into_iter().filter(|show| {
            let unplayed = show.user_data.as_ref().and_then(|d| d.unplayed_item_count);
            let all = show.number("RecursiveItemCount");
            // An older server may not tell.
            !unplayed
                .zip(all)
                .is_some_and(|(left, all)| i64::from(left) >= all)
        });
        started.extend(found.map(|show| VirtualItemId::from(show.id).normalized()));
    }
    let is_started = |id: &String| started.contains(&VirtualItemId::from(id.as_str()).normalized());
    Ok(ids.into_iter().filter(is_started).collect())
}

/// Identifies one source of a scope's inventory across scans.
pub(super) fn source_key(server: ServerId, parent: Option<&BackendItemId>) -> String {
    format!("{server}:{}", parent.map_or("", |id| id.as_str()))
}

pub(super) fn inventory_update(
    authoritative_inventory: bool,
    report: &CatalogReport,
    snapshots: Vec<MediaCatalogSnapshot>,
    policy: &CatalogRequestPolicy,
) -> Result<InventoryUpdate, ApplicationError> {
    let update = if authoritative_inventory && !report.outcomes().is_empty() {
        let evidence = report
            .outcomes()
            .iter()
            .map(|source| InventorySourceEvidence {
                source_key: source_key(source.server_id, source.parent_id.as_ref()),
                server_id: source.server_id,
                status: match source.outcome {
                    FetchOutcome::Complete | FetchOutcome::Indexed(_) => {
                        InventorySourceStatus::Complete
                    }
                    FetchOutcome::BoundedFeed => InventorySourceStatus::Bounded,
                    FetchOutcome::Partial(_) => InventorySourceStatus::Incomplete,
                },
            })
            .collect::<Vec<_>>();

        InventoryUpdate::validated_inventory(
            snapshots,
            policy.inventory_types.clone(),
            &evidence,
            report.failure_count(),
        )
        .map_err(|error| ApplicationError::Internal(error.into()))?
    } else {
        InventoryUpdate::Observations(snapshots)
    };
    Ok(update)
}

/// Each backend computes Next Up from its own watch history, so a show
/// watched mostly on one server can surface a stale, earlier episode from
/// another. Once two entries are known to belong to the same matched show
/// (both carry its aggregate series ID), keep only the furthest episode, at the
/// rank of the show's first appearance. Entries whose series is not matched
/// across servers keep their own server-local series ID and are never hidden.
pub(super) fn keep_furthest_episode_per_series(items: Vec<CatalogItem>) -> Vec<CatalogItem> {
    let rank = |item: &CatalogItem| {
        // Specials (season 0) never outrank regular progress. Entries without
        // both numbers cannot be compared, so they stay visible.
        match (item.number("ParentIndexNumber"), item.number("IndexNumber")) {
            (Some(season), Some(episode)) => Some((season != 0, season, episode)),
            _ => None,
        }
    };
    let mut slots: Vec<CatalogItem> = Vec::with_capacity(items.len());
    let mut series_slots = HashMap::<String, usize>::new();
    for item in items {
        let series = (item.item_type == BaseItemKind::Episode)
            .then(|| item.series_id.clone())
            .flatten();
        let Some(series) = series else {
            slots.push(item);
            continue;
        };
        // Keep unnumbered entries visible without making them the comparison
        // slot for this show's numbered progress.
        if rank(&item).is_none() {
            slots.push(item);
            continue;
        }
        if let Some(&slot) = series_slots.get(&series) {
            let current = &slots[slot];
            match (rank(current), rank(&item)) {
                (Some(current), Some(candidate)) => {
                    if candidate > current {
                        slots[slot] = item;
                    }
                }
                _ => slots.push(item),
            }
            continue;
        }
        series_slots.insert(series, slots.len());
        slots.push(item);
    }
    slots
}

#[cfg(test)]
mod tests {
    use jellyswarrm_media::{MediaAlias, MediaKind, MediaObservation};

    use crate::{
        index::request_policy::is_authoritative_media_inventory_request,
        media::storage::MediaStorageService, persistence::MIGRATOR, servers::storage::Server,
    };

    use super::*;

    fn next_up_episode(id: &str, series: &str, season: i64, episode: i64) -> CatalogItem {
        serde_json::from_value::<jellyswarrm_media::MediaItem>(serde_json::json!({
            "Id": id, "Type": "Episode", "SeriesId": series,
            "ParentIndexNumber": season, "IndexNumber": episode
        }))
        .unwrap()
        .into()
    }

    fn ids(items: &[CatalogItem]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    #[test]
    fn next_up_keeps_the_furthest_episode_of_a_matched_show_at_its_first_rank() {
        let items = vec![
            next_up_episode("a-show-s1e3", "show", 1, 3),
            next_up_episode("a-other", "other-a", 2, 1),
            next_up_episode("b-show-s2e1", "show", 2, 1),
            next_up_episode("b-other", "other-b", 1, 1),
        ];
        assert_eq!(
            ids(&keep_furthest_episode_per_series(items)),
            vec!["b-show-s2e1", "a-other", "b-other"]
        );
    }

    #[test]
    fn next_up_never_hides_unnumbered_or_special_progress_ahead_of_regular_episodes() {
        let unnumbered: CatalogItem =
            serde_json::from_value::<jellyswarrm_media::MediaItem>(serde_json::json!({
                "Id": "unnumbered", "Type": "Episode", "SeriesId": "show"
            }))
            .unwrap()
            .into();
        let items = vec![
            next_up_episode("regular", "show", 1, 5),
            next_up_episode("special", "show", 0, 9),
            unnumbered,
        ];
        assert_eq!(
            ids(&keep_furthest_episode_per_series(items)),
            vec!["regular", "unnumbered"]
        );
    }

    #[test]
    fn next_up_unnumbered_entries_do_not_block_numbered_progress() {
        for missing_field in ["ParentIndexNumber", "IndexNumber"] {
            for position in 0..=2 {
                let mut unnumbered = next_up_episode("unnumbered", "show", 1, 1);
                unnumbered.extra.remove(missing_field);
                let mut items = vec![
                    next_up_episode("earlier", "show", 1, 3),
                    next_up_episode("furthest", "show", 2, 1),
                ];
                items.insert(position, unnumbered);
                let expected = if position == 0 {
                    vec!["unnumbered", "furthest"]
                } else {
                    vec!["furthest", "unnumbered"]
                };
                assert_eq!(
                    ids(&keep_furthest_episode_per_series(items)),
                    expected,
                    "missing {missing_field}, position {position}"
                );
            }
        }
    }

    #[tokio::test]
    async fn partial_inventories_retain_sightings_until_a_full_inventory_removes_them() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let row = sqlx::query("INSERT INTO servers (name, url, priority, created_at, updated_at) VALUES ('test', 'http://localhost:8096', 100, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) RETURNING *")
            .fetch_one(&pool).await.unwrap();
        let server = Server::from_row(&row).unwrap();
        let storage = MediaStorageService::new(pool.clone());
        let mut observations = Vec::new();
        for (id, kind) in [
            ("movie", "Movie"),
            ("series", "Series"),
            ("season", "Season"),
            ("episode", "Episode"),
        ] {
            let mapping = storage
                .get_or_create_media_mapping(&id.into(), &server)
                .await
                .unwrap();
            let item: jellyswarrm_media::MediaItem = serde_json::from_value(serde_json::json!({
                "Id": mapping.virtual_media_id.as_str(), "Type": kind, "ProviderIds": {"Tmdb": "42"}
            }))
            .unwrap();
            observations.push(MediaObservation {
                virtual_media_id: mapping.virtual_media_id,
                kind: MediaKind::from_item_kind(&item.item_type).unwrap(),
                aliases: MediaAlias::from_item(&item),
            });
        }

        for (path, observed, expected) in [
            (
                "/Items?ParentId=show&Recursive=true",
                observations.clone(),
                4,
            ),
            (
                "/Items?ParentId=show&Recursive=true&IncludeItemTypes=Movie",
                vec![observations[0].clone()],
                4,
            ),
            (
                "/Items?ParentId=show&Recursive=true&IncludeItemTypes=Series",
                vec![observations[1].clone()],
                4,
            ),
            ("/Shows/show/Seasons", vec![observations[2].clone()], 4),
            ("/Shows/show/Episodes", vec![observations[3].clone()], 4),
            (
                "/Shows/show/Episodes?SeasonId=season&IsPlayed=true",
                vec![],
                4,
            ),
            (
                "/Items?ParentId=show&Recursive=true",
                vec![observations[0].clone()],
                1,
            ),
            ("/Items?ParentId=show&Recursive=true", vec![], 0),
        ] {
            let url = url::Url::parse(&format!("http://localhost{path}")).unwrap();
            let complete = is_authoritative_media_inventory_request(&url);
            let generation = storage.begin_media_reconciliation().await.unwrap();
            storage
                .reconcile_media_catalog(
                    "aggregate:show",
                    "user",
                    generation,
                    &[MediaCatalogSnapshot {
                        indexed: None,
                        source_key: format!("{}:show", server.id),
                        server_id: server.id,
                        complete,
                        observations: observed,
                    }],
                    complete,
                )
                .await
                .unwrap();
            let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM movie_catalog_sightings")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, expected, "{path}");
        }
    }
}
