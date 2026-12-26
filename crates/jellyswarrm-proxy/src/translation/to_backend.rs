//! A client's request as one backend understands it.
use std::collections::{BTreeMap, HashMap};

use anyhow::anyhow;
use http::{header, HeaderMap, HeaderName, HeaderValue, Method};
use jellyswarrm_media::VirtualItemId;
use serde_json::Value;

use super::{Translator, MIXED_PLAYLIST, NO_ACCOUNT_ON_SERVER};
use crate::{
    error::ApplicationError,
    protocol::{
        body::{json_body, payload_from_request, set_json_body},
        caller::JellyfinAuthorization,
        url::{
            contains_id, join_server_url, matches_case_insensitive, path_media_ids,
            path_media_source, rewrite_path, selected_media_source, strip_url_prefix,
            API_KEY_QUERY_TAGS, MEDIA_ID_QUERY_TAGS, NAMED_ENTRY_QUERY_TAGS, USER_ID_PATH_TAGS,
            USER_ID_QUERY_TAGS,
        },
    },
    request::caller::AuthorizedTarget,
    translation::json::{walk, Field, ID_FIELDS, MEDIA_ID_LIST_PARENT_FIELDS, USER_FIELDS},
    upstream::remove_hop_by_hop_headers,
};

impl Translator {
    /// Address `original` to `target`, with its URL, credentials and IDs. IDs the
    /// target does not know stay as they are, and so does everything unknown.
    ///
    /// `original` has to be the client's request, never one translated before: a
    /// backend's ID can equal the virtual ID of another item.
    pub(crate) async fn to_backend(
        &self,
        target: &AuthorizedTarget,
        original: &reqwest::Request,
    ) -> Result<reqwest::Request, ApplicationError> {
        let mut request = original
            .try_clone()
            .ok_or_else(|| ApplicationError::internal(anyhow!("request body is not buffered")))?;
        let headers = request.headers_mut();
        remove_hop_by_hop_headers(headers);
        // These describe the client's connection. reqwest sets its own.
        headers.remove(header::HOST);
        headers.remove(header::ACCEPT_ENCODING);
        set_credentials(headers, target.authorization());

        let url = request.url_mut();
        self.translate_path(target, url).await?;
        self.translate_query(target, url).await?;
        let path = strip_url_prefix(url.path(), self.url_prefix.as_deref());
        let mut destination = join_server_url(&target.server().url, path);
        destination.set_query(url.query());
        *url = destination;

        if is_posted_guide(&request) {
            update_posted_guide(&mut request)?;
        } else if let Some(mut body) = json_body(&request) {
            if self.translate_body(target, &mut body).await? {
                set_json_body(&mut request, &body)?;
            }
        }
        Ok(request)
    }

    async fn translate_path(
        &self,
        target: &AuthorizedTarget,
        url: &mut url::Url,
    ) -> Result<(), ApplicationError> {
        let server = target.server().id;
        let mut backend_ids = HashMap::new();
        for tag in USER_ID_PATH_TAGS {
            if let Some(id) = contains_id(url, tag) {
                let user = self.backend_user(&id, target.session(), server).await?;
                backend_ids.extend(user.map(|user| (id, user)));
            }
        }
        if let Some(source) = path_media_source(url) {
            let media = self.backend_media(target, &source).await?;
            backend_ids.extend(media.map(|media| (source, media)));
        }
        let version = selected_media_source(url)?;
        for id in path_media_ids(url) {
            let media = match &version {
                Some(version) => self.backend_version(target, &id, version).await?,
                None => None,
            };
            let media = match media {
                Some(media) => Some(media),
                None => self.backend_media(target, &id).await?,
            };
            backend_ids.extend(media.map(|media| (id, media)));
        }
        if !backend_ids.is_empty() {
            rewrite_path(url, |id| backend_ids.get(id).map(String::as_str));
        }
        Ok(())
    }

