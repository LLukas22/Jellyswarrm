//! Playback reports and transcoder cancellation. Both belong to the one backend
//! that plays the item: any other would update the wrong copy's playback state,
//! so they never fall back to another one.
use jellyswarrm_media::{ServerId, VirtualItemId};
use serde_json::Value;
use tracing::{debug, warn};

use crate::{
    auth::service::AuthorizationSession,
    error::ApplicationError,
    handlers::playback::{preference::EpisodeSeries, target::PlaybackIntent},
    media::storage::{MappedMember, MediaStorageService},
    playback::{
        PlaybackRegistry, PlaybackSession, PlaybackSessionAction, RevisionedPlaybackSession,
    },
    protocol::{
        body::{fields, set_json_body},
        url::{play_session_id, query_values},
    },
    request::{
        body::ReportBody,
        caller::{AuthorizedTarget, RequestContext},
        ClientRequest,
    },
    services::Services,
};

/// `POST /Sessions/Playing[/Progress|/Stopped]`, and what to remember once its
/// backend accepted it.
pub(crate) struct PlaybackReport {
    action: PlaybackSessionAction,
    member: VirtualItemId,
    source: Option<VirtualItemId>,
    pub(crate) resume_ticks: Option<i64>,
    session_change: Option<SessionChange>,
}

impl PlaybackReport {
    /// Find the report's backend and address the report to the copy it plays.
    /// Commits nothing, but records a bandwidth sample.
    pub(crate) async fn prepare(
        state: &Services,
        request: &mut ClientRequest,
        action: PlaybackSessionAction,
    ) -> Result<(AuthorizedTarget, Self), ApplicationError> {
        let context = &request.context;
        let user = context
            .user()
            .ok_or(ApplicationError::Unauthenticated("playback report"))?;
        let body = report_body(request)
            .ok_or(ApplicationError::InvalidInput("missing playback report"))?;
        let registry = &state.playback_registry;
        let playing = match &body.play_session {
            Some(id) => registry.owned_session(id, &user.id).await?,
            None => None,
        };
        let binding = playing.as_ref().map(RevisionedPlaybackSession::session);
        let media = &state.media_storage;
        let (session, copy) = reported_copy(media, context, body, binding).await?;
        let (server, copy) = (copy.server, copy.mapping);
        state
            .bandwidth
            .progress(&session, &server, action, &body.json);

        let session_change = match action {
            PlaybackSessionAction::Start => body.play_session.clone().map(|session_id| {
                SessionChange::Start(PlaybackSession {
                    session_id,
                    item_id: body.item.clone(),
                    user_id: user.id.clone(),
                    server_id: server.id,
                    original_item_id: Some(copy.original_media_id),
                })
            }),
            PlaybackSessionAction::Refresh => playing.map(SessionChange::Refresh),
            PlaybackSessionAction::Remove => playing.map(SessionChange::Remove),
        };
        let report = Self {
            action,
            source: body.source.clone(),
            resume_ticks: resume_ticks(&body.json, action),
            session_change,
            member: copy.virtual_media_id,
        };
        // Translation then maps this copy's ID to the backend's own.
        let mut json = body.json.clone();
        for (key, value) in json.as_object_mut().into_iter().flatten() {
            if key.eq_ignore_ascii_case("ItemId") {
                *value = report.member.as_str().into();
            }
        }
        set_json_body(&mut request.http, &json)?;
        let target = request
            .authorize_target(state, server, Some(session))
            .await?;
        Ok((target, report))
    }

    /// The backend's ID of what is played.
    pub(crate) async fn backend_item(&self, state: &Services) -> Option<String> {
        let item = state.media_storage.item(&self.member).await.ok()??;
        Some(item.mapping.original_media_id.as_str().to_owned())
    }

