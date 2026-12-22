//! One synchronous walk over the fields of a JSON document. Translation walks
//! twice: first to collect the IDs a document names, then to replace them with
//! what a single batched lookup found.
use serde_json::Value;

use crate::protocol::url::matches_case_insensitive;

/// Where a value sits. Fields link to the one enclosing them, so a walk over a
/// large listing builds no paths.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Field<'a> {
    /// `None` for the items of an array.
    key: Option<&'a str>,
    parent: Option<&'a Field<'a>>,
    /// Whether the nearest object that states its type is a playlist.
    pub(crate) in_playlist: bool,
}

impl<'a> Field<'a> {
    pub(crate) fn key(&self) -> Option<&'a str> {
        self.key
    }

    pub(crate) fn is_named(&self, names: &[&str]) -> bool {
        self.key()
            .is_some_and(|key| matches_case_insensitive(key, names))
    }

    /// Names of the enclosing fields, nearest first.
    pub(crate) fn enclosing(&self) -> impl Iterator<Item = &'a str> {
        std::iter::successors(self.parent, |field| field.parent).filter_map(Field::key)
    }

    /// Whether this is an item of an array named in `names`.
    pub(crate) fn is_item_of(&self, names: &[&str]) -> bool {
        self.key().is_none() && self.is_directly_in(names)
    }

    /// Whether the nearest enclosing field is named in `names`.
    pub(crate) fn is_directly_in(&self, names: &[&str]) -> bool {
        self.enclosing()
            .next()
            .is_some_and(|parent| matches_case_insensitive(parent, names))
    }
}

/// Visit every object field, after the values inside it, and every scalar array
/// item. A returned key renames the field.
pub(crate) fn walk(
    document: &mut Value,
    mut visit: impl FnMut(&Field<'_>, &mut Value) -> Option<String>,
) {
    walk_value(document, None, false, &mut visit);
}

fn walk_value(
    value: &mut Value,
    parent: Option<&Field<'_>>,
    in_playlist: bool,
    visit: &mut impl FnMut(&Field<'_>, &mut Value) -> Option<String>,
) {
    match value {
        Value::Object(fields) => {
            let in_playlist = states_playlist(fields).unwrap_or(in_playlist);
            // Renaming is rare (maps keyed by media ID), so the map is changed
            // in place rather than rebuilt for every object.
            let mut renames = Vec::new();
            for (key, value) in fields.iter_mut() {
                let field = Field {
                    key: Some(key),
                    parent,
                    in_playlist,
                };
                walk_value(value, Some(&field), in_playlist, visit);
                if let Some(renamed) = visit(&field, value) {
                    renames.push((key.clone(), renamed));
                }
            }
            for (key, renamed) in renames {
                if let Some(value) = fields.remove(&key) {
                    fields.insert(renamed, value);
                }
            }
        }
        Value::Array(items) => {
            let field = Field {
                key: None,
                parent,
                in_playlist,
            };
            for item in items {
                if item.is_object() || item.is_array() {
                    walk_value(item, Some(&field), in_playlist, visit);
                } else {
                    visit(&field, item);
                }
            }
        }
        _ => {}
    }
}

/// `None` if the object does not state what it is.
fn states_playlist(fields: &serde_json::Map<String, Value>) -> Option<bool> {
    let mut stated = None;
    for (key, value) in fields {
        if key.eq_ignore_ascii_case("Type") {
            return Some(
                value
                    .as_str()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("Playlist")),
            );
        }
        if key.eq_ignore_ascii_case("CollectionType") {
            stated = Some(false);
        }
    }
    stated
}

pub(crate) const ID_FIELDS: &[&str] = &[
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

pub(crate) const SESSION_FIELDS: &[&str] = &["SessionId", "PlaySessionId"];

pub(crate) const USER_FIELDS: &[&str] = &["UserId"];

/// Media IDs only responses carry, besides [`ID_FIELDS`].
pub(crate) const RESPONSE_MEDIA_ID_FIELDS: &[&str] = &[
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

pub(crate) const DELIVERY_URL_FIELDS: &[&str] = &["DeliveryUrl", "TranscodingUrl", "StreamUrl"];

pub(crate) const DISABLED_BOOL_FIELDS: &[&str] = &["CanDelete", "CanDownload"];

pub(crate) const SERVER_ID_FIELDS: &[&str] = &["ServerId"];

pub(crate) const MEDIA_ID_ARRAY_FIELDS: &[&str] = &[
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
pub(crate) const MEDIA_ID_LIST_PARENT_FIELDS: &[&str] =
    &["Ids", "ItemIds", "EntryIds", "PlaylistItemIds"];

pub(crate) const MEDIA_ID_MAP_VALUE_FIELDS: &[&str] = &["ImageTags"];

pub(crate) const MEDIA_ID_MAP_KEY_FIELDS: &[&str] = &["Trickplay"];

pub(crate) const MEDIA_ID_NESTED_MAP_KEY_FIELDS: &[&str] = &["ImageBlurHashes"];

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The keys from the root to `field`, with `*` for an array item.
    fn path(field: &Field<'_>) -> String {
        let fields = std::iter::successors(Some(field), |field| field.parent);
        let mut keys: Vec<_> = fields.map(|field| field.key().unwrap_or("*")).collect();
        keys.reverse();
        keys.join(".")
    }

    fn visited(mut document: Value) -> Vec<String> {
        let mut seen = Vec::new();
        walk(&mut document, |field, _| {
            seen.push(path(field));
            None
        });
        seen
    }

    #[test]
    fn fields_follow_their_contents_and_nested_arrays_are_walked() {
        assert_eq!(
            visited(json!({"Items": [{"Id": "a", "Children": [["nested"]]}, ["scalar"]]})),
            [
                "Items.*.Children.*.*",
                "Items.*.Children",
                "Items.*.Id",
                "Items.*.*",
                "Items",
            ]
        );
        assert_eq!(
            visited(json!([[{"Id": "a"}], ["b", ["c"]]])),
            ["*.*.Id", "*.*", "*.*.*"]
        );
        assert!(visited(json!("root scalar")).is_empty());
    }

    #[test]
    fn fields_know_their_position_and_the_playlist_they_describe() {
        let mut document = json!({
            "Type": "Playlist", "CanDelete": true, "Ids": ["a"],
            "Item": {"Type": "Movie", "CanDelete": true},
            "Plain": {"CanDelete": true},
        });
        let mut playlists = std::collections::BTreeMap::new();
        walk(&mut document, |field, _| {
            if field.is_named(&["candelete"]) {
                playlists.insert(path(field), field.in_playlist);
            }
            if field.is_item_of(&["ids"]) {
                assert!(field.key().is_none());
                assert_eq!(field.enclosing().collect::<Vec<_>>(), ["Ids"]);
            }
            None
        });
        assert_eq!(
            playlists.into_iter().collect::<Vec<_>>(),
            [
                ("CanDelete".to_owned(), true),
                ("Item.CanDelete".to_owned(), false),
                ("Plain.CanDelete".to_owned(), true),
            ]
        );
    }

    #[test]
    fn renamed_fields_keep_their_values() {
        let mut document = json!({"Trickplay": {"a": {"Width": 320}}});
        walk(&mut document, |field, _| {
            field.is_directly_in(&["Trickplay"]).then(|| "b".to_owned())
        });
        assert_eq!(document, json!({"Trickplay": {"b": {"Width": 320}}}));
    }
}
