//! Jellyfin URL conventions for ID lookup/replacement and URL composition.
use std::borrow::Cow;

use jellyswarrm_media::VirtualItemId;
use url::Url;
use uuid::Uuid;

use crate::{domain::ids::PlaybackSessionId, error::ApplicationError};

pub(crate) fn is_id_like(segment: &str) -> bool {
    Uuid::parse_str(segment).is_ok()
}

/// Joins a server URL with a request path, preserving any subdirectories in the server URL
///
/// For example, `http://server.com/jellyfin` plus `/Users/123` becomes
/// `http://server.com/jellyfin/Users/123`. The module's unit tests cover path
/// composition; this helper is internal to the library.
pub(crate) fn join_server_url(server_url: &Url, request_path: &str) -> Url {
    let mut new_url = server_url.clone();
    let server_path = new_url.path().trim_end_matches('/');
    let combined_path = if server_path.is_empty() {
        request_path.to_string()
    } else {
        format!("{}{}", server_path, request_path)
    };
    new_url.set_path(&combined_path);
    new_url
}

/// Strip the proxy URL prefix (stored without slashes) from a request path:
/// once, and only at a segment boundary. Other paths are returned unchanged.
pub(crate) fn strip_url_prefix<'a>(path: &'a str, prefix: Option<&str>) -> &'a str {
    let Some(prefix) = prefix else {
        return path;
    };
    match path
        .strip_prefix('/')
        .and_then(|rest| rest.strip_prefix(prefix))
    {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
        _ => path,
    }
}

pub(crate) fn decoded_path_segments(path: &str) -> Vec<String> {
    let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    decoded
        .strip_prefix('/')
        .unwrap_or(&decoded)
        .split('/')
        .map(str::to_owned)
        .collect()
}

/// The ID segment right after the `name` segments (`/`-separated, any case).
pub(crate) fn contains_id(url: &Url, name: &str) -> Option<String> {
    id_after(name, &decoded_path(url))
}

fn decoded_path(url: &Url) -> Cow<'_, str> {
    percent_encoding::percent_decode_str(url.path()).decode_utf8_lossy()
}

/// [`path_media_ids`] calls this for every known tag on every request, so it
/// only allocates for the match.
fn id_after(name: &str, path: &str) -> Option<String> {
    let mut rest = path.strip_prefix('/').unwrap_or(path);
    loop {
        let mut parts = rest.split('/');
        let tags_match = name.split('/').all(|tag| {
            parts
                .next()
                .is_some_and(|part| part.eq_ignore_ascii_case(tag))
        });
        if let Some(id) = parts.next().filter(|id| tags_match && is_id_like(id)) {
            return Some(id.to_owned());
        }
        rest = &rest[rest.find('/')? + 1..];
    }
}

/// Exchange whole path segments, compared without their percent encoding.
pub(crate) fn rewrite_path<'a>(url: &mut Url, replacement: impl Fn(&str) -> Option<&'a str>) {
    let segments = decoded_path_segments(url.path());
    if let Ok(mut path) = url.path_segments_mut() {
        let segments = segments.iter();
        path.clear()
            .extend(segments.map(|segment| replacement(segment).unwrap_or(segment)));
    }
}

/// Replaces the media ID immediately following `path_tag` without requiring
/// callers to know the request's full route shape.
pub(crate) fn replace_path_id(url: &Url, path_tag: &str, replacement: &str) -> Option<Url> {
    let original = contains_id(url, path_tag)?;
    let mut url = url.clone();
    rewrite_path(&mut url, |segment| {
        (segment == original).then_some(replacement)
    });
    Some(url)
}

/// Repeating a value is fine, contradicting it is not.
pub(crate) fn single<T: PartialEq>(
    values: impl IntoIterator<Item = T>,
    conflict: &'static str,
) -> Result<Option<T>, ApplicationError> {
    let mut values = values.into_iter();
    let first = values.next();
    if values.any(|value| first.as_ref() != Some(&value)) {
        return Err(ApplicationError::InvalidInput(conflict));
    }
    Ok(first)
}

