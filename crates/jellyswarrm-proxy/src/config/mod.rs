//! Load and validate process configuration and persisted secrets at explicit paths.
mod paths;
pub(crate) mod service;
mod snapshots;
use std::{fmt, fs, io::Write, ops::Deref, path::Path, str::FromStr, sync::LazyLock};

use base64::prelude::*;
use jellyfin_api::ClientInfo;
use serde::{de::Error as _, Deserialize, Deserializer, Serialize, Serializer};
use tower_sessions::cookie::Key;
use tracing::info;
use uuid::Uuid;

pub(crate) use paths::Paths;
pub(crate) use snapshots::{AdminCredentials, CatalogCacheSettings, SettingsView, StartupConfig};

use crate::{auth::credentials::LocalCredential, domain::security::Password};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum MediaStreamingMode {
    Redirect,
    #[default]
    Proxy,
}

impl FromStr for MediaStreamingMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "redirect" => Ok(MediaStreamingMode::Redirect),
            "proxy" => Ok(MediaStreamingMode::Proxy),
            _ => Err(format!("Invalid media streaming mode: {s}")),
        }
    }
}

impl fmt::Display for MediaStreamingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            MediaStreamingMode::Redirect => "Redirect",
            MediaStreamingMode::Proxy => "Proxy",
        })
    }
}

pub(crate) static CLIENT_INFO: LazyLock<ClientInfo> = LazyLock::new(|| ClientInfo {
    client: "Jellyswarrm Proxy".to_string(),
    device: "Server".to_string(),
    device_id: "jellyswarrm-proxy".to_string(),
    version: env!("CARGO_PKG_VERSION").to_string(),
});

/// Signs management sessions and protects stored credentials. Kept as base64.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SessionKey(Vec<u8>);

impl Deref for SessionKey {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} bytes>", self.0.len())
    }
}

impl Serialize for SessionKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&BASE64_STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for SessionKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let key = BASE64_STANDARD.decode(String::deserialize(deserializer)?);
        key.map(Self).map_err(D::Error::custom)
    }
}

/// Settings for which an invalid value is ignored in favor of the default.
macro_rules! lenient {
    ($($setting:ident: $type:ty,)*) => {
        mod lenient {
            use super::*;
            $(pub(super) fn $setting<'de, D: Deserializer<'de>>(
                deserializer: D,
            ) -> Result<$type, D::Error> {
                let value = parse_setting(deserializer, stringify!($setting));
                Ok(value.unwrap_or_else(|| AppConfig::default().$setting))
            })*
        }
    };
}

lenient! {
    host: String,
    port: u16,
    include_server_name_in_media: bool,
    timeout: u64,
    ui_route: UrlSegment,
    server_background_check_interval_secs: u64,
    auto_create_users_on_login: bool,
    merge_libraries: bool,
    deduplicate_media: bool,
    catalog_cache_size_mb: u64,
    catalog_cache_fresh_secs: u64,
    catalog_cache_max_age_secs: u64,
    catalog_cache_disk_mb: u64,
    prefer_best_version: bool,
}

