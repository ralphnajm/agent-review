//! Persistence of settings and review state under the XDG base directories.
//!
//! Review state is deliberately kept outside the repository so reviewing
//! never adds files to the working tree being reviewed.

pub mod schema;
pub mod store;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::{AgentKind, PermissionMode};
use ar_repo::hash;

use crate::durable::{self, Migration};
use ar_repo::review::ReviewState;

/// Which releases Check for Updates offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    /// Stable releases and pre-releases such as `1.0.0-alpha.1`.
    Prerelease,
}

impl Channel {
    /// The channel of a user who never picked one: the one `version` came from.
    pub fn of(version: &str) -> Self {
        if version.contains('-') { Self::Prerelease } else { Self::Stable }
    }
}

/// The current version of the settings file.
const SETTINGS_VERSION: u64 = 3;

const APP_DIR: &str = "agent-hub";
/// What the app's folders were called before it was Agent Hub.
const OLD_APP_DIR: &str = "agent-review";
const MAX_RECENT_PROJECTS: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentProject {
    pub path: PathBuf,
    pub opened_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

impl Default for WindowGeometry {
    fn default() -> Self {
        Self { width: 1280, height: 820, maximized: false }
    }
}

/// What the app opens on start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnStart {
    /// The project open when the app last closed.
    #[default]
    LastProject,
    /// The default project.
    DefaultProject,
}

/// The settings of the General tab.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub on_start: OnStart,
    /// The project opened on start, when [`OnStart::DefaultProject`]; the first project when unset.
    pub default_project: Option<PathBuf>,
}

/// Light, dark, or as the system is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

/// How much room the interface leaves around things.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

/// The settings of the Appearance tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub theme: ThemeMode,
    /// The size of the interface's text, in percent of the theme's sizes.
    pub text_scale: u32,
    pub density: Density,
    /// Whether things move: the orbs while an agent works.
    pub animations: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self { theme: ThemeMode::Dark, text_scale: 100, density: Density::Comfortable, animations: true }
    }
}

/// What new threads with an agent start with, unless the thread picks otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentDefaults {
    /// The agent's command, instead of the one found on `PATH`.
    pub path: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    /// Added to what the app tells every session.
    pub instructions: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The schema version of the file.
    pub version: u64,
    /// Whether the user went through setup, choosing their agents and projects.
    pub setup_done: bool,
    /// The agents the user enabled.
    pub agents: Vec<AgentKind>,
    /// The folders of the projects the user works on.
    pub projects: Vec<PathBuf>,
    /// The name of a theme from the themes folder, used instead of the
    /// built-in theme of its mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    pub recent: Vec<RecentProject>,
    pub last_project: Option<PathBuf>,
    pub window: WindowGeometry,
    /// The main window's size and whether it's maximized; `None` until it
    /// first changes, when the window opens maximized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main_window: Option<WindowGeometry>,
    /// The releases Check for Updates offers; `None` until the user picks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<Channel>,
    pub general: General,
    pub appearance: Appearance,
    /// What new threads start with, by agent.
    pub agent_defaults: BTreeMap<AgentKind, AgentDefaults>,
    /// The keys of the shortcuts the user changed, by shortcut id.
    pub shortcuts: BTreeMap<String, String>,
    /// What a project's new threads start with, by project, where it differs.
    pub project_defaults: BTreeMap<PathBuf, ProjectDefaults>,
    /// What new bots start with.
    pub bots: BotDefaults,
    pub tasks: TaskDefaults,
    pub reviews: ReviewDefaults,
}

/// What a project's new threads start with, instead of the agents' defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectDefaults {
    /// The agent; the first enabled one when unset.
    pub agent: Option<AgentKind>,
    /// The model and effort, for that agent.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Whether new threads start in a worktree of their own.
    pub worktree: bool,
}

/// What new bots start with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BotDefaults {
    /// The agent; the first enabled one when unset.
    pub agent: Option<AgentKind>,
    pub model: Option<String>,
    /// How many tasks a bot has running at once, at most.
    pub max_workers: u32,
}

impl Default for BotDefaults {
    fn default() -> Self {
        Self { agent: None, model: None, max_workers: 3 }
    }
}

