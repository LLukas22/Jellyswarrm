//! Plan a catalog read: which indexed listings may answer it, and which
//! listing answers it if none does.
//!
//! A listing is named by a key over its viewer, sources, settings and query,
//! never by the session that asked for it. The key also holds the viewer's
//! revisions, so a change that may affect the listing leads to a new one.
use super::page;
use crate::{
    application::{
        catalog::{
            changes,
            disk_cache::PersistTarget,
            library_resolution::CatalogFetchTarget,
            request_policy::CatalogRequestPolicy,
            snapshots::{build_identity, Freshness, Snapshot, ViewerRevisions, SHARED_TOKEN},
        },
        media_services::MediaServices,
        request::input::OperationRequest,
    },
    protocol::{caller::JellyfinAuthorization, routes::matches_case_insensitive},
};
use jellyswarrm_catalog::{
    CatalogEndpoint, CatalogQuery, Pagination, SearchRequest, SortPolicy, MAX_BOUNDED_ROW_LIMIT,
};
use jellyswarrm_media::ServerId;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fmt::Write, sync::Arc};

/// Pages up to this size have their user data refreshed after a watched or
/// favorite change. Larger or unlimited pages rebuild instead: refreshing them
/// would take many lookups per request.
const MAX_REFRESHED_PAGE: usize = 300;
/// The same limit for searches, which come with larger pages.
const MAX_REFRESHED_SEARCH_PAGE: usize = 800;

/// What selects a page from listings that are already indexed.
pub(in crate::application::catalog) struct IndexQuery {
    /// `None` if the index does not implement the query.
    pub(super) search: Option<SearchRequest>,
    pub(super) token: Option<String>,
    pub(super) user_data_revision: u64,
    /// Refreshes the user data of a served page when the snapshot predates a
    /// watched or favorite change. `None` when the key already covers it or
    /// the page is too large to refresh.
    pub(super) refresh: Option<OperationRequest>,
}

impl IndexQuery {
    /// Hash the original feed before projection loses options like GroupItems
    /// and NextUpDateCutoff. The identity excludes tokens and includes paging.
    pub(super) fn home_window(&mut self, query: &CatalogQuery) {
        if let Some(search) = &mut self.search {
            if search
                .page
                .limit
                .is_some_and(|n| n <= MAX_BOUNDED_ROW_LIMIT)
                && search.scope.sort != SortPolicy::Random
            {
                search.home_key = Some(Sha256::digest(query.metadata_identity()).into());
            }
        }
    }
}

/// The snapshot that answers a listing when no index does.
pub(super) struct Wanted {
    pub(super) key: String,
    pub(super) user_data_revision: u64,
    /// The key leaves out the user-data revision, but this page cannot be
    /// refreshed item by item: a snapshot older than the viewer's latest
    /// user-data change is rebuilt before serving.
    pub(super) current_user_data: bool,
    /// The build itself applies the page window.
    pub(super) windowed: bool,
    pub(super) freshness: Freshness,
    /// Where the listing is kept on disk, for listings that are.
    pub(super) persist: Option<PersistTarget>,
}

impl Wanted {
    /// Requests join a running build only if it started at the same
    /// user-data revision.
    fn build_key(&self) -> String {
        build_identity(&self.key, self.user_data_revision)
    }
}

/// How one listing request is answered: from an index, else from the snapshot
/// of its own listing, which is built if there is none.
pub(in crate::application::catalog) struct ListingPlan {
    pub(super) index: IndexQuery,
    /// `None` when the listing is built for this request alone.
    pub(super) snapshot: Option<Wanted>,
    /// A bounded row may use the inventory already built for later pages.
    pub(super) reuse: Option<Arc<Snapshot>>,
    /// The page to cut from the snapshot. Unbounded if the build itself
    /// applies the window.
    pub(super) page: Pagination,
    pub(super) viewer: String,
    /// The servers the build reads.
    pub(super) servers: Vec<ServerId>,
    /// How a refresh can tell that the listing is unchanged.
    pub(super) changes: Option<Arc<changes::Plan>>,
}

