//! Startup resource inputs versus the explicit set of dynamically publishable
//! values. AppConfig remains the persisted/backwards-compatible file envelope.
use super::{AppConfig, DebugUser, MediaStreamingMode, PreconfiguredServer, UrlSegment};
use crate::auth::credentials::{is_argon2_hash, LocalCredential};
use crate::domain::security::{HashedPassword, Password};

/// Immutable, scoped administrator credentials, without configuration mutation.
#[derive(Clone)]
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

// Deliberately no Debug: session keys must never appear in diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct StartupConfig {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) timeout: u64,
    pub(crate) ui_route: UrlSegment,
    pub(crate) url_prefix: Option<UrlSegment>,
    pub(crate) session_key: Vec<u8>,
    pub(crate) server_background_check_interval_secs: u64,
    pub(crate) catalog_cache: CatalogCacheSettings,
    login_idle_expiry_days: u32,
    preserve_upstream_device_ids: bool,
    username: String,
    password: Password,
    preconfigured_servers: Vec<PreconfiguredServer>,
    debug_user: Option<DebugUser>,
}

/// Catalog snapshot cache limits. The cache is built once at startup, so
/// changes take effect after a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CatalogCacheSettings {
    pub(crate) max_bytes: u64,
    /// Budget for listings kept on disk. 0 disables it.
    pub(crate) disk_bytes: u64,
    pub(crate) fresh_for: std::time::Duration,
    /// Never shorter than `fresh_for`.
    pub(crate) max_age: std::time::Duration,
}

impl Default for CatalogCacheSettings {
    fn default() -> Self {
        Self::from_config(
            super::default_catalog_cache_size_mb(),
            super::default_catalog_cache_fresh_secs(),
            super::default_catalog_cache_max_age_secs(),
            super::default_catalog_cache_disk_mb(),
        )
    }
}

impl CatalogCacheSettings {
    fn from_config(size_mb: u64, fresh_secs: u64, max_age_secs: u64, disk_mb: u64) -> Self {
        // Deadlines are computed as `Instant::now() + duration`, which panics
        // on overflow. Fall back to the default for absurdly long periods.
        let duration = |seconds, fallback| {
            std::time::Duration::from_secs(if seconds <= 1_000 * 365 * 24 * 3600 {
                seconds
            } else {
                fallback
            })
        };
        let fresh_for = duration(fresh_secs, super::default_catalog_cache_fresh_secs());
        Self {
            max_bytes: size_mb.saturating_mul(1024 * 1024),
            disk_bytes: disk_mb.saturating_mul(1024 * 1024),
            fresh_for,
            max_age: duration(max_age_secs, super::default_catalog_cache_max_age_secs())
                .max(fresh_for),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RuntimeSettings {
    pub(crate) server_id: String,
    pub(crate) public_address: String,
    pub(crate) server_name: String,
    pub(crate) include_server_name_in_media: bool,
    pub(crate) media_streaming_mode: MediaStreamingMode,
    pub(crate) auto_create_users_on_login: bool,
    pub(crate) merge_libraries: bool,
    pub(crate) deduplicate_media: bool,
    pub(crate) prefer_best_version: bool,
}

/// Read-only capability for request workflows. No administrator password,
/// session key, listener binding or configured backend bootstrap input is
/// reachable through this view. Reads return an owned, internally consistent
/// snapshot and never retain a configuration lock across upstream I/O.
#[derive(Clone)]
pub(crate) struct SettingsView(std::sync::Arc<tokio::sync::RwLock<AppConfig>>);

pub(crate) struct RequestSettings {
    runtime: RuntimeSettings,
    pub(crate) timeout: u64,
    pub(crate) url_prefix: Option<UrlSegment>,
}
impl std::ops::Deref for RequestSettings {
    type Target = RuntimeSettings;
    fn deref(&self) -> &Self::Target {
        &self.runtime
    }
}
impl SettingsView {
    pub(crate) fn new(config: std::sync::Arc<tokio::sync::RwLock<AppConfig>>) -> Self {
        Self(config)
    }
    pub(crate) async fn read(&self) -> RequestSettings {
        let config = self.0.read().await;
        RequestSettings {
            runtime: config.runtime_settings(),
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
            catalog_cache: self.catalog_cache_settings(),
            username: self.username.clone(),
            password: self.password.clone(),
            login_idle_expiry_days: self.login_idle_expiry_days,
            preserve_upstream_device_ids: self.preserve_upstream_device_ids,
            preconfigured_servers: self.preconfigured_servers.clone(),
            debug_user: self.debug_user.clone(),
        }
    }

    fn catalog_cache_settings(&self) -> CatalogCacheSettings {
        CatalogCacheSettings::from_config(
            self.catalog_cache_size_mb,
            self.catalog_cache_fresh_secs,
            self.catalog_cache_max_age_secs,
            self.catalog_cache_disk_mb,
        )
    }

    pub(crate) fn runtime_settings(&self) -> RuntimeSettings {
        RuntimeSettings {
            server_id: self.server_id.clone(),
            public_address: self.public_address.clone(),
            server_name: self.server_name.clone(),
            include_server_name_in_media: self.include_server_name_in_media,
            media_streaming_mode: self.media_streaming_mode,
            auto_create_users_on_login: self.auto_create_users_on_login,
            merge_libraries: self.merge_libraries,
            deduplicate_media: self.deduplicate_media,
            prefer_best_version: self.prefer_best_version,
        }
    }

    pub(super) fn publish_runtime_settings(&mut self, settings: RuntimeSettings) {
        self.server_id = settings.server_id;
        self.public_address = settings.public_address;
        self.server_name = settings.server_name;
        self.include_server_name_in_media = settings.include_server_name_in_media;
        self.media_streaming_mode = settings.media_streaming_mode;
        self.auto_create_users_on_login = settings.auto_create_users_on_login;
        self.merge_libraries = settings.merge_libraries;
        self.deduplicate_media = settings.deduplicate_media;
        self.prefer_best_version = settings.prefer_best_version;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_credentials_are_immutable_and_settings_remain_secret_free() {
        let config = std::sync::Arc::new(tokio::sync::RwLock::new(AppConfig::default()));
        let credentials = config.read().await.admin_credentials();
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
