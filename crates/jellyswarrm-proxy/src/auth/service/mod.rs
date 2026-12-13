//! Own authorization-service configuration and compose focused user, API-key, mapping, and session operations.
use sqlx::{Row, SqlitePool};
use tracing::{debug, info};

use crate::domain::ids::ServerId;
use crate::domain::security::{
    decrypt_password, decrypt_password_with_key_material, encrypt_password, is_legacy_plaintext,
    EncryptedPassword, HashedPassword, MappingEncryptionKey, Password,
};
use crate::persistence::epochs::EpochCache;
use crate::servers::storage::Server;
use crate::{domain::security::generate_token, protocol::authorization::Authorization};

pub(crate) use super::credentials::LocalCredential;
pub(crate) use super::models::{
    AuthorizationSession, CredentialFormat, LocalUser, MappingAuth, ServerMapping,
    VirtualUserApiKey,
};
use crate::protocol::device::{normalize_device, Device};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CallerCredential {
    Login(i64),
    ApplicationKey(i64),
}

/// Declared first in every function that writes users, logins, API keys,
/// sessions or server mappings: dropped last, after the commit, it discards
/// the cached lookups below. Early returns and rollbacks discard them too.
pub(crate) struct AuthChange;

impl Drop for AuthChange {
    fn drop(&mut self) {
        crate::persistence::epochs::AUTH.bump();
    }
}

const AUTH_DOMAINS: &[&crate::persistence::epochs::Epoch] = &[&crate::persistence::epochs::AUTH];
const SESSION_DOMAINS: &[&crate::persistence::epochs::Epoch] = &[
    &crate::persistence::epochs::AUTH,
    &crate::persistence::epochs::SERVERS,
];

/// A token's user, kept by the token's SHA-256 so the cache holds no token.
#[derive(Clone)]
struct CachedCredential {
    user: LocalUser,
    credential: CallerCredential,
    login_id: i64,
    api_key: bool,
    /// When the login was last marked used, so a request marks it at most
    /// every ten minutes, as before.
    last_used_at: std::sync::Arc<std::sync::atomic::AtomicI64>,
}

