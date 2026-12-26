//! Get the items of a listing from its sources: from the indexer's copies
//! ([`crate::indexer`]) if they hold them, else from the backends.
use std::{future::Future, sync::Arc, time::Duration};

use futures_util::StreamExt;
use jellyswarrm_catalog::{
    CatalogEndpoint, ItemList, ItemStore, Pagination, ResponseShape, SortPolicy,
};
use jellyswarrm_index::Answer;
use jellyswarrm_media::{ItemsResponseVariants, ServerId, VirtualItemId};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

use crate::{
    auth::service::AuthorizationSession,
    domain::ids::BackendItemId,
    error::ApplicationError,
    index::{
        filters::restrict_named_ids,
        merge::{RowReader, Rows},
        report::{CatalogReport, FetchOutcome, SourceOutcome},
        request_policy::{
            normalize_upstream_pagination, replace_aggregate_parent_id, CatalogRequestPolicy,
        },
        snapshots::FEED_WAIT,
        sources::{is_library_folder, library_metadata, CatalogFetchTarget, Combine, Sources},
    },
    indexer::{
        blocking,
        scan::{self, Pages, PartialReason, Scan},
        Found,
    },
    libraries::service::DiscoveredLibrary,
    protocol::{
        caller::JellyfinAuthorization,
        url::{query_values, replace_path_id, rewrite_query},
    },
    request::caller::AuthorizedTarget,
    servers::storage::Server,
    services::Services,
};

/// What the sources of a listing returned.
pub(super) struct Fetched<T> {
    pub(super) sources: Vec<FetchedSource<T>>,
    pub(super) shape: ResponseShape,
    pub(super) report: CatalogReport,
}

pub(super) struct FetchedSource<T> {
    pub(super) server: Server,
    /// The library or show that was read, by the backend's ID.
    pub(super) parent: Option<BackendItemId>,
    pub(super) items: T,
    pub(super) outcome: FetchOutcome,
    pub(super) shape: ResponseShape,
}

/// The items of one source, the shape they came in and how complete they are.
type SourceItems<T> = (T, ResponseShape, FetchOutcome);

/// The request for each source of a listing.
pub(super) struct Requests {
    sources: Vec<SourceRequest>,
    /// Of every source, whether it is asked or not.
    outcomes: Vec<SourceOutcome>,
    skipped: usize,
    /// How long to wait for the others once one source has answered.
    patience: Option<Duration>,
}

/// One source's part of a listing, owned by its fetch task.
struct SourceRequest {
    /// Its position in [`Requests::outcomes`].
    index: usize,
    state: Services,
    request: reqwest::Request,
    target: CatalogFetchTarget,
    /// Set if the source's first items are enough. Otherwise all are scanned.
    window: Option<Window>,
    /// The listing in the indexer's copies, if they hold it.
    found: Option<Arc<Found>>,
}

/// The first items of a source, in one request.
struct Window {
    page: Pagination,
    /// Where a cold feed keeps this source's answer.
    keep_as: Option<String>,
}

impl SourceRequest {
    async fn window(&mut self) -> Result<Option<ItemsResponseVariants>, ApplicationError> {
        let Some(Window { page, keep_as }) = self.window.take() else {
            return Ok(None);
        };
        normalize_upstream_pagination(self.request.url_mut(), page);
        let response = fetch_page(&self.state, &self.request, &self.target);
        let Some(key) = keep_as else {
            return response.await.map(Some);
        };
        let answers = &self.state.catalog_snapshots.feed_sources;
        let answer = answers.try_get_with(key, response).await;
        answer.map(Some).map_err(ApplicationError::Shared)
    }

    /// Look for the listing in the indexer's copies.
    async fn find(&self, sort: &SortPolicy) -> Option<Found> {
        // Copies are in no order of the backend's own.
        if !matches!(sort, SortPolicy::Fields(_) | SortPolicy::Random)
            || self.request.method() != reqwest::Method::GET
            || self.window.is_some()
        {
            return None;
        }
        let CatalogFetchTarget {
            session,
            server,
            parent,
        } = &self.target;
        let library = parent.as_ref().map(|parent| parent.backend.as_str());
        let (state, url) = (&self.state, self.request.url());
        let indexer = &state.indexer;
        indexer.find(state, server, session, url, library).await
    }