    async fn translate_query(
        &self,
        target: &AuthorizedTarget,
        url: &mut url::Url,
    ) -> Result<(), ApplicationError> {
        if url.query().is_none() {
            return Ok(());
        }
        // Playback and transcode cleanup identify the backend's player in the URL
        // as well as the authorization header. Elsewhere it can be any device.
        let names_player = url
            .path_segments()
            .into_iter()
            .flatten()
            .any(|part| matches_case_insensitive(part, &["Videos", "Audio", "PlaybackInfo"]));
        let mut pairs = Vec::new();
        for (key, value) in url.query_pairs() {
            let translated = match target.session() {
                _ if matches_case_insensitive(&key, NAMED_ENTRY_QUERY_TAGS) => {
                    self.backend_entry_list(target, &value).await?
                }
                _ if matches_case_insensitive(&key, MEDIA_ID_QUERY_TAGS) => {
                    self.backend_media_list(target, &value).await?
                }
                None => None,
                Some(session) if matches_case_insensitive(&key, USER_ID_QUERY_TAGS) => {
                    let server = target.server().id;
                    self.backend_user(&value, Some(session), server).await?
                }
                Some(session) if matches_case_insensitive(&key, API_KEY_QUERY_TAGS) => {
                    Some(session.jellyfin_token.clone())
                }
                Some(session) if names_player && key.eq_ignore_ascii_case("DeviceId") => {
                    session.upstream_device_id.clone()
                }
                Some(_) if key.eq_ignore_ascii_case("LiveStreamId") => {
                    self.backend_live_stream(target, &value).await
                }
                Some(_) => None,
            };
            let value = translated.unwrap_or_else(|| value.into_owned());
            pairs.push((key.into_owned(), value));
        }
        url.query_pairs_mut().clear().extend_pairs(pairs);
        Ok(())
    }

    async fn backend_media(
        &self,
        target: &AuthorizedTarget,
        id: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let scope = target.access_scope();
        let server = target.server().id;
        let copy = self.libraries.copy_on(server, &id.into(), scope).await?;
        Ok(copy.map(|copy| copy.original_media_id.into_string()))
    }

    /// The copy of a merged item that has `version`. A backend can have several.
    async fn backend_version(
        &self,
        target: &AuthorizedTarget,
        item: &str,
        version: &VirtualItemId,
    ) -> Result<Option<String>, sqlx::Error> {
        let Some(group) = self.media.get_media_version_group(&item.into()).await? else {
            return Ok(None);
        };
        let copy = self.media.get_media_version_source_route(group.id, version);
        let copy = copy.await?;
        let copy = copy.filter(|copy| copy.server_id == target.server().id);
        Ok(copy.map(|copy| copy.original_media_id.into_string()))
    }