/// The task board's defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskDefaults {
    pub columns: Columns,
}

/// The board's columns shown; Cancelled follows the board's own switch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Columns {
    pub backlog: bool,
    pub to_do: bool,
    pub in_progress: bool,
    pub in_review: bool,
    pub blocked: bool,
    pub done: bool,
}

impl Default for Columns {
    fn default() -> Self {
        Self { backlog: true, to_do: true, in_progress: true, in_review: true, blocked: true, done: true }
    }
}

/// How reviews open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewDefaults {
    /// Whether opening a review shows its first file, rather than the review's overview.
    pub open_first_file: bool,
}

impl Default for ReviewDefaults {
    fn default() -> Self {
        Self { open_first_file: true }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            setup_done: false,
            agents: Vec::new(),
            projects: Vec::new(),
            theme: None,
            recent: Vec::new(),
            last_project: None,
            window: WindowGeometry::default(),
            main_window: None,
            channel: None,
            general: General::default(),
            appearance: Appearance::default(),
            agent_defaults: AgentKind::ALL.into_iter().map(|kind| (kind, AgentDefaults::default())).collect(),
            shortcuts: BTreeMap::new(),
            project_defaults: BTreeMap::new(),
            bots: BotDefaults::default(),
            tasks: TaskDefaults::default(),
            reviews: ReviewDefaults::default(),
        }
    }
}

/// Turns each version of the settings file into the next: the one at index
/// `n` reads version `n`.
pub const MIGRATIONS: [Migration; 3] = [
    // Version 1 only added the version; its fields were all there before.
    |mut value| {
        value["version"] = 1.into();
        value
    },
    // Version 2 dropped what the GTK app kept (the sidebar's width and
    // visibility, side-by-side diffs) and grouped the new settings by tab,
    // with defaults for them.
    |mut value| {
        if let Some(fields) = value.as_object_mut() {
            for dead in ["sidebar_width", "show_sidebar", "side_by_side"] {
                fields.remove(dead);
            }
        }
        // A named light theme stays: the app now picks the theme by mode, dark unless set.
        let named = value.get("theme").and_then(serde_json::Value::as_str).map(str::to_owned);
        if let Some(name) = named
            && theme_is_light(&name, &themes_dir())
        {
            value["appearance"] = serde_json::json!({ "theme": "light" });
        }
        value["version"] = 2.into();
        value
    },
    // Full screen was already written as maximized. Drop its retired shortcut.
    |mut value| {
        if let Some(shortcuts) = value.get_mut("shortcuts").and_then(serde_json::Value::as_object_mut) {
            shortcuts.remove("full_screen");
        }
        value["version"] = 3.into();
        value
    },
];

/// Whether the theme `name` is a light one: as its file in `dir` says, or
/// else as its name does ("… Light").
fn theme_is_light(name: &str, dir: &Path) -> bool {
    let from_files = std::fs::read_dir(dir).into_iter().flatten().flatten().find_map(|entry| {
        let set: serde_json::Value = read_json(&entry.path())?;
        let themes = set.get("themes")?.as_array()?;
        let theme = themes.iter().find(|theme| theme.get("name").and_then(serde_json::Value::as_str) == Some(name))?;
        Some(theme.get("mode").and_then(serde_json::Value::as_str) == Some("light"))
    });
    from_files.unwrap_or_else(|| name.to_lowercase().split_whitespace().any(|word| word == "light"))
}

impl Settings {
    /// The settings as they are now: the app's settings store's.
    pub fn load() -> Self {
        store::global().settings()
    }

    /// Reads the settings file at `path`, migrating it from older versions.
    pub fn read(path: &Path) -> durable::Loaded<Self> {
        durable::read_versioned(path, &MIGRATIONS)
    }

    /// Changes the settings with `change` and saves them now. It starts from
    /// the file as it is, so two instances of the app don't undo each other's
    /// projects or window.
    pub fn update(change: impl FnOnce(&mut Self)) -> std::io::Result<()> {
        store::global().update_file(change)
    }

