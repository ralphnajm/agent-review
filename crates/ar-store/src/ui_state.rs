//! Where the user left the app, so it opens the same way: the thread open
//! in each project, the task, bot and panels open, each list's filters and
//! quick filters, where views were scrolled to and where the window was.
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
use crate::settings::schema::Tab;

const VERSION: u64 = 7;

/// Turns each version of the file into the next: the one at index `n` reads version `n`.
const MIGRATIONS: [durable::Migration; 7] = [
    |mut value| {
        value["version"] = 1.into();
        value
    },
    // Version 2 added the sidebar, with its defaults.
    |mut value| {
        value["version"] = 2.into();
        value
    },
    // Version 3 replaced the board's fixed filters with filter sets and quick filters.
    board_filters_to_sets,
    // Version 4 turned the title of a task being added to a column, kept with
    // its column, into the new task dialog's draft, with the column as its status.
    |mut value| {
        if let Some([column, title]) = value["board_drafts"]["new_task"].as_array().cloned().as_deref() {
            let draft = serde_json::json!({"title": title, "properties": {"status": column}});
            value["board_drafts"]["new_task"] = draft;
        }
        value["version"] = 4.into();
        value
    },
    // Version 5 added the file viewer's layout, chosen by its width until picked.
    |mut value| {
        value["version"] = 5.into();
        value
    },
    // Version 6 remembers each pane width separately for each window size.
    |mut value| {
        if let Some(width) = value
            .get_mut("sidebar")
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|sidebar| sidebar.remove("width"))
            .filter(serde_json::Value::is_number)
        {
            value["pane_widths"] = serde_json::json!({
                "compact": { "section_sidebar": width },
                "regular": { "section_sidebar": width },
                "wide": { "section_sidebar": width },
            });
        }
        value["version"] = 6.into();
        value
    },
    // Version 7 uses the section sidebar for Settings and lists only views in Tasks.
    |mut value| {
        if let Some(classes) = value.get_mut("pane_widths").and_then(serde_json::Value::as_object_mut) {
            for panes in classes.values_mut().filter_map(serde_json::Value::as_object_mut) {
                panes.remove("settings_tabs");
                panes.remove("bot_panel");
            }
        }
        if let Some(hidden) = value.get_mut("hidden_panes").and_then(serde_json::Value::as_array_mut) {
            hidden.retain(|pane| !matches!(pane.as_str(), Some("settings_tabs" | "bot_panel")));
        }
        if let Some(groups) = value.pointer_mut("/sidebar/collapsed").and_then(serde_json::Value::as_array_mut) {
            groups.retain(|group| group.get("task_status").is_none() && group.get("quick_filters").is_none());
        }
        if let Some(filters) = value.get_mut("filters").and_then(serde_json::Value::as_object_mut) {
            filters.remove(LEGACY_TASKS_SIDEBAR);
        }
        if let Some(old_tab) = value.as_object_mut().and_then(|state| state.remove("bot_tab")) {
            value["bot_settings_open"] = (old_tab.as_str() == Some("settings")).into();
        }
        value["version"] = 7.into();
        value
    },
];

