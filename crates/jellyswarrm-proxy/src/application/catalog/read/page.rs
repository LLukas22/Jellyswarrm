//! Serve the page a plan selects: from the index, from the listing's cached
//! snapshot, or from a build that the snapshot cache shares between readers.
//! Pages of shared listings carry [`SHARED_TOKEN`] until each caller gets its own.
use super::plan::ListingPlan;
use crate::protocol::routes::{matches_case_insensitive, API_KEY_QUERY_TAGS};
use crate::protocol::url::{query_values, remove_query, rewrite_query};
use crate::{
    application::{
        catalog::{
            item_lookup,
            snapshots::{
                BuildOptions, ServedPage, Snapshot, SnapshotResponse, FEED_WAIT, SHARED_TOKEN,
            },
            CatalogResponse,
        },
        error::ApplicationError,
        media_services::MediaServices,
        request::input::OperationRequest,
    },
    client_sessions::PageId,
};
use futures_util::FutureExt;
use hyper::body::Bytes;
use jellyswarrm_catalog::RawPage;
use std::{collections::HashMap, sync::Arc};

impl ListingPlan {
    /// Answer from the index, else from the listing's snapshot, which `build`
    /// makes if there is none. `build` runs as its own task, so it owns
    /// everything it uses.
    pub(in crate::application::catalog) async fn serve(
        self,
        state: &MediaServices,
        build: impl std::future::Future<Output = Result<SnapshotResponse, ApplicationError>>
            + Send
            + 'static,
    ) -> Result<CatalogResponse, ApplicationError> {
        let ListingPlan {
            mut index,
            snapshot: wanted,
            reuse,
            page: pagination,
            viewer,
            servers,
            changes,
        } = self;
        let snapshots = &state.catalog_snapshots;
        // Exact full snapshots have a cheaper rendered-page cache. A bounded
        // row may still be answered from a broader complete inventory.
        let exact_cached = index.search.as_ref().is_some_and(|s| s.is_inventory())
            && wanted
                .as_ref()
                .is_some_and(|w| !w.windowed && snapshots.cached(&w.key).is_some());
        if !exact_cached {
            if let Some(page) = index.page(state).await {
                return page.deliver(state, index.token.as_deref()).await;
            }
        }
        let token = index.token.as_deref();
        let hydration = index.refresh;
        // The build can contain an entire discovery and merge workflow.
        // Keep it off the stack as it moves through refresh scheduling.
        let build = {
            let snapshots = Arc::clone(snapshots);
            let viewer = viewer.clone();
            async move {
                let result = build.await;
                // Even a failed build may have merged some items.
                snapshots.build_ended(&viewer, &servers);
                result
            }
        }
        .boxed();
        let Some(wanted) = wanted else {
            return serve_built(state, build, token).await;
        };
        let serve_page = |key: String, snapshot: Arc<Snapshot>| async move {
            // Sample before rendering. An edit during assembly will also
            // invalidate this page on the next read.
            let id = PageId {
                snapshot: snapshot.id,
                revision: snapshots.store_revision(),
                start: pagination.start_index,
                limit: pagination.limit,
            };
            let refresh = hydration.and_then(|template| {
                let current = snapshots.revisions(&viewer).user_data;
                (snapshot.user_data_revision < current || snapshot.restored)
                    .then_some((template, current))
            });
            let refreshed_at = refresh.as_ref().map(|(_, revision)| *revision);
            if let Some(page) = snapshots.rendered_page(&key, id, refreshed_at) {
                return page;
            }
            let mut raw = snapshot.listing.raw_page(pagination);
            let complete = match refresh {
                Some((template, current)) => {
                    refresh_user_data(state, template, &snapshot, current, &mut raw).await
                }
                None => true,
            };
            let page = ServedPage::new(id, raw, refreshed_at);
            if complete {
                snapshots.remember_page(&key, &page);
            }
            page
        };
        let key = wanted.key;
        let (snapshot, refresh) = match reuse {
            Some(snapshot) => (snapshot, None),
            None => {
                let pending = snapshots.materialize_with(
                    key.clone(),
                    wanted.user_data_revision,
                    wanted.current_user_data,
                    wanted.freshness,
                    BuildOptions {
                        persist: wanted.persist,
                        changes,
                        stale: None,
                    },
                    build,
                );
                // The shared build owns its task, so it goes on without this
                // reader. A cold build gives up on slow sources by itself.
                if wanted.windowed {
                    tokio::pin!(pending);
                    match tokio::time::timeout(FEED_WAIT, &mut pending).await {
                        Ok(result) => result?,
                        Err(_) => match snapshots.cached(&key) {
                            Some(previous) => (previous, None),
                            None => pending.await?,
                        },
                    }
                } else {
                    pending.await?
                }
            }
        };
        // The indexer uses Views to decide which folders to warm next. Join
        // its refresh (including one started by a client) in this same pass.
        // Foreground callers can keep using the previous complete page.
        if token == Some(SHARED_TOKEN) && wanted.freshness.bounded {
            drop(refresh);
            if let Some(running) = snapshots.running_build(&key, wanted.user_data_revision) {
                let _ = running.await;
            }
            let page = serve_page(key.clone(), snapshots.cached(&key).unwrap_or(snapshot)).await;
            return page.deliver(state, token).await;
        }
        let page = serve_page(key, snapshot).await;
        drop(refresh);
        page.deliver(state, token).await
    }
}

