//! Jellyfin playback endpoints, relative to the configured backend base URL.
use url::Url;

use crate::protocol::url::{matches_case_insensitive, API_KEY_QUERY_TAGS};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MediaResource {
    /// An item stream can also be the target of an HLS byte range.
    ItemStream,
    Progressive,
    Playlist,
    /// Universal audio may return either a playlist or a progressive file.
    Universal,
    Segment,
    Subtitle,
    Sidecar,
    Other,
}

impl MediaResource {
    pub(crate) fn is_progressive(self) -> bool {
        matches!(self, Self::Progressive | Self::ItemStream)
    }

    pub(crate) fn classify(base: &Url, url: &Url) -> Self {
        let Some(path) = url
            .path()
            .strip_prefix(base.path().trim_end_matches('/'))
            .and_then(|path| path.strip_prefix('/'))
        else {
            return Self::Other;
        };
        if is_playlist_path(url) {
            return Self::Playlist;
        }
        let path = path.to_ascii_lowercase();
        let segments: Vec<_> = path.split('/').collect();
        if segments.contains(&"") {
            return Self::Other;
        }
        let file = segments.last().copied().unwrap_or_default();
        let stem = file.split_once('.').map_or(file, |(stem, _)| stem);
        if segments.contains(&"subtitles") || matches!(extension(file), "vtt" | "srt" | "ass") {
            return Self::Subtitle;
        }
        if segments.contains(&"attachments") || stem == "key" || extension(file) == "key" {
            return Self::Sidecar;
        }

        // Match route structure. Segment names and containers are assigned
        // by Jellyfin and need not be numeric or use a particular codec.
        match segments.as_slice() {
            ["audio", _, "universal"] if requests_hls(url) => Self::Universal,
            ["audio", _, "universal"] => Self::Progressive,
            ["audio" | "videos", _, _] if stem == "stream" => Self::ItemStream,
            ["livetv", "liverecordings" | "livestreamfiles", _, _] if stem == "stream" => {
                Self::Progressive
            }
            ["audio" | "videos", _, "hls" | "hls1", _, _] => Self::Segment,
            ["audio" | "videos", _, _] if stem == "init" => Self::Segment,
            _ => Self::Other,
        }
    }
}

fn requests_hls(url: &Url) -> bool {
    url.query_pairs().any(|(key, value)| {
        key.eq_ignore_ascii_case("TranscodingProtocol") && value.eq_ignore_ascii_case("hls")
    })
}

fn extension(file: &str) -> &str {
    file.rsplit_once('.').map_or("", |(_, extension)| extension)
}

pub(crate) fn is_playlist_path(url: &Url) -> bool {
    extension(url.path()).eq_ignore_ascii_case("m3u8")
}

/// Keep opaque query fields byte-for-byte, including duplicate fields and
/// their original escaping. Only decode names when removing credentials.
pub(crate) fn set_backend_credential(url: &mut Url, token: &str) {
    let query = url
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|field| !field.is_empty() && !is_credential(field))
        .collect::<Vec<_>>()
        .join("&");
    url.set_query((!query.is_empty()).then_some(&query));
    url.query_pairs_mut().append_pair("ApiKey", token);
}

pub(crate) fn is_token_alias(name: &str) -> bool {
    matches_case_insensitive(
        name,
        &[
            "token",
            "access_token",
            "x-emby-token",
            "x-mediabrowser-token",
        ],
    )
}

fn is_credential(field: &str) -> bool {
    url::form_urlencoded::parse(field.as_bytes()).any(|(name, _)| {
        matches_case_insensitive(&name, API_KEY_QUERY_TAGS) || is_token_alias(&name)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        MediaResource::{self, *},
        Url,
    };

    #[test]
    fn classifies_backend_relative_routes() {
        let base = Url::parse("https://server/base/hls1/").unwrap();
        for (path, expected) in [
            ("Videos/item/stream", ItemStream),
            ("Videos/item/stream.mkv?Static=true", ItemStream),
            ("videos/item/STREAM.webm", ItemStream),
            ("Audio/item/stream.flac", ItemStream),
            ("Audio/item/universal?Container=flac", Progressive),
            ("Audio/item/universal?TranscodingProtocol=http", Progressive),
            ("Audio/item/universal?transcodingprotocol=HLS", Universal),
            ("LiveTv/LiveRecordings/rec/stream", Progressive),
            ("LiveTv/LiveStreamFiles/live/stream.ts", Progressive),
            ("LiveTv/LiveStreamFiles/live/stream.m3u8", Playlist),
            ("Videos/item/master.m3u8", Playlist),
            ("Videos/item/main.M3U8?x=1", Playlist),
            ("Videos/item/hls1/main/-1.mp4", Segment),
            ("Videos/item/hls/playlist/stream.ts", Segment),
            ("Audio/item/hls1/main/chunk-01.opus", Segment),
            ("Videos/item/hls1/main/key.bin", Sidecar),
            ("Videos/item/source/Subtitles/2/0/Stream.vtt", Subtitle),
            ("Videos/item/source/Subtitles/2/subtitles.m3u8", Playlist),
            ("Videos/item/source/Attachments/1", Sidecar),
            ("Videos/item/custom/stream.mp4", Other),
            ("/base/hls10/Videos/item/hls1/main/0.ts", Other),
        ] {
            assert_eq!(
                MediaResource::classify(&base, &base.join(path).unwrap()),
                expected,
                "{path}"
            );
        }
    }
}
