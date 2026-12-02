//! Install plugins from a URL or a GitHub release, from the admin UI.
//!
//! A plugin is downloaded, checked (a component for this Jellyswarrm's plugin
//! interface, with a valid manifest that doesn't clash with Jellyswarrm's
//! routes or another plugin's) and staged in memory. The admin sees what it
//! would serve and then installs it into the last plugin directory, which
//! overrides the others. Like every plugin change, it loads at the next start.
use std::{
    collections::{BTreeMap, VecDeque},
    io::Write,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{anyhow, bail, Context};
use axum::http::request::Parts;
use jellyswarrm_plugin_api::{Caller, Host, HostError, SecretRevision, UserSecret};
use jellyswarrm_wasm_host::Manifest;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use super::wasm::{self, WasmPlugins};

/// Larger files are refused; the shipped plugins are well below 10 MiB.
const MAX_SIZE: usize = 64 * 1024 * 1024;
/// Checked plugins kept for installing.
const MAX_STAGED: usize = 4;

/// Where a plugin comes from, as the admin entered it.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    /// A `.wasm` file.
    Direct(Url),
    /// A release's `.wasm` asset: the latest release without a tag.
    GitHub {
        owner: String,
        repo: String,
        tag: Option<String>,
    },
}

/// A `.wasm` asset of a GitHub release.
#[derive(Clone, Debug)]
pub(crate) struct Asset {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) size: u64,
    /// `sha256:<hex>`, when GitHub reports it.
    pub(crate) digest: Option<String>,
}

/// A checked plugin, ready to install.
#[derive(Clone)]
pub(crate) struct Staged {
    pub(crate) digest: String,
    pub(crate) manifest: Manifest,
    /// Where it was downloaded from.
    pub(crate) url: String,
    /// The release it came from, for a GitHub source.
    pub(crate) release: Option<String>,
    pub(crate) size: usize,
    /// It matched a checksum published with it.
    pub(crate) verified: bool,
    wasm: Arc<[u8]>,
}

pub(crate) enum Checked {
    Ready(Box<Staged>),
    /// The release has several `.wasm` assets; the admin picks one.
    Choose {
        release: String,
        assets: Vec<Asset>,
    },
}

pub(crate) struct Installer {
    client: reqwest::Client,
    github_api: String,
    ui_route: String,
    staged: Mutex<VecDeque<Staged>>,
    /// Installed since startup, so the page can show them before they load.
    installed: Arc<Mutex<BTreeMap<String, Manifest>>>,
}

impl Installer {
    pub(crate) fn new(ui_route: &str) -> Self {
        Self::with_github_api("https://api.github.com", ui_route)
    }

