//! Represent stable media identities, aliases, observations, and grouping evidence.
use std::collections::BTreeSet;

use crate::protocol::models::{enums::BaseItemKind, MediaItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum MediaProvider {
    Tmdb,
    Imdb,
    Tvdb,
    MusicBrainz,
    MusicBrainzRecording,
    /// Internal identity derived from a provider-matched parent series.
    SeriesGroup,
    /// Opt-in fallback (`merge_by_title_year`): normalized title and year.
    TitleYear,
}

impl MediaProvider {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Tmdb => "tmdb",
            Self::Imdb => "imdb",
            Self::Tvdb => "tvdb",
            Self::MusicBrainz => "musicbrainz",
            Self::MusicBrainzRecording => "musicbrainz-recording",
            Self::SeriesGroup => "series-group",
            Self::TitleYear => "title-year",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "tmdb" => Some(Self::Tmdb),
            "imdb" => Some(Self::Imdb),
            "tvdb" => Some(Self::Tvdb),
            "musicbrainz" => Some(Self::MusicBrainz),
            "musicbrainz-recording" => Some(Self::MusicBrainzRecording),
            "series-group" => Some(Self::SeriesGroup),
            "title-year" => Some(Self::TitleYear),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum MediaKind {
    Movie,
    Series,
    Season,
    Episode,
    Audio,
    MusicAlbum,
    MusicArtist,
}

impl MediaKind {
    pub(crate) const ALL: [Self; 7] = [
        Self::Movie,
        Self::Series,
        Self::Season,
        Self::Episode,
        Self::Audio,
        Self::MusicAlbum,
        Self::MusicArtist,
    ];

    pub(crate) fn as_str(self) -> &'static str {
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

    pub(crate) fn parse(value: &str) -> Option<Self> {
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

    pub(crate) fn from_item_kind(kind: &BaseItemKind) -> Option<Self> {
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
    pub(crate) fn has_media_sources(self) -> bool {
        matches!(self, Self::Movie | Self::Episode | Self::Audio)
    }
}

/// Only provider identities or numbered children of a matched series can
/// authorize cross-server substitution. Titles alone never establish identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct MediaAlias {
    pub(crate) provider: MediaProvider,
    pub(crate) kind: MediaKind,
    pub(crate) provider_id: String,
}

impl MediaAlias {
    /// Parent series of an episode identified by matched series coordinates.
    pub(crate) fn episode_series_id(&self) -> Option<&str> {
        if self.provider != MediaProvider::SeriesGroup || self.kind != MediaKind::Episode {
            return None;
        }
        self.provider_id
            .split_once(":season:")
            .map(|(series, _)| series)
    }

    pub(crate) fn from_item(item: &MediaItem) -> BTreeSet<Self> {
        let Some(kind) = MediaKind::from_item_kind(&item.item_type) else {
            return BTreeSet::new();
        };
        let range_suffix = if kind == MediaKind::Episode {
            let Some(suffix) = Self::episode_range_suffix(item) else {
                return BTreeSet::new();
            };
            suffix
        } else {
            String::new()
        };

        Self::from_provider_ids(kind, item.provider_ids.as_ref(), &range_suffix)
    }

    pub(crate) fn from_provider_ids(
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

    /// Emergency fallback identities for a movie or series: its normalized
    /// title (and original title, when different) with its production year.
    /// Only used when `merge_by_title_year` is on. Items without a year get
    /// none, and conflicting provider IDs keep a group from being published
    /// (see `title_year_conflict`).
    pub(crate) fn title_year(item: &MediaItem) -> BTreeSet<Self> {
        let kind = match item.item_type {
            BaseItemKind::Movie => MediaKind::Movie,
            BaseItemKind::Series => MediaKind::Series,
            _ => return BTreeSet::new(),
        };
        let Some(year) = item.production_year.map(i64::from).or_else(|| {
            item.extra
                .get("ProductionYear")
                .or_else(|| item.extra.get("productionYear"))
                .and_then(serde_json::Value::as_i64)
        }) else {
            return BTreeSet::new();
        };
        [item.name.as_deref(), item.original_title.as_deref()]
            .into_iter()
            .flatten()
            .map(normalize_title)
            .filter(|title| !title.is_empty())
            .map(|title| Self {
                provider: MediaProvider::TitleYear,
                kind,
                provider_id: format!("{title}:{year}"),
            })
            .collect()
    }

    /// `from_item` plus, with `merge_by_title_year`, the title-and-year
    /// fallback identities.
    pub(crate) fn from_item_with(item: &MediaItem, title_year: bool) -> BTreeSet<Self> {
        let mut aliases = Self::from_item(item);
        if title_year {
            aliases.extend(Self::title_year(item));
        }
        aliases
    }

    /// A numbered season belongs to its matched series regardless of its
    /// localized title or missing/inconsistent season-level provider metadata.
    /// Missing numbers must not be confused with season zero (specials).
    pub(crate) fn for_season(item: &MediaItem, series_group_id: &str) -> Option<Self> {
        if item.item_type != BaseItemKind::Season {
            return None;
        }
        let number = item
            .extra
            .get("IndexNumber")
            .or_else(|| item.extra.get("indexNumber"))?
            .as_i64()?;
        if number < 0 {
            return None;
        }
        Some(Self {
            provider: MediaProvider::SeriesGroup,
            kind: MediaKind::Season,
            provider_id: format!("{series_group_id}:season:{number}"),
        })
    }

    /// Episode titles and episode-level provider metadata can differ between
    /// localized copies. Use the matched series and explicit coordinates.
    pub(crate) fn for_episode(item: &MediaItem, series_group_id: &str) -> Option<Self> {
        if item.item_type != BaseItemKind::Episode {
            return None;
        }
        let number = |upper, lower| {
            item.extra
                .get(upper)
                .or_else(|| item.extra.get(lower))?
                .as_i64()
        };
        let season = number("ParentIndexNumber", "parentIndexNumber")?;
        let episode = number("IndexNumber", "indexNumber")?;
        if season < 0 || episode < 0 {
            return None;
        }
        let range_suffix = Self::episode_range_suffix(item)?;
        Some(Self {
            provider: MediaProvider::SeriesGroup,
            kind: MediaKind::Episode,
            provider_id: format!(
                "{series_group_id}:season:{season}:episode:{episode}{range_suffix}"
            ),
        })
    }

    /// A combined episode is not a playback substitute for its first episode.
    /// Preserve legacy single-episode keys, but qualify ranges on every alias.
    fn episode_range_suffix(item: &MediaItem) -> Option<String> {
        let end = item
            .extra
            .get("IndexNumberEnd")
            .or_else(|| item.extra.get("indexNumberEnd"));
        let Some(end) = end.filter(|value| !value.is_null()) else {
            return Some(String::new());
        };
        let end = end.as_i64()?;
        let start = item
            .extra
            .get("IndexNumber")
            .or_else(|| item.extra.get("indexNumber"))?
            .as_i64()?;
        if start < 0 || end < start {
            return None;
        }
        Some(if end == start {
            String::new()
        } else {
            format!(":range:{start}-{end}")
        })
    }
}

/// Lowercase letters and digits of any script, single-spaced. Punctuation
/// and spacing differences (`Spider-Man: No Way Home` vs `Spider Man No Way
/// Home`) do not prevent a title match.
fn normalize_title(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A group joined through title-and-year aliases must not contain two
/// different IDs from the same provider for the same kind: that is two
/// different titles sharing a name and year (a remake, a same-named show).
pub(crate) fn title_year_conflict<'a>(aliases: impl IntoIterator<Item = &'a MediaAlias>) -> bool {
    let aliases = aliases.into_iter().collect::<Vec<_>>();
    if !aliases
        .iter()
        .any(|alias| alias.provider == MediaProvider::TitleYear)
    {
        return false;
    }
    let mut seen = std::collections::HashMap::new();
    aliases
        .into_iter()
        .filter(|alias| {
            matches!(
                alias.provider,
                MediaProvider::Tmdb | MediaProvider::Imdb | MediaProvider::Tvdb
            )
        })
        .any(|alias| {
            let previous = seen.insert((alias.provider, alias.kind), alias.provider_id.as_str());
            previous.is_some_and(|previous| previous != alias.provider_id)
        })
}

impl MediaAlias {
    /// Storage representation for the `provider` DB column. New rows are
    /// qualified with the media kind (`tmdb:series`) so a movie and a show
    /// sharing the same numeric provider ID never merge. Legacy rows written
    /// before show support contain only `tmdb`/`imdb`/`tvdb` and are read
    /// back as movies.
    pub(crate) fn storage_provider(&self) -> String {
        format!("{}:{}", self.provider.as_str(), self.kind.as_str())
    }

    pub(crate) fn parse_storage(provider: &str, provider_id: &str) -> Option<Self> {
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
pub(crate) struct MediaObservation {
    pub(crate) virtual_media_id: crate::domain::ids::VirtualItemId,
    pub(crate) kind: MediaKind,
    pub(crate) aliases: BTreeSet<MediaAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StableMediaGroup {
    pub(crate) virtual_media_id: crate::domain::ids::VirtualItemId,
    pub(crate) active_member_count: usize,
    pub(crate) ambiguous: bool,
    pub(crate) published: bool,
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
            serde_json::from_value(json!({"Id": "season", "Type": "Season", "indexNumber": 0}))
                .unwrap();
        assert_eq!(
            MediaAlias::for_season(&specials, "show")
                .unwrap()
                .provider_id,
            "show:season:0"
        );
    }
}
