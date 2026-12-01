//! Persistence of settings and review state under the XDG base directories.
//!
//! Review state is deliberately kept outside the repository so reviewing
//! never adds files to the working tree being reviewed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::AgentKind;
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
const SETTINGS_VERSION: u64 = 1;

const APP_DIR: &str = "agent-review";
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
    /// The name of the theme; the app's own dark theme when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    pub recent: Vec<RecentProject>,
    pub last_project: Option<PathBuf>,
    /// Whether diffs show the old and new sides beside each other.
    pub side_by_side: bool,
    pub show_sidebar: bool,
    pub sidebar_width: i32,
    pub window: WindowGeometry,
    /// The main window's size and whether it's maximized; `None` until it
    /// first changes, when the window opens maximized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main_window: Option<WindowGeometry>,
    /// The releases Check for Updates offers; `None` until the user picks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<Channel>,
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
            side_by_side: false,
            show_sidebar: true,
            sidebar_width: 320,
            window: WindowGeometry::default(),
            main_window: None,
            channel: None,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        // Version 1 only added the version; its fields were all there before.
        let to_v1: Migration = |mut value| {
            value["version"] = 1.into();
            value
        };
        durable::read_versioned(&config_dir().join("settings.json"), &[to_v1]).or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let settings = Self { version: SETTINGS_VERSION, ..self.clone() };
        write_json(&config_dir().join("settings.json"), &settings)
    }

    /// Changes the saved settings with `change`, keeping what other parts of
    /// the app saved since this one loaded them.
    pub fn update(change: impl FnOnce(&mut Self)) -> std::io::Result<()> {
        let mut settings = Self::load();
        change(&mut settings);
        settings.save()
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
    xdg_dir("XDG_CACHE_HOME", ".cache").join(APP_DIR).join("web")
}

/// Where a screenshot the user drew on, taken at `millis`, is kept. Outside
/// the repository, like the rest of the review, but readable by the agent.
pub fn screenshot_file(millis: u128) -> PathBuf {
    data_dir().join("screenshots").join(format!("{millis}-{}.png", std::process::id()))
}

/// Where the tool calls each project always allows are kept.
pub fn policies_dir() -> PathBuf {
    data_dir().join("policies")
}

/// Where the projects' threads are kept.
pub fn threads_dir() -> PathBuf {
    data_dir().join("threads")
}

/// Where the user's own theme files go.
pub fn themes_dir() -> PathBuf {
    config_dir().join("themes")
}

fn config_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join(APP_DIR)
}

/// Where the app records what's running, such as its agents' processes.
pub fn state_dir() -> PathBuf {
    xdg_dir("XDG_STATE_HOME", ".local/state").join(APP_DIR)
}

fn data_dir() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share").join(APP_DIR)
}

fn xdg_dir(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| std::env::var_os("HOME").map_or_default(PathBuf::from).join(fallback))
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

    #[test]
    fn json_round_trip_tolerates_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested/settings.json");
        let settings = Settings { sidebar_width: 280, ..Settings::default() };
        write_json(&file, &settings).unwrap();
        assert_eq!(read_json::<Settings>(&file), Some(settings));

        std::fs::write(&file, r#"{"show_sidebar": false}"#).unwrap();
        let partial: Settings = read_json(&file).unwrap();
        assert!(!partial.show_sidebar);
        assert_eq!(partial.sidebar_width, 320);
    }
}
