//! Represent stable media identities, aliases, observations, and grouping evidence.
use std::collections::BTreeSet;

use crate::{BaseItemKind, MediaItem, VirtualItemId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MediaProvider {
    Tmdb,
    Imdb,
    Tvdb,
    MusicBrainz,
    MusicBrainzRecording,
    /// Internal identity derived from a provider-matched parent series.
    SeriesGroup,
}

impl MediaProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tmdb => "tmdb",
            Self::Imdb => "imdb",
            Self::Tvdb => "tvdb",
            Self::MusicBrainz => "musicbrainz",
            Self::MusicBrainzRecording => "musicbrainz-recording",
            Self::SeriesGroup => "series-group",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "tmdb" => Some(Self::Tmdb),
            "imdb" => Some(Self::Imdb),
            "tvdb" => Some(Self::Tvdb),
            "musicbrainz" => Some(Self::MusicBrainz),
            "musicbrainz-recording" => Some(Self::MusicBrainzRecording),
            "series-group" => Some(Self::SeriesGroup),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MediaKind {
    Movie,
    Series,
    Season,
    Episode,
    Audio,
    MusicAlbum,
    MusicArtist,
}

impl MediaKind {
    pub const ALL: [Self; 7] = [
        Self::Movie,
        Self::Series,
        Self::Season,
        Self::Episode,
        Self::Audio,
        Self::MusicAlbum,
        Self::MusicArtist,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Season => "season",
            Self::Episode => "episode",
            Self::Audio => "audio",
            Self::MusicAlbum => "musicalbum",
            Self::MusicArtist => "musicartist",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "movie" => Some(Self::Movie),
            "series" => Some(Self::Series),
            "season" => Some(Self::Season),
            "episode" => Some(Self::Episode),
            "audio" => Some(Self::Audio),
            "musicalbum" => Some(Self::MusicAlbum),
            "musicartist" => Some(Self::MusicArtist),
            _ => None,
        }
    }

    pub fn from_item_kind(kind: &BaseItemKind) -> Option<Self> {
        match kind {
            BaseItemKind::Movie => Some(Self::Movie),
            BaseItemKind::Series => Some(Self::Series),
            BaseItemKind::Season => Some(Self::Season),
            BaseItemKind::Episode => Some(Self::Episode),
            BaseItemKind::Audio => Some(Self::Audio),
            BaseItemKind::MusicAlbum => Some(Self::MusicAlbum),
            BaseItemKind::MusicArtist => Some(Self::MusicArtist),
            _ => None,
        }
    }

    /// Playable items expose sources. Containers only group their children.
    pub fn has_media_sources(self) -> bool {
        matches!(self, Self::Movie | Self::Episode | Self::Audio)
    }
}

/// The things Jellyfin identifies by their name alone. The same name is the same
/// entry on every server, so these share one ID ([`NamedEntry`]).
///
/// `MusicArtist` is left out on purpose, although Jellyfin finds artists by name
/// too. Copies of an artist are already merged by their MusicBrainz ID
/// ([`MediaKind::MusicArtist`]), which tells two artists of the same name apart.
/// Songs and albums link to their artists by name and ID only, so merging by name
/// could not, and one artist would get two competing identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NamedKind {
    Genre,
    MusicGenre,
    Studio,
    Person,
    Year,
}

impl NamedKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Genre => "genre",
            Self::MusicGenre => "musicgenre",
            Self::Studio => "studio",
            Self::Person => "person",
            Self::Year => "year",
        }
    }

    /// The kind of items with this `Type`.
    pub fn from_type(name: &str) -> Option<Self> {
        match name {
            "Genre" => Some(Self::Genre),
            "MusicGenre" => Some(Self::MusicGenre),
            "Studio" => Some(Self::Studio),
            "Person" => Some(Self::Person),
            "Year" => Some(Self::Year),
            _ => None,
        }
    }

    pub fn from_item_kind(kind: &BaseItemKind) -> Option<Self> {
        Self::from_type(kind.as_str())
    }

    /// The kind of the genres that an item of this `Type` lists.
    pub fn genre_of(item: &str) -> Self {
        const MUSIC: [&str; 5] = [
            "Audio",
            "AudioBook",
            "MusicAlbum",
            "MusicArtist",
            "MusicVideo",
        ];
        if MUSIC.iter().any(|music| music.eq_ignore_ascii_case(item)) {
            Self::MusicGenre
        } else {
            Self::Genre
        }
    }
}