    pub(crate) fn with_github_api(github_api: &str, ui_route: &str) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(concat!("Jellyswarrm/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_default();
        Self {
            client,
            github_api: github_api.trim_end_matches('/').to_owned(),
            ui_route: ui_route.to_owned(),
            staged: Mutex::default(),
            installed: Arc::default(),
        }
    }

    /// Download and check the plugin at `source`. `expected` is a
    /// `sha256:<hex>` digest the file must have, e.g. from a release listing.
    pub(crate) async fn check(
        &self,
        plugins: &WasmPlugins,
        source: &str,
        expected: Option<&str>,
    ) -> anyhow::Result<Checked> {
        let (url, digest, release) = match parse_source(source)? {
            Source::Direct(url) => (url.to_string(), expected.map(str::to_owned), None),
            Source::GitHub { owner, repo, tag } => {
                let (release, mut assets) = self.release(&owner, &repo, tag.as_deref()).await?;
                match assets.len() {
                    0 => bail!("Release {release} of {owner}/{repo} has no .wasm file"),
                    1 => {
                        let asset = assets.remove(0);
                        (
                            asset.url,
                            asset.digest,
                            Some(format!("{owner}/{repo} {release}")),
                        )
                    }
                    _ => {
                        return Ok(Checked::Choose {
                            release: format!("{owner}/{repo} {release}"),
                            assets,
                        })
                    }
                }
            }
        };
        let wasm = self.download(&url).await?;
        let actual = wasm::digest(&wasm);
        let verified = digest.is_some();
        if let Some(expected) = digest {
            let expected = expected.strip_prefix("sha256:").unwrap_or(&expected);
            if !expected.eq_ignore_ascii_case(&actual) {
                bail!("The download doesn't match the release's SHA-256 checksum");
            }
        }
        let manifest = inspect(&wasm).await?;
        if let Some(reason) = wasm::clash(plugins, &manifest) {
            bail!("{} can't be installed: {reason}", manifest.name);
        }
        super::routes::check_candidate(plugins, &manifest, &self.ui_route)?;
        let staged = Staged {
            digest: actual,
            manifest,
            url,
            release,
            size: wasm.len(),
            verified,
            wasm: wasm.into(),
        };
        let mut queue = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        queue.retain(|other| other.digest != staged.digest);
        if queue.len() == MAX_STAGED {
            queue.pop_front();
        }
        queue.push_back(staged.clone());
        Ok(Checked::Ready(Box::new(staged)))
    }

    /// Install a plugin checked earlier, by its digest. It replaces a plugin
    /// with the same ID in the install directory and overrides one elsewhere.
    pub(crate) async fn install(
        &self,
        plugins: &WasmPlugins,
        digest: &str,
    ) -> anyhow::Result<Manifest> {
        let staged = {
            let mut queue = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
            let index = queue
                .iter()
                .position(|staged| staged.digest == digest)
                .ok_or_else(|| anyhow!("This check has expired. Check the plugin again."))?;
            queue.remove(index).expect("found above")
        };
        let dir = plugins
            .install_dir()
            .ok_or_else(|| anyhow!("No plugin directory is configured"))?;
        let dir = dir.to_owned();
        let installed = self.installed.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Manifest> {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("Cannot create {}", dir.display()))?;
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            file.write_all(&staged.wasm)?;
            let id = &staged.manifest.id;
            let mut installed = installed.lock().unwrap_or_else(PoisonError::into_inner);
            file.persist(dir.join(format!("{id}.wasm")))
                .with_context(|| format!("Cannot install {id} in {}", dir.display()))?;
            installed.insert(id.clone(), staged.manifest.clone());
            tracing::info!(plugin = %id, digest = %staged.digest, "Installed plugin");
            Ok(staged.manifest)
        })
        .await?
    }

    /// Delete a plugin from the install directory. One shipped elsewhere
    /// takes its place at the next start.
    pub(crate) async fn remove(&self, plugins: &WasmPlugins, id: &str) -> anyhow::Result<()> {
        let path = removable(plugins, id)
            .ok_or_else(|| anyhow!("Only plugins installed here can be removed"))?;
        let installed = self.installed.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut installed = installed.lock().unwrap_or_else(PoisonError::into_inner);
            std::fs::remove_file(&path)
                .with_context(|| format!("Cannot remove {}", path.display()))?;
            installed.remove(&id);
            tracing::info!(plugin = %id, "Removed plugin");
            Ok(())
        })
        .await?
    }

    /// The manifest of a plugin installed since startup.
    pub(crate) fn installed(&self, id: &str) -> Option<Manifest> {
        self.installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    async fn release(
        &self,
        owner: &str,
        repo: &str,
        tag: Option<&str>,
    ) -> anyhow::Result<(String, Vec<Asset>)> {
        #[derive(Deserialize)]
        struct Release {
            tag_name: String,
            assets: Vec<GitHubAsset>,
        }
        #[derive(Deserialize)]
        struct GitHubAsset {
            name: String,
            browser_download_url: String,
            size: u64,
            #[serde(default)]
            digest: Option<String>,
        }

        let mut url = Url::parse(&self.github_api).context("Invalid GitHub API address")?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|()| anyhow!("Invalid GitHub API address"))?;
            segments.extend(["repos", owner, repo, "releases"]);
            match tag {
                Some(tag) => segments.extend(["tags", tag]),
                None => segments.push("latest"),
            };
        }
        let response = self
            .client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .context("Cannot reach GitHub")?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            bail!(
                "{owner}/{repo} has no {} on GitHub",
                tag.map_or("published release".to_owned(), |tag| format!(
                    "release {tag}"
                ))
            );
        }
        if !status.is_success() {
            bail!("GitHub answered {status}; try again later or use the .wasm file's URL");
        }
        let release: Release = response
            .json()
            .await
            .context("Unexpected answer from GitHub")?;
        let assets = release
            .assets
            .into_iter()
            .filter(|asset| asset.name.ends_with(".wasm"))
            .map(|asset| Asset {
                name: asset.name,
                url: asset.browser_download_url,
                size: asset.size,
                digest: asset.digest.filter(|digest| digest.starts_with("sha256:")),
            })
            .collect();
        Ok((release.tag_name, assets))
    }

    async fn download(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let too_large = || anyhow!("The file is larger than {} MiB", MAX_SIZE >> 20);
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("Cannot download the plugin")?;
        if !response.status().is_success() {
            bail!("Downloading the plugin failed: {}", response.status());
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_SIZE as u64)
        {
            return Err(too_large());
        }
        let mut wasm = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)
            .context("Cannot download the plugin")?
        {
            if wasm.len() + chunk.len() > MAX_SIZE {
                return Err(too_large());
            }
            wasm.extend_from_slice(&chunk);
        }
        Ok(wasm)
    }
}

