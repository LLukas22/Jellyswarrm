//! Serve the page a plan selects: from the index, from the listing's cached
//! snapshot, or from a build that the snapshot cache shares between readers.
//! Pages of shared listings carry [`SHARED_TOKEN`] until each caller gets its own.
use std::{future::Future, sync::Arc, time::Duration};

use futures_util::future::{BoxFuture, FutureExt};
use hyper::body::Bytes;
use jellyswarrm_catalog::RawPage;
use jellyswarrm_index::digest;
use jellyswarrm_media::ServerId;

use crate::{
    error::ApplicationError,
    index::{
        item_lookup,
        read::plan::{ListingPlan, ReadMode},
        snapshots::{Snapshot, SnapshotResponse, FEED_WAIT, SHARED_TOKEN},
        CatalogResponse,
    },
    protocol::url::{
        matches_case_insensitive, query_values, remove_query, rewrite_query, API_KEY_QUERY_TAGS,
    },
    request::ClientRequest,
    services::Services,
};

impl ListingPlan {
    /// Answer from the listing's snapshot, which `build` makes if there is none.
    /// `build` runs as its own task, so it owns everything it uses.
    pub(in crate::index) async fn serve(
        self,
        state: &Services,
        build: impl Future<Output = Result<SnapshotResponse, ApplicationError>> + Send + 'static,
    ) -> Result<CatalogResponse, ApplicationError> {
        let ListingPlan {
            index,
            snapshot: wanted,
            page: pagination,
            viewer,
            servers,
        } = self;
        let snapshots = &state.catalog_snapshots;
        let token = index.token.as_deref();
        let (lookup, refresh_page) = (index.lookup, index.refresh);
        let mode = index.mode;
        let wants_user_data = index.wants_user_data;
        let build = noting_end(state, viewer.clone(), servers, build);
        let Some(wanted) = wanted else {
            return serve_built(state, build, token).await;
        };
        let snapshot = snapshots.get_or_build(&wanted, build).await?;
        // Sample before rendering. An edit during assembly will also
        // invalidate this page on the next read.
        let current = snapshots.revisions(&viewer).user_data;
        let view = match mode {
            ReadMode::Browse if !wants_user_data && refresh_page => snapshot.built(),
            ReadMode::Browse => {
                let positions = (refresh_page && snapshot.is_shared()).then(|| {
                    let start = if wanted.windowed {
                        0
                    } else {
                        pagination.start_index
                    };
                    let end = start
                        .saturating_add(pagination.limit.unwrap_or_default())
                        .min(snapshot.listing.len());
                    (start..end).collect::<Vec<_>>()
                });
                snapshot
                    .view(state, current, true, positions.as_deref())
                    .await
            }
            ReadMode::Home | ReadMode::Prepare => snapshot.built(),
        };
        let mut raw = if wanted.windowed {
            view.listing.raw_window(pagination)
        } else {
            view.listing.raw_page(pagination)
        };
        if let Some(lookup) = lookup {
            let outdated = refresh_page && view.reflects < Some(current);
            refresh_user_data(state, lookup, &snapshot, current, outdated, &mut raw).await;
        }
        ServedPage::new(raw).deliver(state, token).await
    }

    /// The whole listing, which `build` makes if it is not cached. If `current`,
    /// it is never one from before a change. Otherwise it is not made if the
    /// cache has no room for it, as each request would have to do that.
    pub(super) async fn snapshot(
        self,
        state: &Services,
        current: bool,
        build: impl Future<Output = Result<SnapshotResponse, ApplicationError>> + Send + 'static,
    ) -> Result<Arc<Snapshot>, ApplicationError> {
        let mut wanted = self.snapshot.ok_or(ApplicationError::NotIndexed)?;
        let snapshots = &state.catalog_snapshots;
        if !current && snapshots.is_oversized(&wanted.key) {
            return Err(ApplicationError::NotIndexed);
        }
        wanted.current = current;
        let build = noting_end(state, self.viewer, self.servers, build);
        snapshots.get_or_build(&wanted, build).await
    }
}

