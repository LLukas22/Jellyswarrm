//! Decide who reads what from a backend, so that everything is read once.
//!
//! Jellyfin hides items from some accounts: by library, age rating or tag. Two
//! accounts under the same restrictions get the same items in every library
//! that both can open. So one of them reads each library for all of them, and
//! 200 accounts without restrictions cost one scan per library.
//!
//! Drawing a plan takes one request for all accounts' settings, and one per
//! distinct access for its list of libraries. A backend that does not list its
//! accounts is asked by each for its own.
use std::{
    collections::{hash_map::Entry, HashMap},
    sync::Arc,
    time::Duration,
};

use http::StatusCode;
use jellyswarrm_media::{
    normalize_media_id, BaseItemKind, CollectionType, ItemsResponseVariants, MediaItem,
};
use serde_json::{Map, Value};

use super::{account::Account, digest, get, ItemId};
use crate::{
    error::ApplicationError, media::storage::ReconciliationGeneration, servers::Server,
    services::Services, upstream::execute_json_request,
};

/// Accounts unused for longer do not get libraries read ahead for them. They
/// are read when somebody uses such an account again.
const RECENT: Duration = Duration::from_secs(7 * 24 * 3600);

/// A query whose complete answer the indexer keeps.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Source {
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
pub(super) struct CopyKey {
    pub(super) source: Source,
    /// Digest of the settings that shape the answer. Accounts with the same
    /// audience get the same one.
    pub(super) audience: u64,
}

/// What an account can see, in terms of copies.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct View {
    pub(super) libraries: Vec<CopyKey>,
    /// Digest of all settings that shape answers. Accounts with the same access
    /// get the same from every library and [`Self::directory`].
    pub(super) access: u64,
    pub(super) own: CopyKey,
    /// The libraries and the account's own items are everything. Folders that
    /// Jellyfin groups for the account can hide a library from the list.
    pub(super) complete: bool,
    /// Digest of how the libraries look on the account's home screen.
    looks: u64,
}

impl View {
    pub(super) fn library(&self, id: &str) -> Option<&CopyKey> {
        let source = Source::Library(normalize_media_id(id));
        self.libraries.iter().find(|key| key.source == source)
    }

    pub(super) fn is_library(&self, id: ItemId) -> bool {
        let mut libraries = self.libraries.iter().map(|key| &key.source);
        libraries
            .any(|source| matches!(source, Source::Library(library) if ItemId::new(library) == id))
    }

    pub(super) fn directory(&self, name: &'static str) -> CopyKey {
        CopyKey {
            source: Source::Directory(name),
            audience: self.access,
        }
    }

    /// Whether both show the same libraries, and the same in them.
    pub(super) fn has_same_access(&self, other: &Self) -> bool {
        self.access == other.access && self.libraries == other.libraries
    }

    pub(super) fn uses(&self, key: &CopyKey) -> bool {
        match key.source {
            Source::Library(_) => self.libraries.contains(key),
            Source::Directory(_) => key.audience == self.access,
            Source::Own => *key == self.own,
        }
    }
}

/// The directories a global search reads, by path, with the parameter Jellyfin
/// Web adds. Their entries cannot be inferred from the items: they have IDs and
/// visibility rules of their own.
pub(super) const DIRECTORIES: [(&str, Option<(&str, &str)>); 6] = [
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
struct Settings {
    access: Access,
    /// Digest of [`HOME_SETTINGS`].
    home: u64,
}

/// Digests of an account's settings. Accounts with equal ones see the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Access {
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

    /// What an account with this access gets from `libraries`.
    fn view(self, libraries: &ItemsResponseVariants) -> View {
        let mut view = View {
            libraries: Vec::new(),
            access: digest(self),
            own: CopyKey {
                source: Source::Own,
                audience: 0,
            },
            complete: true,
            looks: 0,
        };
        let mut looks = Vec::new();
        for library in libraries.items() {
            looks.push((
                &library.id,
                &library.name,
                format!("{:?}", library.image_tags),
            ));
            let kind = library.collection_type.as_ref();
            if library.item_type != BaseItemKind::CollectionFolder {
                let own = matches!(
                    kind,
                    Some(CollectionType::Playlists | CollectionType::LiveTv)
                );
                view.complete &= own;
                continue;
            }
            // Whether a collection is visible depends on what it contains.
            let collections = kind == Some(&CollectionType::BoxSets);
            view.libraries.push(CopyKey {
                source: Source::Library(normalize_media_id(&library.id)),
                audience: if collections {
                    view.access
                } else {
                    self.restrictions
                },
            });
        }
        view.looks = digest(looks);
        view
    }
}

