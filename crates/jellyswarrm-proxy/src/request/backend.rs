//! Which backend a request belongs to, and whether the caller may use it.
//!
//! A forbidden selection, an offline owner and a malformed request are three
//! different errors. None of them falls back to another backend.
use jellyswarrm_media::{ServerId, VirtualItemId};
use tracing::debug;

use crate::{
    auth::service::AuthorizationSession,
    error::ApplicationError,
    protocol::url::{
        decoded_path_segments, matches_case_insensitive, path_media_ids, query_media_ids,
        selected_media_source, USER_ID_QUERY_TAGS,
    },
    request::{caller::AuthorizedTarget, ClientRequest},
    servers::Server,
    services::Services,
    translation::{MIXED_COLLECTION, MIXED_PLAYLIST, NO_ACCOUNT_ON_SERVER},
};

pub(crate) struct Selected {
    pub(crate) server: Server,
    pub(crate) session: Option<AuthorizationSession>,
    /// The request names this backend's media. Otherwise it is only the default.
    pub(crate) named: bool,
}

impl ClientRequest {
    /// The backend for this request, ready to send to.
    pub(crate) async fn resolve_target(
        &self,
        state: &Services,
    ) -> Result<AuthorizedTarget, ApplicationError> {
        let selected = self.select_backend(state).await?;
        self.authorize_target(state, selected.server, selected.session)
            .await
    }

    /// The owner of what the request names, else the caller's first backend.
    pub(crate) async fn select_backend(
        &self,
        state: &Services,
    ) -> Result<Selected, ApplicationError> {
        let owner = self.named_owner(state).await?;
        let named = owner.is_some();
        let sessions = self.context.sessions();
        let (server, session) = if self.context.access_scope().is_some() || !sessions.is_empty() {
            // A signed-in caller only reaches backends they have a session on.
            let found = match &owner {
                Some(owner) => self.context.session_on(owner.id),
                None => sessions.first(),
            };
            let (session, server) = found.ok_or(ApplicationError::Unavailable)?;
            (server.clone(), Some(session.clone()))
        } else {
            let server = match owner {
                Some(owner) => Some(owner),
                None => state.server_storage.get_best_server().await?,
            };
            (server.ok_or(ApplicationError::Unavailable)?, None)
        };
        debug!(server_id = %server.id, named, signed_in = session.is_some(), "Selected backend");
        Ok(Selected {
            server,
            session,
            named,
        })
    }

    /// The version of an item decides, then the URL, then the JSON body.
    async fn named_owner(&self, state: &Services) -> Result<Option<Server>, ApplicationError> {
        let url = self.http.url();
        let mut ids = path_media_ids(url);
        let in_path = ids.len();
        ids.extend(query_media_ids(url));
        self.check_access(state, &ids).await?;
        if let Some(version) = selected_media_source(url)? {
            let owner = self.version_owner(state, &ids[..in_path], &version).await?;
            if owner.is_some() {
                return Ok(owner);
            }
        }
        let mut first = None;
        for id in ids {
            let Some(owner) = self.owner(state, &id.into()).await? else {
                continue;
            };
            // An offline one decides, else the answer would silently lack its items.
            if self.context.session_on(owner.id).is_none() {
                return Ok(Some(owner));
            }
            first = first.or(Some(owner));
        }
        match first {
            Some(owner) => Ok(Some(owner)),
            None => self.body_owner(state).await,
        }
    }

    /// The backend that has an item. A merged item has one on each: take the best
    /// copy the caller can use now, or the best one if they can use none.
    async fn owner(
        &self,
        state: &Services,
        id: &VirtualItemId,
    ) -> Result<Option<Server>, ApplicationError> {
        let scope = self.context.access_scope();
        let copies = state.virtual_library_service.copies(id, scope).await?;
        let mut best = None;
        for copy in copies.iter().filter(|copy| self.allows(copy.server.id)) {
            let usable = match scope {
                Some(_) => self.context.session_on(copy.server.id).is_some(),
                None => state.server_storage.is_online(copy.server.id).await,
            };
            let better = best.is_none_or(|(best_usable, best)| {
                let by_use = usable.cmp(&best_usable);
                by_use.then_with(|| copy.compare_route(best)).is_gt()
            });
            if better {
                best = Some((usable, copy));
            }
        }
        Ok(best.map(|(_, copy)| copy.server.clone()))
    }

    async fn version_owner(
        &self,
        state: &Services,
        path: &[String],
        version: &VirtualItemId,
    ) -> Result<Option<Server>, ApplicationError> {
        let media = &state.media_storage;
        for id in path {
            let Some(group) = media.get_media_version_group(&id.as_str().into()).await? else {
                continue;
            };
            let copy = media.get_media_version_source_route(group.id, version);
            let copy = copy.await?.ok_or(ApplicationError::InvalidInput(
                "media source does not belong to the merged item",
            ))?;
            if !self.allows(copy.server_id) {
                return Err(ApplicationError::AccessDenied);
            }
            return Ok(state
                .server_storage
                .get_server_by_id(copy.server_id)
                .await?);
        }
        self.owner(state, version).await
    }