    /// Read the listing from the backend to its end.
    async fn scan(&self, pages: Pages) -> Result<Scan<'_>, ApplicationError> {
        let CatalogFetchTarget {
            session, server, ..
        } = &self.target;
        let (state, request) = (&self.state, &self.request);
        Ok(Scan {
            state,
            server,
            token: JellyfinAuthorization::token_from_request(request),
            request: prepare_backend_request(request, state, session, server).await?,
            pages,
        })
    }

    async fn scan_items(&self, pages: Pages) -> Result<ItemsResponseVariants, ApplicationError> {
        let mut items = Vec::new();
        let scan = self.scan(pages).await?;
        let accept = |_, page: ItemsResponseVariants| items.extend(page.into_items());
        let shape = scan.run(Ok, accept).await?;
        let count = items.len();
        Ok(shape.wrap(items, count, Pagination::unbounded()))
    }
}

/// The translated items of `sources`.
pub(super) async fn fetch_items(
    state: &Services,
    request: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    sources: Sources,
) -> Result<Fetched<ItemsResponseVariants>, ApplicationError> {
    let requests = address(state, request, policy, sources).await?;
    fetch_sources(requests, |mut source| async move {
        if let Some(items) = source.window().await? {
            let shape = ResponseShape::of(&items);
            return Ok((items, shape, FetchOutcome::BoundedFeed));
        }
        let items = source.scan_items(Pages::Translated).await?;
        let shape = ResponseShape::of(&items);
        Ok((items, shape, FetchOutcome::Complete))
    })
    .await
}

/// What everybody gets from one source who has the same access to it.
#[derive(Clone)]
pub(super) struct SharedSource {
    pub(super) server: Server,
    pub(super) parent: Option<BackendItemId>,
    pub(super) found: Arc<Found>,
}

impl Requests {
    /// Look for every source in the indexer's copies.
    pub(super) async fn find(&mut self, sort: &SortPolicy) {
        let found = self.sources.iter().map(|source| source.find(sort));
        let found = futures_util::future::join_all(found).await;
        for (source, found) in self.sources.iter_mut().zip(found) {
            source.found = found.map(Arc::new);
        }
    }

    /// The sources, if the copies hold all of them.
    pub(super) fn shared(&self) -> Option<Vec<SharedSource>> {
        let shared = |source: &SourceRequest| {
            let CatalogFetchTarget { server, parent, .. } = &source.target;
            Some(SharedSource {
                server: server.clone(),
                parent: parent.as_ref().map(|parent| parent.backend.clone()),
                found: Arc::clone(source.found.as_ref()?),
            })
        };
        let asks_all = !self.sources.is_empty() && self.sources.len() == self.outcomes.len();
        asks_all.then(|| self.sources.iter().map(shared).collect())?
    }

    /// Sources that are missing because their server is unavailable.
    pub(super) fn skipped(&self) -> usize {
        self.skipped
    }
}

/// Fetch sources as rows of a stored listing, page by page.
pub(super) async fn fetch_rows(
    requests: Requests,
    reader: &Arc<RowReader>,
) -> Result<Fetched<Rows>, ApplicationError> {
    fetch_sources(requests, |source| {
        fetch_source_rows(source, Arc::clone(reader))
    })
    .await
}

/// Pages of an indexed listing that are decoded at the same time.
const CONCURRENT_PAGES: usize = 4;

