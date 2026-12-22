//! Translate backend IDs, permissions, and embedded delivery URLs in JSON responses.
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use super::{
    delivery_urls::DeliveryUrlTranslator,
    field_matcher::{
        DELIVERY_URL_FIELDS, DISABLED_BOOL_FIELDS, ID_FIELDS, MEDIA_ID_ARRAY_FIELDS,
        MEDIA_ID_LIST_PARENT_FIELDS, MEDIA_ID_MAP_KEY_FIELDS, MEDIA_ID_MAP_VALUE_FIELDS,
        MEDIA_ID_NESTED_MAP_KEY_FIELDS, RESPONSE_MEDIA_ID_FIELDS, SERVER_ID_FIELDS,
    },
    json_processor::{walk, Field, ProcessingErrors},
    ProcessingError,
};
use crate::{
    auth::UserAuthorizationService, media::MediaStorageService,
    protocol::routes::matches_case_insensitive, servers::storage::Server,
};
use jellyswarrm_media::normalize_media_id;

#[derive(Clone)]
pub(crate) struct ResponseProcessor {
    media_storage: Arc<MediaStorageService>,
    user_authorization: Arc<UserAuthorizationService>,
    delivery: DeliveryUrlTranslator,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PlaylistResponseError {
    #[error("Playlist sharing cannot be represented completely by local users")]
    IncompleteSharing,
    #[error("Invalid playlist sharing response")]
    InvalidSharing,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl ResponseProcessor {
    pub(crate) fn new(
        media_storage: Arc<MediaStorageService>,
        user_authorization: Arc<UserAuthorizationService>,
    ) -> Self {
        Self {
            delivery: DeliveryUrlTranslator::new(media_storage.clone()),
            media_storage,
            user_authorization,
        }
    }

    /// Translate `payload` for the client. Reads the document first, so that
    /// all of its media IDs are mapped with one lookup.
    pub(crate) async fn translate(
        &self,
        payload: &mut Value,
        context: &ResponseProcessingContext,
    ) -> Result<Translated, ProcessingError> {
        let mut modified = false;
        if context.profile == ResponseProcessingProfile::PlaylistPermissions {
            modified = self
                .remap_playlist_users(payload, &context.server)
                .await
                .map_err(ProcessingError::Playlist)?;
        }
        let failed = |errors: ProcessingErrors| ProcessingError::Response(errors.into());
        let mut ids = BTreeSet::new();
        let mut urls = HashMap::new();
        walk(payload, |field, value| {
            match (Rewrite::of(field), value.as_str(), field.key()) {
                (Some(Rewrite::MediaKey), _, Some(id)) | (Some(Rewrite::MediaId), Some(id), _) => {
                    ids.insert(normalize_media_id(id));
                }
                (Some(Rewrite::DeliveryUrl), Some(url), _) => {
                    urls.insert(url.to_owned(), None);
                }
                _ => {}
            }
            Ok(None)
        })
        .map_err(failed)?;

        let ids = self
            .media_storage
            .virtual_media_ids(ids, &context.server)
            .await
            .map_err(|error| ProcessingError::Response(error.into()))?;
        let mut causes = Vec::new();
        for (url, translated) in &mut urls {
            let token = context.proxy_api_key.as_deref();
            match self.delivery.translate(url, &context.server, token).await {
                Ok(url) => *translated = url,
                Err(error) => causes.push(error),
            }
        }
        ProcessingErrors::check(causes).map_err(failed)?;

        walk(payload, |field, value| {
            let replacement = match Rewrite::of(field) {
                Some(Rewrite::MediaKey) => {
                    modified = true;
                    return Ok(field.key().and_then(|id| ids.get(id)).map(str::to_owned));
                }
                Some(Rewrite::MediaId) => value.as_str().and_then(|id| ids.get(id)),
                Some(Rewrite::DeliveryUrl) => {
                    value.as_str().and_then(|url| urls.get(url)?.as_deref())
                }
                Some(Rewrite::ServerId) if value.is_string() => Some(&*context.proxy_server_id),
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
            Ok(None)
        })
        .map_err(failed)?;
        Ok(Translated {
            modified,
            discovered: ids.created,
        })
    }

    // Never return a partial permission list that a client could save back as
    // a replacement. Either every recipient is translated or the read fails.
    async fn remap_playlist_users(
        &self,
        payload: &mut Value,
        server: &Server,
    ) -> Result<bool, PlaylistResponseError> {
        if let Value::Array(permissions) = payload {
            return self
                .remap_playlist_permission_list(permissions, server)
                .await;
        }
        let mut modified = false;
        let mut has_permission_list = false;
        let object = payload
            .as_object_mut()
            .ok_or(PlaylistResponseError::InvalidSharing)?;
        for (key, value) in object.iter_mut() {
            if key.eq_ignore_ascii_case("Shares") || key.eq_ignore_ascii_case("Users") {
                has_permission_list = true;
                let permissions = value
                    .as_array_mut()
                    .ok_or(PlaylistResponseError::InvalidSharing)?;
                modified |= self
                    .remap_playlist_permission_list(permissions, server)
                    .await?;
            }
        }
        if payload
            .as_object()
            .is_some_and(|object| object.keys().any(|key| key.eq_ignore_ascii_case("UserId")))
        {
            modified |= self.remap_playlist_permission(payload, server).await?;
        } else if !has_permission_list {
            return Err(PlaylistResponseError::InvalidSharing);
        }
        Ok(modified)
    }

    async fn remap_playlist_permission_list(
        &self,
        permissions: &mut [Value],
        server: &Server,
    ) -> Result<bool, PlaylistResponseError> {
        let mut modified = false;
        for permission in permissions {
            modified |= self.remap_playlist_permission(permission, server).await?;
        }
        Ok(modified)
    }

    async fn remap_playlist_permission(
        &self,
        permission: &mut Value,
        server: &Server,
    ) -> Result<bool, PlaylistResponseError> {
        let (_, value) = permission
            .as_object_mut()
            .and_then(|object| {
                object
                    .iter_mut()
                    .find(|(key, _)| key.eq_ignore_ascii_case("UserId"))
            })
            .ok_or(PlaylistResponseError::InvalidSharing)?;
        let original_id = value
            .as_str()
            .ok_or(PlaylistResponseError::InvalidSharing)?;
        let virtual_id = self
            .user_authorization
            .virtual_user_id_for_backend(server.id, original_id)
            .await?
            .ok_or(PlaylistResponseError::IncompleteSharing)?;
        *value = Value::String(virtual_id);
        Ok(true)
    }
}

/// What translating a response did.
#[derive(Debug)]
pub(crate) struct Translated {
    pub(crate) modified: bool,
    /// Backend IDs, normalized, that had no virtual ID before.
    pub(crate) discovered: BTreeSet<String>,
}

pub(crate) struct ResponseProcessingContext {
    pub(crate) server: Server,
    pub(crate) proxy_server_id: String,
    pub(crate) proxy_api_key: Option<String>,
    pub(crate) profile: ResponseProcessingProfile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponseProcessingProfile {
    Media,
    /// Playlist sharing: every recipient is translated or the read fails.
    PlaylistPermissions,
}

impl ResponseProcessingProfile {
    pub(crate) fn for_proxy_request(method: &hyper::Method, path: &str) -> Self {
        let segments = crate::protocol::url::decoded_path_segments(path.trim_end_matches('/'));
        let permission_read = match segments.as_slice() {
            [tag, _] => tag.eq_ignore_ascii_case("Playlists"),
            [tag, _, users] | [tag, _, users, _] => {
                tag.eq_ignore_ascii_case("Playlists") && users.eq_ignore_ascii_case("Users")
            }
            _ => false,
        };
        if method == hyper::Method::GET && permission_read {
            Self::PlaylistPermissions
        } else {
            Self::Media
        }
    }

    pub(crate) fn requires_json(self) -> bool {
        matches!(self, Self::PlaylistPermissions)
    }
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
        if field.is_item_of(MEDIA_ID_ARRAY_FIELDS)
            || field.is_item_of(MEDIA_ID_LIST_PARENT_FIELDS)
            || field.is_directly_in(MEDIA_ID_MAP_VALUE_FIELDS)
        {
            return Some(Self::MediaId);
        }
        let key = field.key()?;
        // `ImageBlurHashes` maps an image type to a map keyed by media ID.
        if field.is_directly_in(MEDIA_ID_MAP_KEY_FIELDS)
            || field
                .enclosing()
                .skip(1)
                .any(|name| matches_case_insensitive(name, MEDIA_ID_NESTED_MAP_KEY_FIELDS))
        {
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
    use super::*;

    #[test]
    fn only_playlist_permission_reads_require_complete_json_processing() {
        for path in [
            "/Playlists/id",
            "/Playlists/id/Users",
            "/Playlists/id/Users/user/",
            "/%50laylists/id/%55sers",
        ] {
            let profile = ResponseProcessingProfile::for_proxy_request(&hyper::Method::GET, path);
            assert_eq!(profile, ResponseProcessingProfile::PlaylistPermissions);
            assert!(profile.requires_json());
        }
        for (method, path) in [
            (hyper::Method::POST, "/Playlists/id"),
            (hyper::Method::GET, "/Playlists/id/Items"),
            (hyper::Method::GET, "/Playlists/id/InstantMix"),
            (hyper::Method::GET, "/Collections/id"),
        ] {
            let profile = ResponseProcessingProfile::for_proxy_request(&method, path);
            assert_eq!(profile, ResponseProcessingProfile::Media);
            assert!(!profile.requires_json());
        }
    }
}