    /// The backend with most of the items and play sessions the body names.
    async fn body_owner(&self, state: &Services) -> Result<Option<Server>, ApplicationError> {
        let Some(body) = &self.body else {
            return Ok(None);
        };
        let mut owners = Vec::new();
        for id in &body.media_ids {
            owners.extend(self.owner(state, id).await?);
        }
        if let Some(user) = self.context.user() {
            let registry = &state.playback_registry;
            for id in &body.session_ids {
                let Some(session) = registry.get_session_for_user(id, &user.id).await else {
                    continue;
                };
                let server = session.server_id;
                match state.server_storage.get_server_by_id(server).await? {
                    Some(server) => owners.extend(self.allows(server.id).then_some(server)),
                    None => registry.remove_sessions_for_server(server).await,
                }
            }
        }
        let mut votes: Vec<(Server, usize)> = Vec::new();
        for owner in owners {
            match votes.iter_mut().find(|(server, _)| server.id == owner.id) {
                Some((_, count)) => *count += 1,
                None => votes.push((owner, 1)),
            }
        }
        // `max_by_key` takes the last of equals. The first one named should win.
        let most = votes.into_iter().rev().max_by_key(|(_, count)| *count);
        Ok(most.map(|(server, _)| server))
    }

    fn allows(&self, server: ServerId) -> bool {
        let scope = self.context.access_scope();
        scope.is_none_or(|scope| scope.allows(server))
    }

    /// Refuse media, in the URL or the body, that only exists on backends the
    /// caller is not mapped to. A mapped backend counts while it is offline too.
    async fn check_access(
        &self,
        state: &Services,
        in_url: &[String],
    ) -> Result<(), ApplicationError> {
        let Some(scope) = self.context.access_scope() else {
            return Ok(());
        };
        let viewer = Some(scope.user_id());
        let in_url = in_url.iter().map(|id| id.as_str().into());
        let in_body = self.body.iter().flat_map(|body| body.media_ids.clone());
        for id in in_url.chain(in_body) {
            let copies = state.media_storage.copies(&id, viewer).await?;
            if !copies.is_empty() && !copies.iter().any(|copy| self.allows(copy.server.id)) {
                return Err(ApplicationError::AccessDenied);
            }
        }
        Ok(())
    }

    /// [`Self::check_access`] for a request that several backends answer. At least
    /// one has to be usable.
    pub(crate) async fn validate_access(
        &self,
        state: &Services,
        url: &url::Url,
    ) -> Result<(), ApplicationError> {
        let mut ids = path_media_ids(url);
        ids.extend(query_media_ids(url));
        self.check_access(state, &ids).await?;
        match (self.context.access_scope(), self.context.sessions()) {
            (Some(scope), []) if scope.server_ids().is_empty() => {
                Err(ApplicationError::InvalidInput("empty authorization scope"))
            }
            (Some(_), []) => Err(ApplicationError::Unavailable),
            _ => Ok(()),
        }
    }

    /// Check that the request's playlist or collection lives on the chosen
    /// backend, then swap the caller's credentials for the backend session's.
    pub(crate) async fn authorize_target(
        &self,
        state: &Services,
        server: Server,
        session: Option<AuthorizationSession>,
    ) -> Result<AuthorizedTarget, ApplicationError> {
        self.validate_container(state, &server, session.as_ref())
            .await?;
        self.context.authorize(server, session)
    }