/// Tell the cache when `build` ended. A build can contain an entire discovery
/// and merge workflow, so it is kept off the stack.
fn noting_end(
    state: &Services,
    viewer: String,
    servers: Vec<ServerId>,
    build: impl Future<Output = Result<SnapshotResponse, ApplicationError>> + Send + 'static,
) -> BoxFuture<'static, Result<SnapshotResponse, ApplicationError>> {
    let snapshots = Arc::clone(&state.catalog_snapshots);
    async move {
        let result = build.await;
        // Even a failed build may have merged some items.
        snapshots.build_ended(&viewer, &servers);
        result
    }
    .boxed()
}

/// A page rendered as JSON text.
pub(super) struct ServedPage {
    json: Bytes,
    has_token: bool,
}

impl ServedPage {
    pub(super) fn new(page: RawPage) -> Self {
        let json = page.into_bytes();
        let has_token = std::str::from_utf8(&json).is_ok_and(|text| text.contains(SHARED_TOKEN));
        Self {
            json: json.into(),
            has_token,
        }
    }

    /// The page as sent to the caller holding `token`. Snapshots are shared
    /// builds, so their pages carry [`SHARED_TOKEN`] until this restores it.
    pub(super) async fn deliver(
        self,
        state: &Services,
        token: Option<&str>,
    ) -> Result<CatalogResponse, ApplicationError> {
        let Some(token) = token else {
            return Ok(CatalogResponse::Encoded(self.json));
        };
        let page = digest(&self.json);
        let json = if self.has_token {
            restore_token_text(&self.json, token)
        } else {
            self.json
        };
        // Decode the same page for the metadata cache only the first time.
        if state.client_sessions.first_page_serving(token, page) {
            let response =
                serde_json::from_slice(&json).map_err(ApplicationError::Serialization)?;
            state
                .client_sessions
                .cache_media_response(token, &response)
                .await;
        }
        Ok(CatalogResponse::Encoded(json))
    }
}

/// An uncached response built with the caller’s own credentials.
async fn serve_built(
    state: &Services,
    build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>,
    token: Option<&str>,
) -> Result<CatalogResponse, ApplicationError> {
    let response = build.await?.response.into_json();
    if let Some(token) = token {
        state
            .client_sessions
            .cache_media_response(token, &response)
            .await;
    }
    Ok(CatalogResponse::Json(response))
}

/// Remove every credential the request carries and authenticate it with
/// [`SHARED_TOKEN`] instead. Client metadata in the authorization headers goes
/// too: builds authenticate upstream with the backend session, never these.
pub(super) fn replace_credentials(request: &mut reqwest::Request) {
    let headers = request.headers_mut();
    for name in [
        "authorization",
        "x-emby-authorization",
        "x-emby-token",
        "x-mediabrowser-token",
    ] {
        headers.remove(name);
    }
    headers.insert(
        "x-mediabrowser-token",
        reqwest::header::HeaderValue::from_static(SHARED_TOKEN),
    );
    remove_query(request.url_mut(), API_KEY_QUERY_TAGS);
}

/// Restore the caller’s token in serialized JSON. The token is URL-encoded, so it needs no
/// JSON escaping, and [`SHARED_TOKEN`] only occurs inside strings.
pub(super) fn restore_token_text(json: &[u8], token: &str) -> Bytes {
    std::str::from_utf8(json)
        .expect("serialized JSON is UTF-8")
        .replace(SHARED_TOKEN, &encoded_token(token))
        .into()
}

/// The caller's token as written into URLs.
fn encoded_token(token: &str) -> String {
    url::form_urlencoded::byte_serialize(token.as_bytes()).collect()
}

/// IDs per refresh lookup, which keeps backend URLs well under common
/// request-line limits.
const REFRESH_LOOKUP_IDS: usize = 100;

