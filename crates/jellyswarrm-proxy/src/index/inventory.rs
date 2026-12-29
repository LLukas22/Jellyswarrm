//! Whole listings from what [`crate::indexer`] holds. Most requests of a client
//! select from one of a few: everything there is, a library, or a directory
//! such as the genres. Each is built when somebody first needs it, without
//! asking a backend.
use std::{sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use jellyswarrm_catalog::CREDITS;
use jellyswarrm_index::FIELDS;
use jellyswarrm_media::ServerId;

use crate::{
    error::{diagnostic, ApplicationError},
    index::{
        read::{get_inventory, listing_path},
        snapshots::{Snapshot, SHARED_TOKEN},
    },
    indexer::{wait, Followed, Topic},
    protocol::caller::JellyfinAuthorization,
    request::{caller::RequestContext, ClientRequest},
    services::Services,
};

/// Changes often come in groups.
const SETTLE: Duration = wait(2);

/// What decides which copies are the same title.
const MATCHING: [Topic; 4] = [
    Topic::Items,
    Topic::Directories,
    Topic::Libraries,
    Topic::Access,
];

/// What a viewer's titles were matched from.
#[derive(PartialEq)]
pub(super) struct Basis {
    accounts: Vec<(ServerId, [u64; MATCHING.len()])>,
    inventory: u64,
}

impl Basis {
    /// `None` if the indexer does not follow all accounts of the caller.
    fn of(state: &Services, request: &ClientRequest) -> Option<Self> {
        let sessions = request.context.sessions().iter();
        let accounts = sessions.map(|(session, server)| {
            let account = state.indexer.account(session, server, true)?;
            Some((server.id, account))
        });
        let accounts: Vec<(ServerId, Followed)> = accounts.collect::<Option<_>>()?;
        let heard = accounts.iter().map(|(_, account)| account);
        let known = state
            .catalog_snapshots
            .observe(request.context.viewer_key(), heard);
        let accounts = accounts.iter().map(|(server, account)| {
            let revisions = MATCHING.map(|topic| account.revision(topic));
            (*server, revisions)
        });
        Some(Self {
            accounts: accounts.collect(),
            inventory: known.inventory,
        })
    }
}

/// Let clients in once everything was read. Afterwards, free the listings that
/// a change made useless if nobody asks for them again.
pub(crate) async fn run(state: Services) {
    let mut changes = state.indexer.changes();
    state.indexer.read_all(&state).await;
    state.indexer.open();
    while changes.changed().await.is_ok() {
        tokio::time::sleep(SETTLE).await;
        changes.borrow_and_update();
        state.catalog_snapshots.purge_expired();
    }
}

/// The listing of everything the caller can see at `path`, which comes with a
/// query. An error if the library index does not hold all of it. For `current`
/// see [`super::read::ListingPlan::snapshot`].
pub(super) fn inventory<'a>(
    state: &'a Services,
    request: &'a ClientRequest,
    path: &str,
    separate_copies: bool,
    current: bool,
) -> BoxFuture<'a, Result<Arc<Snapshot>, ApplicationError>> {
    // The same for all clients of the viewer, who share it.
    let mut url = request.http.url().clone();
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    url.set_path(path);
    url.set_query(Some(&format!("{query}&Fields={}", inventory_fields())));
    let http = reqwest::Request::new(reqwest::Method::GET, url);
    let client = &request.context;
    let context = RequestContext::new(
        &http,
        Some(JellyfinAuthorization::XEmbyToken(SHARED_TOKEN.into())),
        client.user().cloned(),
        Some(client.sessions().to_vec()),
        client.access_scope().cloned(),
    );
    let request = ClientRequest::new(http, context);
    // A build can need another one first.
    Box::pin(get_inventory(state, request, separate_copies, current))
}

/// Everything that the library copies keep of an item.
fn inventory_fields() -> String {
    format!("{FIELDS},{CREDITS}")
}

/// Find out which items of the caller's servers are the same title, unless that
/// is known. Seasons and episodes are identified by their show, so a listing of
/// them is built after this. It would depend on what else was opened before
/// otherwise.
pub(super) async fn match_titles(state: &Services, request: &ClientRequest) {
    if request.context.sessions().len() < 2 || request.context.access_scope().is_none() {
        return;
    }
    // This is part of a build. It must not wait for itself.
    let fields = inventory_fields();
    let everything = [("recursive", "true"), ("Fields", &fields)];
    let pairs = request.http.url().query_pairs();
    if pairs.eq(everything.map(|(key, value)| (key.into(), value.into()))) {
        return;
    }
    let Some(basis) = Basis::of(state, request) else {
        return;
    };
    let viewer = request.context.viewer_key();
    if state.catalog_snapshots.matched().get(viewer) == Some(&basis) {
        return;
    }
    let everything = format!("{}?recursive=true", listing_path(state, "Items"));
    match inventory(state, request, &everything, false, true).await {
        Ok(_) => {
            let mut matched = state.catalog_snapshots.matched();
            matched.insert(viewer.to_owned(), basis);
        }
        Err(error) => {
            let error = diagnostic(&error);
            tracing::debug!(viewer, error, "Could not match all titles");
        }
    }
}
