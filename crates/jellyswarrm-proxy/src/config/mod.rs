//! Load and validate process configuration and persisted secrets at explicit paths.
mod paths;
pub(crate) mod service;
pub(crate) use paths::Paths;
mod snapshots;
use serde::{Deserialize, Serialize};
pub(crate) use snapshots::AdminCredentials;
pub(crate) use snapshots::CatalogCacheSettings;
pub(crate) use snapshots::SettingsView;
pub(crate) use snapshots::StartupConfig;

use std::fmt;
use std::fs;
use std::io::Write;
use std::ops::Deref;

use std::sync::LazyLock;
use tower_sessions::cookie::Key;
use tracing::info;
use uuid::Uuid;

use jellyfin_api::ClientInfo;

use base64::prelude::*;

use crate::domain::security::Password;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum MediaStreamingMode {
    Redirect,
    Proxy,
}

impl std::str::FromStr for MediaStreamingMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "redirect" => Ok(MediaStreamingMode::Redirect),
            "proxy" => Ok(MediaStreamingMode::Proxy),
            _ => Err(format!("Invalid media streaming mode: {}", s)),
        }
    }
}

impl fmt::Display for MediaStreamingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaStreamingMode::Redirect => write!(f, "Redirect"),
            MediaStreamingMode::Proxy => write!(f, "Proxy"),
        }
    }
}

pub(crate) static CLIENT_INFO: LazyLock<ClientInfo> = LazyLock::new(|| ClientInfo {
    client: "Jellyswarrm Proxy".to_string(),
    device: "Server".to_string(),
    device_id: "jellyswarrm-proxy".to_string(),
    version: env!("CARGO_PKG_VERSION").to_string(),
});

fn default_server_id() -> String {
    Uuid::new_v4().simple().to_string()
}

fn default_public_address() -> String {
    "localhost:3000".to_string()
}

fn default_server_name() -> String {
    "Jellyswarrm Proxy".to_string()
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    3000
}

fn default_include_server_name_in_media() -> bool {
    true
}

fn default_username() -> String {
    "admin".to_string()
}

fn default_password() -> Password {
    "jellyswarrm".to_string().into()
}

fn default_session_key() -> Vec<u8> {
    Key::generate().master().to_vec()
}

fn default_timeout() -> u64 {
    20
}

fn default_ui_route() -> UrlSegment {
    UrlSegment("ui".to_string())
}

fn default_media_streaming_mode() -> MediaStreamingMode {
    MediaStreamingMode::Proxy
}

fn default_server_background_check_interval_secs() -> u64 {
    30
}

fn default_auto_create_users_on_login() -> bool {
    true
}

fn default_merge_libraries() -> bool {
    true
}

fn default_deduplicate_media() -> bool {
    true
}

/// About the real memory the former 64 MiB JSON budget allowed: a parsed
/// JSON listing used roughly four times its serialized size.
fn default_catalog_cache_size_mb() -> u64 {
    256
}

fn default_catalog_cache_fresh_secs() -> u64 {
    5 * 60
}

/// A listing older than its freshness period is still served once while it
/// is rebuilt, so a long maximum age keeps libraries instant, including after
/// a restart, without serving outdated listings more than once.
fn default_catalog_cache_max_age_secs() -> u64 {
    7 * 24 * 60 * 60
}

fn default_catalog_cache_disk_mb() -> u64 {
    1024
}

fn default_prefer_best_version() -> bool {
    false
}

fn default_sync_watch_state() -> bool {
    false
}

fn default_watch_state_progress_sync_secs() -> u64 {
    60
}

/// On in production. Off by default in unit tests, which inspect what a
/// backend received right after the client's report returns.
fn default_background_playback_reports() -> bool {
    !cfg!(test)
}

fn default_merge_by_title_year() -> bool {
    false
}

mod base64_serde {
    use super::*;
    use serde::de::Error as DeError;
    use serde::{Deserializer, Serializer};

    pub(crate) fn serialize<S>(bytes: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let s = BASE64_STANDARD.encode(bytes);
        serializer.serialize_str(&s)
    }

    pub(crate) fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        BASE64_STANDARD.decode(&s).map_err(D::Error::custom)
    }
}