    /// What new threads with `kind` start with.
    /// Whether the user has `kind` on.
    pub fn agent_enabled(&self, kind: AgentKind) -> bool {
        self.agents.contains(&kind)
    }

    pub fn agent_defaults(&self, kind: AgentKind) -> AgentDefaults {
        self.agent_defaults.get(&kind).cloned().unwrap_or_default()
    }

    /// Moves `path` to the top of the recent projects.
    pub fn touch_project(&mut self, path: &Path, now: i64) {
        self.recent.retain(|p| p.path != path);
        self.recent.insert(0, RecentProject { path: path.to_path_buf(), opened_at: now });
        self.recent.truncate(MAX_RECENT_PROJECTS);
        self.last_project = Some(path.to_path_buf());
    }

    /// Adds `path` to the projects unless it is one already; returns whether it was added.
    pub fn add_project(&mut self, path: PathBuf) -> bool {
        if self.projects.contains(&path) {
            return false;
        }
        self.projects.push(path);
        true
    }

    pub fn forget_project(&mut self, path: &Path) {
        self.recent.retain(|p| p.path != path);
        if self.last_project.as_deref() == Some(path) {
            self.last_project = None;
        }
    }

    /// The project to open on start: the last one or the default one, as the
    /// user chose, if it's still among the projects; else the first project.
    pub fn start_project(&self) -> Option<PathBuf> {
        let chosen = match self.general.on_start {
            OnStart::LastProject => self.last_project.as_ref(),
            OnStart::DefaultProject => self.general.default_project.as_ref(),
        };
        chosen.filter(|path| self.projects.contains(path)).or(self.projects.first()).cloned()
    }
}

/// What a review is kept under: a commit's id, or this for the uncommitted changes.
pub const WORKTREE_KEY: &str = "worktree";

/// The review of what `key` names in the project at `path`; `None` if there is none yet.
pub fn find_review(path: &Path, key: &str) -> Option<ReviewState> {
    read_json(&review_file(path, key))
}

pub fn load_review(path: &Path, key: &str) -> ReviewState {
    find_review(path, key).unwrap_or_default()
}

pub fn save_review(path: &Path, key: &str, review: &ReviewState) -> std::io::Result<()> {
    write_json(&review_file(path, key), review)
}

/// The commits of the project at `path` whose every file the user marked reviewed.
pub fn load_checked(path: &Path) -> BTreeSet<String> {
    read_json(&reviews_dir(path).join("checked.json")).unwrap_or_default()
}

pub fn save_checked(path: &Path, checked: &BTreeSet<String>) -> std::io::Result<()> {
    write_json(&reviews_dir(path).join("checked.json"), checked)
}

fn review_file(path: &Path, key: &str) -> PathBuf {
    reviews_dir(path).join(format!("{key}.json"))
}

fn reviews_dir(path: &Path) -> PathBuf {
    let key = hash::hex(path.as_os_str().as_encoded_bytes());
    data_dir().join("reviews").join("commits").join(key)
}

/// Where the product view keeps cookies and other website data, so logins
/// to the products under review last.
pub fn web_data_dir() -> PathBuf {
    data_dir().join("web")
}

pub fn web_cache_dir() -> PathBuf {
    cache_dir().join("web")
}

/// Where a screenshot the user drew on, taken at `millis`, is kept. Outside
/// the repository, like the rest of the review, but readable by the agent.
pub fn screenshot_file(millis: u128) -> PathBuf {
    data_dir().join("screenshots").join(format!("{millis}-{}.png", std::process::id()))
}

/// Where the bots live, a folder each.
pub fn bots_dir() -> PathBuf {
    data_dir().join("bots")
}

/// Where deleted bots wait, a folder each, until they're restored or expire.
pub fn bots_trash_dir() -> PathBuf {
    data_dir().join("trash").join("bots")
}

/// Where the tool calls each project always allows are kept.
pub fn policies_dir() -> PathBuf {
    data_dir().join("policies")
}

/// Where the tasks are kept: one store for every project.
pub fn tasks_dir() -> PathBuf {
    data_dir().join("tasks")
}

/// Where the operator's marks on reviewed file versions are kept.
pub fn reviewed_dir() -> PathBuf {
    data_dir().join("reviewed")
}

