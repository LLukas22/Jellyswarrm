//! Jellyfin protocol enumeration types and wire-compatible representations.
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BaseItemKind {
    AggregateFolder,
    Audio,
    AudioBook,
    BasePluginFolder,
    Book,
    BoxSet,
    Channel,
    ChannelFolderItem,
    CollectionFolder,
    Episode,
    Folder,
    Genre,
    ManualPlaylistsFolder,
    Movie,
    LiveTvChannel,
    LiveTvProgram,
    MusicAlbum,
    MusicArtist,
    MusicGenre,
    MusicVideo,
    Person,
    Photo,
    PhotoAlbum,
    Playlist,
    PlaylistsFolder,
    Program,
    Recording,
    Season,
    Series,
    Studio,
    Trailer,
    TvChannel,
    TvProgram,
    UserRootFolder,
    UserView,
    Video,
    Year,
    Unknown(String),
}

impl BaseItemKind {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::AggregateFolder => "AggregateFolder",
            Self::Audio => "Audio",
            Self::AudioBook => "AudioBook",
            Self::BasePluginFolder => "BasePluginFolder",
            Self::Book => "Book",
            Self::BoxSet => "BoxSet",
            Self::Channel => "Channel",
            Self::ChannelFolderItem => "ChannelFolderItem",
            Self::CollectionFolder => "CollectionFolder",
            Self::Episode => "Episode",
            Self::Folder => "Folder",
            Self::Genre => "Genre",
            Self::ManualPlaylistsFolder => "ManualPlaylistsFolder",
            Self::Movie => "Movie",
            Self::LiveTvChannel => "LiveTvChannel",
            Self::LiveTvProgram => "LiveTvProgram",
            Self::MusicAlbum => "MusicAlbum",
            Self::MusicArtist => "MusicArtist",
            Self::MusicGenre => "MusicGenre",
            Self::MusicVideo => "MusicVideo",
            Self::Person => "Person",
            Self::Photo => "Photo",
            Self::PhotoAlbum => "PhotoAlbum",
            Self::Playlist => "Playlist",
            Self::PlaylistsFolder => "PlaylistsFolder",
            Self::Program => "Program",
            Self::Recording => "Recording",
            Self::Season => "Season",
            Self::Series => "Series",
            Self::Studio => "Studio",
            Self::Trailer => "Trailer",
            Self::TvChannel => "TvChannel",
            Self::TvProgram => "TvProgram",
            Self::UserRootFolder => "UserRootFolder",
            Self::UserView => "UserView",
            Self::Video => "Video",
            Self::Year => "Year",
            Self::Unknown(name) => name,
        }
    }
}

impl Serialize for BaseItemKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for BaseItemKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "AggregateFolder" => Ok(BaseItemKind::AggregateFolder),
            "Audio" => Ok(BaseItemKind::Audio),
            "AudioBook" => Ok(BaseItemKind::AudioBook),
            "BasePluginFolder" => Ok(BaseItemKind::BasePluginFolder),
            "Book" => Ok(BaseItemKind::Book),
            "BoxSet" => Ok(BaseItemKind::BoxSet),
            "Channel" => Ok(BaseItemKind::Channel),
            "ChannelFolderItem" => Ok(BaseItemKind::ChannelFolderItem),
            "CollectionFolder" => Ok(BaseItemKind::CollectionFolder),
            "Episode" => Ok(BaseItemKind::Episode),
            "Folder" => Ok(BaseItemKind::Folder),
            "Genre" => Ok(BaseItemKind::Genre),
            "ManualPlaylistsFolder" => Ok(BaseItemKind::ManualPlaylistsFolder),
            "Movie" => Ok(BaseItemKind::Movie),
            "LiveTvChannel" => Ok(BaseItemKind::LiveTvChannel),
            "LiveTvProgram" => Ok(BaseItemKind::LiveTvProgram),
            "MusicAlbum" => Ok(BaseItemKind::MusicAlbum),
            "MusicArtist" => Ok(BaseItemKind::MusicArtist),
            "MusicGenre" => Ok(BaseItemKind::MusicGenre),
            "MusicVideo" => Ok(BaseItemKind::MusicVideo),
            "Person" => Ok(BaseItemKind::Person),
            "Photo" => Ok(BaseItemKind::Photo),
            "PhotoAlbum" => Ok(BaseItemKind::PhotoAlbum),
            "Playlist" => Ok(BaseItemKind::Playlist),
            "PlaylistsFolder" => Ok(BaseItemKind::PlaylistsFolder),
            "Program" => Ok(BaseItemKind::Program),
            "Recording" => Ok(BaseItemKind::Recording),
            "Season" => Ok(BaseItemKind::Season),
            "Series" => Ok(BaseItemKind::Series),
            "Studio" => Ok(BaseItemKind::Studio),
            "Trailer" => Ok(BaseItemKind::Trailer),
            "TvChannel" => Ok(BaseItemKind::TvChannel),
            "TvProgram" => Ok(BaseItemKind::TvProgram),
            "UserRootFolder" => Ok(BaseItemKind::UserRootFolder),
            "UserView" => Ok(BaseItemKind::UserView),
            "Video" => Ok(BaseItemKind::Video),
            "Year" => Ok(BaseItemKind::Year),
            _ => Ok(BaseItemKind::Unknown(s)),
        }
    }
}

impl Default for BaseItemKind {
    fn default() -> Self {
        Self::Unknown("".to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum CollectionType {
    #[default]
    Unknown,
    Movies,
    TvShows,
    Music,
    MusicVideos,
    Trailers,
    HomeVideos,
    BoxSets,
    Books,
    Photos,
    LiveTv,
    Playlists,
    Folders,
    UnknownVariant(String),
}

impl CollectionType {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Unknown => "unknown",
            Self::Movies => "movies",
            Self::TvShows => "tvshows",
            Self::Music => "music",
            Self::MusicVideos => "musicvideos",
            Self::Trailers => "trailers",
            Self::HomeVideos => "homevideos",
            Self::BoxSets => "boxsets",
            Self::Books => "books",
            Self::Photos => "photos",
            Self::LiveTv => "livetv",
            Self::Playlists => "playlists",
            Self::Folders => "folders",
            Self::UnknownVariant(value) => value,
        }
    }
}

impl Serialize for CollectionType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CollectionType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "unknown" => Ok(CollectionType::Unknown),
            "movies" => Ok(CollectionType::Movies),
            "tvshows" => Ok(CollectionType::TvShows),
            "music" => Ok(CollectionType::Music),
            "musicvideos" => Ok(CollectionType::MusicVideos),
            "trailers" => Ok(CollectionType::Trailers),
            "homevideos" => Ok(CollectionType::HomeVideos),
            "boxsets" => Ok(CollectionType::BoxSets),
            "books" => Ok(CollectionType::Books),
            "photos" => Ok(CollectionType::Photos),
            "livetv" => Ok(CollectionType::LiveTv),
            "playlists" => Ok(CollectionType::Playlists),
            "folders" => Ok(CollectionType::Folders),
            _ => Ok(CollectionType::UnknownVariant(s)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) enum ItemSortBy {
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
pub(crate) enum SortOrder {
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
