//! Reconcile fetched media observations and validated inventory evidence before catalog presentation.
use crate::application::error::ApplicationError;
use crate::media::presentation::CatalogItem;
use crate::protocol::models::enums::BaseItemKind;
use futures_util::StreamExt;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::application::media_services::MediaServices;
use crate::{
    application::request::input::OperationRequest,
    domain::ids::VirtualItemId,
    media::grouping::{MediaDedupPlan, TaggedMediaItem},
    media::identity::{MediaAlias, MediaKind, MediaObservation},
    media::scope::{MediaCatalogScope, MediaScopeKind},
    media::storage::{
        InventorySourceEvidence, InventorySourceStatus, InventoryUpdate, MediaCatalogSnapshot,
        ReconciliationGeneration,
    },
};

use super::{
    fetch::{fetch_catalog, fetch_items_from_server, FetchMode, FetchedCatalog},
    library_resolution::CatalogFetchTarget,
    postprocessing::{FederatedItems, Pagination, ServerItems},
    query::CatalogEndpoint,
    request_policy::{CatalogRequestPolicy, UPSTREAM_SCAN_CONCURRENCY},
    CatalogResponse,
};

pub(super) fn series_parent(item: &crate::protocol::models::MediaItem) -> Option<&str> {
    match item.item_type {
        BaseItemKind::Season => item.series_id.as_deref().or(item.parent_id.as_deref()),
        BaseItemKind::Episode => item.series_id.as_deref(),
        _ => None,
    }
}

pub(super) fn show_catalog_aliases(
    item: &crate::protocol::models::MediaItem,
    series_group: Option<&str>,
    parents: &HashMap<VirtualItemId, VirtualItemId>,
    title_year: bool,
) -> BTreeSet<MediaAlias> {
    if matches!(item.item_type, BaseItemKind::Season | BaseItemKind::Episode) {
        let group = series_group.or_else(|| {
            let id = VirtualItemId::from(series_parent(item)?).normalized();
            parents.get(&id).map(VirtualItemId::as_str)
        });
        if let Some(alias) = group.and_then(|group| {
            MediaAlias::for_season(item, group).or_else(|| MediaAlias::for_episode(item, group))
        }) {
            // Some backends reuse the show's IDs on its children. Prefer
            // the matched series and coordinates over those unreliable IDs.
            return BTreeSet::from([alias]);
        }
    }
    MediaAlias::from_item_with(item, title_year)
}

pub(crate) async fn get_virtual_library_items(
    state: &MediaServices,
    query: super::query::CatalogQuery,
    preprocessed: OperationRequest,
    catalog_scope_key: String,
    targets: Vec<CatalogFetchTarget>,
    skipped_targets: usize,
) -> Result<CatalogResponse, ApplicationError> {
    get_reconciled_catalog(
        state,
        query,
        preprocessed,
        catalog_scope_key,
        targets,
        skipped_targets,
        None,
    )
    .await
}

async fn get_reconciled_catalog(
    state: &MediaServices,
    query: super::query::CatalogQuery,
    preprocessed: OperationRequest,
    catalog_scope_key: String,
    targets: Vec<CatalogFetchTarget>,
    skipped_targets: usize,
    series_group: Option<String>,
) -> Result<CatalogResponse, ApplicationError> {
    let (snapshot, policy) = super::snapshots::SnapshotRequest::prepare(
        state,
        &preprocessed,
        query,
        &targets,
        skipped_targets,
        &catalog_scope_key,
    )
    .await;
    let preprocessed = snapshot.build_request(preprocessed);
    let build_state = state.clone();
    snapshot
        .serve(state, async move {
            get_reconciled_catalog_uncached(
                &build_state,
                preprocessed,
                catalog_scope_key,
                targets,
                skipped_targets,
                series_group,
                policy,
            )
            .await
        })
        .await
}

