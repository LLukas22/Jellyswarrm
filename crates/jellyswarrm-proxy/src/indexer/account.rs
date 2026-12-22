//! One backend account: who uses it, what it may see and what it has watched.
//!
//! The watched state is the only part of a library that differs between
//! accounts with the same access. It is loaded once somebody uses the account,
//! and kept current by the changes its own connection announces.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, PoisonError, RwLock,
    },
    time::{Duration, Instant},
};

use http::StatusCode;
use jellyswarrm_media::UserData;
use tokio::sync::watch;

use super::{
    lock, next_revision,
    plan::View,
    scan::{Pages, Scan},
    socket::Event,
    ItemId,
};
use crate::{
    auth::service::AuthorizationSession, error::ApplicationError, servers::Server,
    services::Services,
};

/// How long after its last use an account counts as active. Its watched state
/// is followed until then.
pub(super) const ACTIVE_FOR: Duration = Duration::from_secs(3600);
/// Jellyfin announces a change of the watched state within half a second.
const ANNOUNCED_WITHIN: Duration = Duration::from_secs(3);

/// Watched state by item. Items without any are left out.
pub(super) type Watched = HashMap<ItemId, UserData>;

/// What of an account can change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Topic {
    /// The items in its libraries.
    Items,
    /// The people, genres and so on that these mention.
    Directories,
    /// The list of its libraries.
    Libraries,
    /// What it may see at all. Older listings can show too much.
    Access,
    /// Its watched state, favorites and ratings.
    UserData,
    /// Only favorites and ratings, which people and artists have, too.
    Ratings,
}

impl Topic {
    pub(crate) const ALL: [Self; 6] = [
        Self::Items,
        Self::Directories,
        Self::Libraries,
        Self::Access,
        Self::UserData,
        Self::Ratings,
    ];
}

pub(super) struct Account {
    /// The backend's ID of the account.
    pub(super) id: String,
    session: RwLock<AuthorizationSession>,
    used: Mutex<Option<Instant>>,
    /// What it may see. `None` if that is not known.
    view: RwLock<Option<Arc<View>>>,
    /// The last view that was known.
    known_view: Mutex<Option<Arc<View>>>,
    /// `view` is up to date, also if there is none.
    planned: AtomicBool,
    /// By [`Topic`].
    revisions: [AtomicU64; Topic::ALL.len()],
    /// The number of its latest change to the library, see [`super::sync`].
    write: AtomicU64,
    connected: watch::Sender<bool>,
    /// The backend refused the session. Another login may bring a new one.
    rejected: AtomicBool,
    watched: tokio::sync::Mutex<Option<Loaded>>,
    /// A client changed the watched state, and Jellyfin has yet to announce it.
    expecting: watch::Sender<bool>,
}

struct Loaded {
    items: Arc<Watched>,
    at: Instant,
    /// A change may have been missed.
    stale: bool,
}

impl Account {
    pub(super) fn new(session: AuthorizationSession, used: Option<Instant>) -> Self {
        Self {
            id: session.original_user_id.clone(),
            session: RwLock::new(session),
            used: Mutex::new(used),
            view: RwLock::default(),
            known_view: Mutex::default(),
            planned: AtomicBool::default(),
            revisions: Default::default(),
            write: AtomicU64::default(),
            connected: watch::channel(false).0,
            rejected: AtomicBool::default(),
            watched: tokio::sync::Mutex::default(),
            expecting: watch::channel(false).0,
        }
    }