impl ListingPlan {
    /// Plan the listing `query` asks for and the policy that builds it.
    /// `skipped` counts the sources missing from `targets` because their
    /// server is unavailable.
    pub(in crate::application::catalog) async fn prepare(
        state: &MediaServices,
        request: &OperationRequest,
        query: CatalogQuery,
        targets: &[CatalogFetchTarget],
        skipped: usize,
        scope: &str,
    ) -> (Self, CatalogRequestPolicy) {
        // Derive fetch policy before viewer normalization changes the cache key.
        let mut policy = CatalogRequestPolicy::from_query(&query);
        let plan = Sources::new(state, request, targets, skipped)
            .await
            .listing(query, &policy, scope);
        if let Some(wanted) = plan.snapshot.as_ref() {
            if !wanted.windowed && plan.reuse.is_none() {
                policy.materialize();
            }
            if wanted.windowed
                && wanted.current_user_data
                && state.catalog_snapshots.cached(&wanted.key).is_none()
            {
                policy.cold_feed = Some(wanted.build_key());
            }
        }
        policy.changes = plan.changes.clone();
        if plan.is_materialized() {
            policy.search = plan
                .index
                .search
                .as_ref()
                .filter(|search| search.is_inventory())
                .map(|search| search.scope.clone());
        }
        (plan, policy)
    }

    /// The request a build runs with. A listing shared by the viewer's sessions
    /// is built with [`SHARED_TOKEN`] in place of the caller's credentials, so
    /// no session's token ends up in a listing that other sessions are served.
    pub(super) fn build_request(&self, mut request: OperationRequest) -> OperationRequest {
        if self.snapshot.is_some() && self.index.token.is_some() {
            page::replace_credentials(&mut request.original_request);
        }
        request
    }

    /// Whether the build produces a full snapshot rather than a bounded row.
    pub(super) fn is_materialized(&self) -> bool {
        self.reuse.is_none()
            && self
                .snapshot
                .as_ref()
                .is_some_and(|wanted| !wanted.freshness.bounded)
    }
}

/// The backends one read uses, and everything besides the query that shapes a
/// listing of them. A read can plan several queries of the same sources.
pub(in crate::application::catalog) struct Sources<'a> {
    state: &'a MediaServices,
    request: &'a OperationRequest,
    targets: &'a [CatalogFetchTarget],
    /// Sources missing from `targets` because their server is unavailable.
    skipped: usize,
    token: Option<String>,
    viewer: String,
    /// Change signals of `targets`, if the catalog tracks changes.
    signals: Option<Vec<Arc<changes::Signal>>>,
    revisions: ViewerRevisions,
    outage: u64,
    /// The viewer has a server that this request cannot use.
    missing_server: bool,
    deduplicate: bool,
    /// The proxy settings and then the targets that shape an item.
    identity: String,
    settings_len: usize,
}

impl<'a> Sources<'a> {
    pub(in crate::application::catalog) async fn new(
        state: &'a MediaServices,
        request: &'a OperationRequest,
        targets: &'a [CatalogFetchTarget],
        skipped: usize,
    ) -> Self {
        let token = request
            .context
            .authorization()
            .and_then(|auth| auth.token_ref())
            .map(str::to_string)
            .or_else(|| JellyfinAuthorization::token_from_request(&request.original_request));
        let access = request.context.access_scope();
        let viewer = access
            .map(|scope| scope.user_id())
            .or_else(|| request.context.user().map(|user| user.id.as_str()))
            .unwrap_or("anonymous")
            .to_string();
        let snapshots = &state.catalog_snapshots;
        let signals = snapshots.signals(targets);
        let playback = signals
            .iter()
            .flatten()
            .map(|signal| signal.playback_revision())
            .max()
            .unwrap_or_default();
        let revisions = snapshots.observe_playback(&viewer, playback);
        let usable: HashSet<ServerId> = sessions(request).map(|(_, server)| server.id).collect();
        // An ID lookup covers all of the viewer's servers, so its key follows
        // every outage, even one that does not touch this listing.
        let missing_server =
            access.is_some_and(|scope| scope.server_ids().iter().any(|id| !usable.contains(id)));
        let outage = snapshots.observe_servers(&viewer, usable);
        let config = state.config.read().await;
        let mut identity = format!(
            "{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}",
            config.deduplicate_media,
            config.include_server_name_in_media,
            config.server_id,
            config.url_prefix,
            config.public_address,
            config.server_name,
            config.media_streaming_mode
        );
        let deduplicate = config.deduplicate_media;
        drop(config);
        let settings_len = identity.len();
        // The backend account decides what a source returns, not the session.
        // Only server settings that shape the response count: startup saves
        // configured servers again, which must not change every key.
        for target in targets {
            let server = &target.server;
            write!(
                identity,
                "{}|{}|{}|{}|{:?}|{:?}|{}",
                server.id,
                server.name,
                server.url.as_str(),
                server.priority,
                server.media_streaming_mode,
                target.parent,
                target.session.original_user_id,
            )
            .unwrap();
        }
        Self {
            state,
            request,
            targets,
            skipped,
            token,
            viewer,
            signals,
            revisions,
            outage,
            missing_server,
            deduplicate,
            identity,
            settings_len,
        }
    }

