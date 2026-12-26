//! Build the listings of everyone who is around before they ask for them.
//!
//! This runs the requests that clients start with, but only from what
//! [`crate::indexer`] holds. Apart from the list of a viewer's libraries it
//! asks the backends for nothing.
use std::{
    cmp::Reverse,
    collections::HashMap,
    time::{Duration, Instant},
};

use jellyswarrm_index::FIELDS;
use jellyswarrm_media::ServerId;

use crate::{
    auth::service::{AuthorizationSession, LocalUser},
    domain::user_id::UserId,
    error::{diagnostic, ApplicationError},
    index::{get_catalog, read::get_listing, snapshots::SHARED_TOKEN, CatalogResponse},
    indexer::{wait, Followed, Topic},
    libraries::service::VirtualLibraryAccessScope,
    persistence::epochs::MATCHES,
    protocol::caller::JellyfinAuthorization,
    request::{caller::RequestContext, ClientRequest},
    servers::Server,
    services::Services,
};

/// Changes often come in groups.
const SETTLE: Duration = wait(2);
/// How long after a viewer's last request to keep their listings ready. Later
/// changes wait until they come back, and are taken in by what they open.
pub(super) const READY_FOR: Duration = Duration::from_secs(10 * 60);

/// Finds out which copies are the same title.
const EVERYTHING: &str = "Items?Recursive=true";
/// What clients search and browse in all libraries. Directories need their
/// own requests, because credits do not tell who may see a person.
const GLOBAL: &[&str] = &[
    EVERYTHING,
    "Items?Recursive=true&MediaTypes=Video&ExcludeItemTypes=Movie,Episode,TvChannel",
    "Persons?ExcludePersonTypes=Artist,AlbumArtist",
    "Artists?",
    "Artists/AlbumArtists?",
    "Genres?",
    "Years?",
    "Studios?",
];

/// What a viewer's listings were built from. What the viewer watched is added
/// when they look.
const SHAPING: [Topic; 4] = [
    Topic::Items,
    Topic::Directories,
    Topic::Libraries,
    Topic::Access,
];

#[derive(PartialEq)]
struct Basis {
    /// Empty if they were not all built, or could have been dropped since.
    accounts: Vec<(ServerId, [u64; SHAPING.len()])>,
    inventory: u64,
    /// The state of [`MATCHES`] that they show.
    matches: u64,
}

pub(crate) async fn run(state: Services) {
    if !state.catalog_snapshots.caching_enabled() {
        return;
    }
    let mut changes = state.indexer.changes();
    let mut prepared = HashMap::new();
    while changes.changed().await.is_ok() {
        tokio::time::sleep(SETTLE).await;
        changes.borrow_and_update();
        let began = Instant::now();
        if let Err(error) = pass(&state, &mut prepared).await {
            let error = &error as &dyn std::error::Error;
            tracing::warn!(error, "Could not list whose catalog to prepare");
        }
        // Leave at least half of the time to everything else.
        tokio::time::sleep(began.elapsed()).await;
    }
}

/// Prepare the listings of everyone who is around and for whom something
/// changed, for as long as there is room. Who was here last comes first.
async fn pass(state: &Services, prepared: &mut HashMap<UserId, Basis>) -> Result<(), sqlx::Error> {
    state.catalog_snapshots.purge_expired();
    let viewers = state.indexer.recent_viewers(READY_FOR);
    let left = prepared.iter_mut();
    let left = left.filter(|(id, _)| !viewers.contains_key(id));
    left.for_each(|(_, basis)| basis.accounts.clear());
    let mut around = Vec::new();
    for (id, used) in viewers {
        let mut sessions = Vec::new();
        let mut accounts = Vec::new();
        for (session, server) in state.user_authorization.sessions(&id, None).await? {
            if !state.server_storage.is_online(server.id).await {
                continue;
            }
            let account = state.indexer.account(&session, &server, false);
            accounts.extend(account.map(|account| (server.id, account)));
            sessions.push((session, server));
        }
        if !accounts.is_empty()
            && accounts.len() == sessions.len()
            && accounts.iter().all(|(_, account)| account.has_items())
        {
            around.push((used, id, sessions, accounts));
        }
    }
    around.sort_unstable_by_key(|(used, ..)| Reverse(*used));
    for (_, id, sessions, accounts) in around {
        let revisions = |(server, account): &(ServerId, Followed)| {
            (*server, SHAPING.map(|topic| account.revision(topic)))
        };
        let heard = accounts.iter().map(|(_, account)| account);
        let mut basis = Basis {
            accounts: accounts.iter().map(revisions).collect(),
            inventory: state.catalog_snapshots.observe(&id, heard).inventory,
            matches: MATCHES.current(),
        };
        let before = prepared.get(&id);
        if before == Some(&basis) {
            continue;
        }
        let shown = before.map(|before| before.matches);
        let Some(user) = state.user_authorization.get_user_by_id(&id).await? else {
            continue;
        };
        let servers = state.user_authorization.get_mapped_servers(&user.id);
        let servers = servers.await?.into_iter().map(|server| server.id);
        let viewer = Viewer {
            scope: VirtualLibraryAccessScope::new(&user.id, servers),
            state,
            user: &user,
            sessions,
        };
        let began = Instant::now();
        basis.matches = viewer.prepare(shown).await;
        tracing::debug!(
            user = %user.id,
            elapsed_ms = began.elapsed().as_millis(),
            "Prepared a viewer's catalog"
        );
        let crowded = state.catalog_snapshots.was_crowded();
        if crowded {
            basis.accounts.clear();
        }
        prepared.insert(user.id, basis);
        if crowded {
            tracing::debug!("The catalog cache is full. Other listings are built when asked for");
            break;
        }
    }
    Ok(())
}

