//! Decide who reads what from a backend, so that everything is read once.
//!
//! Jellyfin hides items from some accounts: by library, age rating or tag. Two
//! accounts under the same restrictions get the same items in every library
//! that both can open. So one of them reads each library for all of them, and
//! 200 accounts without restrictions cost one scan per library.
//!
//! Drawing a plan takes one request for all accounts' settings, and one per
//! distinct access for its list of libraries. A backend that does not list its
//! accounts is asked only for the selected readers and active viewers.
use std::{
    collections::{hash_map::Entry, HashMap},
    sync::Arc,
};

use http::StatusCode;
use jellyswarrm_index::access::{Access, CopyKey, Libraries, Settings, User, View};
use jellyswarrm_media::normalize_media_id;

use super::{account::Account, get};
use crate::{
    auth::service::AuthorizationSession, error::ApplicationError,
    media::storage::ReconciliationGeneration, servers::Server, services::Services,
    upstream::execute_json_request,
};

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
    libraries: HashMap<Access, Arc<Libraries>>,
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
                let libraries = first(&members, |session| {
                    let request = get(session, server, "UserViews", &hidden);
                    execute_json_request(&state.reqwest_client, request)
                });
                entry.insert(access.libraries(libraries.await?));
            }
        }
        Ok(rules)
    }

    fn settings(&self, account: &Account) -> Option<Settings> {
        let id = normalize_media_id(&account.id);
        self.accounts.get(&id).copied()
    }

    /// Group the selected readers and viewers by access.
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
            for (key, name) in libraries.shared() {
                add(key, name, &members[0]);
            }
            for account in members {
                let Some(settings) = self.settings(&account) else {
                    continue;
                };
                let Some(view) = libraries.for_account(&account.id, settings) else {
                    continue;
                };
                if account.is_active() {
                    add(view.own().clone(), "Playlists and channels", &account);
                }
                views.insert(account.id.clone(), Arc::new(view));
            }
        }
        (plan, views)
    }
}

/// The settings of `accounts` and maybe others, by backend ID. Jellyfin lists
/// all accounts to any of them.
async fn settings(
    state: &Services,
    server: &Server,
    accounts: &[Arc<Account>],
) -> Result<HashMap<String, Settings>, ApplicationError> {
    let users = first(accounts, |session| {
        let request = get(session, server, "Users", &[]);
        execute_json_request::<Vec<User>>(&state.reqwest_client, request)
    });
    match users.await {
        Ok(users) => {
            let users = users.into_iter().filter(|user| !user.is_locked_out());
            let settings: Option<_> = users.map(User::settings).collect();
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
            Ok(own) => settings.extend(own),
            Err(_) if account.is_rejected() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(settings)
}

/// `None` if the account can be locked out.
pub(super) async fn own_settings(
    state: &Services,
    server: &Server,
    account: &Account,
) -> Result<Option<(String, Settings)>, ApplicationError> {
    let path = format!("Users/{}", account.id);
    let session = account.session();
    let request = get(&session, server, &path, &[]);
    let user = execute_json_request::<User>(&state.reqwest_client, request).await;
    let user = user.inspect_err(|error| account.note_failure(session, error))?;
    if user.is_locked_out() {
        return Ok(None);
    }
    let hidden = ApplicationError::InvalidUpstreamPayload("an account without a policy");
    user.settings().ok_or(hidden).map(Some)
}

/// Whether `account` still gets the same from `key` as everybody else who uses
/// that copy.
pub(super) async fn may_read(
    state: &Services,
    server: &Server,
    account: &Account,
    key: &CopyKey,
) -> Result<bool, ApplicationError> {
    let own = own_settings(state, server, account).await?;
    let (Some((_, settings)), Some(view)) = (own, account.view()) else {
        return Ok(false);
    };
    Ok(view.may_read(settings, key))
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