/// The media IDs after a [`MEDIA_ID_PATH_TAGS`] name, in the order of that list.
pub(crate) fn path_media_ids(url: &Url) -> Vec<String> {
    let path = decoded_path(url);
    if !path.split('/').any(is_id_like) {
        return Vec::new();
    }
    let tags = MEDIA_ID_PATH_TAGS.iter();
    tags.filter_map(|tag| id_after(tag, &path)).collect()
}

/// The media IDs in the query.
pub(crate) fn query_media_ids(url: &Url) -> Vec<String> {
    let mut ids = Vec::new();
    for (key, value) in url.query_pairs() {
        if matches_case_insensitive(&key, MEDIA_ID_QUERY_TAGS) {
            let values = value.split(',').map(str::trim);
            ids.extend(values.filter(|id| !id.is_empty()).map(str::to_owned));
        }
    }
    ids
}

/// The second ID of `Videos/{item}/{source}/Subtitles` and `…/Attachments`.
pub(crate) fn path_media_source(url: &Url) -> Option<String> {
    decoded_path_segments(url.path())
        .windows(4)
        .find(|parts| {
            parts[0].eq_ignore_ascii_case("Videos")
                && is_id_like(&parts[1])
                && is_id_like(&parts[2])
                && matches_case_insensitive(&parts[3], &["Subtitles", "Attachments"])
        })
        .map(|parts| parts[2].clone())
}

/// The version of an item a URL names. The path and the query count the same.
pub(crate) fn selected_media_source(url: &Url) -> Result<Option<VirtualItemId>, ApplicationError> {
    let query = query_list(url, "MediaSourceId");
    let sources = path_media_source(url).into_iter().chain(query);
    let sources = sources.map(|id| VirtualItemId::from(id).normalized());
    single(sources, "conflicting media source selections")
}

pub(crate) fn play_session_id(url: &Url) -> Result<Option<PlaybackSessionId>, ApplicationError> {
    let sessions = url.query_pairs().filter(|(key, value)| {
        matches_case_insensitive(key, &["PlaySessionId", "SessionId"]) && !value.is_empty()
    });
    let sessions = sessions.map(|(_, id)| PlaybackSessionId::from(id.into_owned()));
    single(sessions, "conflicting playback session IDs")
}

pub(crate) fn has_query_key(url: &Url, names: &[&str]) -> bool {
    url.query_pairs()
        .any(|(key, _)| matches_case_insensitive(&key, names))
}

/// Every value of one parameter, in order.
pub(crate) fn query_values<'a>(
    url: &'a Url,
    name: &'a str,
) -> impl Iterator<Item = Cow<'a, str>> + 'a {
    url.query_pairs()
        .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// The entries of a repeated or comma-separated parameter.
pub(crate) fn query_list(url: &Url, name: &str) -> Vec<String> {
    let mut entries = Vec::new();
    for value in query_values(url, name) {
        let values = value.split(',').map(str::trim);
        entries.extend(values.filter(|entry| !entry.is_empty()).map(str::to_owned));
    }
    entries
}

/// Replace the value of each parameter in place; `None` drops the parameter.
pub(crate) fn rewrite_query(
    url: &mut Url,
    mut rewrite: impl FnMut(&str, String) -> Option<String>,
) {
    let pairs = url
        .query_pairs()
        .filter_map(|(key, value)| Some((rewrite(&key, value.into_owned())?, key.into_owned())))
        .collect::<Vec<_>>();
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut()
            .extend_pairs(pairs.iter().map(|(value, key)| (key, value)));
    }
}

pub(crate) fn remove_query(url: &mut Url, names: &[&str]) {
    rewrite_query(url, |key, value| {
        (!matches_case_insensitive(key, names)).then_some(value)
    });
}

/// Consolidates repeated/comma-separated values into one query parameter,
/// ensuring the required values are present and preserving unrelated parameters.
pub(crate) fn ensure_query_list_values(url: &mut Url, expected_key: &str, required: &[&str]) {
    if required.is_empty() {
        return;
    }
    let mut values = query_list(url, expected_key);
    values.extend(required.iter().map(ToString::to_string));
    let mut unique = Vec::<String>::new();
    for entry in values {
        if !unique
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&entry))
        {
            unique.push(entry);
        }
    }
    // Jellyfin only splits comma-delimited collections when there is one value.
    remove_query(url, &[expected_key]);
    url.query_pairs_mut()
        .append_pair(expected_key, &unique.join(","));
}

