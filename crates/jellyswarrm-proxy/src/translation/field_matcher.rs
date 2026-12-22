//! JSON field names that carry IDs, URLs or permissions. Matched in any case.

pub(super) const ID_FIELDS: &[&str] = &[
    "Id",
    "AlbumId",
    "ItemId",
    "ParentId",
    "SeriesId",
    "ChannelId",
    "ProgramId",
    "TimerId",
    "SeriesTimerId",
    "SeasonId",
    "MediaSourceId",
    "PlaylistItemId",
];

pub(super) const SESSION_FIELDS: &[&str] = &["SessionId", "PlaySessionId"];

pub(super) const USER_FIELDS: &[&str] = &["UserId"];

/// Media IDs only responses carry, besides [`ID_FIELDS`].
pub(super) const RESPONSE_MEDIA_ID_FIELDS: &[&str] = &[
    "Etag",
    "DisplayPreferencesId",
    "ParentLogoItemId",
    "ParentBackdropItemId",
    "ParentLogoImageTag",
    "ParentPrimaryImageItemId",
    "ParentPrimaryImageTag",
    "ParentThumbItemId",
    "ParentThumbImageTag",
    "SeriesPrimaryImageTag",
    "ImageTag",
];

pub(super) const DELIVERY_URL_FIELDS: &[&str] = &["DeliveryUrl", "TranscodingUrl", "StreamUrl"];

pub(super) const DISABLED_BOOL_FIELDS: &[&str] = &["CanDelete", "CanDownload"];

pub(super) const SERVER_ID_FIELDS: &[&str] = &["ServerId"];

pub(super) const MEDIA_ID_ARRAY_FIELDS: &[&str] = &[
    "BackdropImageTags",
    "ParentBackdropImageTags",
    // KodiSyncQueue returns bare item IDs, not BaseItemDto objects.
    "ItemsAdded",
    "ItemsUpdated",
    "ItemsRemoved",
];

/// JSON array parents whose string items are media IDs (e.g.
/// `CreatePlaylistDto { Ids: [...] }`). Array items carry the index as key,
/// so the name of the array decides.
pub(super) const MEDIA_ID_LIST_PARENT_FIELDS: &[&str] =
    &["Ids", "ItemIds", "EntryIds", "PlaylistItemIds"];

pub(super) const MEDIA_ID_MAP_VALUE_FIELDS: &[&str] = &["ImageTags"];

pub(super) const MEDIA_ID_MAP_KEY_FIELDS: &[&str] = &["Trickplay"];

pub(super) const MEDIA_ID_NESTED_MAP_KEY_FIELDS: &[&str] = &["ImageBlurHashes"];