    /// Plan a read from listings that are already indexed. `query` selects
    /// from them on behalf of the request and is never sent to a backend.
    pub(in crate::application::catalog) fn index(
        &self,
        query: CatalogQuery,
        scope: &str,
    ) -> IndexQuery {
        let user_data_revision = self.user_data_revision(query.endpoint());
        let query = self.normalize(query);
        let sort = SortPolicy::from_query(&query);
        IndexQuery {
            search: self.search(&query, sort, scope),
            token: self.token.clone(),
            user_data_revision,
            refresh: None,
        }
    }

    /// Playback cannot change folder membership. Keep the same root and
    /// per-source baselines across progress writes and watched-state events.
    fn user_data_revision(&self, endpoint: CatalogEndpoint) -> u64 {
        if endpoint.is_library_root() {
            0
        } else {
            self.revisions.user_data
        }
    }

    /// Plan the listing that answers `query`, for a build under `policy`.
    fn listing(
        &self,
        query: CatalogQuery,
        policy: &CatalogRequestPolicy,
        scope: &str,
    ) -> ListingPlan {
        let snapshots = &self.state.catalog_snapshots;
        let endpoint = query.endpoint();
        tracing::debug!(?endpoint, scope, "Planning catalog materialization");
        let patchable = endpoint == CatalogEndpoint::Items && !depends_on_user_data(&query);
        let changes = self.track_changes(&query, policy, patchable);
        let page = query.pagination;
        let user_data_revision = self.user_data_revision(endpoint);
        let query = self.normalize(query);
        let mut index = IndexQuery {
            search: self.search(&query, policy.sort.clone(), scope),
            token: self.token.clone(),
            user_data_revision,
            refresh: None,
        };
        let plan = |index, snapshot, reuse, page| ListingPlan {
            index,
            snapshot,
            reuse,
            page,
            viewer: self.viewer.clone(),
            servers: self.targets.iter().map(|target| target.server.id).collect(),
            changes: changes.clone(),
        };
        let feed = endpoint.is_feed() || endpoint.is_library_root();
        let windowed = feed && policy.is_upstream_window();
        let row = !feed && policy.is_bounded_row();
        // A random row can sample a complete index, but must never reuse
        // a rendered window. Unsupported tie-breakers still sample upstream.
        if row && query.has_value("SortBy", "Random") {
            return plan(index, None, None, page);
        }
        let limit = if query.has("SearchTerm") {
            MAX_REFRESHED_SEARCH_PAGE
        } else {
            MAX_REFRESHED_PAGE
        };
        if patchable && page.limit.is_some_and(|rows| rows <= limit) {
            index.refresh =
                self.request
                    .original_request
                    .try_clone()
                    .map(|request| OperationRequest {
                        original_request: request,
                        context: self.request.context.clone(),
                        body_analysis: None,
                    });
        }
        let current_user_data = windowed || (patchable && index.refresh.is_none());
        let identity = self.listing_identity(&query, scope, windowed.then_some(page));
        let mut hash = Sha256::new();
        hash.update(identity.as_bytes());
        hash.update(self.revisions.inventory.to_le_bytes());
        if !patchable && !windowed {
            hash.update(user_data_revision.to_le_bytes());
        }
        if self.skipped > 0 {
            hash.update(format!("outage|{}", self.outage));
        }
        let key = hex::encode(hash.finalize());
        let mut wanted = Wanted {
            key,
            user_data_revision,
            current_user_data,
            windowed,
            freshness: if feed {
                snapshots.feed_freshness()
            } else {
                snapshots.listing_freshness()
            },
            persist: None,
        };
        if row {
            let revision = if current_user_data {
                self.revisions.user_data
            } else {
                0
            };
            let reuse = snapshots
                .cached(&wanted.key)
                .filter(|snapshot| snapshot.is_current(revision));
            if reuse.is_some() {
                return plan(index, Some(wanted), reuse, page);
            }
            // A row is never evidence for a full inventory. Keep it separate
            // by range and watch state, even for an otherwise patchable query.
            wanted.key = format!(
                "row:{}:{:?}:{}",
                wanted.key, page.limit, self.revisions.user_data
            );
            wanted.current_user_data = false;
            wanted.windowed = true;
            wanted.freshness = snapshots.feed_freshness();
        } else if patchable && self.skipped == 0 {
            // The outage revision does not survive a restart.
            wanted.persist = Some(PersistTarget {
                viewer: self.viewer.clone(),
                key: identity,
                inventory: self.revisions.inventory,
            });
        }
        let page = if wanted.windowed {
            Pagination::unbounded()
        } else {
            page
        };
        plan(index, Some(wanted), None, page)
    }