fn parse_setting<'de, D, T>(deserializer: D, name: &str) -> Option<T>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned + FromStr,
{
    let value = serde_json::Value::deserialize(deserializer).ok();
    let parsed = value.as_ref().and_then(|value| {
        // Environment variables arrive as text.
        T::deserialize(value)
            .ok()
            .or_else(|| value.as_str()?.parse().ok())
    });
    if parsed.is_none() {
        info!("Ignoring invalid value for {name}, falling back to default");
    }
    parsed
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct PreconfiguredServer {
    pub(crate) url: String,
    pub(crate) name: String,
    pub(crate) priority: i32,
    #[serde(default)]
    pub(crate) media_streaming_mode: MediaStreamingMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct DebugUser {
    pub(crate) username: String,
    pub(crate) password: Password,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct AppConfig {
    pub(crate) server_id: String,
    pub(crate) public_address: String,
    pub(crate) server_name: String,
    #[serde(deserialize_with = "lenient::host")]
    pub(crate) host: String,
    #[serde(deserialize_with = "lenient::port")]
    pub(crate) port: u16,
    #[serde(deserialize_with = "lenient::include_server_name_in_media")]
    pub(crate) include_server_name_in_media: bool,

    pub(crate) username: String,
    pub(crate) password: Password,

    pub(crate) preconfigured_servers: Vec<PreconfiguredServer>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) debug_user: Option<DebugUser>,

    pub(crate) session_key: SessionKey,

    #[serde(deserialize_with = "lenient::timeout")]
    pub(crate) timeout: u64, // in seconds

    #[serde(deserialize_with = "lenient::ui_route")]
    pub(crate) ui_route: UrlSegment,

    pub(crate) url_prefix: Option<UrlSegment>,

    #[serde(deserialize_with = "lenient::server_background_check_interval_secs")]
    pub(crate) server_background_check_interval_secs: u64,

    #[serde(deserialize_with = "lenient::auto_create_users_on_login")]
    pub(crate) auto_create_users_on_login: bool,

    pub(crate) login_idle_expiry_days: u32,

    pub(crate) preserve_upstream_device_ids: bool,

    #[serde(deserialize_with = "lenient::merge_libraries")]
    pub(crate) merge_libraries: bool,

    /// Collapse duplicate movies and shows across backend servers into a
    /// single item whose media sources carry one entry per server.
    /// Covers movies as well as series/seasons/episodes (Jellyfin v12 adds
    /// multi-versions for episodes).
    #[serde(
        deserialize_with = "lenient::deduplicate_media",
        alias = "deduplicate_movies"
    )]
    pub(crate) deduplicate_media: bool,

    /// Memory budget for cached catalog listings, in MiB of estimated retained
    /// memory. Items shared between listings count once, and what the library
    /// index holds anyway does not count. At least [`MIN_CATALOG_CACHE_MB`].
    #[serde(deserialize_with = "lenient::catalog_cache_size_mb")]
    pub(crate) catalog_cache_size_mb: u64,

    /// How often to look for changes that a server does not announce, and to
    /// rebuild listings that no announcement covers.
    #[serde(deserialize_with = "lenient::catalog_cache_fresh_secs")]
    pub(crate) catalog_cache_fresh_secs: u64,

    /// How long an outdated listing may still be served while it is rebuilt
    /// in the background.
    #[serde(deserialize_with = "lenient::catalog_cache_max_age_secs")]
    pub(crate) catalog_cache_max_age_secs: u64,

    /// Disk budget, in MiB, for the copies of the libraries kept across
    /// restarts. 0 keeps them in memory only.
    #[serde(deserialize_with = "lenient::catalog_cache_disk_mb")]
    pub(crate) catalog_cache_disk_mb: u64,

    /// Order the versions of a merged item by quality (resolution, then HDR
    /// format, then bitrate) for the initial version selector, and start that
    /// version when a client names none, unless the viewer chose another.
    #[serde(deserialize_with = "lenient::prefer_best_version")]
    pub(crate) prefer_best_version: bool,
}

/// Room for the listings of a few viewers.
pub(crate) const MIN_CATALOG_CACHE_MB: u64 = 32;

const CATALOG_CACHE_FRESH_SECS: u64 = 5 * 60;

/// An outdated listing can be served while it is rebuilt, so a long maximum age
/// keeps libraries instant.
const CATALOG_CACHE_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server_id: Uuid::new_v4().simple().to_string(),
            public_address: "localhost:3000".into(),
            server_name: "Jellyswarrm Proxy".into(),
            host: "0.0.0.0".into(),
            port: 3000,
            include_server_name_in_media: true,
            username: "admin".into(),
            password: "jellyswarrm".into(),
            preconfigured_servers: Vec::new(),
            debug_user: None,
            session_key: SessionKey(Key::generate().master().to_vec()),
            timeout: 20,
            ui_route: "ui".into(),
            url_prefix: None,
            server_background_check_interval_secs: 30,
            auto_create_users_on_login: true,
            login_idle_expiry_days: 0,
            preserve_upstream_device_ids: false,
            merge_libraries: true,
            deduplicate_media: true,
            // About the real memory the former 64 MiB JSON budget allowed: a
            // parsed JSON listing used roughly four times its serialized size.
            catalog_cache_size_mb: 256,
            catalog_cache_fresh_secs: CATALOG_CACHE_FRESH_SECS,
            catalog_cache_max_age_secs: CATALOG_CACHE_MAX_AGE_SECS,
            catalog_cache_disk_mb: 1024,
            prefer_best_version: false,
        }
    }
}

/// `JELLYSWARRM_<KEY>` overrides a top-level key, so multi-word keys such as
/// `JELLYSWARRM_CATALOG_CACHE_SIZE_MB` work. A double underscore reaches a
/// nested key, as in `JELLYSWARRM_DEBUG_USER__USERNAME`.
fn environment() -> config::Environment {
    config::Environment::with_prefix("JELLYSWARRM")
        .prefix_separator("_")
        .separator("__")
}