/// The board's view, assignee, creator and priority of version 2, as the
/// task lists' filters and the Waiting on me quick filter.
fn board_filters_to_sets(mut value: serde_json::Value) -> serde_json::Value {
    let board = value.get("board").cloned().unwrap_or_default();
    let text = |key: &str| board.get(key).and_then(serde_json::Value::as_str).map(str::to_owned);
    let mut set = FilterSet::default();
    if let Some(project) = board.get("scope").and_then(|scope| scope.get("project")).and_then(|path| path.as_str()) {
        set.toggle("project", project);
    }
    let assignee = match text("who").as_deref() {
        Some("me") => Some("me"),
        Some("agents") => Some("agents"),
        Some("bots") => Some("bots"),
        Some("nobody") => Some("none"),
        _ => None,
    };
    if let Some(assignee) = assignee {
        set.toggle("assignee", assignee);
    }
    if let Some(creator) = text("creator").filter(|creator| ["me", "agents", "bots"].contains(&creator.as_str())) {
        set.toggle("creator", &creator);
    }
    if let Some(priority) = text("priority") {
        set.toggle("priority", &priority);
    }
    if !set.is_empty() {
        let set = serde_json::to_value(&set).unwrap_or_default();
        value["filters"] = serde_json::json!({ LEGACY_TASKS_SIDEBAR: set, TASKS_BOARD: set });
    }
    if board.get("scope").and_then(serde_json::Value::as_str) == Some("waiting") {
        value["quick_filters"] = serde_json::json!({ TASKS: { "active": "waiting" } });
    }
    value["version"] = 3.into();
    value
}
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
    /// The bot shown on the Bots side.
    pub bot: Option<String>,
    /// Whether that bot's settings are open in the main area.
    pub bot_settings_open: bool,
    pub board: BoardState,
    /// Where the window was, on screens that let apps place windows.
    pub window: Option<Position>,
    /// Where views were scrolled to, by view: see [`chat_view`], [`file_view`] and [`BOARD_VIEW`].
    pub scroll: BTreeMap<String, Anchor>,
    /// The navigation rail's sidebar.
    pub sidebar: SidebarState,
    /// The category shown in Settings.
    pub settings_tab: Tab,
    pub pane_widths: BTreeMap<WindowSizeClass, BTreeMap<Pane, f32>>,
    pub hidden_panes: BTreeSet<Pane>,
    /// What was being written on the board and not sent yet.
    pub board_drafts: BoardDrafts,
    /// Each list's filters, by view: see [`TASKS_BOARD`].
    pub filters: BTreeMap<String, FilterSet>,
    /// Each section's quick filters, by section: see [`TASKS`].
    pub quick_filters: BTreeMap<String, QuickFilters>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            version: VERSION,
            projects: BTreeMap::new(),
            task: None,
            bot: None,
            bot_settings_open: false,
            board: BoardState::default(),
            window: None,
            scroll: BTreeMap::new(),
            sidebar: SidebarState::default(),
            settings_tab: Tab::default(),
            pane_widths: BTreeMap::new(),
            hidden_panes: BTreeSet::new(),
            board_drafts: BoardDrafts::default(),
            filters: BTreeMap::new(),
            quick_filters: BTreeMap::new(),
        }
    }
}

/// The old task list in the sidebar, used by migrations.
const LEGACY_TASKS_SIDEBAR: &str = "tasks.sidebar";
/// The Tasks board, or list, in the main area.
pub const TASKS_BOARD: &str = "tasks.board";
/// The Tasks section, for its quick filters.
pub const TASKS: &str = "tasks";

/// A list's filters: an item is listed when it matches every clause.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterSet {
    pub clauses: Vec<Clause>,
}

/// One filter: a field and the values it matches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Clause {
    /// The field, as the list names it, such as `status`.
    pub field: String,
    /// Any of these matches; dates and text have one.
    pub values: Vec<String>,
    /// Matches what has none of the values instead.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub negate: bool,
}

impl FilterSet {
    pub fn is_empty(&self) -> bool {
        self.clauses.is_empty()
    }

    pub fn clause(&self, field: &str) -> Option<&Clause> {
        self.clauses.iter().find(|clause| clause.field == field)
    }

    /// Whether `field` is filtered on `value`.
    pub fn has(&self, field: &str, value: &str) -> bool {
        self.clause(field).is_some_and(|clause| clause.values.iter().any(|known| known == value))
    }

    /// Adds `value` to `field`'s values, or takes it out; a field left with none is dropped.
    pub fn toggle(&mut self, field: &str, value: &str) {
        match self.clauses.iter_mut().position(|clause| clause.field == field) {
            Some(index) => {
                let values = &mut self.clauses[index].values;
                match values.iter().position(|known| known == value) {
                    Some(at) => {
                        values.remove(at);
                    }
                    None => values.push(value.to_owned()),
                }
                if values.is_empty() {
                    self.clauses.remove(index);
                }
            }
            None => {
                self.clauses.push(Clause { field: field.to_owned(), values: vec![value.to_owned()], negate: false });
            }
        }
    }