/// What a genre, studio, person or year is, whichever server names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NamedEntry {
    pub kind: NamedKind,
    /// Equal for all spellings that are one entry on a Jellyfin server.
    pub key: String,
}

impl NamedEntry {
    /// `None` if nothing is left of the name. Jellyfin derives an entry's ID from
    /// the folder it would keep the entry in, so names that lead to the same
    /// folder are the same entry, such as "Warner Bros." and "Warner Bros".
    pub fn new(kind: NamedKind, name: &str) -> Option<Self> {
        let key: String = Self::key_of(name).collect();
        (!key.is_empty()).then_some(Self { kind, key })
    }

    /// Whether two names of the same kind are one entry. Allocates nothing, for
    /// comparing the names of a whole library.
    pub fn same_name(left: &str, right: &str) -> bool {
        let mut key = Self::key_of(left).peekable();
        left == right || (key.peek().is_some() && key.eq(Self::key_of(right)))
    }

    fn key_of(name: &str) -> impl Iterator<Item = char> + '_ {
        let invalid = |c: char| c < ' ' || "\"<>|:*?\\/".contains(c);
        let folder = name.trim_matches(move |c: char| invalid(c) || c.is_whitespace());
        let folder = folder.trim_end_matches('.').chars();
        folder.flat_map(move |c| if invalid(c) { ' ' } else { c }.to_lowercase())
    }
}

/// Only provider identities or numbered children of a matched series can
/// authorize cross-server substitution. Titles alone never establish identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MediaAlias {
    pub provider: MediaProvider,
    pub kind: MediaKind,
    pub provider_id: String,
}

impl MediaAlias {
    /// The merged series of a season or episode that is identified by its place
    /// in it.
    pub fn series_id(&self) -> Option<&str> {
        if self.provider != MediaProvider::SeriesGroup {
            return None;
        }
        self.provider_id
            .split_once(":season:")
            .map(|(series, _)| series)
    }

    /// The same place in the series `id`.
    pub fn in_series(&self, id: &str) -> Self {
        let place = self.series_id().map_or("", |series| {
            self.provider_id.strip_prefix(series).unwrap_or_default()
        });
        Self {
            provider_id: format!("{id}{place}"),
            ..self.clone()
        }
    }

    pub fn from_item(item: &MediaItem) -> BTreeSet<Self> {
        let Some(kind) = MediaKind::from_item_kind(&item.item_type) else {
            return BTreeSet::new();
        };
        let range_suffix = if kind == MediaKind::Episode
            && item
                .extra
                .get("IndexNumberEnd")
                .is_some_and(|end| !end.is_null())
        {
            let Some(start) = item.number("IndexNumber").filter(|n| *n >= 0) else {
                return BTreeSet::new();
            };
            let Some(end) = episode_end(item, start) else {
                return BTreeSet::new();
            };
            range_suffix(start, end)
        } else {
            String::new()
        };

        Self::from_provider_ids(kind, item.provider_ids.as_ref(), &range_suffix)
    }