macro_rules! define_fallback_deserializer {
    ($name:ident, $type:ty, $fallback_fn:path) => {
        fn $name<'de, D>(deserializer: D) -> Result<$type, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            use serde::Deserialize;
            let v: Result<serde_json::Value, _> = Deserialize::deserialize(deserializer);
            match v {
                Ok(val) => {
                    // First try direct deserialization (handles numbers, booleans, etc.)
                    if let Ok(t) = serde_json::from_value::<$type>(val.clone()) {
                        return Ok(t);
                    }

                    // If that fails, try parsing from string if it is a string
                    if let serde_json::Value::String(s) = &val {
                        match s.parse::<$type>() {
                            Ok(parsed) => return Ok(parsed),
                            Err(_) => tracing::info!(
                                "Ignoring invalid value for {}: '{}', falling back to default",
                                stringify!($name),
                                s
                            ),
                        }
                    } else {
                        tracing::info!(
                            "Ignoring invalid value for {}, falling back to default",
                            stringify!($name)
                        );
                    }

                    Ok($fallback_fn())
                }
                Err(_) => {
                    tracing::info!(
                        "Ignoring invalid configuration structure for {}, falling back to default",
                        stringify!($name)
                    );
                    Ok($fallback_fn())
                }
            }
        }
    };
}

