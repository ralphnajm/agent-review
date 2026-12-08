//! Persistence of settings and review state under the XDG base directories.
//!
//! Review state is deliberately kept outside the repository so reviewing
//! never adds files to the working tree being reviewed.

pub use ar_data::settings::*;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_repo::hash;

use crate::durable;
use ar_repo::review::ReviewState;

const APP_DIR: &str = "agent-hub";
/// What the app's folders were called before it was Agent Hub.
const OLD_APP_DIR: &str = "agent-review";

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

/// Where the operator's chats with no repo are kept: the project they're
/// stored under, a plain folder outside any repository, with a folder of
/// its own for each chat to work in ([`no_repo_folder`]).
pub fn no_repo_dir() -> PathBuf {
    data_dir().join("no-repo")
}

/// Whether `project` is where the chats with no repo are kept.
pub fn is_no_repo(project: &Path) -> bool {
    project == no_repo_dir()
}

/// The folder the chat `id`, which has no repo, works in.
pub fn no_repo_folder(id: &str) -> PathBuf {
    no_repo_dir().join(id)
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
    use ar_agents::AgentKind;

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
}