    pub fn from_provider_ids(
        kind: MediaKind,
        ids: Option<&serde_json::Value>,
        range_suffix: &str,
    ) -> BTreeSet<Self> {
        let Some(provider_ids) = ids.and_then(|ids| ids.as_object()) else {
            return BTreeSet::new();
        };
        let id = |key: &str| {
            provider_ids.iter().find_map(|(name, value)| {
                let value = value.as_str()?.trim();
                (name.eq_ignore_ascii_case(key) && !value.is_empty()).then_some(value)
            })
        };
        // Track IDs identify a specific release track. A recording may occur on
        // multiple releases, so never use it to bridge two different track IDs.
        let music_id = match kind {
            MediaKind::MusicArtist => id("MusicBrainzArtist"),
            MediaKind::MusicAlbum => id("MusicBrainzAlbum"),
            MediaKind::Audio => id("MusicBrainzTrack"),
            _ => {
                return [
                    (MediaProvider::Tmdb, "Tmdb"),
                    (MediaProvider::Imdb, "Imdb"),
                    (MediaProvider::Tvdb, "Tvdb"),
                ]
                .into_iter()
                .filter_map(|(provider, key)| {
                    let value = id(key)?;
                    let value = if provider == MediaProvider::Imdb {
                        value.to_ascii_lowercase()
                    } else {
                        value.to_string()
                    };
                    Some(Self {
                        provider,
                        kind,
                        provider_id: format!("{value}{range_suffix}"),
                    })
                })
                .collect()
            }
        };
        let (provider, provider_id) = if let Some(track_or_container) = music_id {
            (
                MediaProvider::MusicBrainz,
                track_or_container.to_ascii_lowercase(),
            )
        } else if let (MediaKind::Audio, Some(recording)) = (kind, id("MusicBrainzRecording")) {
            let album = id("MusicBrainzAlbum").unwrap_or_default();
            (
                MediaProvider::MusicBrainzRecording,
                format!("{recording}:{album}").to_ascii_lowercase(),
            )
        } else {
            return BTreeSet::new();
        };
        BTreeSet::from([Self {
            provider,
            kind,
            provider_id,
        }])
    }

    /// A numbered season belongs to its matched series regardless of its
    /// localized title or missing/inconsistent season-level provider metadata.
    /// Missing numbers must not be confused with season zero (specials).
    pub fn for_season(item: &MediaItem, series_group_id: &str) -> Option<Self> {
        (item.item_type == BaseItemKind::Season).then_some(())?;
        Some(SeriesPosition::of(item)?.alias(series_group_id))
    }

    pub fn for_episode(item: &MediaItem, series_group_id: &str) -> Option<Self> {
        (item.item_type == BaseItemKind::Episode).then_some(())?;
        Some(SeriesPosition::of(item)?.alias(series_group_id))
    }
}

/// A child's coordinates can be read before its series has a merged ID.
#[derive(Clone, Copy)]
pub enum SeriesPosition {
    Season(i64),
    Episode { season: i64, start: i64, end: i64 },
}

impl SeriesPosition {
    pub fn of(item: &MediaItem) -> Option<Self> {
        let number = || item.number("IndexNumber").filter(|n| *n >= 0);
        match item.item_type {
            BaseItemKind::Season => Some(Self::Season(number()?)),
            BaseItemKind::Episode => {
                let season = item.number("ParentIndexNumber").filter(|n| *n >= 0)?;
                let start = number()?;
                Some(Self::Episode {
                    season,
                    start,
                    end: episode_end(item, start)?,
                })
            }
            _ => None,
        }
    }

    pub fn alias(self, series: &str) -> MediaAlias {
        let (kind, provider_id) = match self {
            Self::Season(number) => (MediaKind::Season, format!("{series}:season:{number}")),
            Self::Episode { season, start, end } => {
                let range = range_suffix(start, end);
                (
                    MediaKind::Episode,
                    format!("{series}:season:{season}:episode:{start}{range}"),
                )
            }
        };
        MediaAlias {
            provider: MediaProvider::SeriesGroup,
            kind,
            provider_id,
        }
    }
}