define_fallback_deserializer!(deserialize_port, u16, default_port);
define_fallback_deserializer!(deserialize_host, String, default_host);
define_fallback_deserializer!(
    deserialize_include_server_name_in_media,
    bool,
    default_include_server_name_in_media
);
define_fallback_deserializer!(deserialize_timeout, u64, default_timeout);
define_fallback_deserializer!(deserialize_ui_route, UrlSegment, default_ui_route);
define_fallback_deserializer!(
    deserialize_media_streaming_mode,
    MediaStreamingMode,
    default_media_streaming_mode
);
define_fallback_deserializer!(
    deserialize_server_background_check_interval_secs,
    u64,
    default_server_background_check_interval_secs
);
define_fallback_deserializer!(
    deserialize_auto_create_users_on_login,
    bool,
    default_auto_create_users_on_login
);
define_fallback_deserializer!(deserialize_merge_libraries, bool, default_merge_libraries);
define_fallback_deserializer!(
    deserialize_deduplicate_media,
    bool,
    default_deduplicate_media
);
define_fallback_deserializer!(
    deserialize_catalog_cache_size_mb,
    u64,
    default_catalog_cache_size_mb
);
define_fallback_deserializer!(
    deserialize_catalog_cache_fresh_secs,
    u64,
    default_catalog_cache_fresh_secs
);
define_fallback_deserializer!(
    deserialize_catalog_cache_max_age_secs,
    u64,
    default_catalog_cache_max_age_secs
);
define_fallback_deserializer!(
    deserialize_catalog_cache_disk_mb,
    u64,
    default_catalog_cache_disk_mb
);
define_fallback_deserializer!(
    deserialize_prefer_best_version,
    bool,
    default_prefer_best_version
);
define_fallback_deserializer!(deserialize_sync_watch_state, bool, default_sync_watch_state);
define_fallback_deserializer!(
    deserialize_watch_state_progress_sync_secs,
    u64,
    default_watch_state_progress_sync_secs
);
define_fallback_deserializer!(
    deserialize_background_playback_reports,
    bool,
    default_background_playback_reports
);
define_fallback_deserializer!(
    deserialize_merge_by_title_year,
    bool,
    default_merge_by_title_year
);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct PreconfiguredServer {
    pub(crate) url: String,
    pub(crate) name: String,
    pub(crate) priority: i32,
    #[serde(default = "default_media_streaming_mode")]
    pub(crate) media_streaming_mode: MediaStreamingMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct DebugUser {
    pub(crate) username: String,
    pub(crate) password: Password,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct AppConfig {
    #[serde(default = "default_server_id")]
    pub(crate) server_id: String,
    #[serde(default = "default_public_address")]
    pub(crate) public_address: String,
    #[serde(default = "default_server_name")]
    pub(crate) server_name: String,
    #[serde(default = "default_host", deserialize_with = "deserialize_host")]
    pub(crate) host: String,
    #[serde(default = "default_port", deserialize_with = "deserialize_port")]
    pub(crate) port: u16,
    #[serde(
        default = "default_include_server_name_in_media",
        deserialize_with = "deserialize_include_server_name_in_media"
    )]
    pub(crate) include_server_name_in_media: bool,

    #[serde(default = "default_username")]
    pub(crate) username: String,
    #[serde(default = "default_password")]
    pub(crate) password: Password,

    #[serde(default)]
    pub(crate) preconfigured_servers: Vec<PreconfiguredServer>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) debug_user: Option<DebugUser>,

    #[serde(default = "default_session_key", with = "base64_serde")]
    pub(crate) session_key: Vec<u8>,

    #[serde(default = "default_timeout", deserialize_with = "deserialize_timeout")]
    pub(crate) timeout: u64, // in seconds

    #[serde(
        default = "default_ui_route",
        deserialize_with = "deserialize_ui_route"
    )]
    pub(crate) ui_route: UrlSegment,

    #[serde(default)]
    pub(crate) url_prefix: Option<UrlSegment>,

    #[serde(
        default = "default_media_streaming_mode",
        deserialize_with = "deserialize_media_streaming_mode"
    )]
    pub(crate) media_streaming_mode: MediaStreamingMode,

    #[serde(
        default = "default_server_background_check_interval_secs",
        deserialize_with = "deserialize_server_background_check_interval_secs"
    )]
    pub(crate) server_background_check_interval_secs: u64,

    #[serde(
        default = "default_auto_create_users_on_login",
        deserialize_with = "deserialize_auto_create_users_on_login"
    )]
    pub(crate) auto_create_users_on_login: bool,

    #[serde(default)]
    pub(crate) login_idle_expiry_days: u32,

    #[serde(default)]
    pub(crate) preserve_upstream_device_ids: bool,

    #[serde(
        default = "default_merge_libraries",
        deserialize_with = "deserialize_merge_libraries"
    )]
    pub(crate) merge_libraries: bool,

    /// Collapse duplicate movies and shows across backend servers into a
    /// single item whose media sources carry one entry per server.
    /// Covers movies as well as series/seasons/episodes (Jellyfin v12 adds
    /// multi-versions for episodes).
    #[serde(
        default = "default_deduplicate_media",
        deserialize_with = "deserialize_deduplicate_media",
        alias = "deduplicate_movies"
    )]
    pub(crate) deduplicate_media: bool,

    /// Memory budget for cached catalog listings, in MiB of estimated retained
    /// memory. Items shared between listings count once. 0 disables the cache.
    #[serde(
        default = "default_catalog_cache_size_mb",
        deserialize_with = "deserialize_catalog_cache_size_mb"
    )]
    pub(crate) catalog_cache_size_mb: u64,

    /// How long a cached listing is served without being rebuilt.
    #[serde(
        default = "default_catalog_cache_fresh_secs",
        deserialize_with = "deserialize_catalog_cache_fresh_secs"
    )]
    pub(crate) catalog_cache_fresh_secs: u64,

    /// How long an outdated listing may still be served while it is rebuilt
    /// in the background.
    #[serde(
        default = "default_catalog_cache_max_age_secs",
        deserialize_with = "deserialize_catalog_cache_max_age_secs"
    )]
    pub(crate) catalog_cache_max_age_secs: u64,

    /// Disk budget, in MiB, for catalog listings kept across restarts. 0
    /// keeps listings in memory only.
    #[serde(
        default = "default_catalog_cache_disk_mb",
        deserialize_with = "deserialize_catalog_cache_disk_mb"
    )]
    pub(crate) catalog_cache_disk_mb: u64,

    /// Order the versions of a merged item by quality (resolution, then HDR
    /// format, then bitrate) for the initial version selector, and start that
    /// version when a client names none, unless the viewer chose another.
    #[serde(
        default = "default_prefer_best_version",
        deserialize_with = "deserialize_prefer_best_version"
    )]
    pub(crate) prefer_best_version: bool,

    /// Copy watch state from the played copy of a merged item to its other
    /// copies when playback stops (requires `deduplicate_media`). Opt-in:
    /// it writes to every backend that holds a copy.
    #[serde(
        default = "default_sync_watch_state",
        deserialize_with = "deserialize_sync_watch_state"
    )]
    pub(crate) sync_watch_state: bool,

    /// Also copy the position during playback, at most this often per item
    /// (seconds). `0` syncs only when playback stops.
    #[serde(
        default = "default_watch_state_progress_sync_secs",
        deserialize_with = "deserialize_watch_state_progress_sync_secs"
    )]
    pub(crate) watch_state_progress_sync_secs: u64,

    /// Answer playback start, progress and stop reports at once and forward
    /// them to the backend in the background, instead of waiting for a
    /// backend that may be slower than `timeout` to accept them.
    #[serde(
        default = "default_background_playback_reports",
        deserialize_with = "deserialize_background_playback_reports"
    )]
    pub(crate) background_playback_reports: bool,

    /// Emergency fallback for `deduplicate_media`: also merge movies and
    /// shows whose title and year match, when they share no provider ID.
    #[serde(
        default = "default_merge_by_title_year",
        deserialize_with = "deserialize_merge_by_title_year"
    )]
    pub(crate) merge_by_title_year: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server_id: default_server_id(),
            public_address: default_public_address(),
            server_name: default_server_name(),
            host: default_host(),
            port: default_port(),
            include_server_name_in_media: default_include_server_name_in_media(),
            username: default_username(),
            password: default_password(),
            preconfigured_servers: Vec::new(),
            debug_user: None,
            session_key: default_session_key(),
            timeout: default_timeout(),
            ui_route: default_ui_route(),
            url_prefix: None,
            media_streaming_mode: default_media_streaming_mode(),
            server_background_check_interval_secs: default_server_background_check_interval_secs(),
            auto_create_users_on_login: default_auto_create_users_on_login(),
            login_idle_expiry_days: 0,
            preserve_upstream_device_ids: false,
            merge_libraries: default_merge_libraries(),
            deduplicate_media: default_deduplicate_media(),
            catalog_cache_size_mb: default_catalog_cache_size_mb(),
            catalog_cache_fresh_secs: default_catalog_cache_fresh_secs(),
            catalog_cache_max_age_secs: default_catalog_cache_max_age_secs(),
            catalog_cache_disk_mb: default_catalog_cache_disk_mb(),
            prefer_best_version: default_prefer_best_version(),
            sync_watch_state: default_sync_watch_state(),
            watch_state_progress_sync_secs: default_watch_state_progress_sync_secs(),
            background_playback_reports: default_background_playback_reports(),
            merge_by_title_year: default_merge_by_title_year(),
        }
    }
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let session_key = format!("<{} bytes>", self.session_key.len());
        f.debug_struct("AppConfig")
            .field("server_id", &self.server_id)
            .field("public_address", &self.public_address)
            .field("server_name", &self.server_name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "include_server_name_in_media",
                &self.include_server_name_in_media,
            )
            .field("username", &self.username)
            .field("password", &self.password)
            .field("preconfigured_servers", &self.preconfigured_servers)
            .field("debug_user", &self.debug_user)
            .field("session_key", &session_key)
            .field("timeout", &self.timeout)
            .field("ui_route", &self.ui_route)
            .field("url_prefix", &self.url_prefix)
            .field("media_streaming_mode", &self.media_streaming_mode)
            .field(
                "server_background_check_interval_secs",
                &self.server_background_check_interval_secs,
            )
            .field(
                "auto_create_users_on_login",
                &self.auto_create_users_on_login,
            )
            .field("deduplicate_media", &self.deduplicate_media)
            .field("catalog_cache_size_mb", &self.catalog_cache_size_mb)
            .field("catalog_cache_fresh_secs", &self.catalog_cache_fresh_secs)
            .field(
                "catalog_cache_max_age_secs",
                &self.catalog_cache_max_age_secs,
            )
            .field("catalog_cache_disk_mb", &self.catalog_cache_disk_mb)
            .field("prefer_best_version", &self.prefer_best_version)
            .field("sync_watch_state", &self.sync_watch_state)
            .field(
                "watch_state_progress_sync_secs",
                &self.watch_state_progress_sync_secs,
            )
            .field(
                "background_playback_reports",
                &self.background_playback_reports,
            )
            .field("merge_by_title_year", &self.merge_by_title_year)
            .finish()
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