    /// Sets `field` to the one `value`, as for dates and text; none, or an empty one, drops it.
    pub fn set(&mut self, field: &str, value: Option<&str>) {
        let value = value.filter(|value| !value.trim().is_empty());
        match (self.clauses.iter_mut().find(|clause| clause.field == field), value) {
            (Some(clause), Some(value)) => clause.values = vec![value.to_owned()],
            (None, Some(value)) => {
                self.clauses.push(Clause { field: field.to_owned(), values: vec![value.to_owned()], negate: false });
            }
            (_, None) => self.remove(field),
        }
    }

    pub fn remove(&mut self, field: &str) {
        self.clauses.retain(|clause| clause.field != field);
    }

    /// Turns `field`'s "is" into "is not", or back.
    pub fn negate(&mut self, field: &str) {
        if let Some(clause) = self.clauses.iter_mut().find(|clause| clause.field == field) {
            clause.negate = !clause.negate;
        }
    }

    /// The clauses of both: what matches both sets.
    #[must_use]
    pub fn and(&self, other: &Self) -> Self {
        Self { clauses: self.clauses.iter().chain(&other.clauses).cloned().collect() }
    }
}

/// A section's quick filters: saved filter sets listed in its sidebar, one applied at a time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuickFilters {
    /// In the order shown: the section's defaults and the ones pinned.
    pub items: Vec<QuickFilter>,
    /// The one applied, by id.
    pub active: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuickFilter {
    /// The default's name for the defaults (such as `waiting`); `pin-` and a number for pinned ones.
    pub id: String,
    pub name: String,
    pub filters: FilterSet,
    /// A default the user hid; pinned ones are unpinned instead.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

/// A new task being written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NewTaskDraft {
    /// Whether the dialog is open.
    pub open: bool,
    /// Whether it fills the main area rather than floating over it.
    pub expanded: bool,
    /// Whether it stays open for another task after one is made.
    pub create_more: bool,
    pub title: String,
    pub description: String,
    /// Its status, priority, assignee, project and blockers, as the app names them.
    pub properties: serde_json::Value,
}

/// A section of the navigation rail, shown in the sidebar beside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarSection {
    #[default]
    Threads,
    Tasks,
    Bots,
    Settings,
}

impl SidebarSection {
    pub fn scroll_key(self) -> &'static str {
        match self {
            Self::Threads => "sidebar:threads",
            Self::Tasks => "sidebar:tasks",
            Self::Bots => "sidebar:bots",
            Self::Settings => "sidebar:settings",
        }
    }
}

/// A group in the sidebar that can be collapsed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarGroup {
    Project(PathBuf),
    Workspace { project: PathBuf, folder: Option<PathBuf>, branch: Option<String> },
    Bot(String),
}

/// The window-width ranges that have independent pane preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSizeClass {
    Compact,
    Regular,
    Wide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pane {
    SectionSidebar,
    ChatPanel,
    TaskProperties,
    DiffColumns,
}

/// The sidebar's state: the section it shows, how it's laid out, what's open in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarState {
    pub section: SidebarSection,
    /// Whether the section sidebar shows beside the rail.
    pub visible: bool,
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
    /// How a diff lays out its two versions, if the user picked: `unified`
    /// or `split` (side by side); empty for the default, by the view's width.
    pub layout: String,
    /// Whether the panel is hidden while a file is open in the main area.
    pub panel_hidden: bool,
}

/// The Tasks board's choices; its filters are under [`TASKS_BOARD`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoardState {
    /// Shown as a list rather than a board.
    pub list: bool,
    /// Showing the Recently deleted view.
    pub deleted: bool,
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