/// Never write a plaintext administrator password, even on first boot.
pub(crate) async fn load_config(paths: &Paths) -> anyhow::Result<AppConfig> {
    let mut config = load_config_with_session_key(paths, None)?;
    if !paths.config.try_exists()? {
        if let Some(hash) = admin_hash(&config.password).await? {
            config.password = hash.into();
        }
        write_config(paths, &toml::to_string_pretty(&config)?)?;
        config = load_config_with_session_key(paths, None)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(&paths.config)?.permissions().mode() & 0o777 != 0o600 {
            if let Err(error) =
                fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o600))
            {
                tracing::warn!(%error, "Cannot restrict configuration permissions to 0600");
            }
        }
    }
    Ok(config)
}

async fn admin_hash(password: &Password) -> anyhow::Result<Option<String>> {
    if password.as_str().starts_with("$argon2id$") || password.as_str().is_empty() {
        return Ok(None);
    }
    let LocalCredential::Argon2(hash) = LocalCredential::from_password(password).await? else {
        unreachable!("nonempty passwords use Argon2id")
    };
    Ok(Some(hash.as_str().to_owned()))
}

#[derive(Deserialize)]
pub(crate) struct FilePassword {
    pub password: Option<toml::Spanned<Password>>,
}

/// Replace only the original password literal, after its database users have migrated.
pub(crate) async fn upgrade_password(
    paths: &Paths,
    mut source: String,
    password: toml::Spanned<Password>,
) -> anyhow::Result<bool> {
    if let Some(hash) = admin_hash(password.get_ref()).await? {
        source.replace_range(password.span(), &toml::Value::String(hash).to_string());
        write_config(paths, &source)?;
        return Ok(true);
    }
    Ok(false)
}

/// On hot reload, preserve the key held by the active session middleware if
/// an old config omitted it. Do not persist a different key and orphan data.
pub(crate) fn load_config_with_session_key(
    paths: &Paths,
    existing_key: Option<&SessionKey>,
) -> anyhow::Result<AppConfig> {
    let path = &paths.config;
    let file = |path: &Path| config::File::with_name(&path.to_string_lossy()).required(false);
    let mut builder = config::Config::builder().add_source(file(path));
    if cfg!(debug_assertions) {
        // In debug mode, also load a dev-specific config file if it exists.
        let dev_config_path = &paths.dev_config;
        info!("Loading config from {path:?} and dev config from {dev_config_path:?}");
        builder = builder.add_source(file(dev_config_path));
    }
    let source = builder.add_source(environment()).build()?;
    let had_session_key = source.get_string("session_key").is_ok();
    let mut config: AppConfig = source.try_deserialize()?;
    if let Some(existing_key) = existing_key {
        if had_session_key {
            anyhow::ensure!(
                config.session_key == *existing_key,
                "session_key cannot be changed while running"
            );
        } else {
            config.session_key = existing_key.clone();
        }
    }
    anyhow::ensure!(
        config.session_key.len() >= 64,
        "session_key must contain at least 64 bytes"
    );

    // An older config may omit this field. Never use a freshly generated
    // key for durable credentials without persisting it first.
    if !had_session_key && path.exists() {
        let mut file: toml::Table = toml::from_str(&fs::read_to_string(path)?)?;
        file.insert(
            "session_key".into(),
            BASE64_STANDARD.encode(&*config.session_key).into(),
        );
        write_config(paths, &toml::to_string_pretty(&file)?)?;
    }
    Ok(config)
}

/// Management saves must never copy the effective environment credentials to disk.
pub(crate) fn save_config(paths: &Paths, cfg: &AppConfig) -> std::io::Result<()> {
    let mut next = toml::Table::try_from(cfg).map_err(std::io::Error::other)?;
    let mut file: toml::Table =
        toml::from_str(&fs::read_to_string(&paths.config)?).map_err(std::io::Error::other)?;
    for key in ["username", "password", "session_key"] {
        next.remove(key);
        if let Some(value) = file.remove(key) {
            next.insert(key.into(), value);
        }
    }
    write_config(
        paths,
        &toml::to_string_pretty(&next).map_err(std::io::Error::other)?,
    )
}

fn write_config(paths: &Paths, toml_str: &str) -> std::io::Result<()> {
    let path = &paths.config;
    let temp_path = path.with_extension(format!("toml.tmp-{}", std::process::id()));
    let write_result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(toml_str.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp_path, path)
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(temp_path);
        return Err(error);
    }
    info!("Configuration saved to {path:?}");
    Ok(())
}