async fn get_reconciled_catalog_uncached(
    state: &MediaServices,
    preprocessed: OperationRequest,
    catalog_scope_key: String,
    targets: Vec<CatalogFetchTarget>,
    skipped_targets: usize,
    series_group: Option<String>,
    mut policy: CatalogRequestPolicy,
) -> Result<super::snapshots::SnapshotResponse, ApplicationError> {
    policy.reconcile_playback = state.deduplicate_media_enabled().await;
    let generation = if policy.reconcile_playback {
        Some(
            state
                .media_storage
                .begin_media_reconciliation()
                .await
                .map_err(ApplicationError::Storage)?,
        )
    } else {
        None
    };
    if let Some(generation) = generation {
        if series_group.is_none()
            && policy.endpoint() == CatalogEndpoint::Items
            && policy.search.is_some()
        {
            return super::streaming::build(
                state,
                preprocessed,
                catalog_scope_key,
                targets,
                skipped_targets,
                policy,
                generation,
            )
            .await;
        }
    }
    let original_request = preprocessed.original_request;
    let mode = if series_group.is_some() {
        FetchMode::Show
    } else {
        FetchMode::VirtualLibrary
    };
    let FetchedCatalog {
        mut server_items,
        response_shape,
        mut report,
    } = fetch_catalog(
        state,
        &original_request,
        &policy,
        targets,
        mode,
        skipped_targets,
    )
    .await?;

    if matches!(
        policy.endpoint(),
        CatalogEndpoint::Resume | CatalogEndpoint::NextUp
    ) && policy.reconcile_playback
        && policy.is_upstream_window()
    {
        complete_playback_window(
            state,
            &policy,
            &preprocessed.context,
            &original_request,
            &mut server_items,
            &mut report,
        )
        .await?;
    }

    // Jellyfin owns progress. Rebuild routing after restart or playback
    // outside this proxy, before the merge replaces member IDs.
    if policy.endpoint() == CatalogEndpoint::Resume {
        if let Some(scope) = preprocessed.context.access_scope() {
            state.catalog_snapshots.resume_scanned(scope.user_id());
        }
    }
    if policy.endpoint() == CatalogEndpoint::Resume
        || (policy.endpoint() == CatalogEndpoint::Items && policy.search.is_some())
    {
        for fetch in &server_items {
            let Ok(target) = preprocessed.context.target(fetch.server_items.server.id) else {
                continue;
            };
            let Some(session) = target.session() else {
                continue;
            };
            for item in fetch.server_items.response.items() {
                if let Some(data) = item.user_data.as_ref().filter(|d| {
                    policy.endpoint() == CatalogEndpoint::Resume || d.playback_position_ticks > 0
                }) {
                    state
                        .playback_registry
                        .observe_resume(session, &item.id.as_str().into(), data)
                        .await;
                }
            }
        }
    }
    let viewer = preprocessed
        .context
        .access_scope()
        .map(|scope| scope.user_id().to_string())
        .unwrap_or_else(|| "anonymous".to_string());
    let items = reconcile_fetched_catalog(
        state,
        ReconciliationContext {
            viewer: &viewer,
            catalog_scope_key: &catalog_scope_key,
            series_group: series_group.as_deref(),
            generation,
        },
        &policy,
        server_items,
        &report,
    )
    .await?;
    if let Some(start_id) = policy.episode_start_id.as_deref() {
        // Alternate/member episode IDs collapse to a different public ID. Use
        // this viewer's freshly reconciled catalog to locate the queue anchor.
        if let Some(aggregate) = state
            .media_storage
            .get_media_parent_group_id_for_scope(
                &start_id.into(),
                &viewer,
                Some(&catalog_scope_key),
            )
            .await
            .map_err(ApplicationError::Storage)?
        {
            policy.episode_start_id = Some(aggregate.into_string());
        }
    }
    Ok(super::snapshots::SnapshotResponse {
        response: super::finalize_snapshot_response(
            state,
            &original_request,
            items,
            &policy,
            response_shape,
        )
        .await?,
        report,
    })
}

