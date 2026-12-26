//! Plan a catalog read: which indexed listings may answer it, and which
//! listing answers it if none does.
//!
//! A listing is named by a key over its viewer, sources, settings and query,
//! never by the session that asked for it. The key also holds the viewer's
//! revisions, so a change that may affect the listing leads to a new one.
use std::{collections::HashSet, fmt::Write, sync::Arc};

use jellyswarrm_catalog::{
    CatalogEndpoint, CatalogQuery, Pagination, SearchRequest, SortPolicy, MAX_BOUNDED_ROW_LIMIT,
};
use jellyswarrm_media::ServerId;
use sha2::{Digest, Sha256};

use crate::{
    index::{
        read::page,
        request_policy::CatalogRequestPolicy,
        snapshots::{Follows, Snapshot, ViewerRevisions, Wanted, SHARED_TOKEN},
        sources::{CatalogFetchTarget, Sources},
    },
    indexer::{Followed, Topic},
    protocol::{caller::JellyfinAuthorization, url::matches_case_insensitive},
    request::ClientRequest,
    services::Services,
};

/// Pages up to this size have their user data refreshed after a watched or
/// favorite change. Larger or unlimited pages rebuild instead: refreshing them
/// would take many lookups per request.
const MAX_REFRESHED_PAGE: usize = 300;
/// The same limit for searches, which come with larger pages.
const MAX_REFRESHED_SEARCH_PAGE: usize = 800;

/// Only regular browsing starts library scans. It also loads personal history, as
/// does Next Up of several servers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadMode {
    Prepare,
    Home,
    Browse,
}

/// What selects a page from listings that are already indexed.
pub(in crate::index) struct IndexQuery {
    /// `None` if the index does not implement the query.
    pub(super) search: Option<SearchRequest>,
    pub(super) token: Option<String>,
    pub(super) user_data_revision: u64,
    /// Looks up the user data that a served page lacks or, if `refresh`, all of
    /// it. `None` for listings that depend on it.
    pub(super) lookup: Option<ClientRequest>,
    /// A page is refreshed when the snapshot predates a watched or favorite
    /// change. Otherwise it is too large, or the key already covers that.
    pub(super) refresh: bool,
    /// The client did not decline user data.
    pub(super) wants_user_data: bool,
    pub(super) mode: ReadMode,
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
                // Latest of the same view can come with or without what was played.
                let identity = (query.metadata_identity(), search.uses_user_data());
                search.home_key = Some(Sha256::digest(format!("{identity:?}")).into());
            }
        }
    }
}

/// How one listing request is answered: from an index, else from the snapshot
/// of its own listing, which is built if there is none.
pub(in crate::index) struct ListingPlan {
    pub(super) index: IndexQuery,
    /// `None` when the listing is built for this request alone.
    pub(super) snapshot: Option<Wanted>,
    /// A bounded row may use the inventory already built for later pages.
    pub(super) reuse: Option<Arc<Snapshot>>,
    /// The requested page. A windowed snapshot already contains just this page.
    pub(super) page: Pagination,
    pub(super) viewer: String,
    /// The servers the build reads.
    pub(super) servers: Vec<ServerId>,
}