pub(crate) const DEFAULT_CONFIG_FILENAME: &str = "jellyswarrm.toml";

/// Load configuration from known files and environment. Falls back to defaults.
pub(crate) fn load_config(paths: &Paths) -> anyhow::Result<AppConfig> {
    load_config_with_session_key(paths, None)
}

/// On hot reload, preserve the key held by the active session middleware if
/// an old config omitted it. Do not persist a different key and orphan data.
pub(crate) fn load_config_with_session_key(
    paths: &Paths,
    existing_key: Option<&[u8]>,
) -> anyhow::Result<AppConfig> {
    let path = &paths.config;
    let builder = if cfg!(debug_assertions) {
        // In debug mode, also load a dev-specific config file if it exists.
        info!(
            "Loading config from {path:?} and dev config from {dev_config_path:?}",
            dev_config_path = paths.dev_config
        );
        config::Config::builder()
            .add_source(config::File::with_name(path.to_string_lossy().as_ref()).required(false))
            .add_source(
                config::File::with_name(paths.dev_config.to_string_lossy().as_ref())
                    .required(false),
            )
            .add_source(environment())
    } else {
        config::Config::builder()
            .add_source(config::File::with_name(path.to_string_lossy().as_ref()).required(false))
            .add_source(environment())
    };

    let source = builder
        .set_override_option(
            "preserve_upstream_device_ids",
            std::env::var("JELLYSWARRM_PRESERVE_UPSTREAM_DEVICE_IDS").ok(),
        )?
        .build()?;
    let had_session_key = source.get_string("session_key").is_ok();
    let mut config: AppConfig = source.try_deserialize()?;
    if let Some(existing_key) = existing_key {
        if had_session_key {
            anyhow::ensure!(
                config.session_key == existing_key,
                "session_key cannot be changed while running"
            );
        } else {
            config.session_key = existing_key.to_vec();
        }
    }
    anyhow::ensure!(
        config.session_key.len() >= 64,
        "session_key must contain at least 64 bytes"
    );

    // An older config may omit this field. Never use a freshly generated
    // key for durable credentials without persisting it first.
    if !path.exists() || !had_session_key {
        save_config(paths, &config)?;
    }

    Ok(config)
}