/// A completed copy disappears from Resume, and a show's furthest episode
/// may fall outside another server's Next Up page. Check only known siblings
/// of visible entries, then run the ordinary merge once.
async fn complete_playback_window(
    state: &MediaServices,
    policy: &CatalogRequestPolicy,
    context: &crate::application::request::context::RequestContext,
    request: &reqwest::Request,
    sources: &mut [super::fetch::FetchedServerItems],
    report: &mut super::scan::CatalogReport,
) -> Result<(), ApplicationError> {
    let url = request.url();
    // A group from a broader inventory cannot widen a library-specific read.
    let narrowed = url
        .query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("ParentId") || k.eq_ignore_ascii_case("SeriesId"));
    let Some(scope) = context.access_scope().filter(|_| !narrowed) else {
        return Ok(());
    };
    let resume_path = policy.endpoint().resume_listing_path(url.path());
    let listed = sources
        .iter()
        .flat_map(|source| source.server_items.response.items())
        .filter_map(|item| match resume_path {
            Some(_) => Some(item.id.as_str()),
            None => item.series_id.as_deref(),
        })
        .map(|id| VirtualItemId::from(id).normalized())
        .collect::<HashSet<_>>();
    let storage = &state.media_storage;
    let groups = storage
        .media_parent_groups(listed.clone(), scope.user_id(), None)
        .await
        .map_err(ApplicationError::Storage)?;
    let mut copies = HashMap::<_, Vec<String>>::new();
    for group in groups.into_values().collect::<HashSet<_>>() {
        for member in storage
            .get_media_version_members_by_virtual_id(&group)
            .await
            .map_err(ApplicationError::Storage)?
        {
            let id = member.mapping.virtual_media_id;
            if !listed.contains(&id.normalized()) {
                copies
                    .entry(member.server.id)
                    .or_default()
                    .push(id.into_string());
            }
        }
    }

    let mut checks = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let server = &source.server_items.server;
        let Some(ids) = copies.remove(&server.id) else {
            continue;
        };
        let target = context
            .target(server.id)
            .map_err(|_| ApplicationError::UnavailableOwner)?;
        let session = target.session().ok_or(ApplicationError::UnavailableOwner)?;
        // Jellyfin accepts several item IDs, but only one SeriesId for Next Up.
        let (key, size) = match resume_path {
            Some(_) => ("Ids", 100),
            None => ("SeriesId", 1),
        };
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
            let fetch = fetch_items_from_server(
                index,
                state.clone(),
                lookup,
                session.clone(),
                server.clone(),
                page,
            );
            checks.push(async move { (index, fetch.await) });
        }
    }
    let mut checks = futures_util::stream::iter(checks).buffered(UPSTREAM_SCAN_CONCURRENCY);
    while let Some((index, found)) = checks.next().await {
        let source = &mut sources[index].server_items;
        match found {
            Ok(found) => source
                .response
                .items_mut()
                .extend(found.response.into_items()),
            Err(_) => report.incomplete_source(source.server.id),
        }
    }
    Ok(())
}

struct ReconciliationContext<'a> {
    viewer: &'a str,
    catalog_scope_key: &'a str,
    series_group: Option<&'a str>,
    generation: Option<ReconciliationGeneration>,
}