#[derive(Clone)]
struct CachedSessions {
    sessions: std::sync::Arc<[(AuthorizationSession, Server)]>,
    /// The earliest expiry among them; the entry is reloaded from then on.
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Mapping ID, server ID, saved password rejected, login already bound, last mapping edit.
pub(crate) type SessionBinding = (i64, i64, bool, bool, chrono::DateTime<chrono::Utc>);

/// Lookups every authenticated request makes, until an auth write.
#[derive(Clone, Debug)]
struct AuthCaches {
    credentials: EpochCache<[u8; 32], Option<CachedCredential>>,
    sessions: EpochCache<(String, Option<CallerCredential>), CachedSessions>,
    mapped_servers: EpochCache<String, std::sync::Arc<[Server]>>,
    read_only_keys: EpochCache<[u8; 32], bool>,
    bindings: EpochCache<(String, i64), std::sync::Arc<[SessionBinding]>>,
}

impl Default for AuthCaches {
    fn default() -> Self {
        const IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
        Self {
            credentials: EpochCache::new(AUTH_DOMAINS, 20_000, IDLE),
            sessions: EpochCache::new(SESSION_DOMAINS, 20_000, IDLE),
            mapped_servers: EpochCache::new(SESSION_DOMAINS, 10_000, IDLE),
            read_only_keys: EpochCache::new(AUTH_DOMAINS, 20_000, IDLE),
            bindings: EpochCache::new(SESSION_DOMAINS, 10_000, IDLE),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct UserAuthorizationService {
    pub(crate) session_changes: tokio::sync::watch::Sender<()>,
    /// Mapping changes concern one viewer. A completed binding concerns one login.
    pub(crate) library_changes: tokio::sync::broadcast::Sender<(String, Option<i64>)>,
    pub(crate) pool: SqlitePool,
    caches: AuthCaches,
    preserved_devices: moka::future::Cache<String, std::sync::Arc<tokio::sync::Mutex<()>>>,
    preserve_upstream_device_ids: bool,
    mapping_key: Option<MappingEncryptionKey>,
    session_key: Option<MappingEncryptionKey>,
    legacy_admin_key: Option<HashedPassword>,
}

#[cfg(test)]
pub(crate) enum ServerReference<'a> {
    Server(&'a Server),
    Url(&'a str),
}

#[cfg(test)]
impl<'a> From<&'a Server> for ServerReference<'a> {
    fn from(server: &'a Server) -> Self {
        Self::Server(server)
    }
}

#[cfg(test)]
impl<'a> From<&'a str> for ServerReference<'a> {
    fn from(server_url: &'a str) -> Self {
        Self::Url(server_url)
    }
}

#[cfg(test)]
impl<'a> From<&'a &'a str> for ServerReference<'a> {
    fn from(server_url: &'a &'a str) -> Self {
        Self::Url(server_url)
    }
}

mod api_keys;
mod server_mappings;
pub(crate) use server_mappings::MappingCredentialError;
mod authorization_sessions;
mod users;
pub(crate) use users::LoginScreenError;

impl UserAuthorizationService {
    /// Jellyfin replaces an earlier token when a user authenticates again with
    /// the same upstream DeviceId. Keep the real player metadata on the proxy.
    pub(crate) fn upstream_login_device(&self, client: &Authorization) -> Authorization {
        let mut upstream = client.clone();
        upstream.token = None;
        if !self.preserve_upstream_device_ids
            || !Device::has_known_device_id(&normalize_device(&client.device_id))
        {
            upstream.device_id = generate_token();
        }
        upstream
    }

    /// Jellyfin rotates a preserved device's token immediately. Serialize the
    /// upstream exchange through local publication so competing sign-ins agree
    /// on which token wins, even for two mappings to the same backend account.
    pub(crate) async fn lock_preserved_device(
        &self,
        client: &Authorization,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        if !self.preserve_upstream_device_ids
            || !Device::has_known_device_id(&normalize_device(&client.device_id))
        {
            return None;
        }
        let lock = self
            .preserved_devices
            .get_with(client.device_id.clone(), async { Default::default() })
            .await;
        Some(lock.lock_owned().await)
    }

    /// Production construction, shared with full HTTP fixtures: mapping and
    /// session encryption are both keyed from the configured session secret.
    pub(crate) async fn from_config(
        pool: SqlitePool,
        config: &crate::config::AppConfig,
    ) -> anyhow::Result<Self> {
        let mapping_key = MappingEncryptionKey::from_session_key(&config.session_key)?;
        let mut authorization =
            Self::with_mapping_key(pool, mapping_key, (&config.password).into());
        authorization.preserve_upstream_device_ids = config.preserve_upstream_device_ids;
        authorization
            .enable_session_encryption(&config.session_key)
            .await?;
        Ok(authorization)
    }

    /// Use the persisted session secret in production. `new` remains available
    /// for legacy-format test fixtures that exercise old database rows.
    pub(crate) fn with_mapping_key(
        pool: SqlitePool,
        mapping_key: MappingEncryptionKey,
        legacy_admin_key: HashedPassword,
    ) -> Self {
        Self {
            pool,
            session_changes: tokio::sync::watch::channel(()).0,
            library_changes: tokio::sync::broadcast::channel(128).0,
            caches: AuthCaches::default(),
            preserved_devices: moka::future::Cache::builder()
                .time_to_idle(std::time::Duration::from_secs(3600))
                .build(),
            preserve_upstream_device_ids: false,
            mapping_key: Some(mapping_key),
            session_key: None,
            legacy_admin_key: Some(legacy_admin_key),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            session_changes: tokio::sync::watch::channel(()).0,
            library_changes: tokio::sync::broadcast::channel(128).0,
            caches: AuthCaches::default(),
            preserved_devices: moka::future::Cache::builder()
                .time_to_idle(std::time::Duration::from_secs(3600))
                .build(),
            preserve_upstream_device_ids: false,
            mapping_key: None,
            session_key: Some(MappingEncryptionKey::for_authorization_sessions(&[7; 64]).unwrap()),
            legacy_admin_key: None,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod login_migration_tests;