fn episode_end(item: &MediaItem, start: i64) -> Option<i64> {
    match item.extra.get("IndexNumberEnd") {
        Some(end) if !end.is_null() => end.as_i64().filter(|end| *end >= start),
        _ => Some(start),
    }
}

/// A combined episode is not a playback substitute for its first episode.
/// Preserve legacy single-episode keys, but qualify ranges on every alias.
fn range_suffix(start: i64, end: i64) -> String {
    if end == start {
        String::new()
    } else {
        format!(":range:{start}-{end}")
    }
}

impl MediaAlias {
    /// Storage representation for the `provider` DB column. New rows are
    /// qualified with the media kind (`tmdb:series`) so a movie and a show
    /// sharing the same numeric provider ID never merge. Legacy rows written
    /// before show support contain only `tmdb`/`imdb`/`tvdb` and are read
    /// back as movies.
    pub fn storage_provider(&self) -> String {
        format!("{}:{}", self.provider.as_str(), self.kind.as_str())
    }

    pub fn parse_storage(provider: &str, provider_id: &str) -> Option<Self> {
        if let Some((provider_part, kind_part)) = provider.split_once(':') {
            Some(Self {
                provider: MediaProvider::parse(provider_part)?,
                kind: MediaKind::parse(kind_part)?,
                provider_id: provider_id.to_string(),
            })
        } else {
            Some(Self {
                provider: MediaProvider::parse(provider)?,
                kind: MediaKind::Movie,
                provider_id: provider_id.to_string(),
            })
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaObservation {
    pub virtual_media_id: VirtualItemId,
    pub kind: MediaKind,
    pub aliases: BTreeSet<MediaAlias>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn music_aliases_distinguish_releases_and_ignore_shared_artist_and_album_tags() {
        let aliases = |kind: &str, ids: serde_json::Value| {
            let item = serde_json::from_value(
                json!({"Id":"item","Type":kind,"Name":"Same","ProviderIds":ids}),
            )
            .unwrap();
            MediaAlias::from_item(&item)
        };
        let track = |id: &str| {
            aliases(
                "Audio",
                json!({"MusicBrainzTrack":id,"MusicBrainzRecording":"shared","MusicBrainzAlbum":"album"}),
            )
        };
        assert_eq!(track("A"), track(" a "));
        assert!(track("a").is_disjoint(&track("b")));
        let recording = |album: &str| {
            aliases(
                "Audio",
                json!({"MusicBrainzRecording":"shared","MusicBrainzAlbum":album}),
            )
        };
        assert_eq!(recording("first").len(), 1);
        assert!(recording("first").is_disjoint(&recording("second")));
        assert!(aliases(
            "Audio",
            json!({"MusicBrainzAlbum":"album","MusicBrainzArtist":"artist","Tmdb":"1"})
        )
        .is_empty());
        assert!(aliases("MusicAlbum", json!({"MusicBrainzReleaseGroup":"group"})).is_empty());
        for alias in track("a").into_iter().chain(recording("first")) {
            assert_eq!(
                MediaAlias::parse_storage(&alias.storage_provider(), &alias.provider_id),
                Some(alias)
            );
        }
    }

    #[test]
    fn combined_episode_ranges_never_alias_single_episodes() {
        let item = |end| {
            serde_json::from_value::<MediaItem>(json!({"Id": "episode", "Type": "Episode", "ParentIndexNumber": 1, "IndexNumber": 1, "IndexNumberEnd": end, "ProviderIds": {"Tvdb": "42"}})).unwrap()
        };
        let single = item(json!(null));
        assert_eq!(
            MediaAlias::for_episode(&single, "show"),
            MediaAlias::for_episode(&item(json!(1)), "show")
        );
        assert_ne!(
            MediaAlias::for_episode(&single, "show"),
            MediaAlias::for_episode(&item(json!(2)), "show")
        );
        assert!(MediaAlias::from_item(&single).is_disjoint(&MediaAlias::from_item(&item(json!(2)))));
        assert_ne!(
            MediaAlias::for_episode(&item(json!(2)), "show"),
            MediaAlias::for_episode(&item(json!(3)), "show")
        );
        for end in [json!(0), json!(-1), json!("2"), json!(1.5)] {
            assert!(MediaAlias::for_episode(&item(end.clone()), "show").is_none());
            assert!(MediaAlias::from_item(&item(end)).is_empty());
        }
    }

    #[test]
    fn episode_identity_requires_explicit_coordinates_and_matched_series() {
        let item = |name, season, episode| {
            serde_json::from_value::<MediaItem>(json!({
                "Id": name, "Type": "Episode", "Name": name,
                "ParentIndexNumber": season, "IndexNumber": episode
            }))
            .unwrap()
        };
        let english = item("Rebirth", json!(1), json!(1));
        let german = item("Wiedergeburt", json!(1), json!(1));
        let alias = MediaAlias::for_episode(&english, "show").unwrap();
        assert_eq!(
            Some(alias.clone()),
            MediaAlias::for_episode(&german, "show")
        );
        assert_ne!(
            Some(alias.clone()),
            MediaAlias::for_episode(&german, "other")
        );
        assert_ne!(
            Some(alias.clone()),
            MediaAlias::for_episode(&item("Next", json!(1), json!(2)), "show")
        );
        for invalid in [json!(null), json!(-1), json!("1"), json!(1.5)] {
            assert_eq!(
                MediaAlias::for_episode(&item("Invalid", invalid.clone(), json!(1)), "show"),
                None
            );
            assert_eq!(
                MediaAlias::for_episode(&item("Invalid", json!(1), invalid), "show"),
                None
            );
        }
        assert!(MediaAlias::for_episode(&item("Special", json!(0), json!(1)), "show").is_some());
        assert_eq!(
            MediaAlias::parse_storage(&alias.storage_provider(), &alias.provider_id),
            Some(alias)
        );
    }

    #[test]
    fn season_identity_uses_parent_and_number_not_name_or_provider_ids() {
        let season = |name, number, ids| {
            serde_json::from_value::<MediaItem>(json!({
                "Id": name, "Type": "Season", "Name": name,
                "IndexNumber": number, "ProviderIds": ids
            }))
            .unwrap()
        };
        let english = season("Season 1", 1, json!({"Tmdb": "100"}));
        let german = season("Staffel 1", 1, json!({"Imdb": "tt200"}));
        let alias = MediaAlias::for_season(&english, "show-a").unwrap();
        assert_eq!(
            Some(alias.clone()),
            MediaAlias::for_season(&german, "show-a")
        );
        assert_ne!(
            Some(alias.clone()),
            MediaAlias::for_season(&german, "show-b")
        );
        assert_ne!(
            Some(alias.clone()),
            MediaAlias::for_season(&season("Season 2", 2, json!({"Tmdb": "100"})), "show-a")
        );
        assert_eq!(
            MediaAlias::parse_storage(&alias.storage_provider(), &alias.provider_id),
            Some(alias)
        );
    }

    #[test]
    fn unknown_or_invalid_season_numbers_are_not_specials() {
        for number in [json!(null), json!(-1), json!("1"), json!(1.5)] {
            let item = serde_json::from_value(json!({
                "Id": "season", "Type": "Season", "IndexNumber": number
            }))
            .unwrap();
            assert_eq!(MediaAlias::for_season(&item, "show"), None);
        }
        let missing = serde_json::from_value(json!({"Id": "season", "Type": "Season"})).unwrap();
        assert_eq!(MediaAlias::for_season(&missing, "show"), None);
        let specials =
            serde_json::from_value(json!({"Id": "season", "Type": "Season", "IndexNumber": 0}))
                .unwrap();
        assert_eq!(
            MediaAlias::for_season(&specials, "show")
                .unwrap()
                .provider_id,
            "show:season:0"
        );
    }
}