/// The rows of an indexed listing.
pub(super) async fn read_answer(
    answer: Arc<Answer>,
    server: &str,
    store: Arc<ItemStore>,
    reader: &RowReader,
) -> Result<Rows, ApplicationError> {
    // Listings for one viewer are counted by what is merged.
    let merges = reader.merging.as_ref().is_some_and(|m| m.deduplicate) && reader.for_everybody;
    let reader = Arc::new(reader.clone());
    let mut rows = Rows::new(ItemList::new(Arc::clone(&store)));
    let source = Arc::clone(&answer);
    let pages = futures_util::stream::iter(answer.pages(scan::PAGE_SIZE)).map(|page| {
        let (answer, reader) = (Arc::clone(&answer), Arc::clone(&reader));
        let (store, server) = (Arc::clone(&store), server.to_owned());
        blocking(move || reader.read(&store, &server, answer.items(&page)?))
    });
    let mut pages = std::pin::pin!(pages.buffered(CONCURRENT_PAGES));
    while let Some(page) = pages.next().await {
        rows.extend(page??);
    }
    if merges {
        rows.contents = blocking(move || source.contents()).await?;
    }
    Ok(rows)
}

async fn fetch_source_rows(
    mut source: SourceRequest,
    reader: Arc<RowReader>,
) -> Result<SourceItems<Rows>, ApplicationError> {
    let store = source.state.catalog_snapshots.store.clone();
    let server = source.target.server.name.clone();
    if let Some(found) = source.found.take() {
        // Without the watched state, let the backend answer.
        if let Ok(answer) = found.for_account(&source.state).await {
            let rows = read_answer(Arc::new(answer), &server, store, &reader).await?;
            let outcome = FetchOutcome::Indexed(found.indexed());
            return Ok((rows, ResponseShape::Counted, outcome));
        }
    }
    let mut rows = Rows::new(ItemList::new(Arc::clone(&store)));
    if let Some(items) = source.window().await? {
        let shape = ResponseShape::of(&items);
        rows.extend(reader.read(&store, &server, items.into_items())?);
        return Ok((rows, shape, FetchOutcome::BoundedFeed));
    }
    let began = std::time::Instant::now();
    let path = source.request.url().path().to_owned();
    let read = {
        let server = server.clone();
        move |page: ItemsResponseVariants| reader.read(&store, &server, page.into_items())
    };
    let scan = source.scan(Pages::Translated).await?;
    let shape = scan.run(read, |_, page| rows.extend(page)).await?;
    info!(
        server,
        path,
        items = rows.keys.len(),
        elapsed_ms = began.elapsed().as_millis(),
        "Read a listing from the backend that the library index does not hold"
    );
    Ok((rows, shape, FetchOutcome::Complete))
}

/// The library folders of `sources`, still under the backends' own IDs.
pub(super) async fn fetch_inventory(
    state: &Services,
    request: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    sources: Sources,
) -> Result<Fetched<ItemsResponseVariants>, ApplicationError> {
    let requests = address(state, request, policy, sources).await?;
    fetch_sources(requests, |source| async move {
        let items = fetch_library_inventory(source).await?;
        let shape = ResponseShape::of(&items);
        Ok((items, shape, FetchOutcome::Complete))
    })
    .await
}

