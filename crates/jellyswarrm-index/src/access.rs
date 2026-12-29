//! Which copies an account can use, based on its Jellyfin settings and folders.
use jellyswarrm_media::{
    normalize_media_id, BaseItemKind, CollectionType, ItemId, ItemsResponseVariants,
};
use serde_json::{Map, Value};
use std::sync::Arc;

use crate::digest;

/// A query whose complete answer the indexer keeps.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// Everything in one library, named by the backend's ID.
    Library(String),
    /// Everybody or everything the libraries mention: `Persons`, `Genres`, …
    Directory(&'static str),
    /// What only one account sees: its playlists, and the TV channels, which
    /// belong to no library.
    Own,
}

/// Names a copy: what it holds, and for whom.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CopyKey {
    pub source: Source,
    /// Digest of the settings that shape the answer. Accounts with the same
    /// audience get the same one.
    pub audience: u64,
}

/// One shared copy to scan.
#[derive(Debug, PartialEq)]
pub struct Library {
    pub key: CopyKey,
    /// For display.
    pub name: String,
    /// It is for movies, or for anything.
    pub has_movies: bool,
}

/// The library keys and display names for one set of permissions.
#[derive(Debug, PartialEq)]
pub struct Libraries {
    entries: Vec<Library>,
    /// The folder that holds all of them.
    root: Option<ItemId>,
    access: u64,
    /// Grouped folders can hide a library from the list.
    complete: bool,
    looks: u64,
}

impl Libraries {
    pub fn libraries(&self) -> &[Library] {
        &self.entries
    }

    /// Each shared copy to scan besides the libraries, with its display name.
    pub fn directories(&self) -> impl Iterator<Item = (CopyKey, &'static str)> + '_ {
        let names = DIRECTORIES.into_iter().map(|(name, _)| name);
        names.map(|name| (self.directory(name), name))
    }

    fn directory(&self, name: &'static str) -> CopyKey {
        CopyKey {
            source: Source::Directory(name),
            audience: self.access,
        }
    }

    fn keys(&self) -> impl Iterator<Item = &CopyKey> {
        self.entries.iter().map(|library| &library.key)
    }

    /// Bind private items and home screen settings to a member of this group.
    pub fn for_account(self: &Arc<Self>, id: &str, settings: Settings) -> Option<View> {
        (self.access == digest(settings.access)).then(|| View {
            libraries: Arc::clone(self),
            own: CopyKey {
                source: Source::Own,
                audience: digest(id),
            },
            home: settings.home,
            hides_played: settings.hides_played,
        })
    }
}

/// The copies available to one account.
#[derive(Debug, PartialEq)]
pub struct View {
    libraries: Arc<Libraries>,
    own: CopyKey,
    home: u64,
    hides_played: bool,
}

impl View {
    pub fn own(&self) -> &CopyKey {
        &self.own
    }

    /// A complete inventory requires both the libraries and private items.
    pub fn all(&self) -> Option<impl Iterator<Item = &CopyKey>> {
        self.libraries
            .complete
            .then(|| self.libraries.keys().chain([&self.own]))
    }

    /// The copies that everybody with the same access uses.
    pub fn shared(&self) -> impl Iterator<Item = CopyKey> + '_ {
        let directories = self.libraries.directories().map(|(key, _)| key);
        self.libraries.keys().cloned().chain(directories)
    }

    /// Whether Latest leaves out what the account has played.
    pub fn hides_played(&self) -> bool {
        self.hides_played
    }

    pub(super) fn access(&self) -> u64 {
        self.libraries.access
    }

    /// Digest of the libraries, which can change without a change of access.
    pub(super) fn contents(&self) -> u64 {
        digest(self.libraries.keys().collect::<Vec<_>>())
    }

    pub(super) fn library(&self, id: &str) -> Option<&CopyKey> {
        let source = Source::Library(normalize_media_id(id));
        self.libraries.keys().find(|key| key.source == source)
    }