impl ServedPage {
    /// The page as sent to the caller holding `token`. Snapshots are shared
    /// builds, so their pages carry [`SHARED_TOKEN`] until this restores it.
    pub(super) async fn deliver(
        self,
        state: &MediaServices,
        token: Option<&str>,
    ) -> Result<CatalogResponse, ApplicationError> {
        let Some(token) = token else {
            return Ok(CatalogResponse::Encoded(self.json));
        };
        let json = if self.has_token {
            restore_token_text(&self.json, token)
        } else {
            self.json
        };
        // A page served again soon after holds the same items; decode it for
        // the metadata cache only the first time.
        if state.client_sessions.first_page_serving(token, self.id) {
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
    state: &MediaServices,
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

/// Replace the `UserData` of a page's items with the backends' current state,
/// using batch `Ids` lookups. Membership and order stay as in the snapshot.
/// Results are remembered on the snapshot at revision `current`, so later
/// pages look up only items they have not refreshed since the last change.
/// Return false if any lookup is missing so the next request retries it.
/// On failure the page keeps its snapshot user data rather than failing.
pub(super) async fn refresh_user_data(
    state: &MediaServices,
    template: OperationRequest,
    snapshot: &Snapshot,
    current: u64,
    page: &mut RawPage,
) -> bool {
    let url = template.original_request.url();
    if query_values(url, "EnableUserData").any(|value| value.eq_ignore_ascii_case("false")) {
        return true;
    }
    let page_ids = page.item_ids();
    let mut user_data = HashMap::new();
    let ids = {
        let known = snapshot
            .user_data
            .lock()
            .expect("snapshot user data poisoned");
        page_ids
            .iter()
            .flatten()
            .map(String::as_str)
            .filter(|id| match known.get(*id) {
                Some((revision, value)) if *revision >= current => {
                    user_data.insert(id.to_string(), value.clone());
                    false
                }
                _ => true,
            })
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let lookups = ids.chunks(REFRESH_LOOKUP_IDS).map(|ids| {
        let mut lookup = template
            .original_request
            .try_clone()
            .map(|original_request| OperationRequest {
                original_request,
                context: template.context.clone(),
                body_analysis: None,
            });
        if let Some(lookup) = &mut lookup {
            let url = lookup.original_request.url_mut();
            rewrite_query(url, |key, value| {
                matches_case_insensitive(key, &["UserId", "api_key", "ApiKey"]).then_some(value)
            });
            url.query_pairs_mut()
                .append_pair("Ids", &ids.join(","))
                .append_pair("EnableImages", "false")
                .append_pair("EnableUserData", "true");
        }
        async move {
            let lookup = lookup.ok_or(ApplicationError::MissingIdentity("cloneable refresh"))?;
            let query = lookup.catalog_query();
            match item_lookup::RequestedItems::resolve(state, &lookup, &query).await? {
                Some(requested) => requested.fetch(state, lookup, &query).await.map(Some),
                None => Ok(None),
            }
        }
    });
    let mut fetched = Vec::new();
    for fresh in futures_util::future::join_all(lookups).await {
        let fresh = match fresh {
            Ok(Some(fresh)) => fresh,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!("Serving snapshot user data; refreshing it failed: {error:?}");
                continue;
            }
        };
        let fresh_items = fresh
            .get("Items")
            .and_then(serde_json::Value::as_array)
            .or_else(|| fresh.as_array());
        fetched.extend(fresh_items.into_iter().flatten().filter_map(|item| {
            Some((
                item.get("Id")?.as_str()?.to_string(),
                item.get("UserData")?.clone(),
            ))
        }));
    }
    if !fetched.is_empty() {
        let mut known = snapshot
            .user_data
            .lock()
            .expect("snapshot user data poisoned");
        for (id, value) in &fetched {
            known.insert(id.clone(), (current, value.clone()));
        }
    }
    user_data.extend(fetched);
    let mut complete = true;
    for (index, id) in page_ids.iter().enumerate() {
        let Some(id) = id else {
            continue;
        };
        if let Some(value) = user_data.get(id) {
            page.set_item_field(index, "UserData", value);
        } else {
            complete = false;
        }
    }
    complete
}