/// Every copy to keep.
pub(super) type Plan = Vec<Planned>;

#[derive(Clone)]
pub(super) struct Planned {
    pub(super) key: CopyKey,
    /// For the log.
    pub(super) name: String,
    /// The account that reads it for everyone.
    pub(super) reader: Arc<Account>,
}

/// What a backend says about its accounts' access.
pub(super) struct Rules {
    /// By the backend's ID of the account.
    accounts: HashMap<String, Settings>,
    libraries: HashMap<Access, ItemsResponseVariants>,
    /// From after the backend answered. Whatever an account got from it since
    /// is something it may see.
    pub(super) as_of: ReconciliationGeneration,
}

impl Rules {
    /// Ask for every account's settings, and for the libraries of each distinct
    /// access that matters now. `known` spares asking for libraries again.
    pub(super) async fn load(
        state: &Services,
        server: &Server,
        accounts: &[Arc<Account>],
        known: Option<Rules>,
    ) -> Result<Self, ApplicationError> {
        let mut rules = Self {
            accounts: settings(state, server, accounts).await?,
            libraries: known.map(|known| known.libraries).unwrap_or_default(),
            as_of: state.media_storage.begin_media_reconciliation().await?,
        };
        let groups = rules.groups(accounts);
        let current = |access: &Access, _: &mut _| groups.iter().any(|(group, _)| group == access);
        rules.libraries.retain(current);
        for (access, members) in groups {
            if let Entry::Vacant(entry) = rules.libraries.entry(access) {
                // Hidden libraries are only left out of the home screen.
                let hidden = [("includeHidden", "true")];
                let libraries = first(&members, |account| {
                    let request = get(&account.session(), server, "UserViews", &hidden);
                    execute_json_request(&state.reqwest_client, request)
                });
                entry.insert(libraries.await?);
            }
        }
        Ok(rules)
    }

    fn settings(&self, account: &Account) -> Option<Settings> {
        let id = normalize_media_id(&account.id);
        self.accounts.get(&id).copied()
    }

    /// Accounts that see the same, without groups that nobody used for long.
    /// One always remains, so that the first login finds an index.
    fn groups(&self, accounts: &[Arc<Account>]) -> Vec<(Access, Vec<Arc<Account>>)> {
        let mut groups: Vec<(Access, Vec<Arc<Account>>)> = Vec::new();
        for account in accounts {
            let Some(Settings { access, .. }) = self.settings(account) else {
                continue;
            };
            match groups.iter_mut().find(|(other, _)| *other == access) {
                Some((_, members)) => members.push(Arc::clone(account)),
                None => groups.push((access, vec![Arc::clone(account)])),
            }
        }
        let recent = |members: &[Arc<Account>]| {
            let used = members.iter().filter_map(|account| account.last_used());
            used.into_iter().any(|used| used.elapsed() < RECENT)
        };
        if groups.iter().any(|(_, members)| recent(members)) {
            groups.retain(|(_, members)| recent(members));
        } else {
            groups.truncate(1);
        }
        groups
    }