pub(crate) static MEDIA_ID_PATH_TAGS: &[&str] = &[
    "Items",
    "Items/RemoteSearch/Apply",
    "Audio",
    "Songs",
    "Albums",
    "Artists",
    "Movies",
    "Trailers",
    "Shows",
    "Videos",
    "Playlists",
    "Collections",
    "PlayedItems",
    "FavoriteItems",
    "MediaSegments",
    "PlayingItems",
    "Recordings",
    "Channels",
    "Programs",
    "SeriesTimers",
    "Timers",
    "UserFavoriteItems",
    "UserItems",
    "UserPlayedItems",
];

// Image Tag values are opaque cache tokens, not media identities.
/// Filters by genre, studio and person, which are one entry on all servers. They
/// are among [`MEDIA_ID_QUERY_TAGS`] too.
pub(crate) const NAMED_ENTRY_QUERY_TAGS: &[&str] = &["GenreIds", "StudioIds", "PersonIds"];

pub(crate) static MEDIA_ID_QUERY_TAGS: &[&str] = &[
    "AlbumId",
    "AlbumIds",
    "ParentId",
    "ItemId",
    "SeriesId",
    "LibrarySeriesId",
    "ChannelIds",
    "ProgramId",
    "GenreIds",
    "StudioIds",
    "ExcludeItemIds",
    "SeriesTimerId",
    "MediaSourceId",
    "SeasonId",
    "startItemId",
    "AdjacentTo",
    "Id",
    "IDs",
    "EntryIds",
    "PlaylistItemId",
    "PlaylistItemIds",
    "PersonIds",
    "ArtistIds",
    "ContributingArtistIds",
    "AlbumArtistIds",
    "ExcludeArtistIds",
];
pub(crate) static API_KEY_QUERY_TAGS: &[&str] = &["api_key", "ApiKey"];
pub(crate) static USER_ID_PATH_TAGS: &[&str] = &["Users", "Jellyfin.Plugin.KodiSyncQueue"];
pub(crate) static USER_ID_QUERY_TAGS: &[&str] = &["UserId"];

