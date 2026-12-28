//! Own authorization-service configuration and compose focused user, API-key, mapping, and session operations.
use jellyswarrm_media::ServerId;
use sqlx::{Row, SqlitePool};
use tracing::{debug, info};

use crate::{
    domain::security::{
        generate_token, EncryptedPassword, EncryptionError, EncryptionKey, HashedPassword, Password,
    },
    domain::user_id::UserId,
    libraries::view_preferences::ViewPreferences,
    persistence::epochs::{self, EpochCache},
    protocol::{
        authorization::Authorization,
        caller::{normalize_device, Device},
    },
    servers::storage::Server,
};

pub(crate) use crate::auth::credentials::LocalCredential;
pub(crate) use crate::auth::models::AuthorizationSession;
pub(crate) use crate::auth::models::CredentialFormat;
pub(crate) use crate::auth::models::LocalUser;
pub(crate) use crate::auth::models::MappingAuth;
pub(crate) use crate::auth::models::ServerMapping;
pub(crate) use crate::auth::models::VirtualUserApiKey;

/// What a token stands for, with the login that holds its backend sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CallerCredential {
    Login(i64),
    ApplicationKey(i64),
}

impl CallerCredential {
    pub(crate) fn login_id(self) -> i64 {
        match self {
            Self::Login(id) | Self::ApplicationKey(id) => id,
        }
    }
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

const PREFERENCE_DOMAINS: &[&epochs::Epoch] = &[&epochs::VIEW_PREFERENCES, &epochs::AUTH];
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

/// One of a user's mappings, and whether a login is signed in with it.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct SessionBinding {
    pub(crate) mapping_id: i64,
    #[sqlx(try_from = "i64")]
    pub(crate) server_id: ServerId,
    /// The backend refused the saved password.
    pub(crate) rejected: bool,
    pub(crate) bound: bool,
    pub(crate) updated_at: chrono::DateTime<chrono::Utc>,
}

/// Shared account lookups, invalidated when their source tables change.
#[derive(Clone, Debug)]
struct AuthCaches {
    view_preferences: EpochCache<UserId, Option<std::sync::Arc<ViewPreferences>>>,
    credentials: EpochCache<[u8; 32], Option<CachedCredential>>,
    sessions: EpochCache<(String, Option<i64>), CachedSessions>,
    mapped_servers: EpochCache<String, std::sync::Arc<[Server]>>,
    bindings: EpochCache<(String, i64), std::sync::Arc<[SessionBinding]>>,
}

impl Default for AuthCaches {
    fn default() -> Self {
        const IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
        Self {
            // Deleting a user also removes their preferences via ON DELETE CASCADE.
            view_preferences: EpochCache::new(PREFERENCE_DOMAINS, 10_000, IDLE),
            credentials: EpochCache::new(AUTH_DOMAINS, 20_000, IDLE),
            sessions: EpochCache::new(SESSION_DOMAINS, 20_000, IDLE),
            mapped_servers: EpochCache::new(SESSION_DOMAINS, 10_000, IDLE),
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
    /// Encrypts the credentials in `server_mappings`.
    mapping_key: EncryptionKey,
    /// Encrypts the backend tokens of client logins.
    session_key: EncryptionKey,
    /// Old installations encrypted some mappings with it.
    admin_password: Password,
}

mod api_keys;
mod authorization_sessions;
mod server_mappings;
mod users;
mod view_preferences;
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

    /// Production construction, shared with full HTTP fixtures.
    pub(crate) async fn from_config(
        pool: SqlitePool,
        config: &crate::config::AppConfig,
    ) -> anyhow::Result<Self> {
        let mut authorization =
            Self::with_secret(pool, &config.session_key, config.password.clone())?;
        authorization.preserve_upstream_device_ids = config.preserve_upstream_device_ids;
        authorization.retire_plaintext_sessions().await?;
        Ok(authorization)
    }

    pub(crate) fn with_secret(
        pool: SqlitePool,
        secret: &[u8],
        admin_password: Password,
    ) -> Result<Self, EncryptionError> {
        Ok(Self {
            pool,
            session_changes: tokio::sync::watch::channel(()).0,
            library_changes: tokio::sync::broadcast::channel(128).0,
            caches: AuthCaches::default(),
            preserved_devices: moka::future::Cache::builder()
                .time_to_idle(std::time::Duration::from_secs(3600))
                .build(),
            preserve_upstream_device_ids: false,
            mapping_key: EncryptionKey::for_mappings(secret)?,
            session_key: EncryptionKey::for_authorization_sessions(secret)?,
            admin_password,
        })
    }

    #[cfg(test)]
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self::with_secret(pool, &[7; 64], "admin".into()).unwrap()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod login_migration_tests;