    /// The backend accepted the report: update what other clients see and which
    /// server the next episode prefers.
    pub(crate) async fn accepted(
        &self,
        state: &Services,
        request: &ClientRequest,
        server: ServerId,
    ) {
        let context = &request.context;
        let (Some(body), Some(client)) = (report_body(request), context.client_session()) else {
            return;
        };
        let stopped = self.action == PlaybackSessionAction::Remove;
        let sessions = &state.client_sessions;
        sessions.report(client, stopped, &body.json).await;
        if stopped {
            return;
        }
        match EpisodeSeries::of(state, context, &body.item).await {
            Ok(Some(series)) => series.remember(state, server).await,
            Ok(None) => {}
            Err(_) => warn!("Could not retain episode server preference after playback report"),
        }
    }

    /// The client gets a valid response: publish the resume point and play session.
    pub(crate) async fn commit(self, registry: &PlaybackRegistry, target: &AuthorizedTarget) {
        if let (Some(session), Some(ticks)) = (target.session(), self.resume_ticks) {
            registry
                .remember_resume(session, &self.member, ticks, self.source)
                .await;
        }
        if let Some(change) = self.session_change {
            change.commit(registry).await;
        }
    }
}

fn report_body(request: &ClientRequest) -> Option<&ReportBody> {
    request.body.as_ref()?.report.as_ref()
}

fn resume_ticks(report: &Value, action: PlaybackSessionAction) -> Option<i64> {
    let field = |name| fields(report, name).next();
    if field("Failed").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let ticks = field("PositionTicks")?.as_i64()?;
    (ticks > 0 || action == PlaybackSessionAction::Remove).then_some(ticks)
}

/// The one copy a report can be about that the caller can use.
async fn reported_copy(
    media: &MediaStorageService,
    context: &RequestContext,
    report: &ReportBody,
    binding: Option<&PlaybackSession>,
) -> Result<(AuthorizationSession, MappedMember), ApplicationError> {
    let intent = PlaybackIntent {
        item: &report.item,
        source: report.source.as_ref(),
        binding,
    };
    let mut usable = Vec::new();
    for copy in intent.copies(media, context.viewer_key()).await? {
        let session = context.session_on(copy.server.id);
        usable.extend(session.map(|(session, _)| (session.clone(), copy)));
    }
    let copy = usable.pop().ok_or(ApplicationError::Unavailable)?;
    if usable.is_empty() {
        Ok(copy)
    } else {
        Err(ApplicationError::InvalidInput(
            "the report does not say which copy plays",
        ))
    }
}

/// What a report does to its play session. A refresh or removal carries the
/// revision it saw, so a delayed report cannot touch a replacement session.
#[derive(Debug, Clone)]
enum SessionChange {
    Start(PlaybackSession),
    Refresh(RevisionedPlaybackSession),
    Remove(RevisionedPlaybackSession),
}

impl SessionChange {
    async fn commit(self, registry: &PlaybackRegistry) {
        match self {
            Self::Start(session) => registry.add_session(session).await,
            Self::Refresh(binding) => {
                let applied = registry.refresh_revisioned_session(&binding).await;
                debug!(action = "refresh", applied, "Playback report commit");
            }
            Self::Remove(binding) => {
                registry.remove_revisioned_session(&binding).await;
                debug!(action = "remove", "Playback report commit");
            }
        }
    }
}

