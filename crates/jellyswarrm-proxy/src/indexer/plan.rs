//! Decide who reads what from a backend, so that everything is read once.
//!
//! Jellyfin hides items from some accounts: by library, age rating or tag. Two
//! accounts under the same restrictions get the same items in every library
//! that both can open. So one of them reads each library for all of them, and
//! 200 accounts without restrictions cost one scan per library.
//!
//! Drawing a plan takes one request for all accounts' settings, and one per
//! distinct access for its list of libraries. A backend that does not list its
//! accounts is asked for each one that is signed in.
use std::{
    collections::{hash_map::Entry, HashMap},
    sync::Arc,
};

use http::StatusCode;
use jellyswarrm_index::access::{Access, CopyKey, Libraries, Library, Settings, User, View};
use jellyswarrm_media::normalize_media_id;

use super::{account::Account, get, patient_timeout};
use crate::{
    auth::service::{AuthorizationSession, MappingAuth},
    error::ApplicationError,
    media::storage::ReconciliationGeneration,
    servers::Server,
    services::Services,
    upstream::execute_json_request,
};

/// Every copy to keep.
pub(super) type Plan = Vec<Planned>;

#[derive(Clone)]
pub(super) struct Planned {
    pub(super) key: CopyKey,
    /// For the log.
    pub(super) name: String,
    /// It is a library that can have movies in it.
    pub(super) has_movies: bool,
    /// The account that reads it for everyone.
    pub(super) reader: Arc<Account>,
    /// What the reader may see, which is what the copy is for.
    access: Access,
}

/// What a backend says about its accounts' access.
pub(super) struct Rules {
    known: Known,
    libraries: HashMap<Access, Arc<Libraries>>,
    /// From after the backend answered. Whatever an account got from it since
    /// is something it may see.
    pub(super) as_of: ReconciliationGeneration,
}

/// Accounts of a backend, also those that nobody signed in as.
#[derive(Default)]
pub(super) struct Known {
    /// By the backend's ID.
    settings: HashMap<String, Settings>,
    /// The ID by the name in lower case.
    ids: HashMap<String, String>,
}

impl Known {
    fn settings(&self, id: &str) -> Option<Settings> {
        self.settings.get(&normalize_media_id(id)).copied()
    }

    /// What the account that `auth` signs in as may see.
    pub(super) fn linked(&self, auth: &MappingAuth) -> Option<Access> {
        let id = match auth {
            MappingAuth::Password { username, .. } => self.ids.get(&username.to_lowercase())?,
            MappingAuth::QuickConnect {
                backend_user_id, ..
            } => backend_user_id,
        };
        Some(self.settings(id)?.access)
    }

    pub(super) fn access(&self, account: &Account) -> Option<Access> {
        Some(self.settings(&account.id)?.access)
    }
}

impl Rules {
    /// Ask for the libraries of each distinct access among `accounts`.
    /// `before` spares asking for those that it has.
    pub(super) async fn load(
        state: &Services,
        server: &Server,
        accounts: &[Arc<Account>],
        known: Known,
        before: Option<Rules>,
    ) -> Result<Self, ApplicationError> {
        let mut rules = Self {
            known,
            libraries: before.map(|rules| rules.libraries).unwrap_or_default(),
            as_of: state.media_storage.begin_media_reconciliation().await?,
        };
        let groups = rules.groups(accounts);
        let timeout = patient_timeout(state).await;
        let current = |access: &Access, _: &mut _| groups.iter().any(|(group, _)| group == access);
        rules.libraries.retain(current);
        for (access, members) in groups {
            if let Entry::Vacant(entry) = rules.libraries.entry(access) {
                // Hidden libraries are only left out of the home screen.
                let hidden = [("includeHidden", "true")];
                let libraries = first(&members, |session| {
                    let mut request = get(session, server, "UserViews", &hidden);
                    *request.timeout_mut() = Some(timeout);
                    execute_json_request(&state.reqwest_client, request)
                });
                entry.insert(access.libraries(libraries.await?));
            }
        }
        Ok(rules)
    }

    /// The accounts with each access.
    fn groups(&self, accounts: &[Arc<Account>]) -> Vec<(Access, Vec<Arc<Account>>)> {
        let mut groups: Vec<(Access, Vec<Arc<Account>>)> = Vec::new();
        for account in accounts {
            let Some(access) = self.known.access(account) else {
                continue;
            };
            match groups.iter_mut().find(|(other, _)| *other == access) {
                Some((_, members)) => members.push(Arc::clone(account)),
                None => groups.push((access, vec![Arc::clone(account)])),
            }
        }
        groups
    }