    pub(super) fn directory(&self, name: &'static str) -> CopyKey {
        self.libraries.directory(name)
    }

    pub fn is_library(&self, id: ItemId) -> bool {
        self.libraries.keys().any(
            |key| matches!(&key.source, Source::Library(library) if ItemId::new(library) == id),
        )
    }

    /// Whether `id` is the folder that holds the libraries. It changes whenever
    /// one is added, renamed or removed.
    pub fn is_root(&self, id: ItemId) -> bool {
        self.libraries.root == Some(id)
    }

    /// Home screen changes alone do not revoke access.
    pub fn has_same_access(&self, other: &Self) -> bool {
        self.access() == other.access() && self.libraries.keys().eq(other.libraries.keys())
    }

    /// Whether this only adds libraries to `other`. With other permissions,
    /// something can be gone as well.
    pub fn extends(&self, other: &Self) -> bool {
        let mut known = other.libraries.keys();
        self.access() == other.access()
            && known.all(|key| self.libraries.keys().any(|own| own == key))
    }

    pub fn uses(&self, key: &CopyKey) -> bool {
        match key.source {
            Source::Library(_) => self.libraries.keys().any(|library| library == key),
            Source::Directory(_) => key.audience == self.access(),
            Source::Own => *key == self.own,
        }
    }
}

/// The directories a global search reads, by path, with the parameter Jellyfin
/// Web adds. Their entries cannot be inferred from the items: they have IDs and
/// visibility rules of their own.
pub const DIRECTORIES: [(&str, Option<(&str, &str)>); 6] = [
    (
        "Persons",
        Some(("ExcludePersonTypes", "Artist,AlbumArtist")),
    ),
    ("Artists", None),
    ("Artists/AlbumArtists", None),
    ("Genres", None),
    ("Years", None),
    ("Studios", None),
];

/// Settings that choose libraries. The rest of the relevant ones hide single
/// items, whatever library they are in.
const FOLDER_SETTINGS: &[&str] = &[
    "BlockedChannels",
    "BlockedMediaFolders",
    "EnableAllChannels",
    "EnableAllFolders",
    "EnableLiveTvAccess",
    "EnabledChannels",
    "EnabledFolders",
    "GroupedFolders",
];
/// Settings that only arrange the libraries on the home screen.
const HOME_SETTINGS: &[&str] = &["DisplayCollectionsView", "MyMediaExcludes", "OrderedViews"];
/// Settings that change nothing about the items an account gets. Any other
/// setting, also one of a future Jellyfin, separates accounts.
const IRRELEVANT_SETTINGS: &[&str] = &[
    // Policy
    "AccessSchedules",
    "AuthenticationProviderId",
    "EnableAllDevices",
    "EnableAudioPlaybackTranscoding",
    "EnableCollectionManagement",
    "EnableContentDeletion",
    "EnableContentDeletionFromFolders",
    "EnableContentDownloading",
    "EnableLiveTvManagement",
    "EnableLyricManagement",
    "EnableMediaConversion",
    "EnableMediaPlayback",
    "EnablePlaybackRemuxing",
    "EnablePublicSharing",
    "EnableRemoteAccess",
    "EnableRemoteControlOfOtherUsers",
    "EnableSharedDeviceControl",
    "EnableSubtitleManagement",
    "EnableSyncTranscoding",
    "EnableUserPreferenceAccess",
    "EnableVideoPlaybackTranscoding",
    "EnabledDevices",
    "ForceRemoteSourceTranscoding",
    "InvalidLoginAttemptCount",
    "IsAdministrator",
    "IsDisabled",
    "IsHidden",
    "LoginAttemptsBeforeLockout",
    "MaxActiveSessions",
    "PasswordResetProviderId",
    "RemoteClientBitrateLimit",
    "SyncPlayAccess",
    // Configuration
    "AudioLanguagePreference",
    "CastReceiverId",
    "EnableLocalPassword",
    "EnableNextEpisodeAutoPlay",
    "HidePlayedInLatest",
    "LatestItemsExcludes",
    "PlayDefaultAudioTrack",
    "RememberAudioSelections",
    "RememberSubtitleSelections",
    "SubtitleLanguagePreference",
    "SubtitleMode",
];

