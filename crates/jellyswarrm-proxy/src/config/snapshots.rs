//! Narrow views of the configuration: what startup builds from, and what a
//! request may read. AppConfig remains the persisted/backwards-compatible file envelope.
use super::{
    AppConfig, DebugUser, PreconfiguredServer, SessionKey, UrlSegment, CATALOG_CACHE_FRESH_SECS,
    CATALOG_CACHE_MAX_AGE_SECS, MIN_CATALOG_CACHE_MB,
};
use crate::auth::credentials::{is_argon2_hash, LocalCredential};
use crate::domain::security::{HashedPassword, Password};

/// Immutable, scoped administrator credentials, without configuration mutation.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AdminCredentials {
    username: String,
    password: Password,
    local_credential: LocalCredential,
}
impl AdminCredentials {
    pub(crate) fn username(&self) -> &str {
        &self.username
    }
    pub(crate) fn password(&self) -> Password {
        self.password.clone()
    }
    pub(crate) fn local_credential(&self) -> LocalCredential {
        self.local_credential.clone()
    }
    pub(crate) async fn verify_password(&self, candidate: &Password) -> bool {
        self.local_credential
            .verify_async(candidate)
            .await
            .unwrap_or(false)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct StartupConfig {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) timeout: u64,
    pub(crate) ui_route: UrlSegment,
    pub(crate) url_prefix: Option<UrlSegment>,
    pub(crate) session_key: SessionKey,
    pub(crate) server_background_check_interval_secs: u64,
    pub(crate) catalog_cache: CatalogCacheSettings,
    pub(crate) login_idle_expiry_days: u32,
    pub(crate) credentials: AdminCredentials,
    pub(crate) preconfigured_servers: Vec<PreconfiguredServer>,
    pub(crate) debug_user: Option<DebugUser>,
    preserve_upstream_device_ids: bool,
}

/// Limits of the listings built from the library index, which is always there.
/// The cache is built once at startup, so changes take effect after a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CatalogCacheSettings {
    pub(crate) max_bytes: u64,
    /// Budget for the library copies kept on disk. 0 disables it.
    pub(crate) disk_bytes: u64,
    pub(crate) fresh_for: std::time::Duration,
    /// Never shorter than `fresh_for`.
    pub(crate) max_age: std::time::Duration,
}

impl Default for CatalogCacheSettings {
    fn default() -> Self {
        Self::from(&AppConfig::default())
    }
}

impl From<&AppConfig> for CatalogCacheSettings {
    fn from(config: &AppConfig) -> Self {
        // Deadlines are computed as `Instant::now() + duration`, which panics
        // on overflow. Fall back to the default for absurdly long periods.
        let duration = |seconds, fallback| {
            std::time::Duration::from_secs(if seconds <= 1_000 * 365 * 24 * 3600 {
                seconds
            } else {
                fallback
            })
        };
        let fresh_for = duration(config.catalog_cache_fresh_secs, CATALOG_CACHE_FRESH_SECS);
        let max_age = duration(
            config.catalog_cache_max_age_secs,
            CATALOG_CACHE_MAX_AGE_SECS,
        );
        let size = config.catalog_cache_size_mb.max(MIN_CATALOG_CACHE_MB);
        Self {
            max_bytes: size.saturating_mul(1024 * 1024),
            disk_bytes: config.catalog_cache_disk_mb.saturating_mul(1024 * 1024),
            fresh_for,
            max_age: max_age.max(fresh_for),
        }
    }
}

pub(crate) struct RequestSettings {
    pub(crate) server_id: String,
    pub(crate) public_address: String,
    pub(crate) server_name: String,
    pub(crate) include_server_name_in_media: bool,
    pub(crate) auto_create_users_on_login: bool,
    pub(crate) merge_libraries: bool,
    pub(crate) deduplicate_media: bool,
    pub(crate) prefer_best_version: bool,
    pub(crate) timeout: u64,
    pub(crate) url_prefix: Option<UrlSegment>,
}

/// Read-only capability for request workflows. No administrator password,
/// session key, listener binding or configured backend bootstrap input is
/// reachable through this view. Reads return an owned, internally consistent
/// snapshot and never retain a configuration lock across upstream I/O.
#[derive(Clone)]
pub(crate) struct SettingsView(std::sync::Arc<tokio::sync::RwLock<AppConfig>>);