/// Address `original` to each source.
pub(super) async fn address(
    state: &Services,
    original: &reqwest::Request,
    policy: &CatalogRequestPolicy,
    sources: Sources,
) -> Result<Requests, ApplicationError> {
    let Sources {
        targets,
        skipped,
        combine,
    } = sources;
    let show = matches!(combine, Combine::Copies { show: Some(_), .. });
    // A missing SeasonId allows every show member. An unknown one matches none.
    let mut seasons = None;
    if let Some(id) = query_values(original.url(), "SeasonId")
        .next()
        .filter(|_| show)
    {
        let id = VirtualItemId::from(id.as_ref());
        let viewer = targets
            .first()
            .map(|target| target.session.user_id.as_str());
        seasons = Some(state.media_storage.copies(&id, viewer).await?);
    }
    let mut requests = Vec::with_capacity(targets.len());
    let mut outcomes = Vec::with_capacity(targets.len());
    for (index, target) in targets.into_iter().enumerate() {
        let server = target.server.id;
        outcomes.push(SourceOutcome {
            server_id: server,
            parent_id: target.parent.as_ref().map(|parent| parent.backend.clone()),
            outcome: FetchOutcome::Partial(PartialReason::Failed),
        });
        let mut request = original
            .try_clone()
            .ok_or(ApplicationError::MissingIdentity(
                "cloneable catalog request",
            ))?;
        let url = request.url_mut();
        if let Some(seasons) = &seasons {
            let Some(season) = seasons.iter().find(|copy| copy.server.id == server) else {
                continue;
            };
            rewrite_query(url, |key, value| {
                Some(if key.eq_ignore_ascii_case("SeasonId") {
                    season.mapping.virtual_media_id.as_str().to_owned()
                } else {
                    value
                })
            });
        }
        // Discovering the library root takes the client's request as it is.
        if !matches!(combine, Combine::Root { .. }) {
            if !show && !restrict_named_ids(state, url, server).await? {
                continue;
            }
            let merged = matches!(combine, Combine::Copies { .. });
            policy.prepare_upstream(url, merged || target.parent.is_some());
        }
        if let Some(parent) = &target.parent {
            if show {
                if let Some(renamed) = replace_path_id(url, "Shows", parent.member.as_str()) {
                    *url = renamed;
                }
            } else {
                *url = replace_aggregate_parent_id(url, &parent.requested, &parent.member);
            }
        }
        requests.push(SourceRequest {
            index,
            state: state.clone(),
            request,
            target,
            window: policy.is_upstream_window().then(|| Window {
                page: policy.pagination,
                keep_as: policy
                    .cold_feed
                    .as_ref()
                    .map(|feed| format!("{feed}|{index}")),
            }),
            found: None,
        });
    }
    Ok(Requests {
        sources: requests,
        outcomes,
        skipped,
        patience: policy.cold_feed.is_some().then_some(FEED_WAIT),
    })
}

/// Run `fetch` for all sources at once.
async fn fetch_sources<T, F, Fut>(
    requests: Requests,
    fetch: F,
) -> Result<Fetched<T>, ApplicationError>
where
    T: Send + 'static,
    F: Fn(SourceRequest) -> Fut,
    Fut: Future<Output = Result<SourceItems<T>, ApplicationError>> + Send + 'static,
{
    let Requests {
        sources,
        mut outcomes,
        skipped,
        patience,
    } = requests;
    let mut tasks = JoinSet::new();
    for source in sources {
        let index = source.index;
        let server = source.target.server.clone();
        let parent = source.target.parent.as_ref();
        let parent = parent.map(|parent| parent.backend.clone());
        let fetch = fetch(source);
        tasks.spawn(async move {
            let fetched = fetch.await.map(|(items, shape, outcome)| FetchedSource {
                server,
                parent,
                items,
                outcome,
                shape,
            });
            (index, fetched)
        });
    }

    if tasks.is_empty() && skipped == 0 {
        return Ok(Fetched {
            sources: Vec::new(),
            shape: ResponseShape::Counted,
            report: CatalogReport::new(outcomes, skipped),
        });
    }
    let sources = collect_sources(tasks, skipped, &mut outcomes, patience).await?;
    let counted = |source: &FetchedSource<T>| source.shape == ResponseShape::Counted;
    Ok(Fetched {
        shape: ResponseShape::counted_if(sources.iter().any(counted)),
        sources,
        report: CatalogReport::new(outcomes, skipped),
    })
}