pub(crate) fn matches_case_insensitive(value: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_prefix_is_stripped_once_at_a_segment_boundary() {
        assert_eq!(strip_url_prefix("/jf/Items", Some("jf")), "/Items");
        assert_eq!(strip_url_prefix("/jf", Some("jf")), "");
        assert_eq!(strip_url_prefix("/jf/jf/Items", Some("jf")), "/jf/Items");
        assert_eq!(strip_url_prefix("/jfx/Items", Some("jf")), "/jfx/Items");
        assert_eq!(strip_url_prefix("/Items", Some("jf")), "/Items");
        assert_eq!(strip_url_prefix("/jf/Items", None), "/jf/Items");
    }

    #[test]
    fn encoded_id_lookup_and_replacement_preserve_other_path_encoding() {
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let url = Url::parse(&format!(
            "http://localhost/%50laylists/%61{}/%55sers/name%252Fvalue/?keep=%2F",
            &id[1..]
        ))
        .unwrap();
        assert_eq!(contains_id(&url, "Playlists"), Some(id.into()));
        let mut rewritten = url;
        rewrite_path(&mut rewritten, |part| (part == id).then_some("backend"));
        assert_eq!(rewritten.path(), "/Playlists/backend/Users/name%252Fvalue/");
        assert_eq!(rewritten.query(), Some("keep=%2F"));
    }

    #[test]
    fn test_join_server_url() {
        // Test with server having subdirectory
        let server_url = Url::parse("http://server.com/jellyfin").unwrap();
        let result = join_server_url(&server_url, "/Users/123");
        assert_eq!(result.as_str(), "http://server.com/jellyfin/Users/123");

        // Test with server at root
        let server_url = Url::parse("http://server.com").unwrap();
        let result = join_server_url(&server_url, "/Users/123");
        assert_eq!(result.as_str(), "http://server.com/Users/123");

        // Test with server having trailing slash
        let server_url = Url::parse("http://server.com/jellyfin/").unwrap();
        let result = join_server_url(&server_url, "/Users/123");
        assert_eq!(result.as_str(), "http://server.com/jellyfin/Users/123");
    }

    #[test]
    fn test_is_id_like() {
        assert!(is_id_like("0123456789abcdef0123456789abcdef"));
        assert!(is_id_like("c3256b7a-96f3-4772-b7d5-cacb090bbb02")); // with dashes
        assert!(!is_id_like("0123456789abcdef0123456789abcde")); // 31 chars
        assert!(!is_id_like("g123456789abcdef0123456789abcdef")); // non-hex
    }

    #[test]
    fn test_contains_id_found() {
        let url =
            Url::parse("https://example.com/foo/0123456789abcdef0123456789abcdef/bar").unwrap();
        assert_eq!(
            contains_id(&url, "foo"),
            Some("0123456789abcdef0123456789abcdef".to_string())
        );
    }

    #[test]
    fn test_contains_id_not_found() {
        let url = Url::parse("https://example.com/foo/bar").unwrap();
        assert_eq!(contains_id(&url, "foo"), None);
    }

    #[test]
    fn deep_path_id_requires_the_complete_tag_sequence() {
        let id = "0123456789abcdef0123456789abcdef";
        let url = Url::parse(&format!(
            "https://example.com/items/remotesearch/%41pply/{id}?ReplaceAllImages=true"
        ))
        .unwrap();
        assert_eq!(
            contains_id(&url, "Items/RemoteSearch/Apply"),
            Some(id.into())
        );
        assert_eq!(contains_id(&url, "Items"), None);
        assert_eq!(contains_id(&url, "Other/RemoteSearch/Apply"), None);
        let replaced = replace_path_id(&url, "Items/RemoteSearch/Apply", "backend").unwrap();
        assert_eq!(replaced.path(), "/items/remotesearch/Apply/backend");
        assert_eq!(replaced.query(), Some("ReplaceAllImages=true"));
    }

    #[test]
    fn rewrites_matching_path_segments() {
        let url =
            Url::parse("https://example.com/foo/0123456789abcdef0123456789abcdef/bar").unwrap();
        let mut replaced = url;
        rewrite_path(&mut replaced, |part| {
            (part == "0123456789abcdef0123456789abcdef")
                .then_some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        });
        assert_eq!(replaced.path(), "/foo/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/bar");
    }

    #[test]
    fn replaces_id_after_named_path_segment() {
        let url = Url::parse(
            "https://example.com/Users/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/Items/0123456789abcdef0123456789abcdef",
        )
        .unwrap();

        let replaced = replace_path_id(&url, "Items", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();

        assert_eq!(
            replaced.path(),
            "/Users/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/Items/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
    }

    #[test]
    fn query_list_consolidates_sdk_repeated_fields_without_losing_values() {
        let mut url = Url::parse("https://example.com/Items/Latest?fields=PrimaryImageAspectRatio&fields=Path&FIELDS=path,%20ProviderIds,,&enableImageTypes=Primary&enableImageTypes=Backdrop&limit=16").unwrap();
        ensure_query_list_values(&mut url, "Fields", &["DateCreated", "ProviderIds"]);
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            vec![
                ("enableImageTypes".into(), "Primary".into()),
                ("enableImageTypes".into(), "Backdrop".into()),
                ("limit".into(), "16".into()),
                (
                    "Fields".into(),
                    "PrimaryImageAspectRatio,Path,ProviderIds,DateCreated".into()
                ),
            ]
        );
        let normalized = url.clone();
        ensure_query_list_values(&mut url, "Fields", &["providerids", "DATECREATED"]);
        assert_eq!(url, normalized);
    }

    #[test]
    fn query_list_value_is_added_once() {
        let mut url = Url::parse("https://example.com/Items/id?Fields=Overview").unwrap();

        ensure_query_list_values(&mut url, "Fields", &["MediaSources", "mediasources"]);
        ensure_query_list_values(&mut url, "fields", &["mediasources"]);

        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key.eq_ignore_ascii_case("Fields"))
                .map(|(_, value)| value.into_owned()),
            Some("Overview,MediaSources".to_string())
        );
    }

    #[test]
    fn requiring_no_values_leaves_the_client_query_unchanged() {
        let original =
            Url::parse("https://example.com/Items?fields=Path&fields=Genres&Limit=1").unwrap();
        let mut url = original.clone();
        ensure_query_list_values(&mut url, "Fields", &[]);
        assert_eq!(url, original);
    }
}