impl ListingPlan {
    /// Plan the listing `query` asks for and the policy that builds it.
    pub(in crate::index) async fn prepare(
        state: &Services,
        request: &ClientRequest,
        query: CatalogQuery,
        sources: &Sources,
    ) -> (Self, CatalogRequestPolicy) {
        // Derive fetch policy before viewer normalization changes the cache key.
        let mut policy = CatalogRequestPolicy::from_query(&query);
        let plan = Planner::new(state, request, sources, &query)
            .await
            .listing(query, &policy);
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
        policy.only_indexed = plan.index.mode == ReadMode::Prepare;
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
    pub(super) fn build_request(&self, mut request: ClientRequest) -> ClientRequest {
        if self.snapshot.is_some() && self.index.token.is_some() {
            page::replace_credentials(&mut request.http);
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

/// Everything besides the query that shapes a listing of `sources`. A read can
/// plan several queries of the same sources.
pub(in crate::index) struct Planner<'a> {
    state: &'a Services,
    request: &'a ClientRequest,
    sources: &'a Sources,
    token: Option<String>,
    mode: ReadMode,
    viewer: String,
    /// The accounts of the sources, unless the indexer lacks one.
    accounts: Option<Arc<[Followed]>>,
    revisions: ViewerRevisions,
    outage: u64,
    /// The viewer has a server that this request cannot use.
    missing_server: bool,
    deduplicate: bool,
    /// The proxy settings and then the targets that shape an item.
    identity: String,
    settings_len: usize,
}

impl<'a> Planner<'a> {
    pub(in crate::index) async fn new(
        state: &'a Services,
        request: &'a ClientRequest,
        sources: &'a Sources,
        query: &CatalogQuery,
    ) -> Self {
        let targets = &sources.targets;
        let token = request
            .context
            .token()
            .map(str::to_string)
            .or_else(|| JellyfinAuthorization::token_from_request(&request.http));
        let access = request.context.access_scope();
        let viewer = access
            .map(|scope| scope.user_id())
            .or_else(|| request.context.user().map(|user| user.id.as_str()))
            .unwrap_or("anonymous")
            .to_string();
        let snapshots = &state.catalog_snapshots;
        let mode = if token.as_deref() == Some(SHARED_TOKEN) {
            ReadMode::Prepare
        } else if query.endpoint().is_feed() || query.is_bounded_row() {
            ReadMode::Home
        } else {
            ReadMode::Browse
        };
        let account = |target: &CatalogFetchTarget| {
            let indexer = &state.indexer;
            indexer.account(&target.session, &target.server, mode == ReadMode::Browse)
        };
        let accounts: Vec<_> = targets.iter().map(account).collect();
        let revisions = snapshots.observe(&viewer, accounts.iter().flatten());
        let accounts = accounts.into_iter().collect::<Option<Arc<[_]>>>();
        let usable: HashSet<ServerId> = request
            .context
            .sessions()
            .iter()
            .map(|(_, server)| server.id)
            .collect();
        // An ID lookup covers all of the viewer's servers, so its key follows
        // every outage, even one that does not touch this listing.
        let missing_server =
            access.is_some_and(|scope| scope.server_ids().iter().any(|id| !usable.contains(id)));
        let outage = snapshots.observe_servers(&viewer, usable);
        let config = state.config.read().await;
        let mut identity = format!(
            "{}|{}|{:?}|{:?}|{:?}|{:?}",
            config.deduplicate_media,
            config.include_server_name_in_media,
            config.server_id,
            config.url_prefix,
            config.public_address,
            config.server_name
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
            sources,
            token,
            mode,
            viewer,
            accounts,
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
    pub(in crate::index) fn index(&self, query: CatalogQuery, scope: &str) -> IndexQuery {
        let user_data_revision = self.user_data_revision(&query);
        let sort = SortPolicy::from_query(&query);
        self.index_query(&self.normalize(query), sort, scope, user_data_revision)
    }

    fn index_query(
        &self,
        query: &CatalogQuery,
        sort: SortPolicy,
        scope: &str,
        user_data_revision: u64,
    ) -> IndexQuery {
        IndexQuery {
            search: self.search(query, sort, scope),
            token: self.token.clone(),
            user_data_revision,
            lookup: None,
            refresh: false,
            wants_user_data: !query.has_value("EnableUserData", "false"),
            mode: self.mode,
        }
    }

    /// Whether the viewer's accounts want Latest without what they played, as
    /// is Jellyfin's default. `None` if they differ or it is not known yet.
    pub(super) fn hides_played(&self) -> Option<bool> {
        let accounts = self.accounts.iter().flat_map(|accounts| accounts.iter());
        let mut hides = accounts.map(Followed::hides_played);
        let first = hides.next().unwrap_or(Some(true))?;
        hides.all(|other| other == Some(first)).then_some(first)
    }

    /// Playback changes neither the libraries nor the people in them. Keep
    /// these listings across progress writes and watched-state events.
    fn user_data_revision(&self, query: &CatalogQuery) -> u64 {
        if query.endpoint().is_library_root() {
            0
        } else if query.is_search_directory() {
            self.revisions.ratings
        } else {
            self.revisions.user_data
        }
    }

    /// Neither the libraries nor directories change when titles are matched.
    fn matched(&self, query: &CatalogQuery) -> u64 {
        if query.endpoint().is_library_root() || query.is_search_directory() {
            0
        } else {
            self.revisions.matched
        }
    }

    /// Plan the listing that answers `query`, for a build under `policy`.
    fn listing(&self, query: CatalogQuery, policy: &CatalogRequestPolicy) -> ListingPlan {
        let scope = self.sources.scope();
        let snapshots = &self.state.catalog_snapshots;
        let endpoint = query.endpoint();
        tracing::debug!(?endpoint, scope, "Planning catalog materialization");
        let patchable = endpoint == CatalogEndpoint::Items && !depends_on_user_data(&query);
        let follows = self.follows(&query, policy, patchable);
        let page = query.pagination;
        let user_data_revision = self.user_data_revision(&query);
        let matched = self.matched(&query);
        let query = self.normalize(query);
        let mut index = self.index_query(&query, policy.sort.clone(), scope, user_data_revision);
        let plan = |index, snapshot, reuse, page| ListingPlan {
            index,
            snapshot,
            reuse,
            page,
            viewer: self.viewer.clone(),
            servers: self
                .sources
                .targets
                .iter()
                .map(|target| target.server.id)
                .collect(),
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
        if patchable && self.mode == ReadMode::Browse {
            let request = self.request.http.try_clone();
            index.lookup =
                request.map(|http| ClientRequest::new(http, self.request.context.clone()));
            index.refresh = page.limit.is_some_and(|rows| rows <= limit);
        }
        let current_user_data = windowed || (patchable && !index.refresh);
        let mut hash = self.listing_identity(&query, scope, windowed.then_some(page));
        hash.update(self.revisions.inventory.to_le_bytes());
        if !patchable && !windowed {
            hash.update(user_data_revision.to_le_bytes());
        }
        if self.sources.skipped > 0 {
            hash.update(format!("outage|{}", self.outage));
        }
        let key = hex::encode(hash.finalize());
        let mut wanted = Wanted {
            key,
            keys: index.search.as_ref().map(|search| search.keys),
            user_data_revision,
            matched,
            current_user_data,
            windowed,
            freshness: if feed {
                snapshots.feed_freshness()
            } else {
                snapshots.listing_freshness()
            },
            follows,
            prepares: self.mode == ReadMode::Prepare,
        };
        if row {
            let reuse = snapshots
                .cached(&wanted.key)
                // Shared listings go through the index, where a row only
                // uses history already in memory.
                .filter(|snapshot| {
                    !snapshot.is_shared()
                        && snapshot.matched == matched
                        && snapshot.is_current(user_data_revision)
                });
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
        }
        plan(index, Some(wanted), None, page)
    }

    /// What the listing is, whatever its revision.
    fn listing_identity(
        &self,
        query: &CatalogQuery,
        scope: &str,
        window: Option<Pagination>,
    ) -> Sha256 {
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
        hash
    }

    /// What makes the listing out of date.
    fn follows(
        &self,
        query: &CatalogQuery,
        policy: &CatalogRequestPolicy,
        patchable: bool,
    ) -> Option<Follows> {
        if self.request.http.method() != reqwest::Method::GET {
            return None;
        }
        let endpoint = query.endpoint();
        let announced = query.follows_library_events();
        let (topic, announced) = if endpoint.is_library_root() {
            (Topic::Libraries, true)
        } else if query.is_search_directory() && query.parent_id().is_none() {
            (Topic::Directories, announced)
        } else {
            let known = patchable && !policy.inventory_types.is_empty()
                || endpoint == CatalogEndpoint::Latest
                || policy.is_bounded_row();
            (Topic::Items, announced || known)
        };
        let accounts = self.accounts.as_ref().filter(|on| !on.is_empty())?;
        Some(Follows::new(Arc::clone(accounts), topic, announced))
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
        let request = &self.request.http;
        if request.method() != reqwest::Method::GET
            || request
                .body()
                .is_some_and(|body| body.as_bytes() != Some(&[]))
            || self.sources.targets.is_empty()
            || !self.state.catalog_snapshots.caching_enabled()
        {
            return None;
        }
        let mut search = SearchRequest::new(query, &self.viewer, sort, |params| {
            let mut hash = Sha256::new();
            // The global search and browse plans have different reconciliation
            // scopes. Local reads use the published inventory IDs, without writing.
            let scope = if self.sources.targets.iter().all(|t| t.parent.is_none()) {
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
            hash.update(self.matched(query).to_le_bytes());
            if self.sources.skipped > 0 {
                hash.update(format!("outage|{}|", self.outage));
            }
            hash.update(&self.identity);
            hash.finalize().into()
        })?;
        if query.endpoint() == CatalogEndpoint::Items
            && self.request.context.access_scope().is_some()
        {
            search.keys.ids = Some(self.item_ids_key(query));
        }
        search.scope.library_feed = self.mode == ReadMode::Prepare
            && self
                .sources
                .targets
                .iter()
                .all(|target| target.parent.is_some());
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
        for (session, server) in self.request.context.sessions() {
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

/// What makes two requests the same listing: the viewer, what they may see and
/// the query. Not the session: every device and login of a viewer shares the
/// listing, and the caller's token is swapped in when a page is served.
pub(super) fn hash_request_identity(
    hash: &mut Sha256,
    request: &ClientRequest,
    scope: &str,
    has_token: bool,
    query: &str,
) {
    hash.update(format!(
        "{scope}|{}|{}|{:?}|{:?}|{has_token}",
        request.http.method(),
        query,
        request.context.access_scope(),
        request.context.user().map(|user| &user.id),
    ));
    // Origin is HTTP cache metadata, not part of request-independent query intent.
    hash.update(request.http.url().origin().ascii_serialization());
    if let Some(body) = request.http.body().and_then(reqwest::Body::as_bytes) {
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