/// Add the `UserData` a page's items lack or, if it is `outdated`, replace all of
/// it with the backends' current state, using batch `Ids` lookups. Membership
/// and order stay as in the snapshot.
/// Results are remembered on the snapshot at revision `current`, so later
/// pages look up only items they have not refreshed since the last change.
/// If a server fails, its items keep their snapshot user data. So do all if one
/// takes too long, until the lookup is done.
pub(super) async fn refresh_user_data(
    state: &Services,
    template: ClientRequest,
    snapshot: &Arc<Snapshot>,
    current: u64,
    outdated: bool,
    page: &mut RawPage,
) {
    let url = template.http.url();
    if query_values(url, "EnableUserData").any(|value| value.eq_ignore_ascii_case("false")) {
        return;
    }
    let ids = page.item_ids().into_iter().enumerate();
    let mut page_ids: Vec<_> = ids.filter_map(|(index, id)| Some((index, id?))).collect();
    if !outdated {
        if !snapshot.may_lack_user_data() {
            return;
        }
        let missing = page.missing_user_data();
        page_ids.retain(|(index, _)| missing.binary_search(index).is_ok());
    }
    if page_ids.is_empty() {
        return;
    }
    let known = || {
        snapshot
            .user_data
            .lock()
            .expect("snapshot user data poisoned")
    };
    let ids: Vec<_> = {
        let known = known();
        let ids = page_ids.iter().map(|(_, id)| id);
        let is_old = |id: &&String| known.get(*id).is_none_or(|(as_of, _)| *as_of < current);
        ids.filter(is_old).cloned().collect()
    };
    if !ids.is_empty() {
        let key = format!("{:p}@{current}@{}", Arc::as_ptr(snapshot), ids.join(","));
        let lookup = look_up_user_data(state.clone(), template, Arc::clone(snapshot), current, ids);
        let (lookup, since) = state.catalog_snapshots.lookups.join(key, lookup);
        let _ = tokio::time::timeout_at((since + FEED_WAIT).into(), lookup).await;
    }
    let known = known();
    for (index, id) in &page_ids {
        if let Some((_, value)) = known.get(id).filter(|(as_of, _)| *as_of >= current) {
            page.set_item_field(*index, "UserData", value);
        }
    }
}

/// Remember the current `UserData` of the items `ids` on `snapshot`.
async fn look_up_user_data(
    state: Services,
    template: ClientRequest,
    snapshot: Arc<Snapshot>,
    current: u64,
    ids: Vec<String>,
) {
    let lookups = ids.chunks(REFRESH_LOOKUP_IDS).map(|ids| {
        let mut lookup = template
            .http
            .try_clone()
            .map(|original_request| ClientRequest::new(original_request, template.context.clone()));
        if let Some(lookup) = &mut lookup {
            let url = lookup.http.url_mut();
            rewrite_query(url, |key, value| {
                matches_case_insensitive(key, &["UserId", "api_key", "ApiKey"]).then_some(value)
            });
            url.query_pairs_mut()
                .append_pair("Ids", &ids.join(","))
                .append_pair("EnableImages", "false")
                .append_pair("EnableUserData", "true");
        }
        let state = &state;
        async move {
            let lookup = lookup.ok_or(ApplicationError::MissingIdentity("cloneable refresh"))?;
            let query = lookup.catalog_query();
            match item_lookup::RequestedItems::resolve(state, &lookup, &query).await? {
                Some(requested) => {
                    let fetch = requested.fetch(state, lookup, &query, Duration::MAX);
                    fetch.await.map(Some)
                }
                None => Ok(None),
            }
        }
    });
    for fresh in futures_util::future::join_all(lookups).await {
        let fresh = match fresh {
            Ok(Some(fresh)) => fresh,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!("Serving snapshot user data; refreshing it failed: {error:?}");
                continue;
            }
        };
        let items = fresh["Items"].as_array().or_else(|| fresh.as_array());
        let mut known = snapshot
            .user_data
            .lock()
            .expect("snapshot user data poisoned");
        for item in items.into_iter().flatten() {
            let (Some(id), Some(data)) = (item["Id"].as_str(), item.get("UserData")) else {
                continue;
            };
            if known.get(id).is_none_or(|(as_of, _)| *as_of <= current) {
                known.insert(id.to_owned(), (current, data.clone()));
            }
        }
    }
}