    /// What the listing is, independent of this run's revisions: the key on
    /// disk. Revisions fence it in memory.
    fn listing_identity(
        &self,
        query: &CatalogQuery,
        scope: &str,
        window: Option<Pagination>,
    ) -> String {
        let mut hash = Sha256::new();
        if let Some(page) = window {
            hash.update(format!("feed|{}|{:?}", page.start_index, page.limit));
        }
        if query.endpoint().is_library_root() {
            hash.update(
                self.state
                    .virtual_library_service
                    .assignments_revision()
                    .to_le_bytes(),
            );
        }
        hash_request_identity(
            &mut hash,
            self.request,
            scope,
            self.token.is_some(),
            &query.identity(),
        );
        hash.update(&self.identity);
        hex::encode(hash.finalize())
    }

    /// How a refresh can tell that the listing is unchanged.
    fn track_changes(
        &self,
        query: &CatalogQuery,
        policy: &CatalogRequestPolicy,
        patchable: bool,
    ) -> Option<Arc<changes::Plan>> {
        let endpoint = query.endpoint();
        let tracking = if self.request.original_request.method() != reqwest::Method::GET {
            changes::Tracking::None
        } else if patchable && !policy.inventory_types.is_empty() {
            changes::Tracking::Inventory
        } else if endpoint.is_library_root()
            || endpoint == CatalogEndpoint::Latest
            || policy.is_bounded_row()
        {
            changes::Tracking::Window
        } else if query.follows_library_events() {
            changes::Tracking::Stream
        } else {
            changes::Tracking::None
        };
        Some(changes::Plan::new(
            self.signals.as_deref()?,
            &self.state.reqwest_client,
            self.targets,
            query,
            tracking,
            self.state.catalog_snapshots.max_bytes(),
        ))
    }

    /// Routes and parameters that mean the same to this viewer share listings.
    fn normalize(&self, query: CatalogQuery) -> CatalogQuery {
        if self.request.context.access_scope().is_some() {
            query.for_viewer(&self.viewer)
        } else {
            query
        }
    }