/// What was being written on the Tasks side and not sent yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoardDrafts {
    /// The new task dialog, while it has something in it or is open.
    pub new_task: Option<NewTaskDraft>,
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
            state.board.list = true;
            state.filters.insert(
                TASKS_BOARD.into(),
                FilterSet {
                    clauses: vec![Clause { field: "status".into(), values: vec!["done".into()], negate: true }],
                },
            );
        });
        store.scrolled(chat_view("t1"), Anchor { item: 12, offset: 30. });
        store.flush().unwrap();
        let again = UiStore::open(path, Duration::from_millis(10)).get();
        assert_eq!(again.projects[project].thread.as_deref(), Some("t1"));
        assert_eq!((again.task, again.board.list), (Some(42), true));
        assert!(again.filters[TASKS_BOARD].clause("status").is_some_and(|clause| clause.negate));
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
    fn pane_widths_are_independent_across_window_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        std::fs::write(&path, r#"{"version":5,"sidebar":{"visible":false,"width":325}}"#).unwrap();
        let store = UiStore::open(path.clone(), Duration::from_millis(10));
        let state = store.get();
        assert!(!state.sidebar.visible);
        for class in [WindowSizeClass::Compact, WindowSizeClass::Regular, WindowSizeClass::Wide] {
            assert_eq!(state.pane_widths[&class][&Pane::SectionSidebar], 325.);
        }

        store.update(|state| {
            let wide = state.pane_widths.get_mut(&WindowSizeClass::Wide).unwrap();
            wide.insert(Pane::SectionSidebar, 450.);
            wide.insert(Pane::ChatPanel, 475.);
        });
        store.flush().unwrap();
        let saved = UiStore::open(path, Duration::from_millis(10)).get().pane_widths;
        assert_eq!(saved[&WindowSizeClass::Regular][&Pane::SectionSidebar], 325.);
        assert_eq!(saved[&WindowSizeClass::Wide][&Pane::SectionSidebar], 450.);
        assert_eq!(saved[&WindowSizeClass::Wide][&Pane::ChatPanel], 475.);
    }

    #[test]
    fn a_version_1_file_gets_the_default_sidebar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        std::fs::write(&path, r#"{"version": 1, "task": 7}"#).unwrap();
        let state = UiStore::open(path, Duration::from_millis(10)).get();
        assert_eq!((state.version, state.task), (VERSION, Some(7)));
        assert_eq!(state.sidebar, SidebarState::default());
        assert_eq!(state.board_drafts, BoardDrafts::default());
    }

    #[test]
    fn task_drafts_are_saved_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        let drafts = BoardDrafts {
            new_task: Some(NewTaskDraft {
                open: true,
                create_more: true,
                title: "Ship the page".into(),
                properties: serde_json::json!({"priority": "high"}),
                ..NewTaskDraft::default()
            }),
            comments: [(4, "Looks right".into())].into(),
        };
        let store = UiStore::open(path.clone(), Duration::from_millis(10));
        store.update(|state| state.board_drafts = drafts.clone());
        store.flush().unwrap();
        assert_eq!(UiStore::open(path, Duration::from_millis(10)).get().board_drafts, drafts);
    }

    #[test]
    fn a_task_being_added_to_a_column_becomes_a_new_task_draft() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        let old = r#"{"version": 3, "board_drafts": {"new_task": ["in_progress", "Fix it"], "comments": {"3": "Hm"}}}"#;
        std::fs::write(&path, old).unwrap();
        let drafts = UiStore::open(path, Duration::from_millis(10)).get().board_drafts;
        let draft = drafts.new_task.unwrap();
        assert_eq!((draft.title.as_str(), draft.open), ("Fix it", false));
        assert_eq!(draft.properties, serde_json::json!({"status": "in_progress"}));
        assert_eq!(drafts.comments.get(&3).map(String::as_str), Some("Hm"));
    }

    #[test]
    fn filter_sets_toggle_set_and_negate() {
        let mut set = FilterSet::default();
        set.toggle("status", "done");
        set.toggle("status", "blocked");
        set.toggle("assignee", "me");
        assert!(set.has("status", "done") && set.has("status", "blocked") && set.has("assignee", "me"));
        set.toggle("status", "done");
        assert_eq!(set.clause("status").unwrap().values, ["blocked"]);
        set.toggle("status", "blocked");
        assert!(set.clause("status").is_none());
        set.set("content", Some("export"));
        set.set("content", Some("import"));
        assert_eq!(set.clause("content").unwrap().values, ["import"]);
        set.set("content", Some("  "));
        assert!(set.clause("content").is_none());
        set.negate("assignee");
        assert!(set.clause("assignee").unwrap().negate);
        let both = set.and(&FilterSet { clauses: vec![Clause { field: "x".into(), ..Clause::default() }] });
        assert_eq!(both.clauses.len(), 2);
        set.remove("assignee");
        assert!(set.is_empty());
    }

    #[test]
    fn filters_and_quick_filters_are_saved_per_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        let store = UiStore::open(path.clone(), Duration::from_millis(10));
        let mut board = FilterSet::default();
        board.toggle("priority", "urgent");
        board.negate("priority");
        let pinned = QuickFilter { id: "pin-1".into(), name: "Urgent".into(), filters: board.clone(), hidden: false };
        let hidden = QuickFilter { id: "bots".into(), name: "Bots".into(), hidden: true, ..QuickFilter::default() };
        store.update(|state| {
            state.filters.insert(TASKS_BOARD.into(), board.clone());
            state.quick_filters.insert(
                TASKS.into(),
                QuickFilters { items: vec![pinned.clone(), hidden.clone()], active: Some("pin-1".into()) },
            );
            state.sidebar.collapsed.insert(SidebarGroup::Bot("scout".into()));
        });
        store.flush().unwrap();
        let again = UiStore::open(path, Duration::from_millis(10)).get();
        assert_eq!(again.filters[TASKS_BOARD], board);
        let quick = &again.quick_filters[TASKS];
        assert_eq!((quick.items.clone(), quick.active.as_deref()), (vec![pinned, hidden], Some("pin-1")));
        assert!(again.sidebar.collapsed.contains(&SidebarGroup::Bot("scout".into())));
    }

    #[test]
    fn a_version_2_board_becomes_filters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        std::fs::write(
            &path,
            r#"{"version": 2, "board": {"scope": {"project": "/work/demo"}, "list": true, "who": "nobody",
                "creator": "bots", "priority": "high", "show_cancelled": true}}"#,
        )
        .unwrap();
        let state = UiStore::open(path.clone(), Duration::from_millis(10)).get();
        assert_eq!(state.version, VERSION);
        assert!(state.board.list);
        let set = &state.filters[TASKS_BOARD];
        assert!(set.has("project", "/work/demo") && set.has("assignee", "none"));
        assert!(set.has("creator", "bots") && set.has("priority", "high"));
        assert!(!state.filters.contains_key(LEGACY_TASKS_SIDEBAR));
        assert!(state.quick_filters.is_empty());

        std::fs::write(&path, r#"{"version": 2, "board": {"scope": "waiting", "who": "anyone"}}"#).unwrap();
        let state = UiStore::open(path, Duration::from_millis(10)).get();
        assert!(state.filters.is_empty());
        assert_eq!(state.quick_filters[TASKS].active.as_deref(), Some("waiting"));
    }

    #[test]
    fn version_6_drops_the_retired_panes_and_task_groups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-state.json");
        std::fs::write(
            &path,
            r#"{"version": 6, "bot": "scout", "bot_tab": "settings",
                "pane_widths": {"regular": {"settings_tabs": 240.0, "bot_panel": 360.0, "chat_panel": 420.0}},
                "hidden_panes": ["settings_tabs", "bot_panel", "task_properties"],
                "sidebar": {"collapsed": [{"task_status": "Done"}, {"quick_filters": "tasks"}, {"bot": "scout"}]},
                "filters": {"tasks.sidebar": {"clauses": []}}}"#,
        )
        .unwrap();
        let state = UiStore::open(path, Duration::from_millis(10)).get();
        assert_eq!(state.version, VERSION);
        assert!(state.bot_settings_open);
        assert_eq!(state.settings_tab, Tab::General);
        let regular = &state.pane_widths[&WindowSizeClass::Regular];
        assert_eq!(regular.keys().copied().collect::<Vec<_>>(), [Pane::ChatPanel]);
        assert_eq!(state.hidden_panes.iter().copied().collect::<Vec<_>>(), [Pane::TaskProperties]);
        assert_eq!(state.sidebar.collapsed.iter().cloned().collect::<Vec<_>>(), [SidebarGroup::Bot("scout".into())]);
        assert!(state.filters.is_empty());
    }
}