    async fn backend_media_list(
        &self,
        target: &AuthorizedTarget,
        ids: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let mut known = false;
        let mut backend_ids = Vec::new();
        for id in ids.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            let media = self.backend_media(target, id).await?;
            known |= media.is_some();
            backend_ids.push(media.unwrap_or_else(|| id.to_owned()));
        }
        Ok(known.then(|| backend_ids.join(",")))
    }

    /// A server that spells a name in two ways has two entries for it, and its
    /// titles belong to either.
    async fn backend_entry_list(
        &self,
        target: &AuthorizedTarget,
        ids: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let (server, scope) = (target.server().id, target.access_scope());
        if scope.is_some_and(|scope| !scope.allows(server)) {
            return Ok(None);
        }
        let mut known = false;
        let mut backend_ids = Vec::new();
        for id in ids.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            let copies = self.libraries.copies(&id.into(), scope).await?;
            let before = backend_ids.len();
            let on_server = copies.iter().filter(|copy| copy.server.id == server);
            backend_ids
                .extend(on_server.map(|copy| copy.mapping.original_media_id.as_str().to_owned()));
            if backend_ids.len() == before {
                backend_ids.push(id.to_owned());
            } else {
                known = true;
            }
        }
        Ok(known.then(|| backend_ids.join(",")))
    }

    async fn backend_live_stream(&self, target: &AuthorizedTarget, id: &str) -> Option<String> {
        let viewer = &target.session()?.user_id;
        let live = self.playback.live_binding(&id.into(), viewer).await?;
        (live.server_id == target.server().id).then(|| live.original_id.as_str().to_owned())
    }

    /// Returns whether `body` changed.
    async fn translate_body(
        &self,
        target: &AuthorizedTarget,
        body: &mut Value,
    ) -> Result<bool, ApplicationError> {
        let mut ids = BTreeMap::new();
        walk(body, |field, value| {
            ids.extend(named_id(field, value).map(|named| (named, None)));
            None
        });
        for ((kind, id), backend_id) in &mut ids {
            *backend_id = match kind {
                IdKind::Media => self.backend_media(target, id).await?,
                IdKind::Listed => {
                    let media = self.backend_media(target, id).await?;
                    Some(media.ok_or(ApplicationError::Unsupported(MIXED_PLAYLIST))?)
                }
                IdKind::User => {
                    let server = target.server().id;
                    let user = self.backend_user(id, target.session(), server).await?;
                    Some(user.ok_or(ApplicationError::Unsupported(NO_ACCOUNT_ON_SERVER))?)
                }
                IdKind::LiveStream => self.backend_live_stream(target, id).await,
            };
        }
        if ids.values().all(Option::is_none) {
            return Ok(false);
        }
        walk(body, |field, value| {
            let backend_id = named_id(field, value).and_then(|named| ids.get(&named)?.clone());
            if let Some(backend_id) = backend_id {
                *value = backend_id.into();
            }
            None
        });
        Ok(true)
    }
}