    /// What an index has to cover to answer `query`.
    fn search(&self, query: &CatalogQuery, sort: SortPolicy, scope: &str) -> Option<SearchRequest> {
        let request = &self.request.original_request;
        if request.method() != reqwest::Method::GET
            || request
                .body()
                .is_some_and(|body| body.as_bytes() != Some(&[]))
            || self.targets.is_empty()
            || !self.state.catalog_snapshots.caching_enabled()
        {
            return None;
        }
        let mut search = SearchRequest::new(query, &self.viewer, sort, |params| {
            let mut hash = Sha256::new();
            // The global search and browse plans have different reconciliation
            // scopes. Local reads use the published inventory IDs, without writing.
            let scope = if self.targets.iter().all(|t| t.parent.is_none()) {
                "global"
            } else {
                scope
            };
            hash_request_identity(
                &mut hash,
                self.request,
                scope,
                self.token.is_some(),
                &format!("{}?{params}", query.path()),
            );
            hash.update(self.revisions.inventory.to_le_bytes());
            if self.skipped > 0 {
                hash.update(format!("outage|{}|", self.outage));
            }
            hash.update(&self.identity);
            hash.finalize().into()
        })?;
        if query.endpoint() == CatalogEndpoint::Items
            && self.request.context.access_scope().is_some()
        {
            search.scope.id_key = Some(self.item_ids_key(query));
        }
        search.scope.library_feed = self.token.as_deref() == Some(SHARED_TOKEN)
            && self.targets.iter().all(|target| target.parent.is_some());
        search.scope.separate_copies =
            self.deduplicate && scope == "listing" && query.endpoint() == CatalogEndpoint::Items;
        Some(search)
    }

    /// Exact IDs are already scoped identities. A library may supply them to a
    /// global batch, but only for the same viewer and set of active source
    /// accounts, and never from a directory.
    fn item_ids_key(&self, query: &CatalogQuery) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash_request_identity(
            &mut hash,
            self.request,
            "item-ids",
            self.token.is_some(),
            query.path(),
        );
        hash.update(&self.identity.as_bytes()[..self.settings_len]);
        hash.update(self.revisions.inventory.to_le_bytes());
        if self.missing_server {
            hash.update(format!("outage|{}|", self.outage));
        }
        for (session, server) in sessions(self.request) {
            hash.update(format!(
                "{:?}",
                (
                    server.id,
                    &server.name,
                    &server.url,
                    server.priority,
                    server.media_streaming_mode,
                    &session.original_user_id
                )
            ));
        }
        for (key, value) in query.parameters() {
            if matches_case_insensitive(key, &["EnableImages", "EnableUserData", "UserId"]) {
                hash.update(format!("{:?}", (key.to_ascii_lowercase(), value)));
            }
        }
        hash.finalize().into()
    }
}

fn sessions(
    request: &OperationRequest,
) -> impl Iterator<
    Item = &(
        crate::auth::service::AuthorizationSession,
        crate::servers::Server,
    ),
> {
    request.context.backends().sessions.iter().flatten()
}

/// What makes two requests the same listing: the viewer, what they may see and
/// the query. Not the session: every device and login of a viewer shares the
/// listing, and the caller's token is swapped in when a page is served.
pub(super) fn hash_request_identity(
    hash: &mut Sha256,
    request: &OperationRequest,
    scope: &str,
    has_token: bool,
    query: &str,
) {
    hash.update(format!(
        "{scope}|{}|{}|{:?}|{:?}|{has_token}",
        request.original_request.method(),
        query,
        request.context.access_scope(),
        request.context.user().map(|user| &user.id),
    ));
    // Origin is HTTP cache metadata, not part of request-independent query intent.
    hash.update(
        request
            .original_request
            .url()
            .origin()
            .ascii_serialization(),
    );
    if let Some(body) = request
        .original_request
        .body()
        .and_then(reqwest::Body::as_bytes)
    {
        hash.update(body);
    }
}

/// Whether a query's membership or order depends on the viewer's watched,
/// favorite or rating state. Such a listing cannot be patched page by page.
pub(super) fn depends_on_user_data(query: &CatalogQuery) -> bool {
    const FILTERS: &[&str] = &[
        "IsPlayed",
        "IsUnplayed",
        "IsFavorite",
        "IsResumable",
        "Likes",
        "Dislikes",
        "IsFavoriteOrLikes",
    ];
    const SORTS: &[&str] = &[
        "DatePlayed",
        "SeriesDatePlayed",
        "PlayCount",
        "IsFavoriteOrLiked",
        "IsPlayed",
        "IsUnplayed",
    ];
    let lists = |name, values: &[&str]| values.iter().any(|value| query.has_value(name, value));
    lists("Filters", FILTERS)
        || lists("SortBy", SORTS)
        || ["IsPlayed", "IsFavorite", "IsLiked", "IsResumable"]
            .iter()
            .any(|name| query.has(name))
}