    /// Playlists and collections live on exactly one backend. Every container,
    /// member and recipient ID has to map onto it, otherwise the backend would
    /// silently drop or misread part of the request.
    async fn validate_container(
        &self,
        state: &Services,
        server: &Server,
        session: Option<&AuthorizationSession>,
    ) -> Result<(), ApplicationError> {
        let url = self.http.url();
        let segments = decoded_path_segments(url.path());
        let has = |name: &str| segments.iter().any(|part| part.eq_ignore_ascii_case(name));
        let mixed = if has("Playlists") {
            ApplicationError::Unsupported(MIXED_PLAYLIST)
        } else if has("Collections") {
            ApplicationError::Unsupported(MIXED_COLLECTION)
        } else {
            return Ok(());
        };
        // `path_media_ids` only finds UUIDs. Take the container's and recipient's
        // IDs whatever they look like, so malformed ones cannot bypass the check.
        let after = |names: &'static [&'static str]| {
            segments
                .windows(2)
                .filter(|pair| matches_case_insensitive(&pair[0], names))
                .map(|pair| pair[1].clone())
        };
        let media = after(&["Playlists", "Collections"])
            .chain(path_media_ids(url))
            .chain(query_media_ids(url))
            .map(VirtualItemId::from)
            .chain(self.body.iter().flat_map(|body| body.media_ids.clone()));
        let scope = self.context.access_scope();
        for id in media {
            let libraries = &state.virtual_library_service;
            if libraries.copy_on(server.id, &id, scope).await?.is_none() {
                return Err(mixed);
            }
        }
        let recipients = url
            .query_pairs()
            .filter(|(key, _)| matches_case_insensitive(key, USER_ID_QUERY_TAGS))
            .map(|(_, user)| user.into_owned())
            .chain(after(&["Users"]).next());
        for user in recipients {
            let account = state.translation.backend_user(&user, session, server.id);
            if account.await?.is_none() {
                return Err(ApplicationError::Unsupported(NO_ACCOUNT_ON_SERVER));
            }
        }
        Ok(())
    }

    /// The request as `target` understands it.
    pub(crate) async fn build_for(
        &self,
        state: &Services,
        target: &AuthorizedTarget,
    ) -> Result<reqwest::Request, ApplicationError> {
        state.translation.to_backend(target, &self.http).await
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;
    use crate::{
        config::AppConfig,
        request::caller::RequestContext,
        test_support::{catalog::outage_request, memory_pool, session_on, MediaFixture},
    };

    fn anonymous(path: &str) -> ClientRequest {
        let url = format!("http://proxy.example{path}");
        let http = reqwest::Request::new(http::Method::GET, url.parse().unwrap());
        let context = RequestContext::new(&http, None, None, None, None);
        ClientRequest::new(http, context)
    }

    #[tokio::test]
    async fn storage_failure_is_not_an_invalid_selection_or_a_missing_mapping() {
        let pool = memory_pool().await;
        let state = MediaFixture::new(pool.clone(), AppConfig::default());
        let request = anonymous("/Items/0123456789abcdef0123456789abcdef");
        assert!(request.named_owner(&state).await.unwrap().is_none());
        pool.close().await;

        // Known misses are cached; an ID not looked up before needs the database.
        let request = anonymous("/Items/fedcba9876543210fedcba9876543210");
        let error = request.select_backend(&state).await.err().unwrap();
        assert!(matches!(
            error,
            ApplicationError::Storage(sqlx::Error::PoolClosed)
        ));
        assert!(error.source().unwrap().is::<sqlx::Error>());
    }

    #[tokio::test]
    async fn conflicting_versions_are_invalid() {
        let state = MediaFixture::in_memory().await;
        let request = anonymous("/Items?MediaSourceId=one&MediaSourceId=two");
        let error = request.select_backend(&state).await.err().unwrap();
        assert!(matches!(error, ApplicationError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn requests_belong_to_the_server_of_what_they_name() {
        let state = MediaFixture::in_memory().await;
        let first = state.add_server("First", "http://first.example", 200).await;
        let second = state.add_server("Second", "http://second.example", 100);
        let second = second.await;
        let sessions = [session_on(&first), session_on(&second)];
        let item = state.add_item("item", &first).await;
        let source = state.add_item("source", &second).await;
        let libraries = &state.virtual_library_service;
        let empty = libraries.create_group("Empty library").await.unwrap();
        for (path, owner) in [
            (
                format!("/Playlists/{source}/Items?UserId=user"),
                Some(&second),
            ),
            // The version decides before the item.
            (
                format!("/Videos/{item}/stream?MediaSourceId={source}"),
                Some(&second),
            ),
            (format!("/Items?Ids={item},{source}"), Some(&first)),
            (format!("/Items?ParentId={}", empty.virtual_id), None),
            ("/System/Info".into(), None),
        ] {
            let request = outage_request(&path, &sessions, 2);
            let selected = request.select_backend(&state).await.unwrap();
            assert_eq!(selected.named, owner.is_some(), "{path}");
            assert_eq!(selected.server.id, owner.unwrap_or(&first).id, "{path}");
        }
    }

    #[tokio::test]
    async fn merged_items_use_the_best_copy_the_caller_can_reach() {
        let state = MediaFixture::in_memory().await;
        let slow = state.add_server("Slow", "http://slow.example", 100).await;
        let fast = state.add_server("Fast", "http://fast.example", 200).await;
        let copies = [
            state.add_item("item", &slow).await,
            state.add_item("item", &fast).await,
        ];
        let merged = [(&*copies[0], &slow), (&*copies[1], &fast)];
        let path = format!("/Items/{}", state.merge(&merged).await);
        let sessions = [session_on(&slow), session_on(&fast)];
        let owner = async |sessions: &[_], usable| {
            let request = outage_request(&path, sessions, usable);
            let target = request.resolve_target(&state).await;
            target.map(|target| target.server().id)
        };
        assert_eq!(owner(&sessions, 2).await.unwrap(), fast.id);
        // Mapped to both, but only `slow` is online.
        assert_eq!(owner(&sessions, 1).await.unwrap(), slow.id);
        // Not mapped to `fast` at all.
        assert_eq!(owner(&sessions[..1], 1).await.unwrap(), slow.id);
        let error = owner(&sessions, 0).await.unwrap_err();
        assert!(matches!(error, ApplicationError::Unavailable));

        // Neither does the only copy fall back to another server.
        let request = outage_request(&format!("/Items/{}", copies[1]), &sessions, 1);
        let error = request.resolve_target(&state).await.err();
        assert!(matches!(error, Some(ApplicationError::Unavailable)));
        let request = outage_request(&format!("/Items/{}", copies[1]), &sessions[..1], 1);
        let error = request.resolve_target(&state).await.err();
        assert!(matches!(error, Some(ApplicationError::AccessDenied)));
    }
}