fn set_credentials(headers: &mut HeaderMap, auth: Option<&JellyfinAuthorization>) {
    const X_EMBY_TOKEN: HeaderName = HeaderName::from_static("x-emby-token");
    const X_MEDIABROWSER_TOKEN: HeaderName = HeaderName::from_static("x-mediabrowser-token");
    headers.remove(header::AUTHORIZATION);
    headers.remove("x-emby-authorization");
    headers.remove(X_EMBY_TOKEN);
    headers.remove(X_MEDIABROWSER_TOKEN);
    let (name, value) = match auth {
        Some(
            JellyfinAuthorization::Authorization(auth)
            | JellyfinAuthorization::XEmbyAuthorization(auth),
        ) => (header::AUTHORIZATION, auth.to_header_value()),
        Some(JellyfinAuthorization::XMediaBrowser(token)) => (X_MEDIABROWSER_TOKEN, token.clone()),
        Some(JellyfinAuthorization::XEmbyToken(token)) => (X_EMBY_TOKEN, token.clone()),
        // In the query.
        Some(JellyfinAuthorization::ApiKey(_)) | None => return,
    };
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.insert(name, value);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum IdKind {
    /// Part of a selection such as `Ids`, which the server must have entirely.
    Listed,
    Media,
    User,
    LiveStream,
}

fn named_id(field: &Field<'_>, value: &Value) -> Option<(IdKind, String)> {
    let id = value.as_str().filter(|id| !id.trim().is_empty())?;
    let kind = if field.is_item_of(MEDIA_ID_LIST_PARENT_FIELDS) {
        IdKind::Listed
    } else if field.is_named(ID_FIELDS) {
        IdKind::Media
    } else if field.is_named(USER_FIELDS) {
        IdKind::User
    } else if field.is_named(&["LiveStreamId"]) {
        IdKind::LiveStream
    } else {
        return None;
    };
    Some((kind, id.to_owned()))
}

fn is_posted_guide(request: &reqwest::Request) -> bool {
    let path = request.url().path().trim_end_matches('/');
    let tail = path.len().checked_sub("/LiveTv/Programs".len());
    let tail = tail.and_then(|start| path.get(start..));
    request.method() == Method::POST
        && tail.is_some_and(|tail| tail.eq_ignore_ascii_case("/LiveTv/Programs"))
}

/// The guide is asked for by query or by body. `handlers/library.rs` copies the
/// body into the query, so routing and paging only deal with one of them. This
/// puts what became of it back. Does nothing to other requests.
pub(crate) fn update_posted_guide(request: &mut reqwest::Request) -> Result<(), ApplicationError> {
    if !is_posted_guide(request) {
        return Ok(());
    }
    let mut payload: Value = payload_from_request(request)?;
    let fields = payload
        .as_object_mut()
        .ok_or(ApplicationError::InvalidInput("guide body is no object"))?;
    for (key, text) in request.url().query_pairs() {
        let pages = matches_case_insensitive(&key, &["StartIndex", "Limit"]);
        let mut named = fields.iter_mut();
        let field = named.find(|(field, _)| field.eq_ignore_ascii_case(&key));
        let value = match &field {
            None if !pages => continue,
            Some((_, Value::Array(_))) => text.split(',').filter(|id| !id.is_empty()).collect(),
            Some((_, Value::String(_) | Value::Object(_) | Value::Null)) if !pages => {
                text.into_owned().into()
            }
            _ => serde_json::from_str(&text).map_err(ApplicationError::InvalidRequestJson)?,
        };
        match field {
            Some((_, field)) => *field = value,
            None => {
                fields.insert(key.into_owned(), value);
            }
        }
    }
    set_json_body(request, &payload)
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use jellyswarrm_media::ServerId;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::{
        auth::service::{AuthorizationSession, LocalUser},
        config::AppConfig,
        domain::user_id::UserId,
        libraries::service::VirtualLibraryAccessScope,
        protocol::authorization::Authorization,
        servers::Server,
        test_support::{memory_pool, MediaFixture},
    };

    type Session = (AuthorizationSession, Server);

    async fn send(
        data: &MediaFixture,
        server: &Server,
        session: Option<&AuthorizationSession>,
        request: reqwest::Request,
    ) -> Result<reqwest::Request, ApplicationError> {
        let target = AuthorizedTarget::new(server.clone(), session.cloned(), None, None)?;
        data.translation.to_backend(&target, &request).await
    }

    async fn sent_url(
        data: &MediaFixture,
        server: &Server,
        session: Option<&AuthorizationSession>,
        path: &str,
    ) -> url::Url {
        let sent = send(data, server, session, get(path)).await;
        sent.unwrap().url().clone()
    }

    async fn sent_body(
        data: &MediaFixture,
        server: &Server,
        session: Option<&AuthorizationSession>,
        body: Value,
    ) -> Result<Value, ApplicationError> {
        let sent = send(data, server, session, post("/Anything", &body)).await?;
        Ok(json_body(&sent).unwrap())
    }

    fn get(path: &str) -> reqwest::Request {
        let url = format!("http://proxy.example{path}");
        reqwest::Request::new(Method::GET, url.parse().unwrap())
    }

    fn post(path: &str, body: &Value) -> reqwest::Request {
        let mut request = get(path);
        *request.method_mut() = Method::POST;
        set_json_body(&mut request, body).unwrap();
        request
    }

    fn query(url: &url::Url) -> Vec<(String, String)> {
        url.query_pairs().into_owned().collect()
    }

    fn uuid_variants(value: &str) -> Vec<String> {
        let id = Uuid::parse_str(value).unwrap();
        let (simple, hyphenated) = (id.simple().to_string(), id.hyphenated().to_string());
        let upper = [simple.to_uppercase(), hyphenated.to_uppercase()];
        [simple, hyphenated].into_iter().chain(upper).collect()
    }

    /// A viewer with an account on two servers.
    async fn viewer_on_two_servers() -> (MediaFixture, LocalUser, Vec<Session>) {
        let data = MediaFixture::in_memory().await;
        let users = &data.user_authorization;
        let user = users.create_user("viewer", &"password".into()).await;
        let user = user.unwrap();
        let device = Authorization {
            client: "Wholphin".into(),
            device: "Android TV".into(),
            device_id: "test-device".into(),
            version: "test".into(),
            token: None,
        };
        let id = Uuid::new_v4();
        for (name, id) in [
            ("first", id.simple().to_string()),
            ("second", id.hyphenated().to_string().to_uppercase()),
        ] {
            let url = format!("http://{name}.example");
            let server = data.add_server(name, &url, 100).await;
            users
                .add_server_mapping(&user.id, &server, "viewer", &"password".into())
                .await
                .unwrap();
            users
                .bind_fixture_login(
                    &user.id,
                    &server,
                    &device,
                    format!("{name}-token"),
                    id,
                    None,
                )
                .await
                .unwrap();
        }
        let sessions = users.sessions(&user.id, None).await.unwrap();
        assert_eq!(sessions.len(), 2);
        (data, user, sessions)
    }

    #[tokio::test]
    async fn unknown_ids_stay_but_storage_failures_are_reported() {
        let pool = memory_pool().await;
        let data = MediaFixture::new(pool.clone(), AppConfig::default());
        let server = data.add_server("Server", "http://server.example", 1).await;
        let requests = |id: &str| {
            [
                get(&format!("/Items/{id}")),
                get(&format!("/Items?Ids={id}")),
                post("/Anything", &json!({"ItemId": id})),
            ]
        };
        for request in requests("0123456789abcdef0123456789abcdef") {
            let sent = send(&data, &server, None, request.try_clone().unwrap()).await;
            let sent = sent.unwrap();
            assert_eq!(sent.url().path(), request.url().path());
            assert_eq!(sent.url().query(), request.url().query());
            assert_eq!(json_body(&sent), json_body(&request));
        }
        pool.close().await;
        // Known misses are cached; an ID not looked up before needs the database.
        let unseen = requests("fedcba9876543210fedcba9876543210");
        let lists_and_users = [json!({"Ids": ["other"]}), json!({"UserId": "user"})];
        let bodies = lists_and_users.map(|body| post("/Anything", &body));
        for request in unseen.into_iter().chain(bodies) {
            let error = send(&data, &server, None, request).await.unwrap_err();
            let closed = matches!(&error, ApplicationError::Storage(sqlx::Error::PoolClosed));
            assert!(closed, "{error:?}");
        }
    }

    #[tokio::test]
    async fn body_lists_keep_duplicates_and_refuse_ids_of_other_servers() {
        let data = MediaFixture::in_memory().await;
        let server = data.add_server("first", "http://first.example", 1).await;
        let other = data.add_server("second", "http://second.example", 1).await;
        let song = data.add_item("song", &server).await;
        let entries = [
            data.add_item("entry-1", &server).await,
            data.add_item("entry-2", &server).await,
        ];
        for (body, expected) in [
            (
                json!({"Ids": [song, song]}),
                json!({"Ids": ["song", "song"]}),
            ),
            (
                json!({"EntryIds": entries, "PlaylistItemIds": entries}),
                json!({"EntryIds": ["entry-1", "entry-2"], "PlaylistItemIds": ["entry-1", "entry-2"]}),
            ),
        ] {
            assert_eq!(
                sent_body(&data, &server, None, body).await.unwrap(),
                expected
            );
        }
        for unavailable in [data.add_item("foreign", &other).await, "unknown".into()] {
            let body = json!({"Ids": [song, unavailable]});
            let error = sent_body(&data, &server, None, body).await.unwrap_err();
            assert!(matches!(
                error,
                ApplicationError::Unsupported(MIXED_PLAYLIST)
            ));
        }
    }

    #[tokio::test]
    async fn the_callers_user_id_is_translated_in_every_format() {
        let (data, user, sessions) = viewer_on_two_servers().await;
        assert_ne!(
            sessions[0].0.original_user_id,
            sessions[1].0.original_user_id
        );
        for (session, server) in &sessions {
            let backend_id = &session.original_user_id;
            let known = uuid_variants(&user.id).into_iter();
            for id in known.chain(uuid_variants(backend_id)) {
                for endpoint in ["/UserViews", "/UserImage", "/DisplayPreferences/default"] {
                    for key in ["userId", "UserId", "USERID"] {
                        let rest = "fields=Overview&fields=SortName&client=Wholphin";
                        let path = format!("{endpoint}?{key}={id}&{rest}");
                        let url = sent_url(&data, server, Some(session), &path).await;
                        assert_eq!(url.query(), Some(&*format!("{key}={backend_id}&{rest}")));
                    }
                }
                for (resource, action) in [
                    ("Users", "Views"),
                    ("Jellyfin.Plugin.KodiSyncQueue", "GetItems"),
                    ("jellyfin.plugin.kodisyncqueue", "GetItems"),
                ] {
                    let path = format!("/{resource}/{id}/{action}");
                    let url = sent_url(&data, server, Some(session), &path).await;
                    assert_eq!(url.path(), format!("/{resource}/{backend_id}/{action}"));
                }
            }
        }
    }

    #[tokio::test]
    async fn other_users_get_their_own_id_on_the_server() {
        let (data, user, sessions) = viewer_on_two_servers().await;
        let user_on = |id: String, caller: AuthorizationSession, server: ServerId| {
            let translation = data.translation.clone();
            async move {
                let user = translation.backend_user(&id, Some(&caller), server).await;
                user.unwrap()
            }
        };
        for (session, server) in &sessions {
            let backend_id = &session.original_user_id;
            let mut caller = session.clone();
            caller.user_id = UserId::new(Uuid::new_v4().simple().to_string());
            caller.original_user_id = "caller-upstream-id".into();
            for id in uuid_variants(&user.id) {
                let path = format!("/Playlists/list/Users/{id}?userId={id}");
                let url = sent_url(&data, server, Some(&caller), &path).await;
                assert_eq!(url.path(), format!("/Playlists/list/Users/{backend_id}"));
                assert_eq!(url.query(), Some(&*format!("userId={backend_id}")));
                for key in ["UserId", "userId", "USERID"] {
                    let body = json!({key: id, "Users": [{key: id}]});
                    let body = sent_body(&data, server, Some(&caller), body).await;
                    let expected = json!({key: backend_id, "Users": [{key: backend_id}]});
                    assert_eq!(body.unwrap(), expected);
                }
                let nowhere = ServerId::new(i64::MAX);
                assert_eq!(user_on(id, caller.clone(), nowhere).await, None);
            }
            for unknown in ["unknown".into(), Uuid::new_v4().hyphenated().to_string()] {
                let body = json!({"UserId": unknown});
                let error = sent_body(&data, server, Some(&caller), body).await;
                assert!(matches!(
                    error.unwrap_err(),
                    ApplicationError::Unsupported(NO_ACCOUNT_ON_SERVER)
                ));
                assert_eq!(user_on(unknown, caller.clone(), server.id).await, None);
            }
            let own = user_on("caller-upstream-id".into(), caller, server.id).await;
            assert_eq!(own.as_deref(), Some("caller-upstream-id"));
        }
    }

    #[tokio::test]
    async fn live_streams_are_translated_for_their_viewer_and_server() {
        let (data, _, sessions) = viewer_on_two_servers().await;
        let (session, server) = &sessions[0];
        let viewer = session.user_id.as_str();
        let live = &data.playback_registry;
        let own = live.register_live_stream("tuner", viewer, server.id).await;
        let foreign = live.register_live_stream("tuner", "other", server.id).await;
        for (id, expected) in [(&own, "tuner"), (&foreign, &*foreign)] {
            let path = format!("/LiveStreams/Close?liveStreamId={id}");
            let url = sent_url(&data, server, Some(session), &path).await;
            assert_eq!(url.query(), Some(&*format!("liveStreamId={expected}")));
            let body = json!({"LiveStreamId": id});
            let body = sent_body(&data, server, Some(session), body).await.unwrap();
            assert_eq!(body, json!({"LiveStreamId": expected}));
        }
    }

    #[tokio::test]
    async fn merged_items_become_the_copy_on_the_server() {
        let data = MediaFixture::in_memory().await;
        let server = data.add_server("Server", "http://server.example", 1).await;
        let item = data.add_item("upstream-item", &server).await;
        let merged = data.merge(&[(&item, &server)]).await;
        let body = json!({"ItemId": merged, "Ids": [merged]});
        assert_eq!(
            sent_body(&data, &server, None, body).await.unwrap(),
            json!({"ItemId": "upstream-item", "Ids": ["upstream-item"]})
        );
    }

    #[tokio::test]
    async fn media_ids_are_translated_in_paths_and_known_parameters_only() {
        let data = MediaFixture::in_memory().await;
        let server = data.add_server("Server", "http://server.example", 1).await;
        let id = data.add_item("backend-id", &server).await;
        for (path, expected) in [
            // An image tag is an opaque cache token, whatever it looks like.
            (
                format!("/Items/{id}/Images/Primary?tag={id}"),
                format!("/Items/backend-id/Images/Primary?tag={id}"),
            ),
            (
                format!("/Items?ContributingArtistIds={id}"),
                "/Items?ContributingArtistIds=backend-id".into(),
            ),
            (
                format!("/Playlists/{id}/Items?EntryIds={id}"),
                "/Playlists/backend-id/Items?EntryIds=backend-id".into(),
            ),
        ] {
            let url = sent_url(&data, &server, None, &path).await;
            assert_eq!(url.as_str(), format!("http://server.example{expected}"));
        }
    }

    #[tokio::test]
    async fn posted_guides_take_their_paging_from_the_query() {
        let data = MediaFixture::in_memory().await;
        let server = data.add_server("Server", "http://server.example", 1).await;
        let id = data.add_item("channel", &server).await;
        let body = json!({"ChannelIds": [id], "Limit": 5});
        let path = format!("/LiveTv/Programs?ChannelIds={id}&Limit=20&StartIndex=0");
        let sent = send(&data, &server, None, post(&path, &body))
            .await
            .unwrap();
        let expected = json!({"ChannelIds": ["channel"], "Limit": 20, "StartIndex": 0});
        assert_eq!(json_body(&sent), Some(expected));

        let request = post("/LiveTv/Programs?Limit=not-a-number", &json!({}));
        let error = send(&data, &server, None, request).await.unwrap_err();
        assert!(matches!(error, ApplicationError::InvalidRequestJson(_)));
        assert!(error.source().unwrap().is::<serde_json::Error>());
        assert!(!format!("{error:?}").contains("not-a-number"));
    }

    const CREDENTIAL_HEADERS: [&str; 4] = [
        "authorization",
        "x-emby-authorization",
        "x-emby-token",
        "x-mediabrowser-token",
    ];

    #[tokio::test]
    async fn the_original_is_kept_and_ids_are_translated_once() {
        let mut data = MediaFixture::in_memory().await;
        let translation = std::sync::Arc::get_mut(&mut data.services.translation).unwrap();
        translation.url_prefix = Some("jelly".into());
        let sibling = data
            .add_server("Sibling", "http://sibling.example", 200)
            .await;
        let url = "http://chosen.example/backend/jellyfin";
        let chosen = data.add_server("Chosen", url, 100).await;
        // The backend's IDs are virtual IDs of other items. A second translation
        // would turn them into "translated-twice".
        let decoy = data.add_item("translated-twice", &chosen).await;
        let item = data.add_item(&decoy, &chosen).await;
        let source_decoy = data.add_item("source-translated-twice", &chosen).await;
        let source = data.add_item(&source_decoy, &chosen).await;
        let foreign = data.add_item("sibling-only", &sibling).await;

        let raw_url = format!(
            "http://proxy.example/jelly/Videos/{item}/stream?MediaSourceId={source}\
             &ItemId={item}&Extension=one%2Ftwo&Extension=three&IDs={foreign}"
        );
        let body = json!({"ItemId": item, "Extension": {"opaque": [1, 2, 3]}});
        #[derive(Clone, Debug, PartialEq)]
        struct Marker(&'static str);
        let raw = http::Request::post(raw_url.as_str())
            .version(http::Version::HTTP_11)
            .extension(Marker("opaque request metadata"))
            .body(body.to_string())
            .unwrap();
        let mut original = reqwest::Request::try_from(raw).unwrap();
        let headers = original.headers_mut();
        for (name, value) in [
            ("host", "proxy.example"),
            ("accept-encoding", "gzip, br, future-encoding"),
            ("connection", "keep-alive"),
            ("keep-alive", "timeout=5"),
            ("proxy-authorization", "proxy-secret"),
            ("x-extension", "opaque-header"),
            ("content-type", "application/json"),
        ] {
            headers.insert(name, value.parse().unwrap());
        }
        for name in CREDENTIAL_HEADERS {
            headers.insert(name, "client-secret".parse().unwrap());
        }
        let original_headers = headers.clone();

        let scope = VirtualLibraryAccessScope::new("viewer", [chosen.id, sibling.id]);
        let auth = JellyfinAuthorization::XMediaBrowser("chosen-token".into());
        let target = AuthorizedTarget::new(chosen, None, Some(auth), Some(scope)).unwrap();
        for _ in 0..2 {
            let sent = data.translation.to_backend(&target, &original).await;
            let sent = sent.unwrap();
            let path = format!("/backend/jellyfin/Videos/{decoy}/stream");
            assert_eq!(sent.url().host_str(), Some("chosen.example"));
            assert_eq!(sent.url().path(), path);
            assert_eq!(
                query(sent.url()),
                [
                    ("MediaSourceId", source_decoy.as_str()),
                    ("ItemId", &decoy),
                    ("Extension", "one/two"),
                    ("Extension", "three"),
                    // Only a sibling has it, so its ID there must not be used.
                    ("IDs", &foreign),
                ]
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
            );
            assert_eq!(
                json_body(&sent).unwrap(),
                json!({"ItemId": decoy, "Extension": {"opaque": [1, 2, 3]}})
            );
            assert_eq!(sent.method(), Method::POST);
            assert_eq!(sent.version(), reqwest::Version::HTTP_11);
            let mut left = sent.headers().clone();
            for (name, value) in [
                ("x-mediabrowser-token", "chosen-token"),
                ("x-extension", "opaque-header"),
                ("content-type", "application/json"),
            ] {
                assert_eq!(left.remove(name).unwrap(), value);
            }
            left.remove("content-length");
            assert!(left.is_empty(), "must remove {left:?}");
            let sent: http::Request<reqwest::Body> = sent.try_into().unwrap();
            assert!(sent.extensions().get::<Marker>().is_some());
        }
        assert_eq!(original.url().as_str(), raw_url);
        assert_eq!(original.headers(), &original_headers);
        assert_eq!(json_body(&original).unwrap(), body);
    }

    #[tokio::test]
    async fn paths_and_missing_credentials_are_not_invented() {
        let data = MediaFixture::in_memory().await;
        let url = "http://chosen.example/backend/jellyfin";
        let server = data.add_server("Chosen", url, 100).await;
        let mut original = get("/jelly/System/Info?Extension=kept");
        for name in CREDENTIAL_HEADERS {
            let secret = "client-secret".parse().unwrap();
            original.headers_mut().insert(name, secret);
        }
        let sent = send(&data, &server, None, original).await.unwrap();
        assert_eq!(
            sent.url().as_str(),
            format!("{url}/jelly/System/Info?Extension=kept")
        );
        assert!(sent.headers().is_empty());
        let sent = send(&data, &server, None, get("/System/Info"))
            .await
            .unwrap();
        assert_eq!(sent.url().as_str(), format!("{url}/System/Info"));
    }
}