/// The path of `id` in the install directory, if that's where it is now.
fn removable(plugins: &WasmPlugins, id: &str) -> Option<std::path::PathBuf> {
    let path = plugins.install_path(id)?;
    (plugins.on_disk().get(id) == Some(&path)).then_some(path)
}

/// Inspect uninstalled code without live settings, callers or network access.
async fn inspect(wasm: &[u8]) -> anyhow::Result<Manifest> {
    let runtime = wasm::runtime().ok_or_else(|| anyhow!("WebAssembly plugins are unavailable"))?;
    runtime
        .inspect(
            wasm,
            Arc::new(CheckHost),
            jellyswarrm_wasm_host::Policy::default(),
        )
        .await
        .map_err(|cause| anyhow!("Not a compatible plugin: {cause:#}"))
}

struct CheckHost;

#[async_trait::async_trait]
impl Host for CheckHost {
    async fn server_name(&self) -> String {
        "Jellyswarrm".to_owned()
    }

    fn url_prefix(&self) -> Option<&str> {
        None
    }

    fn settings(&self) -> Option<&Value> {
        None
    }

    async fn caller(&self, _: &Parts) -> Result<Option<Caller>, HostError> {
        Ok(None)
    }

    async fn user_secret(&self, _: &Caller, _: &str) -> Result<Option<UserSecret>, HostError> {
        Ok(None)
    }

    async fn set_user_secret(&self, _: &Caller, _: &str, _: &str) -> Result<(), HostError> {
        Err(HostError::new("not available while checking a plugin"))
    }

    async fn take_user_secret(&self, _: &Caller, _: &str) -> Result<Option<UserSecret>, HostError> {
        Ok(None)
    }

    async fn replace_user_secret(
        &self,
        _: &Caller,
        _: &str,
        _: &SecretRevision,
        _: Option<&str>,
    ) -> Result<bool, HostError> {
        Ok(false)
    }
}

