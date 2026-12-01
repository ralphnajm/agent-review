//! Where the user left the app, so it opens the same way: the thread open
//! in each project, the task, bot and panels open, the board's filters,
//! where views were scrolled to and where the window was.
//!
//! Kept in `ui-state.json` under the state directory, apart from the
//! settings: it changes all the time, and losing it only loses places.
//! Changes are written in the background once they settle.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::durable::{self, Debounced};

const VERSION: u64 = 2;

/// Turns each version of the file into the next: the one at index `n` reads version `n`.
const MIGRATIONS: [durable::Migration; 2] = [
    |mut value| {
        value["version"] = 1.into();
        value
    },
    // Version 2 added the sidebar, with its defaults.
    |mut value| {
        value["version"] = 2.into();
        value
    },
];
/// How long changes settle before they're written.
pub const DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    pub version: u64,
    /// Each project's state, by its folder.
    pub projects: BTreeMap<PathBuf, ProjectState>,
    /// The task whose detail is open.
    pub task: Option<u64>,
    /// The bot shown on the Bots side, and its panel's tab.
    pub bot: Option<String>,
    pub bot_tab: Option<String>,
    pub board: BoardState,
    /// Where the window was, on screens that let apps place windows.
    pub window: Option<Position>,
    /// Where views were scrolled to, by view: see [`chat_view`], [`file_view`] and [`BOARD_VIEW`].
    pub scroll: BTreeMap<String, Anchor>,
    /// The navigation rail's sidebar.
    pub sidebar: SidebarState,
    /// What was being written on the board and not sent yet.
    pub board_drafts: BoardDrafts,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            version: VERSION,
            projects: BTreeMap::new(),
            task: None,
            bot: None,
            bot_tab: None,
            board: BoardState::default(),
            window: None,
            scroll: BTreeMap::new(),
            sidebar: SidebarState::default(),
            board_drafts: BoardDrafts::default(),
        }
    }
}

/// A section of the navigation rail, shown in the sidebar beside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarSection {
    #[default]
    Threads,
    Tasks,
    Bots,
}

/// A group in the sidebar that can be collapsed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarGroup {
    Project(PathBuf),
    Workspace { project: PathBuf, folder: Option<PathBuf>, branch: Option<String> },
    TaskStatus(String),
    Bot(String),
}

/// The sidebar's state: the section it shows, how it's laid out, what's open in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarState {
    pub section: SidebarSection,
    /// Whether the section sidebar shows beside the rail.
    pub visible: bool,
    /// Its width, in pixels.
    pub width: i32,
    /// Each section's search.
    pub searches: BTreeMap<SidebarSection, String>,
    pub collapsed: BTreeSet<SidebarGroup>,
    /// Whether the done threads are listed.
    pub done_open: bool,
    /// The worker thread open on the Bots side: its project and id.
    pub bot_worker: Option<(PathBuf, String)>,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            section: SidebarSection::default(),
            visible: true,
            width: 320,
            searches: BTreeMap::new(),
            collapsed: BTreeSet::new(),
            done_open: false,
            bot_worker: None,
        }
    }
}

/// A project's state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectState {
    /// The thread open in it; none for a new thread not sent yet.
    pub thread: Option<String>,
    /// Whether its settings are open in place of the thread.
    pub settings_open: bool,
    /// The file viewer, while open.
    pub files: Option<FileViewer>,
}

/// The file viewer's state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileViewer {
    /// The viewer's tab, as it names them (such as `changes`).
    pub tab: String,
    /// The file shown, relative to the project; none for the list of changes.
    pub path: Option<String>,
    /// How it's shown, as the viewer names its modes (such as `diff`).
    pub mode: String,
    /// The row at the top of the view, when scrolled.
    pub top: usize,
}

/// The Tasks board's choices.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoardState {
    pub scope: BoardScope,
    pub list: bool,
    /// Whose tasks, who made them and their priority, as the board names them.
    pub who: String,
    pub creator: String,
    pub priority: Option<String>,
    pub show_cancelled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardScope {
    #[default]
    Waiting,
    All,
    Project(PathBuf),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

/// Where a list was scrolled to: the item at its top, and how far into it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Anchor {
    pub item: usize,
    pub offset: f32,
}

/// What was being written on the board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoardDrafts {
    /// A new task's title, and the column it was being added to (as the board names it).
    pub new_task: Option<(String, String)>,
    /// The comment being written on each task, by task number.
    pub comments: BTreeMap<u64, String>,
}

/// The list view's scroll key.
pub const TASK_LIST_VIEW: &str = "task-list";

/// The board's scroll key.
pub const BOARD_VIEW: &str = "board";

/// The scroll key of a thread's chat.
pub fn chat_view(thread: &str) -> String {
    format!("chat:{thread}")
}

/// The scroll key of a file in a project's file viewer.
pub fn file_view(project: &Path, path: &str) -> String {
    format!("file:{}:{path}", project.display())
}

/// The UI state, read once and saved as it changes.
#[derive(Debug)]
pub struct UiStore {
    state: Mutex<UiState>,
    writer: Option<Debounced>,
}

