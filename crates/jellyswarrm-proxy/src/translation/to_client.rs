//! A backend's JSON response as the client understands it.
use std::collections::{BTreeSet, HashMap};

use jellyswarrm_media::{normalize_media_id, NamedEntry, NamedKind};
use serde_json::Value;

use super::Translator;
use crate::{
    error::ApplicationError,
    media::storage::NamedIds,
    protocol::url::matches_case_insensitive,
    servers::Server,
    translation::json::{
        walk, Field, DELIVERY_URL_FIELDS, DISABLED_BOOL_FIELDS, ID_FIELDS, MEDIA_ID_ARRAY_FIELDS,
        MEDIA_ID_LIST_PARENT_FIELDS, MEDIA_ID_MAP_KEY_FIELDS, RESPONSE_MEDIA_ID_FIELDS,
        SERVER_ID_FIELDS,
    },
};

/// What translating a response did.
#[derive(Debug)]
pub(crate) struct Translated {
    pub(crate) modified: bool,
    /// Backend IDs, normalized, that had no virtual ID before.
    pub(crate) discovered: BTreeSet<String>,
}

impl Translator {
    /// Translate `payload` from `server` for the client holding `token`. Reads the
    /// document first, so that all of its media IDs are mapped with one lookup.
    pub(crate) async fn to_client(
        &self,
        payload: &mut Value,
        server: &Server,
        token: Option<&str>,
    ) -> Result<Translated, sqlx::Error> {
        self.genres_to_client(payload, server, token, NamedKind::Genre)
            .await
    }

    /// [`Self::to_client`] for a document that lists genres of the kind `genres`
    /// without an item to tell it by.
    pub(crate) async fn genres_to_client(
        &self,
        payload: &mut Value,
        server: &Server,
        token: Option<&str>,
        genres: NamedKind,
    ) -> Result<Translated, sqlx::Error> {
        let (ids, mut urls) = mentioned(payload, genres);
        let ids = self.media.virtual_media_ids(ids, server).await?;
        for (url, translated) in &mut urls {
            *translated = self.delivery_url(url, server, token).await?;
        }
        let proxy_server_id = self.config.read().await.server_id;

        let mut modified = false;
        walk(payload, |field, value| {
            let replacement = match Rewrite::of(field) {
                Some(Rewrite::MediaKey) => {
                    modified = true;
                    return field.key().and_then(|id| ids.get(id)).map(str::to_owned);
                }
                Some(Rewrite::MediaId) => value.as_str().and_then(|id| ids.get(id)),
                Some(Rewrite::DeliveryUrl) => {
                    value.as_str().and_then(|url| urls.get(url)?.as_deref())
                }
                Some(Rewrite::ServerId) if value.is_string() => Some(&*proxy_server_id),
                Some(Rewrite::Denied) if value.is_boolean() => {
                    modified = true;
                    *value = Value::Bool(false);
                    None
                }
                _ => None,
            };
            if let Some(replacement) = replacement {
                modified = true;
                *value = Value::String(replacement.to_owned());
            }
            None
        });
        Ok(Translated {
            modified,
            discovered: ids.created,
        })
    }

    /// Translate the users a playlist is shared with. A client can save the list
    /// back as a replacement, so one unknown user fails the whole read.
    pub(crate) async fn playlist_users(
        &self,
        payload: &mut Value,
        server: &Server,
    ) -> Result<(), ApplicationError> {
        let invalid = ApplicationError::InvalidUpstreamPayload("invalid playlist sharing");
        let Some(users) = shared_users(payload) else {
            return Err(invalid);
        };
        for user in users {
            let Some(id) = user.as_str() else {
                return Err(invalid);
            };
            let known = self.users.virtual_user_id_for_backend(server.id, id);
            let known = known.await?.ok_or(ApplicationError::Conflict(
                "playlist is shared with a user the proxy does not know",
            ))?;
            *user = known.into();
        }
        Ok(())
    }
}

/// The media IDs in a document, to map those of several with one write.
pub(crate) fn media_ids(payload: &mut Value) -> NamedIds {
    mentioned(payload, NamedKind::Genre).0
}