pub(super) fn inventory_update(
    authoritative_inventory: bool,
    report: &super::scan::CatalogReport,
    snapshots: Vec<MediaCatalogSnapshot>,
    policy: &CatalogRequestPolicy,
) -> Result<InventoryUpdate, ApplicationError> {
    let update = if authoritative_inventory && !report.outcomes().is_empty() {
        let evidence = report
            .outcomes()
            .iter()
            .map(|source| InventorySourceEvidence {
                source_key: format!(
                    "{}:{}",
                    source.server_id,
                    source
                        .parent_id
                        .as_ref()
                        .map(|id| id.as_str())
                        .unwrap_or_default()
                ),
                server_id: source.server_id,
                status: match source.outcome {
                    super::scan::FetchOutcome::Complete => InventorySourceStatus::Complete,
                    super::scan::FetchOutcome::BoundedFeed => InventorySourceStatus::Bounded,
                    super::scan::FetchOutcome::Reused | super::scan::FetchOutcome::Partial(_) => {
                        InventorySourceStatus::Incomplete
                    }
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

async fn reconcile_fetched_catalog(
    state: &MediaServices,
    ReconciliationContext {
        viewer,
        catalog_scope_key,
        series_group,
        generation,
    }: ReconciliationContext<'_>,
    policy: &CatalogRequestPolicy,
    server_items: Vec<super::fetch::FetchedServerItems>,
    report: &super::scan::CatalogReport,
) -> Result<FederatedItems, ApplicationError> {
    let deduplicate_media = generation.is_some();
    let title_year = deduplicate_media && state.merge_by_title_year_enabled().await;
    let authoritative_inventory = series_group.is_none() && !policy.inventory_types.is_empty();
    let mut snapshots = Vec::new();
    let mut sources = Vec::new();
    // A cold recursive listing can contain both the parent series and its
    // children. Publish provider-matched parents before deriving child aliases,
    // rather than requiring another request to establish the parent identity.
    // This additive pass shares the request generation and never prunes an
    // inventory; the full snapshots below remain authoritative for removals.
    if deduplicate_media
        && server_items.iter().any(|fetch| {
            fetch
                .server_items
                .response
                .items()
                .iter()
                .any(|item| matches!(item.item_type, BaseItemKind::Season | BaseItemKind::Episode))
        })
    {
        let parents = server_items
            .iter()
            .filter(|f| f.outcome != super::scan::FetchOutcome::Reused)
            .map(|fetch| MediaCatalogSnapshot {
                source_key: format!(
                    "{}:{}",
                    fetch.server_items.server.id,
                    fetch
                        .source_parent_id
                        .as_ref()
                        .map(|id| id.as_str())
                        .unwrap_or_default()
                ),
                server_id: fetch.server_items.server.id,
                complete: false,
                observations: fetch
                    .server_items
                    .response
                    .items()
                    .iter()
                    .filter(|item| item.item_type == BaseItemKind::Series)
                    .map(|item| MediaObservation {
                        virtual_media_id: item.id.as_str().into(),
                        kind: MediaKind::Series,
                        aliases: MediaAlias::from_item_with(item, title_year),
                    })
                    .collect(),
            })
            .collect::<Vec<_>>();
        if let Some(generation) = generation {
            if parents
                .iter()
                .any(|snapshot| !snapshot.observations.is_empty())
            {
                state
                    .media_storage
                    .apply_inventory_update(
                        catalog_scope_key,
                        generation,
                        InventoryUpdate::Observations(parents),
                    )
                    .await
                    .map_err(ApplicationError::Storage)?;
            }
        }
    }
    // The series pass above can establish new parents. Resolve them once
    // across all sources before deriving episode identities.
    let parents = if deduplicate_media && series_group.is_none() {
        let ids = server_items
            .iter()
            .flat_map(|source| source.server_items.response.items())
            .filter_map(series_parent)
            .map(|id| VirtualItemId::from(id).normalized())
            .collect();
        state
            .media_storage
            .media_parent_groups(ids, viewer, Some(catalog_scope_key))
            .await
            .map_err(ApplicationError::Storage)?
    } else {
        HashMap::new()
    };
    for fetch in server_items {
        let ServerItems { response, server } = fetch.server_items;
        let items = response.into_items();
        if deduplicate_media {
            let aliases = items
                .iter()
                .map(|item| show_catalog_aliases(item, series_group, &parents, title_year))
                .collect::<Vec<_>>();
            // Only observations from this generation may change storage.
            // Reused items still participate in ordering and deduplication.
            if fetch.outcome != super::scan::FetchOutcome::Reused {
                snapshots.push(MediaCatalogSnapshot {
                    source_key: format!(
                        "{}:{}",
                        server.id,
                        fetch
                            .source_parent_id
                            .as_ref()
                            .map(|id| id.as_str())
                            .unwrap_or_default()
                    ),
                    server_id: server.id,
                    complete: fetch.outcome == super::scan::FetchOutcome::Complete
                        && authoritative_inventory,
                    observations: items
                        .iter()
                        .zip(&aliases)
                        .filter_map(|(item, aliases)| {
                            Some(MediaObservation {
                                virtual_media_id: item.id.as_str().into(),
                                kind: MediaKind::from_item_kind(&item.item_type)?,
                                aliases: aliases.clone(),
                            })
                        })
                        .collect(),
                });
            }
            sources.push(
                items
                    .into_iter()
                    .zip(aliases.into_iter().map(Some))
                    .map(|(item, aliases)| {
                        let server = server.clone();
                        (TaggedMediaItem { item, server }, aliases)
                    })
                    .collect::<Vec<_>>(),
            );
        } else {
            sources.push(
                items
                    .into_iter()
                    .map(|item| {
                        let server = server.clone();
                        (TaggedMediaItem { item, server }, None)
                    })
                    .collect(),
            );
        }
    }
    // Alternate between backends, as unreconciled listings do. A sort the
    // proxy cannot apply keeps this order, and a row cut to `Limit` must not
    // be filled from the first backend alone. Aliases stay paired by index.
    let (tagged_items, item_aliases): (Vec<_>, Vec<_>) =
        super::postprocessing::interleave_sources(sources, |_| false)
            .into_iter()
            .unzip();
    let catalog_aliases = item_aliases.into_iter().flatten().collect::<Vec<_>>();

    let mut items = if let Some(generation) = generation {
        let plan =
            MediaDedupPlan::with_aliases(tagged_items, catalog_aliases, policy.search.is_some());
        let update = inventory_update(authoritative_inventory, report, snapshots, policy)?;
        let stable_group_ids = state
            .media_storage
            .apply_inventory_update(catalog_scope_key, generation, update)
            .await
            .map_err(ApplicationError::Storage)?;
        FederatedItems::from_merged_items(plan.collapse(&stable_group_ids))
    } else {
        FederatedItems::from_tagged_items(tagged_items)
    };
    if deduplicate_media || series_group.is_some() {
        // Reconciliation can publish new season identities, so resolve
        // navigation after the write, separately from the alias pass.
        crate::application::details::sources::preserve_media_parent_groups(
            state,
            items.items_mut().iter_mut().map(|item| &mut item.item),
            viewer,
            Some(catalog_scope_key),
        )
        .await?;
    }
    if let Some(group) = series_group {
        for item in items.items_mut() {
            if matches!(item.item_type, BaseItemKind::Season | BaseItemKind::Episode) {
                if item.series_id.is_some() && item.parent_id == item.series_id {
                    item.parent_id = Some(group.to_string());
                }
                item.series_id = Some(group.to_string());
            }
        }
    }
    if policy.endpoint() == CatalogEndpoint::NextUp && deduplicate_media {
        items =
            FederatedItems::from_merged_items(keep_furthest_episode_per_series(items.into_items()));
    }
    Ok(items)
}

/// Each backend computes Next Up from its own watch history, so a show
/// watched mostly on one server can surface a stale, earlier episode from
/// another. Once two entries are known to belong to the same matched show
/// (both carry its aggregate series ID), keep only the furthest episode, at the
/// rank of the show's first appearance. Entries whose series is not matched
/// across servers keep their own server-local series ID and are never hidden.
fn keep_furthest_episode_per_series(items: Vec<CatalogItem>) -> Vec<CatalogItem> {
    let rank = |item: &CatalogItem| {
        let number = |key: &str| {
            item.extra
                .iter()
                .find(|(field, _)| field.eq_ignore_ascii_case(key))
                .and_then(|(_, value)| value.as_i64())
        };
        // Specials (season 0) never outrank regular progress. Entries without
        // both numbers cannot be compared, so they stay visible.
        match (number("ParentIndexNumber"), number("IndexNumber")) {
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

/// Federates `/Shows/{aggregateId}/Seasons|Episodes` across the member
/// series of a collapsed show. Seasons and (Jellyfin v12+) episodes merge
/// using provider identities, with children identified by their matched parent
/// series and season/episode numbers when available.
pub(crate) async fn get_aggregate_show_items(
    state: &MediaServices,
    preprocessed: OperationRequest,
    aggregate_id: String,
    targets: Vec<CatalogFetchTarget>,
    skipped_targets: usize,
) -> Result<CatalogResponse, ApplicationError> {
    let viewer = preprocessed
        .context
        .access_scope()
        .map(|scope| scope.user_id().to_string())
        .unwrap_or_else(|| "anonymous".to_string());
    let catalog_scope_key = MediaCatalogScope {
        kind: MediaScopeKind::Aggregate,
        viewer: &viewer,
        resource_id: &aggregate_id,
    }
    .to_string();
    get_reconciled_catalog(
        state,
        preprocessed.catalog_query(),
        preprocessed,
        catalog_scope_key,
        targets,
        skipped_targets,
        Some(aggregate_id),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::catalog::request_policy::is_authoritative_media_inventory_request;
    use crate::{
        media::storage::MediaStorageService, persistence::MIGRATOR, servers::storage::Server,
    };

    fn next_up_episode(id: &str, series: &str, season: i64, episode: i64) -> CatalogItem {
        serde_json::from_value::<crate::protocol::models::MediaItem>(serde_json::json!({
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
            serde_json::from_value::<crate::protocol::models::MediaItem>(serde_json::json!({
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
        let server = Server::from_row(row).unwrap();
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
            let item: crate::protocol::models::MediaItem =
                serde_json::from_value(serde_json::json!({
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
                    "aggregate:show:user",
                    generation,
                    &[MediaCatalogSnapshot {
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