impl UiStore {
    /// The state in the file at `path`, written back there once changes settle.
    pub fn open(path: PathBuf, debounce: Duration) -> Self {
        let state = durable::read_versioned::<UiState>(&path, &MIGRATIONS).or_default();
        Self { state: Mutex::new(state), writer: Some(Debounced::start(path, debounce)) }
    }

    /// A store that keeps nothing on disk, for tests.
    pub fn in_memory() -> Self {
        Self { state: Mutex::new(UiState::default()), writer: None }
    }

    fn lock(&self) -> MutexGuard<'_, UiState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn get(&self) -> UiState {
        self.lock().clone()
    }

    pub fn read<R>(&self, read: impl FnOnce(&UiState) -> R) -> R {
        read(&self.lock())
    }

    /// Changes the state with `change`, and saves it if that changed it.
    pub fn update(&self, change: impl FnOnce(&mut UiState)) {
        let mut state = self.lock();
        let before = state.clone();
        change(&mut state);
        if *state == before {
            return;
        }
        state.version = VERSION;
        if let (Some(writer), Ok(bytes)) = (&self.writer, serde_json::to_vec_pretty(&*state)) {
            writer.save(bytes);
        }
    }

    /// Changes `project`'s state.
    pub fn project(&self, project: &Path, change: impl FnOnce(&mut ProjectState)) {
        self.update(|state| {
            let entry = state.projects.entry(project.to_path_buf()).or_default();
            change(entry);
            if *entry == ProjectState::default() {
                state.projects.remove(project);
            }
        });
    }

    /// Notes where the view `key` is scrolled to; the top is forgotten.
    pub fn scrolled(&self, key: String, anchor: Anchor) {
        self.update(|state| {
            if anchor == Anchor::default() {
                state.scroll.remove(&key);
            } else {
                state.scroll.insert(key, anchor);
            }
        });
    }

    pub fn anchor(&self, key: &str) -> Option<Anchor> {
        self.lock().scroll.get(key).copied()
    }

    /// Writes waiting changes now, such as when the app quits.
    pub fn flush(&self) -> std::io::Result<()> {
        self.writer.as_ref().map_or(Ok(()), Debounced::flush)
    }
}

/// Where the UI state lives.
pub fn path() -> PathBuf {
    crate::settings::state_dir().join("ui-state.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_saved_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        let store = UiStore::open(path.clone(), Duration::from_millis(10));
        let project = Path::new("/work/demo");
        store.project(project, |state| state.thread = Some("t1".into()));
        store.update(|state| {
            state.task = Some(42);
            state.board.scope = BoardScope::Project(project.to_path_buf());
            state.board.list = true;
        });
        store.scrolled(chat_view("t1"), Anchor { item: 12, offset: 30. });
        store.flush().unwrap();
        let again = UiStore::open(path, Duration::from_millis(10)).get();
        assert_eq!(again.projects[project].thread.as_deref(), Some("t1"));
        assert_eq!((again.task, again.board.list), (Some(42), true));
        assert_eq!(again.board.scope, BoardScope::Project(project.to_path_buf()));
        assert_eq!(again.scroll[&chat_view("t1")], Anchor { item: 12, offset: 30. });
    }

    #[test]
    fn empty_entries_are_dropped() {
        let store = UiStore::in_memory();
        let project = Path::new("/work/demo");
        store.project(project, |state| state.settings_open = true);
        store.scrolled(BOARD_VIEW.into(), Anchor { item: 3, offset: 0. });
        store.project(project, |state| state.settings_open = false);
        store.scrolled(BOARD_VIEW.into(), Anchor::default());
        let state = store.get();
        assert!(state.projects.is_empty() && state.scroll.is_empty());
    }

    #[test]
    fn an_unreadable_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        std::fs::write(&path, "{ not json").unwrap();
        let store = UiStore::open(path.clone(), Duration::from_millis(10));
        assert_eq!(store.get(), UiState::default());
        assert!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .any(|entry| { entry.unwrap().file_name().to_string_lossy().starts_with("ui-state.json.unreadable-") })
        );
    }

    #[test]
    fn the_sidebar_is_saved_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        let project = PathBuf::from("/work/demo");
        let sidebar = SidebarState {
            section: SidebarSection::Tasks,
            visible: false,
            width: 360,
            searches: [(SidebarSection::Tasks, "export".into())].into(),
            collapsed: [SidebarGroup::Workspace {
                project: project.clone(),
                folder: None,
                branch: Some("main".into()),
            }]
            .into(),
            done_open: true,
            bot_worker: Some((project, "t1".into())),
        };
        let store = UiStore::open(path.clone(), Duration::from_millis(10));
        store.update(|state| state.sidebar = sidebar.clone());
        store.flush().unwrap();
        assert_eq!(UiStore::open(path, Duration::from_millis(10)).get().sidebar, sidebar);
    }

    #[test]
    fn a_version_1_file_gets_the_default_sidebar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        std::fs::write(&path, r#"{"version": 1, "task": 7}"#).unwrap();
        let state = UiStore::open(path, Duration::from_millis(10)).get();
        assert_eq!((state.version, state.task), (VERSION, Some(7)));
        assert_eq!(state.sidebar, SidebarState::default());
    }
}
