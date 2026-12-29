//! Answer a listing from the copies instead of asking its backend.
use std::{collections::HashMap, sync::Arc};

use jellyswarrm_index::{
    access::{CopyKey, Source},
    Answer, Contents, Missing, Question, Resolved,
};
use jellyswarrm_media::{normalize_media_id, ItemId, PersonalData};

use super::{
    account::ANNOUNCED_WITHIN, blocking, copy::SourceCopy, shape, CopyState, Followed, Indexer,
};
use crate::{
    auth::service::AuthorizationSession,
    error::ApplicationError,
    media::storage::{Access, Indexed},
    protocol::url::{contains_id, query_list},
    servers::Server,
    services::Services,
};

/// A listing that the copies hold completely, for one account.
pub(crate) struct Found {
    account: Followed,
    resolved: Resolved,
    indexed: Indexed,
    /// What the copies for everybody with the same access held. A later change
    /// has a higher number. 0 if the account may open no library.
    pub(crate) version: u64,
}

impl Found {
    pub(crate) fn account(&self) -> &Followed {
        &self.account
    }

    pub(crate) fn indexed(&self) -> Indexed {
        self.indexed
    }

    pub(crate) fn identity(&self) -> impl std::fmt::Debug + '_ {
        self.resolved.identity()
    }

    /// The items as somebody gets them who never touched any.
    pub(crate) async fn for_everybody(self: &Arc<Self>) -> Result<Answer, ApplicationError> {
        let found = Arc::clone(self);
        blocking(move || found.resolved.select()).await
    }

    /// The items as the account gets them.
    pub(crate) async fn for_account(
        self: &Arc<Self>,
        state: &Services,
    ) -> Result<Answer, ApplicationError> {
        let answer = self.for_everybody().await?;
        if !answer.needs_user_data() {
            return Ok(answer);
        }
        let watched = self.account.watched(state).await?;
        blocking(move || answer.with_watched(&watched.items)).await
    }
}

impl Indexer {
    /// The listing `url` from `server` for `session`, if the copies hold all of
    /// it. Waits for a library that is being read, after a change of the access.
    /// `library` is the backend's ID of the parent.
    pub(crate) async fn find(
        &self,
        state: &Services,
        server: &Server,
        session: &AuthorizationSession,
        url: &url::Url,
        library: Option<&str>,
    ) -> Option<Found> {
        // Whether an account may see another one's library is up to the backend.
        let users = contains_id(url, "Users");
        let mut users = users.into_iter().chain(query_list(url, "UserId"));
        let own = [session.user_id.as_str(), &session.original_user_id].map(normalize_media_id);
        if users.any(|user| !own.contains(&normalize_media_id(&user))) {
            return None;
        }
        let question = Question::parse(url, library)?;
        let followed = self.account(session, server, true)?;
        if followed.backend.shape != shape(state, server).await {
            return None;
        }
        followed.find(Arc::new(question)).await
    }
}

/// What an account has of a show, season or album.
pub(crate) struct Held {
    /// `None` if only the backend can tell what was played of it.
    pub(crate) contents: Option<Contents>,
    /// What the account did with the item itself.
    pub(crate) state: Option<Arc<PersonalData>>,
}

impl Followed {
    /// `None` if the copies do not hold `item`, which is the backend's ID.
    pub(crate) async fn held(&self, state: &Services, item: &str) -> Option<Held> {
        let item = ItemId::new(item);
        let mut copies = self.copies()?.into_iter();
        let copy = copies.find(|copy| copy.data.lists(item))?;
        let watched = self.watched(state).await.ok()?;
        let held = blocking(move || {
            let state = |_, id| watched.items.get(&id).cloned();
            Held {
                contents: copy.data.contents([(item, 0)], state).remove(&0),
                state: watched.items.get(&item).cloned(),
            }
        });
        held.await.ok()
    }

    /// Whether `item`, which is the backend's ID, is in none of the libraries that
    /// are `allowed`, but in another one.
    pub(crate) fn is_only_outside(&self, item: &str, allowed: impl Fn(&str) -> bool) -> bool {
        let item = ItemId::new(item);
        let Some(view) = self.account.view() else {
            return false;
        };
        let mut is_outside = false;
        for key in view.shared() {
            let Source::Library(library) = &key.source else {
                continue;
            };
            let copy = self.backend.copy(&key);
            if copy.is_some_and(|copy| copy.data.lists(item)) {
                if allowed(library) {
                    return false;
                }
                is_outside = true;
            }
        }
        is_outside
    }

    /// What the account has of the `shows` and seasons, by the number that each
    /// has there.
    pub(crate) async fn contents(
        &self,
        state: &Services,
        shows: Vec<(ItemId, usize)>,
    ) -> Option<HashMap<usize, Contents>> {
        let mut copies = self.copies()?;
        copies.retain(|copy| shows.iter().any(|(show, _)| copy.data.lists(*show)));
        if copies.is_empty() {
            return None;
        }
        let watched = self.watched(state).await.ok()?;
        let contents = blocking(move || {
            let state = |_, id| watched.items.get(&id).cloned();
            let copies = copies.iter();
            copies
                .flat_map(|copy| copy.data.contents(shows.iter().copied(), state))
                .collect()
        });
        contents.await.ok()
    }

    /// The copies of the account's libraries that hold all it did itself.
    fn copies(&self) -> Option<Vec<Arc<SourceCopy>>> {
        let write = self.account.last_write();
        if !self.account.is_planned() || self.backend.is_behind(&self.account) {
            return None;
        }
        let view = self.account.view()?;
        let copies = view.all()?.filter_map(|key| self.backend.copy(key));
        Some(copies.filter(|copy| !copy.lacks(write)).collect())
    }

    async fn find(self, question: Arc<Question>) -> Option<Found> {
        let since = self.account.access_since();
        let until = tokio::time::Instant::now() + ANNOUNCED_WITHIN;
        let mut progress = self.backend.progress.subscribe();
        loop {
            progress.borrow_and_update();
            if self.is_gone() {
                return None;
            }
            if self.account.is_planned() && !self.backend.is_behind(&self.account) {
                let view = self.account.view()?;
                let write = self.account.last_write();
                let mut version = 0;
                let mut as_of = None;
                let lookup = |key: &CopyKey| {
                    let copies = self.backend.copies();
                    let copy = match copies.get(key) {
                        Some(CopyState::Ready(copy)) if !copy.lacks(write) => copy,
                        Some(CopyState::Reading) => return Err(Missing::Reading),
                        _ => return Err(Missing::Unavailable),
                    };
                    if key.source != Source::Own {
                        version = version.max(copy.version);
                    }
                    // Jellyfin announces changes together, so the latest answer
                    // tells us about every copy.
                    as_of = as_of.max(Some(copy.as_of()));
                    Ok(Arc::clone(&copy.data))
                };
                match question.resolve(&view, lookup) {
                    Ok(resolved) => {
                        let access = Access {
                            audience: resolved.audience(),
                            since,
                        };
                        return Some(Found {
                            account: self,
                            resolved,
                            indexed: Indexed {
                                as_of: as_of?,
                                access,
                            },
                            version,
                        });
                    }
                    Err(Missing::Unavailable) => return None,
                    Err(Missing::Reading) => {}
                }
            }
            // The backend can be busy with a library for long. It answers itself then.
            let changed = tokio::time::timeout_at(until, progress.changed());
            changed.await.ok()?.ok()?;
        }
    }
}