/// The media IDs and delivery URLs in a document, still without a translation.
fn mentioned(
    payload: &mut Value,
    genres: NamedKind,
) -> (NamedIds, HashMap<String, Option<String>>) {
    let mut ids = NamedIds::new();
    let mut urls = HashMap::new();
    walk(payload, |field, value| {
        match (Rewrite::of(field), value.as_str(), field.key()) {
            (Some(Rewrite::MediaKey), _, Some(id)) | (Some(Rewrite::MediaId), Some(id), _) => {
                ids.insert(normalize_media_id(id), None);
            }
            (Some(Rewrite::DeliveryUrl), Some(url), _) => {
                urls.insert(url.to_owned(), None);
            }
            _ => {}
        }
        None
    });
    name_entries(payload, genres, None, &mut ids);
    (ids, urls)
}

/// Note in `ids` which of them are genres, studios, people and years, by the names
/// in `value`. It lists entries of the kind `listed`, if any, and its own genres
/// are `genres`.
fn name_entries(value: &Value, genres: NamedKind, listed: Option<NamedKind>, ids: &mut NamedIds) {
    let fields = match value {
        Value::Object(fields) => fields,
        Value::Array(items) => {
            for item in items {
                name_entries(item, genres, listed, ids);
            }
            return;
        }
        _ => return,
    };
    let (mut kind, mut name, mut entry_ids) = (None, None, [None; 2]);
    for (key, value) in fields {
        let Value::String(text) = value else { continue };
        let text = Some(text.as_str());
        // Search hints have both IDs.
        match key.len() {
            2 if key.eq_ignore_ascii_case("Id") => entry_ids[0] = text,
            6 if key.eq_ignore_ascii_case("ItemId") => entry_ids[1] = text,
            4 if key.eq_ignore_ascii_case("Name") => name = text,
            4 if key.eq_ignore_ascii_case("Type") => kind = text,
            _ => {}
        }
    }
    // People state their role as their type.
    let named = listed.or_else(|| NamedKind::from_type(kind?));
    if let Some(entry) = named.and_then(|named| NamedEntry::new(named, name?)) {
        for id in entry_ids.into_iter().flatten() {
            if let Some(known) = ids.get_mut(&normalize_media_id(id)) {
                *known = Some(entry.clone());
            }
        }
    }
    let genres = kind.map_or(genres, NamedKind::genre_of);
    for (key, value) in fields {
        if !value.is_object() && !value.is_array() {
            continue;
        }
        // Items have the names of their genres in `Genres`, filters have entries.
        let listed = if matches_case_insensitive(key, &["GenreItems", "Genres"]) {
            Some(genres)
        } else if key.eq_ignore_ascii_case("Studios") {
            Some(NamedKind::Studio)
        } else if key.eq_ignore_ascii_case("People") {
            Some(NamedKind::Person)
        } else {
            None
        };
        name_entries(value, genres, listed, ids);
    }
}

/// The user IDs in a list of permissions, one permission, or a playlist with
/// such a list. `None` for anything else.
fn shared_users(payload: &mut Value) -> Option<Vec<&mut Value>> {
    fn user(permission: &mut Value) -> Option<&mut Value> {
        let mut fields = permission.as_object_mut()?.iter_mut();
        fields
            .find(|(key, _)| key.eq_ignore_ascii_case("UserId"))
            .map(|(_, user)| user)
    }
    let fields = match payload {
        Value::Array(permissions) => return permissions.iter_mut().map(user).collect(),
        Value::Object(fields) => fields,
        _ => return None,
    };
    let mut users = Vec::new();
    let mut shares = false;
    for (key, value) in fields {
        if key.eq_ignore_ascii_case("UserId") {
            users.push(value);
        } else if matches_case_insensitive(key, &["Shares", "Users"]) {
            shares = true;
            for permission in value.as_array_mut()? {
                users.push(user(permission)?);
            }
        }
    }
    (shares || !users.is_empty()).then_some(users)
}

/// How a field of a response changes for the client.
enum Rewrite {
    MediaId,
    /// The field's name is a media ID.
    MediaKey,
    DeliveryUrl,
    ServerId,
    /// A permission the proxy never grants.
    Denied,
}

