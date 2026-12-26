//! Answer a listing from the copies instead of asking its backend.
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use jellyswarrm_index::{
    access::{CopyKey, Source},
    Answer, Missing, Question, Resolved,
};

use jellyswarrm_media::normalize_media_id;

use super::{blocking, shape, CopyState, Followed, Indexer};
use crate::{
    auth::service::AuthorizationSession,
    error::ApplicationError,
    media::storage::{Access, Indexed},
    protocol::url::{contains_id, query_list},
    servers::Server,
    services::Services,
};

/// How long a read waits for a copy that is on its way. After that it asks
/// the backend itself, rather than make a client wait for a whole library.
const PATIENCE: Duration = Duration::from_secs(30);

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
    /// it. `library` is the backend's ID of the parent.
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
        let backend = self.backend(server)?;
        let question = Question::parse(url, library)?;
        if backend.shape != shape(state, server).await {
            return None;
        }
        let account = backend.account(session);
        let followed = Followed { backend, account };
        tokio::time::timeout(PATIENCE, followed.find(Arc::new(question)))
            .await
            .ok()?
    }
}

impl Followed {
    async fn find(self, question: Arc<Question>) -> Option<Found> {
        let since = self.account.access_since();
        let mut progress = self.backend.progress.subscribe();
        loop {
            progress.borrow_and_update();
            if self.backend.retired.load(Ordering::Acquire) {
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
            progress.changed().await.ok()?;
        }
    }
}