/// What matters of an account's settings.
#[derive(Clone, Copy)]
pub struct Settings {
    pub access: Access,
    /// Digest of [`HOME_SETTINGS`].
    home: u64,
    /// See [`View::hides_played`].
    hides_played: bool,
}

/// Digests of an account's settings. Accounts with equal ones see the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Access {
    /// What hides single items.
    restrictions: u64,
    /// Which libraries there are.
    folders: u64,
}

impl Access {
    fn of(settings: [&Map<String, Value>; 2]) -> Self {
        let select = |folders: bool| {
            let settings = settings.into_iter().flatten();
            settings
                .filter(|(key, _)| !IRRELEVANT_SETTINGS.contains(&key.as_str()))
                .filter(|(key, _)| !HOME_SETTINGS.contains(&key.as_str()))
                .filter(|(key, _)| FOLDER_SETTINGS.contains(&key.as_str()) == folders)
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
        };
        Self {
            restrictions: digest(select(false)),
            folders: digest(select(true)),
        }
    }

    /// Keep only the keys and names needed to plan reads of these folders.
    pub fn libraries(self, libraries: ItemsResponseVariants) -> Arc<Libraries> {
        let access = digest(self);
        let mut entries = Vec::new();
        let mut root = None;
        let mut complete = true;
        let looks = digest(
            libraries
                .items()
                .iter()
                .map(|library| {
                    (
                        &library.id,
                        &library.name,
                        format!("{:?}", library.image_tags),
                    )
                })
                .collect::<Vec<_>>(),
        );
        for library in libraries.into_items() {
            let kind = library.collection_type.as_ref();
            if library.item_type != BaseItemKind::CollectionFolder {
                let own = matches!(
                    kind,
                    Some(CollectionType::Playlists | CollectionType::LiveTv)
                );
                complete &= own;
                continue;
            }
            root = root.or(library.parent_id.as_deref().map(ItemId::new));
            // Whether a collection is visible depends on what it contains.
            let collections = kind == Some(&CollectionType::BoxSets);
            let key = CopyKey {
                source: Source::Library(normalize_media_id(&library.id)),
                audience: if collections {
                    access
                } else {
                    self.restrictions
                },
            };
            entries.push(Library {
                key,
                name: library.name.unwrap_or_else(|| "?".into()),
                has_movies: matches!(kind, None | Some(CollectionType::Movies)),
            });
        }
        Arc::new(Libraries {
            entries,
            root,
            access,
            complete,
            looks,
        })
    }
}

/// An account with its settings.
#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct User {
    id: String,
    #[serde(default)]
    name: String,
    policy: Option<Map<String, Value>>,
    configuration: Option<Map<String, Value>>,
}

impl User {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What it signs in with, in any casing.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the backend refuses everything the account asks for, always or
    /// at some times of the day.
    pub fn is_locked_out(&self) -> bool {
        let setting = |name: &str| self.policy.as_ref()?.get(name);
        let schedules = setting("AccessSchedules").and_then(Value::as_array);
        setting("IsDisabled") == Some(&Value::Bool(true))
            || schedules.is_some_and(|schedules| !schedules.is_empty())
    }

    /// `None` if the backend does not tell what the account may see.
    pub fn settings(self) -> Option<(String, Settings)> {
        let policy = self.policy?;
        let configuration = self.configuration.unwrap_or_default();
        let home = HOME_SETTINGS.iter().map(|key| configuration.get(*key));
        let home = home.map(|value| value.map(Value::to_string));
        let settings = Settings {
            access: Access::of([&policy, &configuration]),
            home: digest(home.collect::<Vec<_>>()),
            // This is Jellyfin's default.
            hides_played: configuration.get("HidePlayedInLatest") != Some(&Value::Bool(false)),
        };
        Some((normalize_media_id(&self.id), settings))
    }
}