/// Where the agents' plan usage, as last read, is kept.
pub fn usage_file() -> PathBuf {
    data_dir().join("usage.json")
}

/// The data layer's database (`ar_data::Hub`).
pub fn hub_file() -> PathBuf {
    data_dir().join("hub.db")
}

/// Where the projects' threads are kept.
pub fn threads_dir() -> PathBuf {
    data_dir().join("threads")
}

/// Where the user's own theme files go.
pub fn themes_dir() -> PathBuf {
    config_dir().join("themes")
}

/// Where the settings are kept.
pub fn settings_file() -> PathBuf {
    config_dir().join("settings.json")
}

/// Where the app keeps what it can make again, such as the product view's web cache.
pub fn cache_dir() -> PathBuf {
    xdg_dir("XDG_CACHE_HOME", ".cache").join(APP_DIR)
}

/// Where the app's log files are.
pub fn logs_dir() -> PathBuf {
    state_dir().join("logs")
}

pub fn config_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join(APP_DIR)
}

/// Where the app records what's running, such as its agents' processes.
pub fn state_dir() -> PathBuf {
    xdg_dir("XDG_STATE_HOME", ".local/state").join(APP_DIR)
}

/// Where the app keeps its data: threads, tasks, reviews and bots.
pub fn data_dir() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share").join(APP_DIR)
}

/// The XDG base folders the app keeps a folder of its own in.
fn base_dirs() -> [PathBuf; 4] {
    [
        xdg_dir("XDG_CONFIG_HOME", ".config"),
        xdg_dir("XDG_DATA_HOME", ".local/share"),
        xdg_dir("XDG_STATE_HOME", ".local/state"),
        xdg_dir("XDG_CACHE_HOME", ".cache"),
    ]
}

/// A folder of the app's moved over from its name before the app was Agent Hub.
#[derive(Debug)]
pub struct MovedDir {
    pub from: PathBuf,
    pub to: PathBuf,
    /// Whether it moved, or why it couldn't.
    pub result: std::io::Result<()>,
}

/// Moves the app's config, data, state and cache folders from their names
/// before the app was Agent Hub (`agent-review`) to the new ones, where only
/// the old one exists, so settings, threads and logs carry over. Runs before
/// anything reads them; returns the folders it moved or tried to.
pub fn move_old_dirs() -> Vec<MovedDir> {
    base_dirs().iter().filter_map(|base| move_old_dir(base)).collect()
}

/// Moves `base`'s old app folder to the new one, unless there's no old one or
/// already a new one.
fn move_old_dir(base: &Path) -> Option<MovedDir> {
    let (from, to) = (base.join(OLD_APP_DIR), base.join(APP_DIR));
    if to.symlink_metadata().is_ok() || !from.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    let result = move_dir(&from, &to);
    Some(MovedDir { from, to, result })
}

/// Renames `from` to `to` in one step, or else, across file systems, copies
/// it next to `to`, renames the copy into place and then removes `from`.
fn move_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::rename(from, to) {
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => copy_over(from, to),
        moved => moved,
    }
}

fn copy_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let name = to.file_name().map_or_default(|name| name.to_string_lossy().into_owned());
    let partial = to.with_file_name(format!(".{name}.moving"));
    // Left behind by a copy cut short.
    if partial.exists() {
        std::fs::remove_dir_all(&partial)?;
    }
    copy_tree(from, &partial)?;
    std::fs::rename(&partial, to)?;
    std::fs::remove_dir_all(from)
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_symlink() {
            copy_link(&source, &target)?;
        } else {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_link(source: &Path, target: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(source)?, target)
}

/// Copies what the link points to where links need privileges to make.
#[cfg(not(unix))]
fn copy_link(source: &Path, target: &Path) -> std::io::Result<()> {
    if source.is_dir() { copy_tree(source, target) } else { std::fs::copy(source, target).map(drop) }
}

fn xdg_dir(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        // Windows desktop sessions normally have USERPROFILE instead of HOME.
        #[cfg(windows)]
        let home = home.or_else(std::env::home_dir);
        home.unwrap_or_default().join(fallback)
    })
}

pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Writes atomically so a crash never leaves a truncated file behind.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    durable::write_atomic(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_projects_are_ordered_and_deduplicated() {
        let mut settings = Settings::default();
        settings.touch_project(Path::new("/a"), 1);
        settings.touch_project(Path::new("/b"), 2);
        settings.touch_project(Path::new("/a"), 3);
        let paths: Vec<_> = settings.recent.iter().map(|p| p.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("/a"), PathBuf::from("/b")]);
        settings.forget_project(Path::new("/a"));
        assert_eq!(settings.last_project, None);
        assert_eq!(settings.recent.len(), 1);
    }

    #[test]
    fn projects_are_added_once_in_order() {
        let mut settings = Settings::default();
        assert!(settings.add_project(PathBuf::from("/b")));
        assert!(settings.add_project(PathBuf::from("/a")));
        assert!(!settings.add_project(PathBuf::from("/b")));
        assert_eq!(settings.projects, [PathBuf::from("/b"), PathBuf::from("/a")]);
    }

    #[test]
    fn enabled_agents_are_stored_by_name() {
        let settings = Settings { agents: vec![AgentKind::Claude], ..Settings::default() };
        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json["agents"], serde_json::json!(["claude"]));
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn the_old_folder_moves_to_the_new_name() {
        let base = tempfile::tempdir().unwrap();
        write(&base.path().join("agent-review/settings.json"), "{}");
        write(&base.path().join("agent-review/threads/a.jsonl"), "line");

        let moved = move_old_dir(base.path()).unwrap();
        assert!(moved.result.is_ok());
        assert_eq!(moved.to, base.path().join("agent-hub"));
        assert!(!base.path().join("agent-review").exists());
        assert_eq!(std::fs::read_to_string(base.path().join("agent-hub/threads/a.jsonl")).unwrap(), "line");
        assert!(move_old_dir(base.path()).is_none(), "moves once");
    }

    #[test]
    fn a_new_folder_is_kept_as_it_is() {
        let base = tempfile::tempdir().unwrap();
        write(&base.path().join("agent-review/settings.json"), "old");
        write(&base.path().join("agent-hub/settings.json"), "new");

        assert!(move_old_dir(base.path()).is_none());
        assert_eq!(std::fs::read_to_string(base.path().join("agent-hub/settings.json")).unwrap(), "new");
        assert!(base.path().join("agent-review/settings.json").exists());
    }

    #[test]
    fn nothing_moves_without_an_old_folder() {
        let base = tempfile::tempdir().unwrap();
        assert!(move_old_dir(base.path()).is_none());
        // A file of that name isn't the app's folder.
        write(&base.path().join("agent-review"), "");
        assert!(move_old_dir(base.path()).is_none());
        assert!(!base.path().join("agent-hub").exists());
    }

    #[test]
    fn copying_over_moves_everything_and_replaces_a_partial_copy() {
        let base = tempfile::tempdir().unwrap();
        let (from, to) = (base.path().join("agent-review"), base.path().join("agent-hub"));
        write(&from.join("settings.json"), "{}");
        write(&from.join("logs/agent-review.log"), "log");
        #[cfg(unix)]
        std::os::unix::fs::symlink("settings.json", from.join("link")).unwrap();
        write(&base.path().join(".agent-hub.moving/stale"), "");

        copy_over(&from, &to).unwrap();
        assert!(!from.exists());
        assert!(!base.path().join(".agent-hub.moving").exists());
        assert_eq!(std::fs::read_to_string(to.join("logs/agent-review.log")).unwrap(), "log");
        assert!(!to.join("stale").exists());
        #[cfg(unix)]
        assert_eq!(std::fs::read_link(to.join("link")).unwrap(), Path::new("settings.json"));
    }

    #[test]
    fn json_round_trip_tolerates_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested/settings.json");
        let mut settings = Settings::default();
        settings.appearance.text_scale = 120;
        write_json(&file, &settings).unwrap();
        assert_eq!(read_json::<Settings>(&file), Some(settings));

        std::fs::write(&file, r#"{"version": 2, "appearance": {"animations": false}}"#).unwrap();
        let partial: Settings = read_json(&file).unwrap();
        assert!(!partial.appearance.animations);
        assert_eq!(partial.appearance.text_scale, 100);
        assert_eq!(partial.general, General::default());
    }

    #[test]
    fn version_1_files_lose_the_gtk_fields_and_keep_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let old = r#"{"version": 1, "setup_done": true, "agents": ["claude"], "projects": ["/p"],
            "theme": "Mine", "last_project": "/p", "side_by_side": true, "show_sidebar": false,
            "sidebar_width": 280, "channel": "prerelease", "main_window": {"width": 900, "height": 700, "maximized": false}}"#;
        std::fs::write(&file, old).unwrap();
        let durable::Loaded::Read(settings) = Settings::read(&file) else { panic!("unread") };
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert!(settings.setup_done);
        assert_eq!(settings.agents, [AgentKind::Claude]);
        assert_eq!(settings.theme.as_deref(), Some("Mine"));
        assert_eq!(settings.channel, Some(Channel::Prerelease));
        assert_eq!(settings.main_window.map(|w| w.width), Some(900));
        assert_eq!(settings.appearance, Appearance::default());
        let saved = serde_json::to_value(&settings).unwrap();
        assert!(saved.get("sidebar_width").is_none() && saved.get("side_by_side").is_none());
    }

    #[test]
    fn a_named_light_theme_keeps_light() {
        let dir = tempfile::tempdir().unwrap();
        let themes = dir.path().join("themes");
        write(
            &themes.join("mine.json"),
            r#"{"themes": [{"name": "Paper", "mode": "light"}, {"name": "Ink", "mode": "dark"}]}"#,
        );
        assert!(theme_is_light("Paper", &themes));
        assert!(!theme_is_light("Ink", &themes));
        assert!(theme_is_light("Solarized Light", &themes), "by its name");
        assert!(!theme_is_light("Agent Hub Dark", &themes));

        // The migration itself, with a name that says light.
        let file = dir.path().join("settings.json");
        std::fs::write(&file, r#"{"version": 1, "theme": "Default Light"}"#).unwrap();
        let durable::Loaded::Read(settings) = Settings::read(&file) else { panic!("unread") };
        assert_eq!(settings.appearance.theme, ThemeMode::Light);
        assert_eq!(settings.theme.as_deref(), Some("Default Light"));
        std::fs::write(&file, r#"{"version": 1, "theme": "Agent Hub Dark"}"#).unwrap();
        let durable::Loaded::Read(settings) = Settings::read(&file) else { panic!("unread") };
        assert_eq!(settings.appearance.theme, ThemeMode::Dark);
    }

    #[test]
    fn version_0_files_migrate_too() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        std::fs::write(&file, r#"{"projects": ["/a", "/b"], "show_sidebar": true}"#).unwrap();
        let durable::Loaded::Read(settings) = Settings::read(&file) else { panic!("unread") };
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert_eq!(settings.projects.len(), 2);
    }

    #[test]
    fn version_2_files_lose_the_full_screen_shortcut() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        std::fs::write(&file, r#"{"version": 2, "shortcuts": {"full_screen": "f12", "toggle_sidebar": "ctrl-j"}}"#)
            .unwrap();
        let durable::Loaded::Read(settings) = Settings::read(&file) else { panic!("unread") };
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert!(!settings.shortcuts.contains_key("full_screen"));
        assert_eq!(settings.shortcuts.get("toggle_sidebar").map(String::as_str), Some("ctrl-j"));
    }

    #[test]
    fn the_start_project_follows_the_choice() {
        let mut settings = Settings { projects: vec!["/a".into(), "/b".into()], ..Settings::default() };
        assert_eq!(settings.start_project(), Some("/a".into()));
        settings.last_project = Some("/b".into());
        assert_eq!(settings.start_project(), Some("/b".into()));
        settings.general = General { on_start: OnStart::DefaultProject, default_project: Some("/a".into()) };
        assert_eq!(settings.start_project(), Some("/a".into()));
        // A project no longer on the list falls back to the first.
        settings.general.default_project = Some("/gone".into());
        assert_eq!(settings.start_project(), Some("/a".into()));
    }
}