/// After `patience`, sources that have not answered count as failed if another
/// one has. Their requests go on.
async fn collect_sources<T: Send + 'static>(
    mut join_set: JoinSet<(usize, Result<FetchedSource<T>, ApplicationError>)>,
    mut failures: usize,
    outcomes: &mut [SourceOutcome],
    patience: Option<Duration>,
) -> Result<Vec<FetchedSource<T>>, ApplicationError> {
    let mut fetched = Vec::new();
    let mut causes = Vec::new();
    let deadline = tokio::time::sleep(patience.unwrap_or_default());
    tokio::pin!(deadline);
    loop {
        let result = tokio::select! {
            biased;
            result = join_set.join_next() => match result {
                Some(result) => result,
                None => break,
            },
            () = &mut deadline, if patience.is_some() && !fetched.is_empty() => {
                failures += join_set.len();
                join_set.detach_all();
                break;
            }
        };
        match result {
            Ok((index, Ok(source))) => {
                outcomes[index].outcome = source.outcome;
                fetched.push((index, source));
            }
            Ok((_, Err(e @ ApplicationError::NotIndexed))) => return Err(e),
            Ok((index, Err(e))) => {
                failures += 1;
                error!("Federated server request failed: {:?}", e);
                if let ApplicationError::IncompleteCatalog { reason, .. } = &e {
                    outcomes[index].outcome = FetchOutcome::Partial(*reason);
                }
                causes.push(e);
            }
            Err(e) => {
                failures += 1;
                error!("Task failed: {:?}", e);
                causes.push(ApplicationError::Internal(e.into()));
            }
        }
    }

    if fetched.is_empty() {
        error!("All federated server requests failed");
        return Err(ApplicationError::SourcesFailed(causes));
    }
    if failures > 0 {
        warn!(
            failures,
            "Serving available federation sources; failed sources retain their inventories"
        );
    }

    fetched.sort_by_key(|(index, _)| *index);
    Ok(fetched.into_iter().map(|(_, source)| source).collect())
}

/// The translated answer to one request.
pub(super) async fn fetch_page(
    state: &Services,
    request: &reqwest::Request,
    target: &CatalogFetchTarget,
) -> Result<ItemsResponseVariants, ApplicationError> {
    let server = &target.server;
    let token = JellyfinAuthorization::token_from_request(request);
    let request = prepare_backend_request(request, state, &target.session, server).await?;
    let mut items = scan::fetch_items(state, request, server).await?;
    track_libraries(state, server, &discovered_libraries(server.id, &items)).await;
    scan::translate(&mut items, state, server, token.as_deref()).await?;
    Ok(items)
}

async fn fetch_library_inventory(
    mut source: SourceRequest,
) -> Result<ItemsResponseVariants, ApplicationError> {
    let url = source.request.url_mut();
    let unfiltered = jellyswarrm_catalog::has_only_presentation_parameters(url);
    normalize_upstream_pagination(url, Pagination::unbounded());
    let libraries = &source.state.virtual_library_service;
    // Keep the first request unpaginated for ordinary Jellyfin user Views.
    // MediaFolders can be an administrator-wide inventory; filtered Views are
    // not evidence that omitted libraries are inaccessible to this viewer.
    let generation = if CatalogEndpoint::from_url(url) == CatalogEndpoint::UserViews {
        Some(libraries.begin_viewer_inventory().await?)
    } else {
        None
    };
    let response = source.scan_items(Pages::Unpaged).await?;
    // Commit discoveries only after all pages succeeded. A failed continuation
    // must not make a partial inventory look authoritative.
    let CatalogFetchTarget {
        session, server, ..
    } = &source.target;
    let found = discovered_libraries(server.id, &response);
    if let Some(generation) = generation {
        // A folder without a usable name was skipped by discovery.
        // Its absence from the list cannot justify removing a route.
        let folders = response
            .items()
            .iter()
            .filter(|item| is_library_folder(item));
        let complete = unfiltered && folders.count() == found.len();
        libraries
            .record_viewer_libraries(&session.user_id, server.id, generation, complete, &found)
            .await?;
    } else {
        track_libraries(&source.state, server, &found).await;
    }
    Ok(response)
}