impl SettingsView {
    pub(crate) fn new(config: std::sync::Arc<tokio::sync::RwLock<AppConfig>>) -> Self {
        Self(config)
    }
    pub(crate) async fn read(&self) -> RequestSettings {
        let config = self.0.read().await;
        RequestSettings {
            server_id: config.server_id.clone(),
            public_address: config.public_address.clone(),
            server_name: config.server_name.clone(),
            include_server_name_in_media: config.include_server_name_in_media,
            auto_create_users_on_login: config.auto_create_users_on_login,
            merge_libraries: config.merge_libraries,
            deduplicate_media: config.deduplicate_media,
            prefer_best_version: config.prefer_best_version,
            timeout: config.timeout,
            url_prefix: config.url_prefix.clone(),
        }
    }
}

impl AppConfig {
    pub(crate) fn admin_credentials(&self) -> AdminCredentials {
        let local_credential = if is_argon2_hash(self.password.as_str()) {
            LocalCredential::Argon2(HashedPassword::from_hashed(
                self.password.as_str().to_string(),
            ))
        } else {
            LocalCredential::Password(HashedPassword::from(&self.password))
        };
        AdminCredentials {
            username: self.username.clone(),
            password: self.password.clone(),
            local_credential,
        }
    }
    pub(crate) fn startup_config(&self) -> StartupConfig {
        StartupConfig {
            host: self.host.clone(),
            port: self.port,
            timeout: self.timeout,
            ui_route: self.ui_route.clone(),
            url_prefix: self.url_prefix.clone(),
            session_key: self.session_key.clone(),
            server_background_check_interval_secs: self.server_background_check_interval_secs,
            catalog_cache: self.into(),
            credentials: self.admin_credentials(),
            login_idle_expiry_days: self.login_idle_expiry_days,
            preserve_upstream_device_ids: self.preserve_upstream_device_ids,
            preconfigured_servers: self.preconfigured_servers.clone(),
            debug_user: self.debug_user.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_credentials_are_immutable_and_settings_remain_secret_free() {
        let config = std::sync::Arc::new(tokio::sync::RwLock::new(AppConfig::default()));
        let credentials = config.read().await.startup_config().credentials;
        let original_password = credentials.password();
        let original_username = credentials.username().to_owned();
        let settings = SettingsView::new(config.clone());
        {
            let mut config = config.write().await;
            config.password = "different test password".into();
            config.username = "different admin".into();
            config.server_name = "published name".into();
        }
        assert_eq!(credentials.password(), original_password);
        assert_eq!(credentials.username(), original_username);
        assert_eq!(settings.read().await.server_name, "published name");
    }

    #[tokio::test]
    async fn request_view_owns_a_coherent_snapshot_without_holding_the_config_lock() {
        let config = std::sync::Arc::new(tokio::sync::RwLock::new(AppConfig::default()));
        let view = SettingsView::new(config.clone());
        let before = view.read().await;
        let original_name = before.server_name.clone();
        // A retained request snapshot cannot block configuration publication.
        let mut updated = config
            .try_write()
            .expect("view retained a configuration lock");
        updated.server_name = "new identity".into();
        updated.deduplicate_media = !before.deduplicate_media;
        drop(updated);
        let after = view.read().await;
        assert_eq!(before.server_name, original_name);
        assert_eq!(after.server_name, "new identity");
        assert_ne!(before.deduplicate_media, after.deduplicate_media);
        assert_eq!(before.url_prefix, after.url_prefix);
    }

    #[tokio::test]
    async fn admin_credentials_verify_both_argon2id_and_plaintext() {
        let plain_cfg = AppConfig::default();
        let plain_creds = plain_cfg.admin_credentials();
        assert!(
            plain_creds
                .verify_password(&Password::from("jellyswarrm"))
                .await
        );
        assert!(!plain_creds.verify_password(&Password::from("wrong")).await);

        let hashed = crate::auth::credentials::hash_argon2_password_async(Password::from("s3cr3t"))
            .await
            .unwrap();
        let argon_cfg = AppConfig {
            password: Password::from(hashed),
            ..AppConfig::default()
        };
        let argon_creds = argon_cfg.admin_credentials();
        assert!(argon_creds.verify_password(&Password::from("s3cr3t")).await);
        assert!(!argon_creds.verify_password(&Password::from("wrong")).await);
        assert!(!argon_creds.verify_password(&Password::from("")).await);
    }
}