    /// What each of `accounts` can see, and who reads it. The first account of
    /// those with the same access is preferred.
    pub(super) fn assign(&self, accounts: &[Arc<Account>]) -> (Plan, HashMap<String, Arc<View>>) {
        let mut plan = Plan::new();
        let mut views = HashMap::new();
        let mut add = |key: CopyKey, name: &str, reader: &Arc<Account>| {
            if !plan.iter().any(|planned| planned.key == key) {
                plan.push(Planned {
                    key,
                    name: name.to_owned(),
                    reader: Arc::clone(reader),
                });
            }
        };
        for (access, members) in self.groups(accounts) {
            let Some(libraries) = self.libraries.get(&access) else {
                continue;
            };
            let view = access.view(libraries);
            for key in &view.libraries {
                let named = |library: &&MediaItem| {
                    key.source == Source::Library(normalize_media_id(&library.id))
                };
                let library = libraries.items().iter().find(named);
                let name = library.and_then(|library| library.name.as_deref());
                add(key.clone(), name.unwrap_or("?"), &members[0]);
            }
            for (directory, _) in DIRECTORIES {
                add(view.directory(directory), directory, &members[0]);
            }
            for account in members {
                let own = CopyKey {
                    source: Source::Own,
                    audience: digest(&account.id),
                };
                if account.is_active() {
                    add(own.clone(), "Playlists and channels", &account);
                }
                let home = self.settings(&account).map(|settings| settings.home);
                let view = View {
                    own,
                    looks: digest((view.looks, home)),
                    ..view.clone()
                };
                views.insert(account.id.clone(), Arc::new(view));
            }
        }
        (plan, views)
    }
}

/// An account with its settings.
#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct User {
    id: String,
    policy: Option<Map<String, Value>>,
    configuration: Option<Map<String, Value>>,
}

impl User {
    /// `None` if the backend does not tell what the account may see.
    fn settings(self) -> Option<(String, Settings)> {
        let policy = self.policy?;
        let configuration = self.configuration.unwrap_or_default();
        let home = HOME_SETTINGS.iter().map(|key| configuration.get(*key));
        let home = home.map(|value| value.map(Value::to_string));
        let settings = Settings {
            access: Access::of([&policy, &configuration]),
            home: digest(home.collect::<Vec<_>>()),
        };
        Some((normalize_media_id(&self.id), settings))
    }
}

/// The settings of `accounts` and maybe others, by backend ID. Jellyfin lists
/// all accounts to any of them.
async fn settings(
    state: &Services,
    server: &Server,
    accounts: &[Arc<Account>],
) -> Result<HashMap<String, Settings>, ApplicationError> {
    let users = first(accounts, |account| {
        let request = get(&account.session(), server, "Users", &[]);
        execute_json_request::<Vec<User>>(&state.reqwest_client, request)
    });
    match users.await {
        Ok(users) => {
            let settings: Option<_> = users.into_iter().map(User::settings).collect();
            if let Some(settings) = settings {
                return Ok(settings);
            }
        }
        Err(ApplicationError::UpstreamStatus(status))
            if status.is_client_error() && status != StatusCode::UNAUTHORIZED => {}
        Err(error) => return Err(error),
    }
    let mut settings = HashMap::new();
    for account in accounts {
        match own_settings(state, server, account).await {
            Ok(own) => settings.extend([own]),
            Err(_) if account.is_rejected() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(settings)
}

async fn own_settings(
    state: &Services,
    server: &Server,
    account: &Account,
) -> Result<(String, Settings), ApplicationError> {
    let path = format!("Users/{}", account.id);
    let request = get(&account.session(), server, &path, &[]);
    let user = execute_json_request::<User>(&state.reqwest_client, request).await;
    let user = user.inspect_err(|error| account.note_failure(error))?;
    let hidden = ApplicationError::InvalidUpstreamPayload("an account without a policy");
    user.settings().ok_or(hidden)
}

/// Whether `account` still gets the same from `key` as everybody else who uses
/// that copy.
pub(super) async fn may_read(
    state: &Services,
    server: &Server,
    account: &Account,
    key: &CopyKey,
) -> Result<bool, ApplicationError> {
    let (_, settings) = own_settings(state, server, account).await?;
    let view = account.view();
    Ok(view.is_some_and(|view| view.access == digest(settings.access) && view.uses(key)))
}

/// The first answer an account gets. Those with an ended session are passed over.
async fn first<T, F>(
    accounts: &[Arc<Account>],
    ask: impl Fn(&Account) -> F,
) -> Result<T, ApplicationError>
where
    F: std::future::Future<Output = Result<T, ApplicationError>>,
{
    let mut failure = ApplicationError::Unavailable;
    for account in accounts {
        match ask(account).await {
            Ok(answer) => return Ok(answer),
            Err(error) => {
                account.note_failure(&error);
                failure = error;
                if !account.is_rejected() {
                    break;
                }
            }
        }
    }
    Err(failure)
}