    /// What each of `accounts` can see, and who reads it. The first account of
    /// those with the same access is preferred.
    pub(super) fn assign(&self, accounts: &[Arc<Account>]) -> (Plan, HashMap<String, Arc<View>>) {
        let mut plan = Plan::new();
        let mut views = HashMap::new();
        let mut add = |key: CopyKey, name: &str, has_movies, reader: &Arc<Account>, access| {
            if !plan.iter().any(|planned| planned.key == key) {
                plan.push(Planned {
                    key,
                    name: name.to_owned(),
                    has_movies,
                    reader: Arc::clone(reader),
                    access,
                });
            }
        };
        for (access, members) in self.groups(accounts) {
            let Some(libraries) = self.libraries.get(&access) else {
                continue;
            };
            for Library {
                key,
                name,
                has_movies,
            } in libraries.libraries()
            {
                add(key.clone(), name, *has_movies, &members[0], access);
            }
            for (key, name) in libraries.directories() {
                add(key, name, false, &members[0], access);
            }
            for account in members {
                let Some(settings) = self.known.settings(&account.id) else {
                    continue;
                };
                let Some(view) = libraries.for_account(&account.id, settings) else {
                    continue;
                };
                if account.is_active() {
                    add(
                        view.own().clone(),
                        "Playlists and channels",
                        false,
                        &account,
                        access,
                    );
                }
                views.insert(account.id.clone(), Arc::new(view));
            }
        }
        (plan, views)
    }
}

/// What `accounts` may see. Jellyfin lists all accounts to any of them. If
/// something in between hides that list, each is asked for itself, and `before`
/// spares asking those that nobody uses, except for one with each access: it
/// lists the libraries for the others.
pub(super) async fn known_accounts(
    state: &Services,
    server: &Server,
    accounts: &[Arc<Account>],
    before: Option<&Rules>,
) -> Result<Known, ApplicationError> {
    let timeout = patient_timeout(state).await;
    let users = first(accounts, |session| {
        let mut request = get(session, server, "Users", &[]);
        *request.timeout_mut() = Some(timeout);
        execute_json_request::<Vec<User>>(&state.reqwest_client, request)
    });
    match users.await {
        Ok(users) => {
            let mut ids = HashMap::new();
            let mut settings = HashMap::new();
            let mut complete = true;
            for user in users.into_iter().filter(|user| !user.is_locked_out()) {
                ids.insert(user.name().to_lowercase(), user.id().to_owned());
                let own = user.settings();
                complete &= own.is_some();
                settings.extend(own);
            }
            if complete {
                return Ok(Known { settings, ids });
            }
        }
        Err(ApplicationError::UpstreamStatus(status))
            if status.is_client_error() && status != StatusCode::UNAUTHORIZED => {}
        Err(error) => return Err(error),
    }
    let mut known = Known::default();
    for account in accounts {
        let unused = !account.is_active() && account.is_planned();
        let before = before.filter(|_| unused);
        let before = before.and_then(|rules| rules.known.settings(&account.id));
        let is_current = |before: &Settings| {
            let mut asked = known.settings.values();
            asked.any(|asked| asked.access == before.access)
        };
        if let Some(settings) = before.filter(is_current) {
            let id = normalize_media_id(&account.id);
            known.settings.insert(id, settings);
            continue;
        }
        match own_settings(state, server, account).await {
            Ok(own) => known.settings.extend(own),
            Err(_) if account.is_rejected() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(known)
}

/// `None` if the account can be locked out.
pub(super) async fn own_settings(
    state: &Services,
    server: &Server,
    account: &Account,
) -> Result<Option<(String, Settings)>, ApplicationError> {
    let path = format!("Users/{}", account.id);
    let session = account.session();
    let mut request = get(&session, server, &path, &[]);
    *request.timeout_mut() = Some(patient_timeout(state).await);
    let user = execute_json_request::<User>(&state.reqwest_client, request).await;
    let user = user.inspect_err(|error| account.note_failure(session, error))?;
    if user.is_locked_out() {
        return Ok(None);
    }
    let hidden = ApplicationError::InvalidUpstreamPayload("an account without a policy");
    user.settings().ok_or(hidden).map(Some)
}

/// Whether the reader still gets the same as everybody else who uses the copy.
pub(super) async fn may_read(
    state: &Services,
    server: &Server,
    planned: &Planned,
) -> Result<bool, ApplicationError> {
    let own = own_settings(state, server, &planned.reader).await?;
    Ok(own.is_some_and(|(_, settings)| settings.access == planned.access))
}

/// The first answer an account gets. Those with an ended session are passed over.
async fn first<T, F>(
    accounts: &[Arc<Account>],
    ask: impl Fn(&AuthorizationSession) -> F,
) -> Result<T, ApplicationError>
where
    F: std::future::Future<Output = Result<T, ApplicationError>>,
{
    let mut failure = ApplicationError::Unavailable;
    for account in accounts {
        let session = account.session();
        match ask(&session).await {
            Ok(answer) => return Ok(answer),
            Err(error) => {
                account.note_failure(session, &error);
                failure = error;
                if !account.is_rejected() {
                    break;
                }
            }
        }
    }
    Err(failure)
}