impl Rewrite {
    fn of(field: &Field<'_>) -> Option<Self> {
        if field.is_item_of(MEDIA_ID_ARRAY_FIELDS) || field.is_item_of(MEDIA_ID_LIST_PARENT_FIELDS)
        {
            return Some(Self::MediaId);
        }
        let key = field.key()?;
        if field.is_directly_in(MEDIA_ID_MAP_KEY_FIELDS) {
            return Some(Self::MediaKey);
        }
        let within = |name: &str| {
            field
                .enclosing()
                .any(|part| part.eq_ignore_ascii_case(name))
        };
        if field.is_named(ID_FIELDS) || field.is_named(RESPONSE_MEDIA_ID_FIELDS) {
            let unmapped = (key.eq_ignore_ascii_case("ItemId") && within("UserData"))
                || (key.eq_ignore_ascii_case("Etag") && within("MediaSources"));
            (!unmapped).then_some(Self::MediaId)
        } else if field.is_named(DELIVERY_URL_FIELDS) {
            Some(Self::DeliveryUrl)
        } else if field.is_named(DISABLED_BOOL_FIELDS) {
            let deletable = field.in_playlist && key.eq_ignore_ascii_case("CanDelete");
            (!deletable).then_some(Self::Denied)
        } else {
            field.is_named(SERVER_ID_FIELDS).then_some(Self::ServerId)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        config::AppConfig,
        test_support::{memory_pool, MediaFixture},
    };

    async fn create_test_state() -> (MediaFixture, Server) {
        let config = AppConfig {
            server_id: "proxy-server".to_string(),
            ..AppConfig::default()
        };
        let state = MediaFixture::new(memory_pool().await, config);
        let url = "http://people.example:8096";
        let server = state.add_server("People Server", url, 100).await;
        (state, server)
    }

    #[tokio::test]
    async fn remaps_media_item_fields() {
        let (state, server) = create_test_state().await;
        let original_item_id = "11111111111111111111111111111111";
        let original_source_id = "22222222222222222222222222222222";
        let original_album_id = "23232323232323232323232323232323";
        let original_person_id = "18181818181818181818181818181818";
        let original_parent_primary_id = "25252525252525252525252525252525";
        let original_parent_primary_tag = "26262626262626262626262626262626";
        let mut media_item = json!({
            "Id": original_item_id,
            "AlbumId": original_album_id,
            "Type": "Audio",
            "Name": "Parity Movie",
            "SeriesName": "Parity Series",
            "ServerId": "upstream-server",
            "ParentId": "33333333333333333333333333333333",
            "ItemId": "44444444444444444444444444444444",
            "Etag": "55555555555555555555555555555555",
            "SeriesId": "66666666666666666666666666666666",
            "SeasonId": "77777777777777777777777777777777",
            "DisplayPreferencesId": "88888888888888888888888888888888",
            "ParentLogoItemId": "99999999999999999999999999999999",
            "ParentBackdropItemId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "ParentLogoImageTag": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "ParentThumbItemId": "cccccccccccccccccccccccccccccccc",
            "ParentThumbImageTag": "dddddddddddddddddddddddddddddddd",
            "SeriesPrimaryImageTag": "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "CanDelete": true,
            "CanDownload": true,
            "ImageTags": {
                "Primary": "12121212121212121212121212121212",
                "Logo": "13131313131313131313131313131313"
            },
            "ImageBlurHashes": {
                "Primary": {
                    "14141414141414141414141414141414": "blur-one"
                }
            },
            "BackdropImageTags": ["15151515151515151515151515151515"],
            "ParentBackdropImageTags": ["16161616161616161616161616161616"],
            "Chapters": [
                {"ImageTag": "17171717171717171717171717171717"}
            ],
            "People": [
                {
                    "Name": "Actor",
                    "Id": original_person_id,
                    "Type": "Actor",
                    "PrimaryImageTag": "person-image-tag"
                }
            ],
            "Trickplay": {
                "19191919191919191919191919191919": {"Width": 320}
            },
            "UserData": {
                "PlaybackPositionTicks": 0,
                "PlayCount": 1,
                "IsFavorite": false,
                "Played": false,
                "Key": "userdata-key",
                "ItemId": "20202020202020202020202020202020"
            },
            "MediaSources": [
                {
                    "Id": original_source_id,
                    "Etag": "source-etag-should-stay",
                    "StreamUrl": format!(
                        "/Audio/{}/universal?api_key=upstream-token&MediaSourceId={}",
                        original_item_id,
                        original_source_id
                    ),
                    "TranscodingUrl": format!(
                        "/Videos/{}/master.m3u8?PlaySessionId=session-1&MediaSourceId={}",
                        original_item_id,
                        original_source_id
                    ),
                    "MediaStreams": [
                        {
                            "Index": 3,
                            "Type": "Subtitle",
                            "DeliveryUrl": format!(
                                "/Videos/{}/{}/Subtitles/3/0/Stream.ass?api_key=upstream-token&MediaSourceId={}",
                                original_item_id,
                                original_source_id,
                                original_source_id
                            )
                        }
                    ],
                    "MediaAttachments": [
                        {
                            "DeliveryUrl": format!(
                                "/Videos/{}/{}/Attachments/5?api_key=upstream-token",
                                original_item_id,
                                original_source_id
                            )
                        }
                    ]
                }
            ]
        });
        // Added outside `json!`: the literal above is already at the macro's recursion limit.
        media_item["ParentPrimaryImageItemId"] = json!(original_parent_primary_id);
        media_item["ParentPrimaryImageTag"] = json!(original_parent_primary_tag);

        let tags = [
            "/ParentPrimaryImageTag",
            "/ParentLogoImageTag",
            "/ParentThumbImageTag",
            "/SeriesPrimaryImageTag",
            "/ImageTags",
            "/ImageBlurHashes",
            "/BackdropImageTags",
            "/ParentBackdropImageTags",
            "/Chapters",
        ];
        let tags = tags.map(|path| (path, media_item.pointer(path).unwrap().clone()));

        let translated = state
            .translation
            .to_client(&mut media_item, &server, Some("proxy-token"))
            .await
            .unwrap();

        assert!(translated.modified);
        assert_ne!(media_item["Id"].as_str(), Some(original_item_id));
        assert!(
            state
                .client_sessions
                .media_metadata("proxy-token", media_item["Id"].as_str().unwrap())
                .await
                .is_none(),
            "translation must not cache intermediate metadata"
        );
        let virtual_album_id = media_item["AlbumId"].as_str().unwrap();
        assert_ne!(virtual_album_id, original_album_id);
        let album_mapping = state
            .media_storage
            .item(&virtual_album_id.into())
            .await
            .unwrap()
            .unwrap()
            .mapping;
        assert_eq!(album_mapping.original_media_id.as_str(), original_album_id);
        assert_eq!(album_mapping.server_id, server.id);
        // Web clients load episode and season posters through ParentPrimaryImageItemId;
        // an untranslated ID falls back to the highest-priority server and 404s there.
        let virtual_parent_primary_id = media_item["ParentPrimaryImageItemId"].as_str().unwrap();
        assert_ne!(virtual_parent_primary_id, original_parent_primary_id);
        let parent_primary_mapping = state
            .media_storage
            .item(&virtual_parent_primary_id.into())
            .await
            .unwrap()
            .unwrap()
            .mapping;
        assert_eq!(
            parent_primary_mapping.original_media_id.as_str(),
            original_parent_primary_id
        );
        assert_eq!(parent_primary_mapping.server_id, server.id);
        for (path, tag) in tags {
            assert_eq!(media_item.pointer(path).unwrap(), &tag, "{path}");
        }
        assert_ne!(
            media_item["People"][0]["Id"].as_str(),
            Some(original_person_id)
        );
        assert_eq!(media_item["CanDelete"], false);
        assert_eq!(media_item["CanDownload"], false);
        assert_eq!(media_item["ServerId"], "proxy-server");
        assert_eq!(
            media_item["UserData"]["ItemId"],
            "20202020202020202020202020202020"
        );
        assert_eq!(
            media_item["MediaSources"][0]["Etag"],
            "source-etag-should-stay"
        );
        assert!(media_item["MediaSources"][0]["StreamUrl"]
            .as_str()
            .unwrap()
            .contains("api_key=proxy-token"));
    }

    #[tokio::test]
    async fn item_name_policy_preserves_titles_or_decorates_only_listing_items() {
        use jellyswarrm_catalog::ItemNamePolicy;
        let (state, server) = create_test_state().await;
        let title = format!("Original title [{}]", server.name);
        for enabled in [false, true] {
            state.config.write().await.include_server_name_in_media = enabled;
            for policy in [ItemNamePolicy::Preserve, ItemNamePolicy::IncludeServerName] {
                let mut payload = json!({"Items": [
                    {"Id": "movie", "Type": "Movie", "Name": title,
                     "People": [{"Id": "actor", "Name": "Actor", "Type": "Actor"}],
                     "MediaSources": [{"Id": "version", "Name": "Version", "Type": "Default"}]},
                    {"Id": "live", "Type": "CollectionFolder", "CollectionType": "livetv", "Name": "Live TV"}
                ]});
                state
                    .translation
                    .to_client(&mut payload, &server, None)
                    .await
                    .unwrap();
                let mut items: jellyswarrm_media::ItemsResponseWithCount =
                    serde_json::from_value(json!({
                        "Items": payload["Items"], "TotalRecordCount": 2, "StartIndex": 0
                    }))
                    .unwrap();
                if enabled {
                    for item in &mut items.items {
                        policy.apply(item, &server.name);
                    }
                }
                payload = serde_json::to_value(items).unwrap();
                let expected = if enabled && policy == ItemNamePolicy::IncludeServerName {
                    format!("{title} [{}]", server.name)
                } else {
                    title.clone()
                };
                assert_eq!(payload["Items"][0]["Name"], expected);
                assert_eq!(payload["Items"][0]["People"][0]["Name"], "Actor");
                assert_eq!(payload["Items"][0]["MediaSources"][0]["Name"], "Version");
                assert_eq!(payload["Items"][1]["Name"], "Live TV");
            }
        }
    }

    #[tokio::test]
    async fn genres_get_the_kind_that_jellyfin_gives_them() {
        let (state, server) = create_test_state().await;
        let titles = |kind: &str| {
            json!({"Type": kind, "Id": format!("title-{kind}"),
                "GenreItems": [{"Id": format!("genre-of-{kind}"), "Name": "Jazz"}]})
        };
        let kinds = ["Movie", "MusicVideo", "Audio", "AudioBook", "MusicAlbum"];
        let mut payload = json!({
            "Items": kinds.map(titles),
            "SearchHints": [{"ItemId": "hint", "Id": "hint", "Type": "MusicGenre", "Name": "JAZZ"},
                {"ItemId": "artist", "Id": "artist", "Type": "MusicArtist", "Name": "Jazz"},
                {"ItemId": "person", "Id": "person", "Type": "Person", "Name": "Jazz"}],
        });
        let translation = &state.translation;
        translation
            .to_client(&mut payload, &server, None)
            .await
            .unwrap();
        let genre = |index: usize| payload["Items"][index]["GenreItems"][0]["Id"].clone();
        assert_ne!(genre(0), genre(1));
        for (index, kind) in kinds.iter().enumerate().skip(2) {
            assert_eq!(genre(index), genre(1), "{kind}");
        }
        let hints = &payload["SearchHints"];
        assert_eq!(hints[0]["ItemId"], genre(1));
        assert_eq!(hints[0]["Id"], genre(1));
        // Artists have the ID of their own server.
        let artist = hints[1]["Id"].as_str().unwrap().into();
        assert!(state.media_storage.item(&artist).await.unwrap().is_some());
        assert_ne!(hints[2]["Id"], hints[1]["Id"]);

        for (kind, expected) in [
            (NamedKind::Genre, genre(0)),
            (NamedKind::MusicGenre, genre(1)),
        ] {
            let mut filters = json!({"Genres": [{"Id": format!("{kind:?}"), "Name": "Jazz"}]});
            translation
                .genres_to_client(&mut filters, &server, None, kind)
                .await
                .unwrap();
            assert_eq!(filters["Genres"][0]["Id"], expected);
        }
    }

    #[tokio::test]
    async fn remaps_top_level_item_arrays() {
        let (state, server) = create_test_state().await;
        let first_id = "31313131313131313131313131313131";
        let person_id = "33333333333333333333333333333333";
        let mut media_items = json!([
            {
                "Id": first_id,
                "Type": "Movie",
                "Name": "First"
            },
            {
                "Id": "32323232323232323232323232323232",
                "Type": "Movie",
                "Name": "Second",
                "People": [
                    {
                        "Name": "Actor",
                        "Id": person_id,
                        "Type": "Actor"
                    }
                ]
            }
        ]);

        let translated = state
            .translation
            .to_client(&mut media_items, &server, None)
            .await
            .unwrap();

        assert!(translated.modified);
        assert_ne!(media_items[0]["Id"].as_str(), Some(first_id));
        assert_ne!(media_items[1]["People"][0]["Id"].as_str(), Some(person_id));
    }

    #[tokio::test]
    async fn remaps_media_like_fields() {
        let (state, server) = create_test_state().await;
        let original_item_id = "41414141414141414141414141414141";
        let mut payload = json!({
            "Id": original_item_id,
            "ServerId": "upstream-server",
            "CanDelete": true,
            "DeliveryUrl": format!("/Videos/{original_item_id}/stream?api_key=upstream-token")
        });

        let translated = state
            .translation
            .to_client(&mut payload, &server, Some("proxy-token"))
            .await
            .unwrap();

        assert!(translated.modified);
        assert_ne!(payload["Id"].as_str(), Some(original_item_id));
        assert_eq!(payload["ServerId"], "proxy-server");
        assert_eq!(payload["CanDelete"], false);
        assert!(payload["DeliveryUrl"]
            .as_str()
            .unwrap()
            .contains("api_key=proxy-token"));
    }

    #[tokio::test]
    async fn removes_upstream_key_when_proxy_key_is_unavailable() {
        let (state, server) = create_test_state().await;
        let mut payload = json!({
            "DeliveryUrl": "/Videos/item/stream?api_key=upstream-token&Static=true"
        });

        state
            .translation
            .to_client(&mut payload, &server, None)
            .await
            .unwrap();

        assert_eq!(payload["DeliveryUrl"], "/Videos/item/stream?Static=true");
    }

    #[tokio::test]
    async fn preserves_non_media_delivery_url_query_params() {
        let (state, server) = create_test_state().await;
        let original_item_id = "71717171717171717171717171717171";
        let original_source_id = "72727272727272727272727272727272";
        let start_position_ticks = "1234567890";
        let play_session_id = "73737373-7373-4737-9373-737373737373";
        let device_id = "74747474-7474-4747-9474-747474747474";
        let mut payload = json!({
            "DeliveryUrl": format!(
                "/Videos/{original_item_id}/{original_source_id}/Subtitles/3/{start_position_ticks}/Stream.ass?api_key=upstream-token&PlaySessionId={play_session_id}&DeviceId={device_id}&MediaSourceId={original_source_id}"
            )
        });

        let translated = state
            .translation
            .to_client(&mut payload, &server, Some("proxy-token"))
            .await
            .unwrap();

        assert!(translated.modified);

        let remapped_url = payload["DeliveryUrl"].as_str().unwrap();
        let url = url::Url::parse(&format!("http://localhost{remapped_url}")).unwrap();
        let segments = url.path_segments().unwrap().collect::<Vec<_>>();
        assert_eq!(segments[0], "Videos");
        assert_ne!(segments[1], original_item_id);
        assert_ne!(segments[2], original_source_id);
        assert_eq!(segments[3], "Subtitles");
        assert_eq!(segments[4], "3");
        assert_eq!(segments[5], start_position_ticks);
        assert_eq!(segments[6], "Stream.ass");

        let query_pairs = url
            .query_pairs()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            query_pairs.get("api_key").map(String::as_str),
            Some("proxy-token")
        );
        assert_eq!(
            query_pairs.get("PlaySessionId").map(String::as_str),
            Some(play_session_id)
        );
        assert_eq!(
            query_pairs.get("DeviceId").map(String::as_str),
            Some(device_id)
        );
        assert_eq!(
            query_pairs.get("MediaSourceId").map(String::as_str),
            Some(segments[2])
        );
    }
}