/// Persist configuration to the first existing file or the primary default file.
pub(crate) fn save_config(paths: &Paths, cfg: &AppConfig) -> std::io::Result<()> {
    let toml_str = toml::to_string_pretty(cfg).map_err(std::io::Error::other)?;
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

// A normalized URL path segment (no leading/trailing slashes, non-empty).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct UrlSegment(String);

impl UrlSegment {
    pub(crate) fn new<S: Into<String>>(s: S) -> Result<Self, &'static str> {
        let t = s
            .into()
            .trim_start_matches('/')
            .trim_end_matches('/')
            .to_string();
        if t.is_empty() {
            Err("empty UrlSegment")
        } else {
            Ok(UrlSegment(t))
        }
    }
}

impl Deref for UrlSegment {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for UrlSegment {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UrlSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for UrlSegment {
    fn from(s: String) -> Self {
        // best-effort: create without returning error (used for programmatic conversions)
        UrlSegment(s.trim_start_matches('/').trim_end_matches('/').to_string())
    }
}

impl From<&str> for UrlSegment {
    fn from(s: &str) -> Self {
        UrlSegment::from(s.to_string())
    }
}

impl std::str::FromStr for UrlSegment {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        UrlSegment::new(s)
    }
}

impl serde::Serialize for UrlSegment {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for UrlSegment {
    fn deserialize<D>(deserializer: D) -> Result<UrlSegment, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        let t = s.trim_start_matches('/').trim_end_matches('/').to_string();
        if t.is_empty() {
            Err(serde::de::Error::custom("url segment must not be empty"))
        } else {
            Ok(UrlSegment(t))
        }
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
            ("JELLYSWARRM_DEBUG_USER__USERNAME", "debug"),
            ("JELLYSWARRM_DEBUG_USER__PASSWORD", "secret"),
        ]);
        assert_eq!(config.port, 4000);
        assert_eq!(config.server_background_check_interval_secs, 77);
        assert_eq!(config.catalog_cache_size_mb, 512);
        assert_eq!(config.catalog_cache_fresh_secs, 60);
        assert_eq!(config.catalog_cache_max_age_secs, 0);
        assert_eq!(config.catalog_cache_disk_mb, 64);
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
}