/// The backend whose transcoder `DELETE /Videos/ActiveEncodings` stops.
pub(crate) async fn cancellation_target(
    context: &RequestContext,
    url: &url::Url,
    registry: &PlaybackRegistry,
) -> Result<AuthorizedTarget, ApplicationError> {
    let viewer = context
        .access_scope()
        .ok_or(ApplicationError::AccessDenied)?
        .user_id();
    // Jellyfin only recognizes PlaySessionId on this endpoint. Accepting
    // SessionId alone would turn a targeted stop into a device-wide stop.
    let id = play_session_id(url)?
        .filter(|_| query_values(url, "PlaySessionId").any(|value| !value.is_empty()))
        .ok_or(ApplicationError::InvalidInput(
            "transcoder cancellation requires PlaySessionId",
        ))?;
    let playing = registry.owned_session(&id, &viewer.into()).await?;
    let playing = playing.ok_or(ApplicationError::InvalidInput("unknown play session"))?;
    context.target(playing.session().server_id)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        libraries::service::VirtualLibraryAccessScope,
        media::storage::{MediaVersionSourceObservation, VersionCoverage},
        servers::Server,
        test_support::{client_request, session_on, viewer, MediaFixture},
    };

    fn playing(item: &str, server_id: ServerId, original_item_id: &str) -> PlaybackSession {
        PlaybackSession {
            session_id: "player".into(),
            item_id: item.into(),
            user_id: "viewer".into(),
            server_id,
            original_item_id: Some(original_item_id.into()),
        }
    }

    /// A viewer with a login on two servers.
    struct Fixture {
        state: MediaFixture,
        first: Server,
        second: Server,
    }

    impl Fixture {
        async fn new() -> Self {
            let state = MediaFixture::in_memory().await;
            let first = state.add_server("first", "http://first.example", 2).await;
            let second = state.add_server("second", "http://second.example", 1);
            let second = second.await;
            Self {
                state,
                first,
                second,
            }
        }

        fn registry(&self) -> &PlaybackRegistry {
            &self.state.playback_registry
        }

        async fn session(&self) -> Option<RevisionedPlaybackSession> {
            let session = self.registry().resolve_report_session("player", "viewer");
            session.await.unwrap()
        }

        async fn prepare_as(
            &self,
            context: impl FnOnce(&reqwest::Request) -> RequestContext,
            action: PlaybackSessionAction,
            body: Value,
        ) -> Result<(AuthorizedTarget, PlaybackReport), ApplicationError> {
            let path = match action {
                PlaybackSessionAction::Start => "",
                PlaybackSessionAction::Refresh => "/Progress",
                PlaybackSessionAction::Remove => "/Stopped",
            };
            let http = reqwest::Client::new()
                .post(format!("http://proxy/Sessions/Playing{path}"))
                .json(&body)
                .build()
                .unwrap();
            let context = context(&http);
            let mut request = client_request(http, context);
            PlaybackReport::prepare(&self.state, &mut request, action).await
        }

        async fn prepare(
            &self,
            action: PlaybackSessionAction,
            body: Value,
        ) -> Result<(AuthorizedTarget, PlaybackReport), ApplicationError> {
            let context = |http: &_| self.context(http, &[&self.first, &self.second]);
            self.prepare_as(context, action, body).await
        }

        /// Mapped to both servers, but only `online` can be used.
        fn context(&self, http: &reqwest::Request, online: &[&Server]) -> RequestContext {
            let sessions = online.iter().map(|server| session_on(server)).collect();
            let servers = [self.first.id, self.second.id];
            let scope = VirtualLibraryAccessScope::new("viewer", servers);
            RequestContext::new(http, None, Some(viewer()), Some(sessions), Some(scope))
        }

        async fn progress(&self, body: Value) -> Result<ServerId, ApplicationError> {
            let prepared = self.prepare(PlaybackSessionAction::Refresh, body).await;
            prepared.map(|(target, _)| target.server().id)
        }
    }

    #[tokio::test]
    async fn an_unknown_play_session_does_not_keep_a_report_from_its_server() {
        let f = Fixture::new().await;
        let item = f.state.add_item("item", &f.first).await;
        let source = f.state.add_item("source", &f.first).await;
        for action in [
            PlaybackSessionAction::Start,
            PlaybackSessionAction::Refresh,
            PlaybackSessionAction::Remove,
        ] {
            for (session, source) in [
                (None, source.as_str()),
                (Some(Value::Null), &source),
                (Some(json!("unknown")), &source),
                (Some(json!("")), &source),
                (Some(json!("  ")), ""),
                (Some(json!("")), "  "),
            ] {
                let mut body = json!({
                    "ItemId": item, "MediaSourceId": source,
                    "NowPlayingQueue": [{"Id": "unrelated-queue-item"}]
                });
                if let Some(session) = &session {
                    body["PlaySessionId"] = session.clone();
                }
                let (target, report) = f.prepare(action, body).await.unwrap();
                assert_eq!(target.server().id, f.first.id);
                assert_eq!(target.session().unwrap().user_id, viewer().id);
                assert_eq!(report.source.is_some(), !source.trim().is_empty());
                let starts =
                    action == PlaybackSessionAction::Start && session == Some(json!("unknown"));
                assert_eq!(report.session_change.is_some(), starts, "{session:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_report_has_to_mean_one_copy_that_the_viewer_can_use() {
        use ApplicationError::{InvalidInput, Unavailable};
        let f = Fixture::new().await;
        let item = f.state.add_item("item", &f.first).await;
        let elsewhere = f.state.add_item("source", &f.second).await;
        let action = PlaybackSessionAction::Refresh;

        assert_eq!(
            f.progress(json!({"ItemId": item})).await.unwrap(),
            f.first.id
        );
        for body in [
            json!({"ItemId": "unknown-item"}),
            json!({"ItemId": item, "MediaSourceId": "unknown-source"}),
            json!({"ItemId": item, "MediaSourceId": elsewhere}),
        ] {
            let error = f.progress(body.clone()).await.unwrap_err();
            assert!(matches!(error, InvalidInput(_)), "{body}: {error:?}");
        }
        let context = |http: &_| f.context(http, &[&f.second]);
        let offline = f.prepare_as(context, action, json!({"ItemId": item}));
        assert!(matches!(offline.await.err(), Some(Unavailable)));

        // The play session has to play the item too.
        let bound = json!({"ItemId": item, "PlaySessionId": "player"});
        for (server, original, agrees) in [
            (&f.first, "item", true),
            (&f.first, "another-item", false),
            (&f.second, "item", false),
        ] {
            let session = playing(&item, server.id, original);
            f.registry().add_session(session).await;
            assert_eq!(f.progress(bound.clone()).await.is_ok(), agrees);
        }
    }

    #[tokio::test]
    async fn a_merged_item_needs_its_source_or_play_session() {
        let f = Fixture::new().await;
        let copies = [
            f.state.add_item("item", &f.first).await,
            f.state.add_item("item", &f.second).await,
        ];
        let merged = [(&*copies[0], &f.first), (&*copies[1], &f.second)];
        let merged = f.state.merge(&merged).await;
        let source = f.state.add_item("source", &f.second).await;
        let media = &f.state.media_storage;
        let group = media.get_media_version_group(&merged.as_str().into()).await;
        let copy = media.item(&copies[1].as_str().into()).await.unwrap();
        let member_mapping_id = copy.unwrap().mapping.id;
        let generation = media.begin_media_reconciliation().await.unwrap();
        let observed = MediaVersionSourceObservation {
            member_mapping_id,
            source_virtual_id: source.as_str().into(),
        };
        let group = group.unwrap().unwrap().id;
        media
            .store_media_version_sources(
                VersionCoverage::Complete,
                group,
                generation,
                &[member_mapping_id],
                &[observed],
            )
            .await
            .unwrap();

        let ambiguous = f.progress(json!({"ItemId": merged})).await;
        assert!(ambiguous.is_err());
        let named = json!({"ItemId": merged, "MediaSourceId": source});
        assert_eq!(f.progress(named).await.unwrap(), f.second.id);
        let other_copy = json!({"ItemId": copies[0], "MediaSourceId": source});
        assert!(f.progress(other_copy).await.is_err());

        let session = playing(&merged, f.first.id, "item");
        f.registry().add_session(session).await;
        let bound = json!({"ItemId": merged, "PlaySessionId": "player"});
        assert_eq!(f.progress(bound).await.unwrap(), f.first.id);
    }

    #[tokio::test]
    async fn reports_need_a_user_and_their_own_play_session() {
        let f = Fixture::new().await;
        let item = f.state.add_item("item", &f.first).await;
        let action = PlaybackSessionAction::Refresh;
        // Naming a user in the body does not sign anyone in.
        let body = json!({"ItemId": item, "UserId": "viewer"});
        let anonymous = |http: &_| RequestContext::new(http, None, None, None, None);
        let error = f.prepare_as(anonymous, action, body).await.err();
        assert!(matches!(error, Some(ApplicationError::Unauthenticated(_))));

        let mut session = playing(&item, f.first.id, "item");
        session.user_id = "victim".into();
        f.registry().add_session(session).await;
        let body = json!({"ItemId": item, "PlaySessionId": "player"});
        let error = f.progress(body).await.unwrap_err();
        assert!(matches!(error, ApplicationError::AccessDenied));
    }

    #[tokio::test]
    async fn cancellation_names_a_known_play_session_and_its_server() {
        let storage = PlaybackRegistry::new();
        let id = ServerId::new(1);
        storage.add_session(playing("item", id, "original")).await;
        let cancel = async |viewer: &str, query: &str| {
            let url = format!("http://proxy/Videos/ActiveEncodings?{query}");
            let request = reqwest::Request::new(http::Method::DELETE, url.parse().unwrap());
            let scope = VirtualLibraryAccessScope::new(viewer, [id]);
            let context = RequestContext::new(&request, None, None, None, Some(scope));
            let target = cancellation_target(&context, request.url(), &storage).await;
            target.err().unwrap()
        };
        for query in ["", "SessionId=player", "PlaySessionId=unknown"] {
            let error = cancel("viewer", query).await;
            assert!(
                matches!(error, ApplicationError::InvalidInput(_)),
                "{query}"
            );
        }
        let error = cancel("viewer", "PlaySessionId=player").await;
        assert!(matches!(error, ApplicationError::Unavailable));
        let error = cancel("other-viewer", "PlaySessionId=player").await;
        assert!(matches!(error, ApplicationError::AccessDenied));
        let session = storage.resolve_report_session("player", "viewer").await;
        assert!(session.unwrap().is_some());
    }

    #[tokio::test]
    async fn play_sessions_change_only_once_the_report_is_committed() {
        let f = Fixture::new().await;
        let item = f.state.add_item("original", &f.first).await;
        let report = async |action| {
            let body = json!({"ItemId": item, "PlaySessionId": "player"});
            f.prepare(action, body).await.unwrap()
        };
        let (target, start) = report(PlaybackSessionAction::Start).await;
        assert!(f.session().await.is_none());
        start.commit(f.registry(), &target).await;
        let (session, started) = f.session().await.unwrap().into_parts();
        assert_eq!(session.item_id.as_str(), item);
        assert_eq!(session.original_item_id, Some("original".into()));

        let (target, refresh) = report(PlaybackSessionAction::Refresh).await;
        refresh.commit(f.registry(), &target).await;
        assert_eq!(f.session().await.unwrap().revision(), started);

        let (target, remove) = report(PlaybackSessionAction::Remove).await;
        assert!(f.session().await.is_some());
        remove.commit(f.registry(), &target).await;
        assert!(f.session().await.is_none());
    }

    #[tokio::test]
    async fn a_delayed_report_does_not_touch_a_replacement_session() {
        for action in [
            PlaybackSessionAction::Refresh,
            PlaybackSessionAction::Remove,
        ] {
            let f = Fixture::new().await;
            let item = f.state.add_item("original", &f.first).await;
            let session = playing(&item, f.first.id, "original");
            f.registry().add_session(session).await;
            let body = json!({"ItemId": item, "PlaySessionId": "player"});
            let (target, delayed) = f.prepare(action, body).await.unwrap();

            let replacement = playing("replacement", f.first.id, "other");
            f.registry().add_session(replacement).await;
            let replaced = f.session().await.unwrap().revision();
            delayed.commit(f.registry(), &target).await;
            let (current, revision) = f.session().await.unwrap().into_parts();
            assert_eq!(current.item_id.as_str(), "replacement");
            assert_eq!(revision, replaced);
        }
    }
}