    pub(super) fn session(&self) -> AuthorizationSession {
        let session = self.session.read();
        session.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Use `session` from now on.
    pub(super) fn sign_in(&self, session: AuthorizationSession) {
        *self.session.write().unwrap_or_else(PoisonError::into_inner) = session;
        self.rejected.store(false, Ordering::Release);
    }

    pub(super) fn is_rejected(&self) -> bool {
        self.rejected.load(Ordering::Acquire)
    }

    /// Note a failed request, which can mean that the session has ended.
    pub(super) fn note_failure(&self, error: &ApplicationError) {
        if matches!(
            error,
            ApplicationError::UpstreamStatus(StatusCode::UNAUTHORIZED)
        ) {
            self.rejected.store(true, Ordering::Release);
        }
    }

    /// Note a use by a client. Returns whether the account was idle.
    pub(super) fn touch(&self) -> bool {
        let mut used = lock(&self.used);
        let idle = used.is_none_or(|used| used.elapsed() >= ACTIVE_FOR);
        *used = Some(Instant::now());
        idle
    }

    pub(super) fn last_used(&self) -> Option<Instant> {
        *lock(&self.used)
    }

    pub(super) fn is_active(&self) -> bool {
        self.last_used()
            .is_some_and(|used| used.elapsed() < ACTIVE_FOR)
    }

    pub(super) fn view(&self) -> Option<Arc<View>> {
        let view = self.view.read().unwrap_or_else(PoisonError::into_inner);
        view.clone()
    }

    /// Take what a new plan found out. Listings follow if it is something else.
    pub(super) fn set_view(&self, view: Option<Arc<View>>) {
        if let Some(view) = &view {
            let known = lock(&self.known_view).replace(Arc::clone(view));
            if known.is_some_and(|known| !known.has_same_access(view)) {
                self.changed(Topic::Access);
            }
        }
        let mut current = self.view.write().unwrap_or_else(PoisonError::into_inner);
        let changed = *current != view;
        *current = view;
        drop(current);
        self.planned.store(true, Ordering::Release);
        if changed {
            for topic in [Topic::Libraries, Topic::Items, Topic::Directories] {
                self.changed(topic);
            }
        }
    }

    pub(super) fn is_planned(&self) -> bool {
        self.planned.load(Ordering::Acquire)
    }

    /// Do not use the view until the next plan confirmed it.
    pub(super) fn await_plan(&self) {
        self.planned.store(false, Ordering::Release);
    }

    pub(super) fn is_connected(&self) -> bool {
        *self.connected.borrow()
    }

    /// Wait for the first connection, but not long: the backend may be behind
    /// a proxy that does not pass WebSockets on. Returns whether there is one.
    pub(super) async fn await_connection(&self) -> bool {
        let mut connected = self.connected.subscribe();
        let connected = connected.wait_for(|connected| *connected);
        let connected = tokio::time::timeout(ANNOUNCED_WITHIN, connected).await;
        matches!(connected, Ok(Ok(_)))
    }

    pub(super) fn wrote(&self, write: u64) {
        self.write.store(write, Ordering::Release);
    }

    pub(super) fn last_write(&self) -> u64 {
        self.write.load(Ordering::Acquire)
    }

    pub(super) fn changed(&self, topic: Topic) {
        self.revisions[topic as usize].store(next_revision(), Ordering::Release);
    }

    pub(super) fn revision(&self, topic: Topic) -> u64 {
        self.revisions[topic as usize].load(Ordering::Acquire)
    }

    /// Take in what the account's connection reports. Returns whether its
    /// watched state changed.
    pub(super) async fn hear(&self, event: &Event) -> bool {
        match event {
            // What happened before the connection was not announced.
            Event::Connected | Event::Disconnected => {
                self.mark_stale().await;
                self.connected
                    .send_replace(matches!(event, Event::Connected));
            }
            Event::UserData(changes) => {
                self.apply(changes).await;
                self.expecting.send_replace(false);
                return true;
            }
            Event::Library(_) | Event::Permissions => {}
        }
        false
    }

    async fn apply(&self, changes: &[UserData]) {
        // Unless the state is known, there is no telling what changed.
        let mut rated = true;
        // Taking the lock waits for a running load, which may have read the
        // state from before this change.
        if let Some(loaded) = &mut *self.watched.lock().await {
            loaded.stale |= changes.is_empty();
            rated = loaded.stale;
            let items = Arc::make_mut(&mut loaded.items);
            for change in changes {
                let Some(id) = change.item_id.as_deref().map(ItemId::new) else {
                    loaded.stale = true;
                    rated = true;
                    continue;
                };
                let before = if is_blank(change) {
                    items.remove(&id)
                } else {
                    items.insert(id, change.clone())
                };
                rated |= ratings(before.as_ref()) != ratings(Some(change));
            }
        }
        self.changed(Topic::UserData);
        if rated {
            self.changed(Topic::Ratings);
        }
    }

    pub(super) async fn mark_stale(&self) {
        if let Some(loaded) = &mut *self.watched.lock().await {
            loaded.stale = true;
        }
    }

    /// A client changed the watched state through the proxy. Readers wait
    /// until the announcement of that change was taken in.
    pub(super) async fn expect_change(&self) {
        if self.is_connected() {
            self.expecting.send_replace(true);
        } else {
            self.mark_stale().await;
        }
    }

    /// The account's current watched state, loaded if it is not known.
    /// Without a connection it is loaded again after `fresh_for`.
    pub(super) async fn watched(
        &self,
        state: &Services,
        server: &Server,
        fresh_for: Duration,
    ) -> Result<Arc<Watched>, ApplicationError> {
        let mut expecting = self.expecting.subscribe();
        let announced = expecting.wait_for(|expecting| !expecting);
        let missed = !matches!(
            tokio::time::timeout(ANNOUNCED_WITHIN, announced).await,
            Ok(Ok(_))
        );
        if missed {
            self.expecting.send_replace(false);
        }
        let mut watched = self.watched.lock().await;
        if let Some(loaded) = &*watched {
            let current = self.is_connected() || loaded.at.elapsed() < fresh_for;
            if current && !loaded.stale && !missed {
                return Ok(Arc::clone(&loaded.items));
            }
        }
        let at = Instant::now();
        let items = Arc::new(self.load(state, server).await?);
        let changed = watched.as_ref().is_some_and(|loaded| loaded.items != items);
        *watched = Some(Loaded {
            items: Arc::clone(&items),
            at,
            stale: false,
        });
        if changed {
            self.changed(Topic::UserData);
            self.changed(Topic::Ratings);
        }
        Ok(items)
    }

    /// Ask only for items with a state. Few of a large library have one.
    async fn load(&self, state: &Services, server: &Server) -> Result<Watched, ApplicationError> {
        let session = self.session();
        let mut watched = Watched::new();
        // Jellyfin only lists people when asked for them.
        let queries = [
            ("IsNotFolder,IsPlayed", None),
            ("IsNotFolder,IsResumable", None),
            ("IsFavorite", None),
            (
                "IsFavorite",
                Some(("IncludeItemTypes", "Person,MusicArtist")),
            ),
        ];
        for (filter, kinds) in queries {
            let mut query = vec![
                ("Recursive", "true"),
                ("Filters", filter),
                ("SortBy", "SortName"),
                ("CollapseBoxSetItems", "false"),
                ("EnableImages", "false"),
                ("EnableUserData", "true"),
            ];
            query.extend(kinds);
            let request = super::get(&session, server, "Items", &query);
            let scan = Scan {
                state,
                server,
                request,
                token: None,
                pages: Pages::Raw,
            };
            let states = |page: jellyswarrm_media::ItemsResponseVariants| {
                let items = page.into_items().into_iter();
                Ok(items.map(|item| item.user_data).collect::<Vec<_>>())
            };
            scan.run(states, |ids, states| {
                let items = ids.iter().map(|item| ItemId::new(&item.id)).zip(states);
                watched.extend(items.filter_map(|(id, state)| Some((id, state?))));
            })
            .await?;
        }
        tracing::debug!(server = %server.name, items = watched.len(), "Loaded an account's watched state");
        Ok(watched)
    }
}

fn ratings(state: Option<&UserData>) -> (bool, Option<bool>, Option<f64>) {
    state.map_or((false, None, None), |state| {
        (state.is_favorite, state.likes, state.rating)
    })
}

fn is_blank(state: &UserData) -> bool {
    !state.played
        && !state.is_favorite
        && state.playback_position_ticks == 0
        && state.play_count == 0
        && state.likes.is_none()
        && state.rating.is_none()
}
