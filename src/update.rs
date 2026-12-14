//! Release checks read the installed software and its feeds off the UI thread.
//! The last available updates live in the Hub, so they also show offline.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use ar_agents::{AgentKind, supervisor};
use ar_data::settings::{self, Channel, Settings};
use ar_data::sync::{Backoff, Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError};
use ar_data::{Action, Actor, Effect, Entity, Error, Hub, Reader, Refused, Tx};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::config;

const CONNECTOR: &str = "updates";
const REFRESH: Duration = Duration::from_hours(4);
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const INSTALL_TIMEOUT: Duration = Duration::from_mins(5);

/// A check and an installation cannot read and write versions over each other.
static UPDATING: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Product {
    AgentHub,
    Claude,
    Codex,
}

impl Product {
    const ALL: [Self; 3] = [Self::AgentHub, Self::Claude, Self::Codex];

    fn key(self) -> &'static str {
        match self {
            Self::AgentHub => "agent_hub",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn agent(self) -> Option<AgentKind> {
        match self {
            Self::AgentHub => None,
            Self::Claude => Some(AgentKind::Claude),
            Self::Codex => Some(AgentKind::Codex),
        }
    }

    pub fn name(self) -> &'static str {
        self.agent().map_or(config::APP_NAME, AgentKind::name)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Feed {
    HubStable,
    HubPrerelease,
    ClaudeStable,
    ClaudeLatest,
    Codex,
}

impl Feed {
    fn hub(settings: &Settings) -> Self {
        match settings.channel.unwrap_or_else(|| Channel::of(config::VERSION)) {
            Channel::Stable => Self::HubStable,
            Channel::Prerelease => Self::HubPrerelease,
        }
    }

    fn claude(home: &Path) -> Self {
        let config = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| home.join(".claude"), PathBuf::from);
        let settings = std::fs::read(config.join("settings.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        if settings.as_ref().and_then(|value| value["autoUpdatesChannel"].as_str()) == Some("stable") {
            Self::ClaudeStable
        } else {
            Self::ClaudeLatest
        }
    }

    fn latest(self) -> Result<Option<Release>> {
        match self {
            Self::HubStable | Self::HubPrerelease => hub_release(self),
            Self::ClaudeStable | Self::ClaudeLatest => {
                let channel = if self == Self::ClaudeStable { "stable" } else { "latest" };
                let bytes = get(&format!("https://downloads.claude.ai/claude-code-releases/{channel}"))?;
                Ok(Some(Release::cli(bytes.trim())?))
            }
            Self::Codex => {
                let bytes = get("https://registry.npmjs.org/@openai%2Fcodex/latest")?;
                let release: NpmRelease = serde_json::from_str(&bytes)?;
                Ok(Some(Release::cli(&release.version)?))
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Update {
    pub product: Product,
    pub installed: Version,
    pub latest: Version,
    pub automatic: bool,
    feed: Feed,
    asset: Option<Asset>,
}

impl Entity for Update {
    const KIND: &str = "software_update";

    fn id(&self) -> String {
        self.product.key().to_owned()
    }
}

/// A locally cached offer for the current channel and running build.
pub fn available(read: &Reader<'_>) -> Result<Vec<Update>, Error> {
    let settings = settings::read(read)?;
    let running = Version::parse(config::VERSION).expect("Cargo's package version is valid");
    let mut offers = read.all::<Update>()?;
    offers.retain(|offer| {
        offer.product != Product::AgentHub || (offer.feed == Feed::hub(&settings) && offer.installed == running)
    });
    if let Some(offer) = offers.iter_mut().find(|offer| offer.product == Product::AgentHub) {
        offer.automatic = app_image();
    }
    offers.sort_by_key(|offer| offer.product);
    Ok(offers)
}

/// Replace only results the check could determine. A transient failure leaves the
/// last applicable offer available. Equality keeps uneventful checks out of the log.
struct Record(Vec<(Product, Option<Update>)>);

impl Action for Record {
    fn name(&self) -> &'static str {
        "updates.record"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for (product, offer) in &self.0 {
            let previous = tx.read().get::<Update>(product.key()).map_err(|err| Refused::Invalid(err.to_string()))?;
            if previous.as_ref() != offer.as_ref() {
                if let Some(offer) = offer {
                    tx.put(offer);
                } else {
                    tx.delete::<Update>(product.key());
                }
            }
        }
        Ok(())
    }
}

pub struct UpdatesConnector;

impl Connector for UpdatesConnector {
    fn name(&self) -> &str {
        CONNECTOR
    }

    fn schedule(&self) -> Schedule {
        Schedule {
            interval: Some(REFRESH),
            backoff: Backoff { initial: Duration::from_mins(15), max_delay: REFRESH, ..Backoff::default() },
            ..Schedule::default()
        }
    }

    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let Ok(_lock) = UPDATING.try_lock() else { return Ok(Vec::new()) };
        let settings = ctx.read(settings::read)?;
        let mut checked = Vec::new();
        let mut failure = None;
        for product in Product::ALL {
            if ctx.is_stopping() {
                break;
            }
            let previous = ctx.read(|read| read.get::<Update>(product.key()))?;
            match Installation::find(product, &settings, || ctx.is_stopping()) {
                Ok(Some(installed)) => {
                    let result = installed.feed.latest();
                    let release = match result {
                        Ok(release) => release,
                        Err(err) => {
                            failure = Some(format!("Could not check {}: {err:#}", product.name()));
                            previous
                                .filter(|offer| offer.feed == installed.feed)
                                .map(|offer| Release { version: offer.latest, asset: offer.asset })
                        }
                    };
                    checked.push((product, release.and_then(|release| installed.offer(release))));
                }
                Ok(None) => checked.push((product, None)),
                Err(err) => failure = Some(format!("Could not read {}'s installed version: {err:#}", product.name())),
            }
        }
        ctx.apply(&Record(checked))?;
        failure.map_or_else(|| Ok(Vec::new()), |message| Err(SyncError::Failed(message)))
    }

    fn push(&self, effect: &Effect, _: &Context<'_>) -> Result<Outcome, SyncError> {
        Ok(Outcome::Rejected { message: format!("Updates do not handle {}", effect.kind) })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Asset {
    url: String,
    sha256: String,
}

struct Release {
    version: Version,
    asset: Option<Asset>,
}

impl Release {
    fn cli(version: &str) -> Result<Self> {
        Ok(Self { version: Version::parse(version)?, asset: None })
    }
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct NpmRelease {
    version: String,
}

fn hub_release(feed: Feed) -> Result<Option<Release>> {
    let repo = config::REPOSITORY.trim_start_matches("https://github.com/");
    // The same release list serves both channels. A prerelease without a
    // published AppImage, or an older package-only release, won't be offered.
    let bytes = get(&format!("https://api.github.com/repos/{repo}/releases?per_page=30"))?;
    eligible_release(bytes.as_bytes(), feed)
}

fn eligible_release(bytes: &[u8], feed: Feed) -> Result<Option<Release>> {
    let releases: Vec<GitHubRelease> = serde_json::from_slice(bytes)?;
    Ok(releases
        .into_iter()
        .filter(|release| !release.draft && (feed != Feed::HubStable || !release.prerelease))
        .filter_map(|release| {
            let version = Version::parse(release.tag_name.strip_prefix('v').unwrap_or(&release.tag_name)).ok()?;
            if feed == Feed::HubStable && !version.pre.is_empty() {
                return None;
            }
            let name = format!("AgentHub-{version}-x86_64.AppImage");
            let asset = release.assets.into_iter().find(|asset| asset.name == name)?;
            let digest = asset.digest?.strip_prefix("sha256:")?.to_owned();
            if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            let url = format!("{}/releases/download/{}/{name}", config::REPOSITORY, release.tag_name);
            Some(Release { version, asset: Some(Asset { url, sha256: digest.to_ascii_lowercase() }) })
        })
        .max_by(|a, b| a.version.cmp_precedence(&b.version)))
}

fn get(url: &str) -> Result<String> {
    let mut request = ar_http::Request::get(url).follow_https_redirects();
    request.timeout = 12;
    // Check-UI stubs these public feeds independently of other HTTP callers.
    // MCP's OAuth tests still need to reach their loopback server.
    let fixture = if cfg!(debug_assertions) { std::env::var_os("AR_TEST_UPDATES_CURL") } else { None };
    let http = fixture.map_or_else(ar_http::Http::system, ar_http::Http::with_curl);
    let response = http.send(&request)?;
    ensure!(response.ok(), "HTTP {}", response.status);
    Ok(response.body)
}

struct Installation {
    product: Product,
    version: Version,
    feed: Feed,
    method: Method,
}

enum Method {
    AppImage,
    Claude(PathBuf),
    Codex { bin: PathBuf, prefix: PathBuf },
    Manual,
}

impl Installation {
    fn find(product: Product, settings: &Settings, stopping: impl Fn() -> bool) -> Result<Option<Self>> {
        if let Some(kind) = product.agent() {
            let path = settings
                .agent_defaults(kind)
                .path
                .filter(|path| path.is_file())
                .or_else(|| ar_agents::program_path(kind));
            let Some(path) = path else { return Ok(None) };
            let path = std::path::absolute(path)?;
            let home = std::env::home_dir().context("Could not find the home directory")?;
            let (feed, method) = match kind {
                AgentKind::Claude => (Feed::claude(&home), claude_method(&path, &home)),
                AgentKind::Codex => (Feed::Codex, codex_method(&path)),
            };
            let mut command = Command::new(&path);
            command.current_dir(&home).arg("--version");
            if let Method::Codex { bin, .. } = &method {
                with_node_path(&mut command, bin)?;
            }
            let output = checked_output(supervisor::run_command(&mut command, PROBE_TIMEOUT, stopping)?)?;
            let version = String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .find_map(|part| Version::parse(part.trim_start_matches('v')).ok())
                .context("The CLI did not report a version")?;
            Ok(Some(Self { product, version, feed, method }))
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            let method = if app_image() { Method::AppImage } else { Method::Manual };
            Ok(Some(Self { product, version: Version::parse(config::VERSION)?, feed: Feed::hub(settings), method }))
        } else {
            Ok(None)
        }
    }

    fn offer(&self, release: Release) -> Option<Update> {
        release.version.cmp_precedence(&self.version).is_gt().then(|| Update {
            product: self.product,
            installed: self.version.clone(),
            latest: release.version,
            automatic: !matches!(self.method, Method::Manual),
            feed: self.feed,
            asset: release.asset,
        })
    }
}

fn app_image() -> bool {
    let Some(app_dir) = std::env::var_os("APPDIR").map(PathBuf::from) else { return false };
    let packaged = app_dir.join("usr/bin/agent-hub");
    std::env::current_exe()
        .ok()
        .zip(packaged.canonicalize().ok())
        .is_some_and(|(current, packaged)| current == packaged)
        && std::env::var_os("APPIMAGE").is_some_and(|path| Path::new(&path).is_file())
}

fn claude_method(path: &Path, home: &Path) -> Method {
    let versions = home.join(".local/share/claude/versions");
    let native = path == home.join(".local/bin/claude")
        && path
            .canonicalize()
            .ok()
            .zip(versions.canonicalize().ok())
            .is_some_and(|(binary, versions)| binary.parent() == Some(versions.as_path()));
    if native { Method::Claude(path.to_owned()) } else { Method::Manual }
}

fn codex_method(path: &Path) -> Method {
    let Some(bin) = path.parent().filter(|dir| dir.ends_with("bin")) else { return Method::Manual };
    let Some(prefix) = bin.parent() else { return Method::Manual };
    let codex = prefix.join("lib/node_modules/@openai/codex/bin/codex.js");
    if path.ends_with("codex")
        && path.canonicalize().is_ok_and(|binary| codex.canonicalize().is_ok_and(|target| binary == target))
        && bin.join("node").is_file()
        && bin.join("npm").is_file()
    {
        Method::Codex { bin: bin.to_owned(), prefix: prefix.to_owned() }
    } else {
        Method::Manual
    }
}

fn with_node_path(command: &mut Command, bin: &Path) -> Result<()> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    command.env("PATH", std::env::join_paths(std::iter::once(bin.to_owned()).chain(std::env::split_paths(&path)))?);
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Installed {
    Restart,
    Updated,
    AlreadyCurrent,
}

/// Explicit local operation requested by the operator. Revalidate the CLI and
/// feed just before running an updater, since either can change outside the app.
pub fn install(offer: &Update, hub: &Hub) -> Result<Installed> {
    let _lock = UPDATING.lock().unwrap_or_else(PoisonError::into_inner);
    let settings = hub.read(settings::read)?;
    let current = Installation::find(offer.product, &settings, || false)?.context("The installation is gone")?;
    ensure!(current.feed == offer.feed, "The release channel changed");
    if !offer.latest.cmp_precedence(&current.version).is_gt() {
        hub.apply(&Actor::Operator, &Record(vec![(offer.product, None)]))?;
        return Ok(Installed::AlreadyCurrent);
    }

    let mut command = match current.method {
        Method::AppImage => {
            let asset = offer.asset.as_ref().context("The release has no AppImage")?;
            let mut shell = Command::new("sh");
            shell
                .arg("-c")
                .arg(include_str!("../scripts/update.sh"))
                .arg("update.sh")
                .arg(&asset.url)
                .arg(&asset.sha256)
                .arg(std::process::id().to_string())
                .args(std::env::args_os().skip(1))
                .stdin(Stdio::null());
            checked_output(shell.output().context("Could not run the AppImage updater")?)?;
            return Ok(Installed::Restart);
        }
        Method::Claude(path) => {
            let mut claude = Command::new(path);
            claude.arg("update");
            claude
        }
        Method::Codex { bin, prefix } => {
            let mut npm = Command::new(bin.join("npm"));
            npm.args(["install", "-g", "@openai/codex@latest"]).env("npm_config_prefix", prefix);
            with_node_path(&mut npm, &bin)?;
            npm
        }
        Method::Manual => bail!("Update it the way you installed it"),
    };
    command.current_dir(std::env::home_dir().context("Could not find the home directory")?);
    checked_output(supervisor::run_command(&mut command, INSTALL_TIMEOUT, || false)?)?;
    let installed = Installation::find(offer.product, &settings, || false)?.context("The installation is gone")?;
    let remaining = installed.offer(Release { version: offer.latest.clone(), asset: offer.asset.clone() });
    hub.apply(&Actor::Operator, &Record(vec![(offer.product, remaining)]))?;
    ensure!(installed.version.cmp_precedence(&current.version).is_gt(), "The installed version did not change");
    Ok(Installed::Updated)
}

fn checked_output(output: Output) -> Result<Output> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let reason = stderr.lines().rev().chain(stdout.lines().rev()).map(str::trim).find(|line| !line.is_empty());
        bail!("{}", reason.unwrap_or("The command failed"));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn channels_offer_the_latest_matching_appimage() {
        let releases = [
            ("9.0.0", false, false, false), // Package-only release.
            ("8.0.0", false, true, true),   // Unpublished.
            ("2.0.0-alpha.9", true, false, true),
            ("1.5.0", false, false, true),
            ("2.0.0-alpha.10", true, false, true),
        ]
        .map(|(version, prerelease, draft, has_image)| {
            let assets = if has_image {
                vec![json!({
                    "name": format!("AgentHub-{version}-x86_64.AppImage"),
                    "digest": format!("sha256:{}", "ab".repeat(32)),
                })]
            } else {
                vec![]
            };
            json!({"tag_name": format!("v{version}"), "prerelease": prerelease, "draft": draft, "assets": assets})
        });
        let bytes = serde_json::to_vec(&releases).unwrap();
        let stable = eligible_release(&bytes, Feed::HubStable).unwrap().unwrap();
        assert_eq!(stable.version.to_string(), "1.5.0");
        let preview = eligible_release(&bytes, Feed::HubPrerelease).unwrap().unwrap();
        assert_eq!(preview.version.to_string(), "2.0.0-alpha.10");
        let asset = preview.asset.unwrap();
        assert_eq!(
            asset.url,
            format!("{}/releases/download/v2.0.0-alpha.10/AgentHub-2.0.0-alpha.10-x86_64.AppImage", config::REPOSITORY)
        );
        assert_eq!(asset.sha256, "ab".repeat(32));
    }

    #[cfg(unix)]
    #[test]
    fn detects_only_the_managed_agent_launchers() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let versions = home.join(".local/share/claude/versions");
        let claude = home.join(".local/bin/claude");
        let native = versions.join("2.1.88");
        fs::create_dir_all(&versions).unwrap();
        fs::create_dir_all(claude.parent().unwrap()).unwrap();
        fs::write(&native, "").unwrap();
        symlink(&native, &claude).unwrap();
        assert!(matches!(claude_method(&claude, home), Method::Claude(path) if path == claude));
        fs::remove_file(&claude).unwrap();
        fs::write(&claude, "").unwrap();
        assert!(matches!(claude_method(&claude, home), Method::Manual));

        let prefix = home.join(".nvm/versions/node/v24.0.0");
        let bin = prefix.join("bin");
        let target = prefix.join("lib/node_modules/@openai/codex/bin/codex.js");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::write(&target, "").unwrap();
        fs::write(bin.join("node"), "").unwrap();
        let codex = bin.join("codex");
        symlink(&target, &codex).unwrap();
        assert!(matches!(codex_method(&codex), Method::Manual));
        fs::write(bin.join("npm"), "").unwrap();
        assert!(
            matches!(codex_method(&codex), Method::Codex { bin: found, prefix: root } if found == bin && root == prefix)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_update_verifies_before_swapping_and_restarts_after_exit() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;
        use std::thread;
        use std::time::Instant;

        const SCRIPT: &str = include_str!("../scripts/update.sh");
        let dir = tempfile::tempdir().unwrap();
        let fixture = dir.path();
        let app = fixture.join("Agent Hub.AppImage");
        let backup = fixture.join("Agent Hub.previous.AppImage");
        let supplied = fixture.join("new");
        let restarted = fixture.join("restarted");
        let new_app = "#!/bin/sh\n[ -z \"${APPIMAGE:-}\" ] || exit 1\nprintf '%s' \"$1\" > restarted\n";
        fs::write(&app, "old app").unwrap();
        fs::write(&supplied, new_app).unwrap();

        let curl = fixture.join("curl");
        fs::write(&curl, "#!/bin/sh\nwhile [ \"$1\" != -o ]; do shift; done\ncp new \"$2\"\n").unwrap();
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths(
            std::iter::once(fixture.to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
        )
        .unwrap();
        let mut old_process = Command::new("sleep").arg("60").spawn().unwrap();
        let process_id = old_process.id().to_string();
        let run = |image: Option<&Path>, sha: &str| {
            let mut command = Command::new("sh");
            command
                .current_dir(fixture)
                .env("PATH", &path)
                .env_remove("APPIMAGE")
                .args(["-c", SCRIPT, "update.sh", "https://github.com/example/app/releases/download/v2/Test.AppImage"])
                .args([sha, &process_id, "a repo with spaces"]);
            if let Some(image) = image {
                command.env("APPIMAGE", image);
            }
            command.output().unwrap()
        };
        let missing = run(None, "");
        let invalid = run(Some(&app), &"0".repeat(64));
        let unchanged = fs::read_to_string(&app).unwrap();
        let has_backup = backup.exists();
        let sha = Command::new("sha256sum").arg(&supplied).output().unwrap();
        let sha = std::str::from_utf8(&sha.stdout).unwrap().split_whitespace().next().unwrap();
        let updated = run(Some(&app), sha);
        let restarted_early = restarted.exists();
        old_process.kill().unwrap();
        old_process.wait().unwrap();

        assert!(checked_output(missing).unwrap_err().to_string().contains("not running from an AppImage"));
        assert!(checked_output(invalid).unwrap_err().to_string().contains("checksum did not match"));
        assert_eq!(unchanged, "old app");
        assert!(!has_backup);
        checked_output(updated).unwrap();
        assert!(!restarted_early);
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old app");
        assert_eq!(fs::read_to_string(&app).unwrap(), new_app);
        assert_ne!(fs::metadata(&app).unwrap().permissions().mode() & 0o111, 0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if fs::read_to_string(&restarted).as_deref().is_ok_and(|arg| arg == "a repo with spaces") {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("AppImage did not restart with the original argument");
    }
}