/// A normalized URL path segment (no leading/trailing slashes, non-empty).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct UrlSegment(String);

impl FromStr for UrlSegment {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim_matches('/') {
            "" => Err("url segment must not be empty"),
            segment => Ok(UrlSegment(segment.to_owned())),
        }
    }
}

impl<'de> Deserialize<'de> for UrlSegment {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<UrlSegment, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(D::Error::custom)
    }
}

/// For defaults and tests: does not check that the segment is not empty.
impl From<&str> for UrlSegment {
    fn from(s: &str) -> Self {
        UrlSegment(s.trim_matches('/').to_owned())
    }
}

impl Deref for UrlSegment {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for UrlSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_environment(vars: &[(&str, &str)]) -> AppConfig {
        let vars = vars
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        config::Config::builder()
            .add_source(environment().source(Some(vars)))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap()
    }

    #[test]
    fn multi_word_environment_keys_override_their_setting() {
        let config = from_environment(&[
            ("JELLYSWARRM_PORT", "4000"),
            ("JELLYSWARRM_SERVER_BACKGROUND_CHECK_INTERVAL_SECS", "77"),
            ("JELLYSWARRM_CATALOG_CACHE_SIZE_MB", "512"),
            ("JELLYSWARRM_CATALOG_CACHE_FRESH_SECS", "60"),
            ("JELLYSWARRM_CATALOG_CACHE_MAX_AGE_SECS", "0"),
            ("JELLYSWARRM_CATALOG_CACHE_DISK_MB", "64"),
            ("JELLYSWARRM_PRESERVE_UPSTREAM_DEVICE_IDS", "true"),
            ("JELLYSWARRM_UI_ROUTE", "/manage/"),
            ("JELLYSWARRM_DEBUG_USER__USERNAME", "debug"),
            ("JELLYSWARRM_DEBUG_USER__PASSWORD", "secret"),
        ]);
        assert_eq!(config.port, 4000);
        assert_eq!(config.server_background_check_interval_secs, 77);
        assert_eq!(config.catalog_cache_size_mb, 512);
        assert_eq!(config.catalog_cache_fresh_secs, 60);
        assert_eq!(config.catalog_cache_max_age_secs, 0);
        assert_eq!(config.catalog_cache_disk_mb, 64);
        assert!(config.preserve_upstream_device_ids);
        assert_eq!(&*config.ui_route, "manage");
        assert_eq!(config.debug_user.unwrap().username, "debug");
    }

    #[test]
    fn invalid_cache_settings_fall_back_to_defaults() {
        let config = from_environment(&[("JELLYSWARRM_CATALOG_CACHE_SIZE_MB", "lots")]);
        assert_eq!(config.catalog_cache_size_mb, 256);
        let excessive = AppConfig {
            catalog_cache_max_age_secs: u64::MAX,
            catalog_cache_fresh_secs: u64::MAX,
            ..AppConfig::default()
        };
        assert_eq!(
            excessive.startup_config().catalog_cache,
            CatalogCacheSettings::default()
        );
    }

    #[tokio::test]
    async fn first_boot_hashes_once_and_saves_never_publish_overrides() {
        let paths = Paths::temporary();
        let mut cfg = load_config(&paths).await.unwrap();
        let original = fs::read_to_string(&paths.config).unwrap();
        let file: AppConfig = toml::from_str(&original).unwrap();
        assert!(file.password.as_str().starts_with("$argon2id$"));
        let admin = cfg.startup_config().credentials;
        assert!(admin
            .credential
            .verify_async(&"jellyswarrm".into())
            .await
            .unwrap());
        assert!(!admin.credential.verify_async(&file.password).await.unwrap());
        assert!(
            admin
                == load_config(&paths)
                    .await
                    .unwrap()
                    .startup_config()
                    .credentials
        );
        assert_eq!(original, fs::read_to_string(&paths.config).unwrap());
        fs::write(
            &paths.config,
            original.replace("deduplicate_media", "deduplicate_movies"),
        )
        .unwrap();
        cfg.password = "environment-only".into();
        cfg.username = "other".into();
        cfg.deduplicate_media = false;
        save_config(&paths, &cfg).unwrap();
        let saved = load_config(&paths).await.unwrap();
        assert!(!saved.deduplicate_media);
        assert_eq!(saved.password, file.password);
        assert_eq!(saved.username, file.username);
    }
}
