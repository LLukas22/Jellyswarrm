//! Jellyfin protocol enumeration types and wire-compatible representations.
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An enumeration whose names on the wire are listed once. Names Jellyfin adds
/// later round-trip through the last variant.
macro_rules! wire_names {
    ($(#[$meta:meta])* $kind:ident, $other:ident {
        $($(#[$variant_meta:meta])* $variant:ident = $name:literal,)+
    }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum $kind {
            $($(#[$variant_meta])* $variant,)+
            $other(String),
        }

        impl $kind {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $name,)+
                    Self::$other(name) => name,
                }
            }
        }

        impl Serialize for $kind {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $kind {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let name = String::deserialize(deserializer)?;
                Ok(match name.as_str() {
                    $($name => Self::$variant,)+
                    _ => Self::$other(name),
                })
            }
        }
    };
}

wire_names!(BaseItemKind, Unknown {
    AggregateFolder = "AggregateFolder",
    Audio = "Audio",
    AudioBook = "AudioBook",
    BasePluginFolder = "BasePluginFolder",
    Book = "Book",
    BoxSet = "BoxSet",
    Channel = "Channel",
    ChannelFolderItem = "ChannelFolderItem",
    CollectionFolder = "CollectionFolder",
    Episode = "Episode",
    Folder = "Folder",
    Genre = "Genre",
    ManualPlaylistsFolder = "ManualPlaylistsFolder",
    Movie = "Movie",
    LiveTvChannel = "LiveTvChannel",
    LiveTvProgram = "LiveTvProgram",
    MusicAlbum = "MusicAlbum",
    MusicArtist = "MusicArtist",
    MusicGenre = "MusicGenre",
    MusicVideo = "MusicVideo",
    Person = "Person",
    Photo = "Photo",
    PhotoAlbum = "PhotoAlbum",
    Playlist = "Playlist",
    PlaylistsFolder = "PlaylistsFolder",
    Program = "Program",
    Recording = "Recording",
    Season = "Season",
    Series = "Series",
    Studio = "Studio",
    Trailer = "Trailer",
    TvChannel = "TvChannel",
    TvProgram = "TvProgram",
    UserRootFolder = "UserRootFolder",
    UserView = "UserView",
    Video = "Video",
    Year = "Year",
});

impl Default for BaseItemKind {
    fn default() -> Self {
        Self::Unknown(String::new())
    }
}

wire_names!(
    #[derive(Default)]
    CollectionType, UnknownVariant {
        #[default]
        Unknown = "unknown",
        Movies = "movies",
        TvShows = "tvshows",
        Music = "music",
        MusicVideos = "musicvideos",
        Trailers = "trailers",
        HomeVideos = "homevideos",
        BoxSets = "boxsets",
        Books = "books",
        Photos = "photos",
        LiveTv = "livetv",
        Playlists = "playlists",
        Folders = "folders",
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum ItemSortBy {
    Default,
    AiredSeasonOrder,
    Album,
    AlbumArtist,
    Artist,
    Budget,
    CommunityRating,
    CriticRating,
    DateCreated,
    DateLastContentAdded,
    DatePlayed,
    EpisodeOrder,
    IndexNumber,
    StartDate,
    InheritedParentalRating,
    IsFolder,
    IsUnplayed,
    Name,
    OfficialRating,
    Overview,
    ParentIndexNumber,
    Path,
    PlayCount,
    PremiereDate,
    ProductionYear,
    Random,
    Revenue,
    Runtime,
    SeriesDatePlayed,
    SeriesSortName,
    SortName,
    Studio,
    #[serde(other)]
    Unknown,
}

impl std::str::FromStr for ItemSortBy {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let json_str = format!("\"{}\"", s);
        Ok(serde_json::from_str(&json_str).unwrap_or(ItemSortBy::Unknown))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub enum SortOrder {
    #[default]
    Ascending,
    Descending,
}

impl std::str::FromStr for SortOrder {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("Descending") {
            Ok(SortOrder::Descending)
        } else {
            Ok(SortOrder::Ascending)
        }
    }
}