async fn prepare_backend_request(
    request: &reqwest::Request,
    state: &Services,
    session: &AuthorizationSession,
    server: &Server,
) -> Result<reqwest::Request, ApplicationError> {
    let auth = JellyfinAuthorization::Authorization(session.to_authorization());
    // This executor only receives concrete targets from access-checked plans.
    // Preserve its established session Authorization wire style.
    let target = AuthorizedTarget::new(server.clone(), Some(session.clone()), Some(auth), None)?;
    state.translation.to_backend(&target, request).await
}

async fn track_libraries(state: &Services, server: &Server, libraries: &[DiscoveredLibrary]) {
    if let Err(error) = state
        .virtual_library_service
        .track_discovered_libraries(libraries)
        .await
    {
        warn!(
            "Failed to track libraries observed on server '{}': {error}",
            server.name
        );
    }
}

fn discovered_libraries(
    server_id: ServerId,
    response: &ItemsResponseVariants,
) -> Vec<DiscoveredLibrary> {
    response
        .items()
        .iter()
        .filter_map(|item| {
            let (kind, name) = library_metadata(item)?;
            Some(DiscoveredLibrary {
                server_id,
                original_library_id: item.id.clone(),
                name: name.to_owned(),
                collection_type: kind.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use hyper::StatusCode;
    use jellyswarrm_media::MediaItem;
    use serde_json::json;

    use crate::test_support::MediaFixture;

    use super::*;

    async fn collision_fixture() -> (
        MediaFixture,
        CatalogFetchTarget,
        crate::media::storage::MediaMapping,
        wiremock::MockServer,
    ) {
        use crate::config::AppConfig;
        use crate::config::MediaStreamingMode;
        use crate::media::storage::MediaStorageService;
        use crate::persistence::MIGRATOR;
        use crate::protocol::caller::Device;
        use crate::servers::storage::ServerStorageService;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let upstream = wiremock::MockServer::start().await;
        let servers = ServerStorageService::new(pool.clone());
        let id = servers
            .add_server(
                "Catalog owner",
                &upstream.uri(),
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let server = servers.get_server_by_id(id).await.unwrap().unwrap();
        let media = MediaStorageService::new(pool.clone());
        let decoy = media
            .get_or_create_media_mapping(&"wrong-parent".into(), &server)
            .await
            .unwrap();
        let parent = media
            .get_or_create_media_mapping(&decoy.virtual_media_id.as_str().into(), &server)
            .await
            .unwrap();
        let season_decoy = media
            .get_or_create_media_mapping(&"wrong-season".into(), &server)
            .await
            .unwrap();
        let season = media
            .get_or_create_media_mapping(&season_decoy.virtual_media_id.as_str().into(), &server)
            .await
            .unwrap();
        let state = MediaFixture::new(pool, AppConfig::default());
        let session = AuthorizationSession {
            user_id: "viewer".into(),
            device: Device {
                client: "test".into(),
                device: "test".into(),
                device_id: "test".into(),
                version: "1".into(),
            },
            upstream_device_id: None,
            jellyfin_token: "backend-token".into(),
            original_user_id: "backend-viewer".into(),
        };
        (
            state,
            CatalogFetchTarget {
                session,
                server,
                parent: Some(crate::index::sources::ResolvedCatalogParent {
                    backend: parent.original_media_id,
                    member: parent.virtual_media_id,
                    requested: "aggregate".into(),
                }),
            },
            season,
            upstream,
        )
    }

    fn merged(target: CatalogFetchTarget, show: Option<&str>) -> Sources {
        Sources {
            combine: Combine::Copies {
                scope: "scope".into(),
                show: show.map(str::to_owned),
                home: None,
            },
            ..Sources::one(target)
        }
    }

    #[tokio::test]
    async fn catalog_fanout_preserves_json_causes_including_failed_continuation_pages() {
        use wiremock::matchers::method;
        use wiremock::Mock;
        use wiremock::ResponseTemplate;
        for continuation in [false, true] {
            let (state, target, _, upstream) = collision_fixture().await;
            Mock::given(method("GET")).respond_with(move |request: &wiremock::Request| {
                let first_page = request.url.query_pairs().any(|(key, value)| key == "StartIndex" && value == "0");
                if continuation && first_page {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "Items":[{"Id":"first", "Type":"Movie"}], "TotalRecordCount":2, "StartIndex":0
                    }))
                } else {
                    ResponseTemplate::new(200).set_body_string("private-invalid-payload")
                }
            }).mount(&upstream).await;
            let request = reqwest::Request::new(
                reqwest::Method::GET,
                "http://proxy/Items?ParentId=aggregate&Recursive=true"
                    .parse()
                    .unwrap(),
            );
            let policy = CatalogRequestPolicy::from_url(request.url());
            let error = match fetch_items(&state, &request, &policy, merged(target, None)).await {
                Ok(_) => panic!("invalid JSON must fail catalog scan"),
                Err(error) => error,
            };

            let ApplicationError::SourcesFailed(causes) = &error else {
                panic!("typed source failures required")
            };
            assert_eq!(causes.len(), 1);
            if continuation {
                assert!(matches!(
                    causes[0],
                    ApplicationError::IncompleteCatalog {
                        reason: PartialReason::Failed,
                        ..
                    }
                ));
            }
            let logged = crate::error::diagnostic(&error);
            assert!(
                logged.contains("invalid upstream JSON: expected value"),
                "{logged}"
            );
            assert!(!format!("{error:?}").contains("private-invalid-payload"));
            assert_eq!(
                upstream.received_requests().await.unwrap().len(),
                if continuation { 2 } else { 1 }
            );
        }
    }

    #[tokio::test]
    async fn catalog_parent_collision_translates_member_once_and_retains_original_metadata() {
        use wiremock::matchers::method;
        use wiremock::matchers::path;
        use wiremock::matchers::query_param;
        use wiremock::Mock;
        use wiremock::ResponseTemplate;
        for key in ["pArEnTiD", "sErIeSiD", "sEaSoNiD"] {
            let (state, target, _, upstream) = collision_fixture().await;
            let original_parent = target.parent.as_ref().unwrap().backend.as_str().to_owned();
            Mock::given(method("GET"))
                .and(path("/Items"))
                .and(query_param(key, &original_parent))
                .and(query_param("Extension", "opaque/value"))
                .and(query_param("StartIndex", "0"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"Items":[],"TotalRecordCount":0,"StartIndex":0})),
                )
                .expect(1)
                .mount(&upstream)
                .await;
            let original = reqwest::Request::new(reqwest::Method::GET,
                format!("http://proxy/Items?{key}=aggregate&Extension=opaque%2Fvalue&StartIndex=7&Limit=2").parse().unwrap());
            let policy = CatalogRequestPolicy::from_url(original.url());
            let fetched = fetch_items(&state, &original, &policy, merged(target, None))
                .await
                .unwrap();
            assert_eq!(
                fetched.report.outcomes()[0]
                    .parent_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some(original_parent.as_str())
            );
            assert_eq!(
                fetched.sources[0].parent.as_ref().map(|id| id.as_str()),
                Some(original_parent.as_str())
            );
            let traffic = upstream.received_requests().await.unwrap();
            assert_eq!(traffic.len(), 1);
            assert!(!traffic[0].url.as_str().contains("wrong-parent"));
            assert!(original.url().as_str().contains("aggregate"));
        }
    }

    #[tokio::test]
    async fn show_and_season_collisions_translate_members_once_and_retain_original_metadata() {
        use wiremock::matchers::method;
        use wiremock::matchers::path;
        use wiremock::matchers::query_param;
        use wiremock::Mock;
        use wiremock::ResponseTemplate;
        for endpoint in ["Seasons", "Episodes"] {
            let (state, target, season, upstream) = collision_fixture().await;
            let original_parent = target.parent.as_ref().unwrap().backend.as_str().to_owned();
            Mock::given(method("GET"))
                .and(path(format!("/Shows/{original_parent}/{endpoint}")))
                .and(query_param("sEaSoNiD", season.original_media_id.as_str()))
                .and(query_param("Extension", "kept"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"Items":[],"TotalRecordCount":0,"StartIndex":0})),
                )
                .expect(1)
                .mount(&upstream)
                .await;
            let original = reqwest::Request::new(
                reqwest::Method::GET,
                format!(
                    "http://proxy/Shows/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/{endpoint}?sEaSoNiD={}&Extension=kept",
                    season.virtual_media_id.as_str()
                )
                .parse()
                .unwrap(),
            );
            let policy = CatalogRequestPolicy::from_url(original.url());
            let fetched = fetch_items(&state, &original, &policy, merged(target, Some("show")))
                .await
                .unwrap();
            assert_eq!(
                fetched.report.outcomes()[0]
                    .parent_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some(original_parent.as_str())
            );
            assert_eq!(
                fetched.sources[0].parent.as_ref().map(|id| id.as_str()),
                Some(original_parent.as_str())
            );
            let traffic = upstream.received_requests().await.unwrap();
            assert_eq!(traffic.len(), 1);
            assert!(!traffic[0].url.as_str().contains("wrong-parent"));
            assert!(!traffic[0].url.as_str().contains("wrong-season"));
        }
    }

    #[tokio::test]
    async fn collection_retains_scan_reason_while_discarding_partial_items() {
        let mut tasks = JoinSet::new();
        tasks.spawn(async {
            let complete = FetchedSource {
                server: crate::test_support::server(0),
                parent: None,
                items: "complete",
                outcome: FetchOutcome::Complete,
                shape: ResponseShape::Bare,
            };
            (0, Ok(complete))
        });
        tasks.spawn(async {
            let changed = ApplicationError::IncompleteCatalog {
                reason: PartialReason::Changed,
                cause: None,
            };
            (1, Err(changed))
        });
        tasks.spawn(async {
            (
                2,
                Err(ApplicationError::UpstreamStatus(StatusCode::BAD_GATEWAY)),
            )
        });
        let mut outcomes = (0..3)
            .map(|index| SourceOutcome {
                server_id: ServerId::new(index),
                parent_id: Some(format!("library-{index}").into()),
                outcome: FetchOutcome::Partial(PartialReason::Failed),
            })
            .collect::<Vec<_>>();
        let visible = collect_sources(tasks, 0, &mut outcomes, None)
            .await
            .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].items, "complete");
        assert_eq!(outcomes[0].outcome, FetchOutcome::Complete);
        assert_eq!(
            outcomes[1].outcome,
            FetchOutcome::Partial(PartialReason::Changed)
        );
        assert_eq!(
            outcomes[1].parent_id.as_ref().map(|id| id.as_str()),
            Some("library-1")
        );
        assert_eq!(
            outcomes[2].outcome,
            FetchOutcome::Partial(PartialReason::Failed)
        );
    }

    #[test]
    fn raw_library_responses_expose_real_libraries_for_tracking() {
        let mut library = typed_media_item("real-library-id", "CollectionFolder", Some("movies"));
        library.name = Some("Movies".to_string());
        let mut live_tv = typed_media_item("live-tv", "UserView", Some("livetv"));
        live_tv.name = Some("Live TV".to_string());
        let response = ItemsResponseVariants::Bare(vec![
            library,
            live_tv,
            typed_media_item("movie", "Movie", None),
        ]);

        assert_eq!(
            discovered_libraries(ServerId::new(7), &response),
            vec![DiscoveredLibrary {
                server_id: ServerId::new(7),
                original_library_id: "real-library-id".to_string(),
                name: "Movies".to_string(),
                collection_type: "movies".to_string(),
            }]
        );
    }

    fn typed_media_item(id: &str, item_type: &str, collection_type: Option<&str>) -> MediaItem {
        let mut item = json!({
            "Id": id,
            "Type": item_type,
        });

        if let Some(collection_type) = collection_type {
            item["CollectionType"] = json!(collection_type);
        }

        serde_json::from_value(item).unwrap()
    }
}