/// Build the listing of everything that the caller can see, unless a server
/// would have to be asked for it.
pub(super) async fn everything(state: &Services, request: &ClientRequest) -> bool {
    let context = &request.context;
    let (Some(user), Some(scope)) = (context.user(), context.access_scope()) else {
        return false;
    };
    let sessions = context.sessions();
    let mut accounts = sessions
        .iter()
        .map(|(session, server)| state.indexer.account(session, server, false));
    if !state.catalog_snapshots.caching_enabled()
        || sessions.is_empty()
        || !accounts.all(|account| account.is_some_and(|account| account.has_items()))
    {
        return false;
    }
    let viewer = Viewer {
        state,
        user,
        scope: scope.clone(),
        sessions: sessions.to_vec(),
    };
    viewer.prepare_global(EVERYTHING).await
}

struct Viewer<'a> {
    state: &'a Services,
    user: &'a LocalUser,
    scope: VirtualLibraryAccessScope,
    sessions: Vec<(AuthorizationSession, Server)>,
}

impl Viewer<'_> {
    /// Build all listings. The present ones show the matches `shown`, if any.
    /// Returns those that they show now.
    async fn prepare(&self, shown: Option<u64>) -> u64 {
        self.prepare_global(EVERYTHING).await;
        let matches = MATCHES.current();
        if shown != Some(matches) {
            self.state.catalog_snapshots.rematched(&self.user.id);
        }
        for path in GLOBAL {
            self.prepare_global(path).await;
        }
        let views = self.request(&format!("UserViews?userId={}", self.user.id));
        let views = get_catalog(self.state, views).await;
        let views = views.and_then(CatalogResponse::into_json);
        let Some(views) = self.log("UserViews", views) else {
            return matches;
        };
        for library in views["Items"].as_array().into_iter().flatten() {
            // Others, such as Live TV, are not libraries.
            let folder = library["Type"] == "CollectionFolder";
            let Some(id) = library["Id"].as_str().filter(|_| folder) else {
                continue;
            };
            let path = format!("Items?ParentId={id}&Recursive=true&{}", self.options());
            let listing = get_catalog(self.state, self.request(&path)).await;
            self.log("Items?ParentId", listing);
        }
        matches
    }

    /// One result is enough: a counted query indexes all of them.
    fn options(&self) -> String {
        format!("userId={}&Fields={FIELDS}&Limit=1", self.user.id)
    }

    async fn prepare_global(&self, path: &str) -> bool {
        let request = self.request(&format!("{path}&{}", self.options()));
        let query = request.catalog_query();
        let media = path.starts_with("Items?");
        let listing = get_listing(self.state, request, query, media).await;
        self.log(path, listing).is_some()
    }

    /// Like one of the viewer's clients would send it. Its listings are the
    /// ones that clients share.
    fn request(&self, path: &str) -> ClientRequest {
        let prefix = self.state.url_prefix();
        let prefix = prefix.map(|prefix| format!("/{prefix}"));
        let url = format!("http://localhost{}/{path}", prefix.unwrap_or_default());
        let url = url.parse().expect("the paths above are valid");
        let request = reqwest::Request::new(reqwest::Method::GET, url);
        let context = RequestContext::new(
            &request,
            Some(JellyfinAuthorization::XEmbyToken(SHARED_TOKEN.into())),
            Some(self.user.clone()),
            Some(self.sessions.clone()),
            Some(self.scope.clone()),
        );
        ClientRequest::new(request, context)
    }

    /// A listing that could not be prepared is built when a client asks.
    fn log<T>(&self, listing: &str, result: Result<T, ApplicationError>) -> Option<T> {
        result
            .inspect_err(|error| {
                let (user, error) = (&self.user.id, diagnostic(error));
                tracing::debug!(%user, listing, error, "Could not prepare a listing");
            })
            .ok()
    }
}