fn parse_source(input: &str) -> anyhow::Result<Source> {
    let usage = "Enter a GitHub repository (owner/repo), a GitHub release URL or a .wasm URL";
    let input = input.trim();
    if input.is_empty() {
        bail!(usage);
    }
    let name_ok = |name: &str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let github = |owner: &str, repo: &str, tag: Option<&str>| {
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        if !name_ok(owner) || !name_ok(repo) || tag.is_some_and(str::is_empty) {
            bail!(usage);
        }
        Ok(Source::GitHub {
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            tag: tag.map(str::to_owned),
        })
    };
    if !input.contains("://") {
        let (repo, tag) = match input.split_once('@') {
            Some((repo, tag)) => (repo, Some(tag)),
            None => (input, None),
        };
        return match repo.split('/').collect::<Vec<_>>().as_slice() {
            [owner, repo] => github(owner, repo, tag),
            _ => bail!(usage),
        };
    }
    let url = Url::parse(input).map_err(|_| anyhow!(usage))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("Only http and https URLs are supported");
    }
    if !matches!(url.host_str(), Some("github.com" | "www.github.com")) {
        return Ok(Source::Direct(url));
    }
    let segments = url
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .map(|segment| {
                    percent_encoding::percent_decode_str(segment)
                        .decode_utf8_lossy()
                        .into_owned()
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let segments = segments.iter().map(String::as_str).collect::<Vec<_>>();
    match segments.as_slice() {
        [owner, repo] | [owner, repo, "releases"] | [owner, repo, "releases", "latest"] => {
            github(owner, repo, None)
        }
        [owner, repo, "releases", "tag", tag] => github(owner, repo, Some(tag)),
        [_, _, "releases", "download", ..] => Ok(Source::Direct(url)),
        _ => bail!("Use the repository's URL, a release URL, or the .wasm file's download link"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn github(owner: &str, repo: &str, tag: Option<&str>) -> Source {
        Source::GitHub {
            owner: owner.into(),
            repo: repo.into(),
            tag: tag.map(Into::into),
        }
    }

    #[test]
    fn sources_name_a_repository_a_release_or_a_file() {
        let parse = |input| parse_source(input).map_err(|cause| cause.to_string());
        assert_eq!(parse("me/plugin").unwrap(), github("me", "plugin", None));
        assert_eq!(
            parse(" me/plugin@v1.2 ").unwrap(),
            github("me", "plugin", Some("v1.2"))
        );
        assert_eq!(
            parse("https://github.com/me/plugin.git").unwrap(),
            github("me", "plugin", None)
        );
        assert_eq!(
            parse("https://github.com/me/plugin/releases/latest").unwrap(),
            github("me", "plugin", None)
        );
        assert_eq!(
            parse("https://github.com/me/plugin/releases/tag/v1%2Bbuild").unwrap(),
            github("me", "plugin", Some("v1+build"))
        );
        for direct in [
            "https://github.com/me/plugin/releases/download/v1/plugin.wasm",
            "http://files.lan:8080/plugin.wasm",
        ] {
            assert_eq!(
                parse(direct).unwrap(),
                Source::Direct(Url::parse(direct).unwrap())
            );
        }
        for invalid in [
            "",
            "plugin",
            "me/plugin/extra",
            "../../etc/passwd",
            "me/plugin@",
            "https://github.com/me/plugin/issues",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
        assert!(parse("file:///etc/passwd").unwrap_err().contains("http"));
    }

    fn hello() -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/target/wasm32-wasip2/release/hello.wasm");
        std::fs::read(&path)
            .unwrap_or_else(|_| panic!("{} is missing: run `just plugins`", path.display()))
    }

    async fn github_release(server: &wiremock::MockServer, assets: serde_json::Value) {
        use wiremock::{matchers, Mock, ResponseTemplate};
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/repos/me/hello/releases/latest"))
            .and(matchers::header_exists("user-agent"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "tag_name": "v1", "assets": assets })),
            )
            .mount(server)
            .await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/download/hello.wasm"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(hello()))
            .mount(server)
            .await;
    }

    fn asset(server: &wiremock::MockServer, name: &str, digest: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "browser_download_url": format!("{}/download/hello.wasm", server.uri()),
            "size": 1,
            "digest": digest,
        })
    }

    #[tokio::test]
    async fn a_release_is_downloaded_verified_checked_and_installed() {
        let server = wiremock::MockServer::start().await;
        let digest = format!("sha256:{}", wasm::digest(&hello()));
        github_release(
            &server,
            serde_json::json!([asset(&server, "hello.wasm", &digest), {
                "name": "notes.txt", "browser_download_url": "x", "size": 1
            }]),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let plugins = WasmPlugins::in_dirs(vec![dir.path().join("plugins")]);
        let installer = Installer::with_github_api(&server.uri(), "ui");

        let Checked::Ready(staged) = installer.check(&plugins, "me/hello", None).await.unwrap()
        else {
            panic!("one .wasm asset needs no choice");
        };
        assert_eq!(staged.manifest.id, "hello");
        assert_eq!(staged.release.as_deref(), Some("me/hello v1"));
        assert!(staged.verified);

        let error = installer.install(&plugins, "0000").await.unwrap_err();
        assert!(error.to_string().contains("expired"), "{error}");
        installer.install(&plugins, &staged.digest).await.unwrap();
        let path = dir.path().join("plugins/hello.wasm");
        assert_eq!(std::fs::read(&path).unwrap(), hello());
        assert_eq!(plugins.on_disk().get("hello"), Some(&path));
        assert_eq!(installer.installed("hello").unwrap().name, "Hello");
        // Staged plugins install once.
        assert!(installer.install(&plugins, &staged.digest).await.is_err());

        installer.remove(&plugins, "hello").await.unwrap();
        assert!(!path.exists());
        assert!(installer.remove(&plugins, "hello").await.is_err());
        assert!(installer.remove(&plugins, "../hello").await.is_err());
    }

    #[tokio::test]
    async fn concurrent_replacements_publish_the_bytes_for_the_displayed_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = WasmPlugins::in_dirs(vec![dir.path().to_owned()]);
        let installer = Installer::new("ui");
        let stage = |byte: u8| {
            let wasm = vec![byte; 256 * 1024];
            let digest = wasm::digest(&wasm);
            installer.staged.lock().unwrap().push_back(Staged {
                digest: digest.clone(),
                manifest: Manifest {
                    id: "adapter".into(),
                    name: digest.clone(),
                    ..Manifest::default()
                },
                url: String::new(),
                release: None,
                size: wasm.len(),
                verified: false,
                wasm: wasm.into(),
            });
            digest
        };
        let (first, second) = (stage(1), stage(2));
        tokio::try_join!(
            installer.install(&plugins, &first),
            installer.install(&plugins, &second)
        )
        .unwrap();
        let bytes = std::fs::read(dir.path().join("adapter.wasm")).unwrap();
        assert_eq!(
            wasm::digest(&bytes),
            installer.installed("adapter").unwrap().name
        );
    }

    #[tokio::test]
    async fn releases_with_several_files_or_a_bad_checksum_are_not_installed() {
        let server = wiremock::MockServer::start().await;
        let wrong = format!("sha256:{}", "0".repeat(64));
        github_release(
            &server,
            serde_json::json!([
                asset(&server, "a.wasm", &wrong),
                asset(&server, "b.wasm", &wrong)
            ]),
        )
        .await;
        let plugins = WasmPlugins::default();
        let installer = Installer::with_github_api(&server.uri(), "ui");

        let Checked::Choose { release, assets } = installer
            .check(&plugins, "https://github.com/me/hello", None)
            .await
            .unwrap()
        else {
            panic!("two .wasm assets need a choice");
        };
        assert_eq!(release, "me/hello v1");
        assert_eq!(assets.len(), 2);
        let error = installer
            .check(&plugins, &assets[0].url, assets[0].digest.as_deref())
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("checksum"), "{error}");

        let missing = installer
            .check(&plugins, "me/hello@v9", None)
            .await
            .err()
            .unwrap();
        assert!(missing.to_string().contains("no release v9"), "{missing}");
    }

    #[tokio::test]
    async fn files_that_are_not_plugins_are_refused() {
        use wiremock::{matchers, Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(matchers::path("/page.wasm"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&server)
            .await;
        let error = Installer::new("ui")
            .check(
                &WasmPlugins::default(),
                &format!("{}/page.wasm", server.uri()),
                None,
            )
            .await
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("not a WebAssembly component"),
            "{error:#}"
        );
    }
}
