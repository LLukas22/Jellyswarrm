//! Values stored per signed-in user, encrypted by Jellyswarrm and deleted
//! together with the user. Every call is bound to the current request's
//! caller; without one they fail.
//!
//! Store structured data as JSON. To update a value after something slow,
//! such as a request to another service, pass the [`Revision`] you read to
//! [`replace`]: it returns `false` if another request changed the value in the
//! meantime, so stale work never overwrites a newer write.
use crate::bindings::jellyswarrm::plugin::host;

/// A stored value and the revision it was read at.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret {
    pub value: String,
    pub revision: Revision,
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secret")
            .field("value", &"<redacted>")
            .field("revision", &self.revision)
            .finish()
    }
}

/// Opaque; pass it back to [`replace`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision(String);

/// Jellyswarrm couldn't answer, e.g. no signed-in user or a storage failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// The caller's value for `key`.
pub fn get(key: &str) -> Result<Option<Secret>, Error> {
    let secret = host::user_secret(key).map_err(Error)?;
    Ok(secret.map(|secret| Secret {
        value: secret.value,
        revision: Revision(secret.revision),
    }))
}

/// Create or overwrite the caller's value for `key`.
pub fn set(key: &str, value: &str) -> Result<(), Error> {
    host::set_user_secret(key, value).map_err(Error)
}

/// Remove the caller's value for `key` and return what it was, in one step:
/// anything written in between is removed too (e.g. a logout racing a login).
pub fn take(key: &str) -> Result<Option<Secret>, Error> {
    let secret = host::take_user_secret(key).map_err(Error)?;
    Ok(secret.map(|secret| Secret {
        value: secret.value,
        revision: Revision(secret.revision),
    }))
}

/// Replace the value (or remove it with `None`) only if `revision` is still
/// current.
pub fn replace(key: &str, revision: &Revision, value: Option<&str>) -> Result<bool, Error> {
    host::replace_user_secret(key, &revision.0, value).map_err(Error)
}
