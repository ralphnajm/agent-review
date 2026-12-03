//! Application preferences and the settings page schema.

pub mod schema;
pub mod store;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::{AgentKind, PermissionMode};

use crate::sections::{self, Snapshot};
use crate::{Error, Hub, Reader};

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

/// The latest version of the settings file the import reads (version 4 added
/// the desktop notifications setting, on unless set).
const SETTINGS_VERSION: u64 = 4;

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub on_start: OnStart,
    /// The project opened on start, when [`OnStart::DefaultProject`]; the first project when unset.
    pub default_project: Option<PathBuf>,
    /// Whether another thread finishing, failing or asking shows a desktop notification.
    pub desktop_notifications: bool,
}

impl Default for General {
    fn default() -> Self {
        Self { on_start: OnStart::default(), default_project: None, desktop_notifications: true }
    }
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
    /// Added to what the app tells every session.
    pub instructions: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The version of the legacy JSON format.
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
    /// What every agent may do without asking, in every thread and bot.
    pub permission_mode: PermissionMode,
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
            permission_mode: PermissionMode::default(),
            agent_defaults: AgentKind::ALL.into_iter().map(|kind| (kind, AgentDefaults::default())).collect(),
            shortcuts: BTreeMap::new(),
            project_defaults: BTreeMap::new(),
            bots: BotDefaults::default(),
            tasks: TaskDefaults::default(),
            reviews: ReviewDefaults::default(),
        }
    }
}

impl Settings {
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

impl Snapshot for Settings {
    const KIND: &str = "settings";
}

pub const KIND: &str = Settings::KIND;

pub fn read(reader: &Reader<'_>) -> Result<Settings, Error> {
    sections::read(reader)
}

pub fn import(hub: &Hub, file: &Path, data_dir: &Path) -> std::io::Result<()> {
    crate::legacy::import::<Settings>(hub, "settings.import", file, data_dir, |value| {
        migrate(value, &file.with_file_name("themes"))
    })
}

/// Whether the theme `name` is a light one: as its file in `dir` says, or
/// else as its name does ("… Light").
fn theme_is_light(name: &str, dir: &Path) -> bool {
    let from_files = std::fs::read_dir(dir).into_iter().flatten().flatten().find_map(|entry| {
        let set: serde_json::Value = serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
        let themes = set.get("themes")?.as_array()?;
        let theme = themes.iter().find(|theme| theme.get("name").and_then(serde_json::Value::as_str) == Some(name))?;
        Some(theme.get("mode").and_then(serde_json::Value::as_str) == Some("light"))
    });
    from_files.unwrap_or_else(|| name.to_lowercase().split_whitespace().any(|word| word == "light"))
}

fn migrate(mut value: serde_json::Value, themes: &Path) -> std::io::Result<Settings> {
    use serde_json::Value;
    let version = crate::legacy::version(&value, SETTINGS_VERSION)?;
    if version < 2 {
        if let Some(fields) = value.as_object_mut() {
            for dead in ["sidebar_width", "show_sidebar", "side_by_side"] {
                fields.remove(dead);
            }
        }
        // A named light theme still needs its mode when imported from GTK.
        if value.get("theme").and_then(Value::as_str).is_some_and(|name| theme_is_light(name, themes)) {
            value["appearance"] = serde_json::json!({ "theme": "light" });
        }
    }
    if version < 3
        && let Some(shortcuts) = value.get_mut("shortcuts").and_then(Value::as_object_mut)
    {
        shortcuts.remove("full_screen");
    }
    // Version 4 added a field with its default; the rest reads as it is.
    value["version"] = SETTINGS_VERSION.into();
    Ok(serde_json::from_value(value)?)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ar_agents::AgentKind;

    use super::*;
    use crate::settings::store::Store;

    const V0: &str = include_str!("../tests/fixtures/settings-v0.json");
    const V1: &str = include_str!("../tests/fixtures/settings-v1.json");
    const V2: &str = include_str!("../tests/fixtures/settings-v2.json");
    const V3: &str = include_str!("../tests/fixtures/settings-v3.json");

    /// Imports `json` as `settings.json` into a new hub beside it.
    fn imported(json: &str) -> (tempfile::TempDir, Arc<Hub>) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        std::fs::write(&file, json).unwrap();
        let hub = Arc::new(Hub::open(&dir.path().join("hub.db")).unwrap());
        import(&hub, &file, dir.path()).unwrap();
        (dir, hub)
    }

    fn settings(hub: &Hub) -> Settings {
        hub.read(read).unwrap()
    }

    #[test]
    fn a_current_file_is_imported_as_it_was_backed_up_and_left_in_place() {
        let (dir, hub) = imported(V3);
        let settings = settings(&hub);
        let mut expected: Settings = serde_json::from_str(V3).unwrap();
        expected.version = SETTINGS_VERSION;
        assert_eq!(settings, expected);
        assert_eq!(settings.appearance.text_scale, 120);
        assert_eq!(settings.channel, Some(Channel::Prerelease));
        assert!(settings.project_defaults[Path::new("/home/user/work/app")].worktree);
        // One row per group.
        let groups = hub.read(|read| read.revision(&[KIND])).unwrap();
        assert!(groups > 0);
        assert!(hub.read(|read| read.get::<crate::usage::Imported>(KIND)).unwrap().is_some());
        // The old file stays, and a copy is in the day's backup folder.
        assert_eq!(std::fs::read_to_string(dir.path().join("settings.json")).unwrap(), V3);
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().starts_with("backup-"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(backup.path().join("settings.json")).unwrap(), V3);
    }

    #[test]
    fn older_files_migrate_on_import() {
        let (_dir, hub) = imported(V2);
        let v2 = settings(&hub);
        assert!(!v2.shortcuts.contains_key("full_screen"));
        assert_eq!(v2.shortcuts["new_thread"], "ctrl-alt-n");

        let (_dir, hub) = imported(V1);
        let v1 = settings(&hub);
        assert!(v1.setup_done);
        assert_eq!(v1.agents, [AgentKind::Claude]);
        assert_eq!(v1.theme.as_deref(), Some("Paper Light"));
        assert_eq!(v1.appearance.theme, ThemeMode::Light, "a light theme's name keeps it light");
        assert_eq!(v1.main_window.map(|window| window.width), Some(1400));
        assert_eq!(v1.shortcuts.keys().collect::<Vec<_>>(), ["toggle_sidebar"]);
        assert!(hub.read(|read| read.get::<crate::usage::Imported>(KIND)).unwrap().is_some());

        let (_dir, hub) = imported(V0);
        let v0 = settings(&hub);
        assert_eq!(v0.agents, [AgentKind::Codex]);
        assert_eq!(v0.projects.len(), 2);
        assert!(v0.window.maximized);
        assert_eq!(v0.appearance, Appearance::default());
    }

    #[test]
    fn the_import_runs_once_and_never_overwrites_later_changes() {
        let (dir, hub) = imported(V3);
        let store = Store::new(hub.clone());
        store.set("appearance.text_scale", 140.into()).unwrap();
        store.reset("shortcuts.new_thread").unwrap();
        // The old file changing, or the app starting again, imports nothing more.
        std::fs::write(dir.path().join("settings.json"), r#"{"version": 3, "agents": []}"#).unwrap();
        import(&hub, &dir.path().join("settings.json"), dir.path()).unwrap();
        let settings = store.settings();
        assert_eq!(settings.appearance.text_scale, 140);
        assert!(settings.shortcuts.is_empty());
        assert_eq!(settings.agents, [AgentKind::Claude, AgentKind::Codex]);
    }

    #[test]
    fn without_a_file_the_defaults_are_marked_imported() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(&dir.path().join("hub.db")).unwrap();
        import(&hub, &dir.path().join("settings.json"), dir.path()).unwrap();
        assert_eq!(settings(&hub), Settings::default());
        assert!(hub.read(|read| read.get::<crate::usage::Imported>(KIND)).unwrap().is_some());
        assert!(!std::fs::read_dir(dir.path()).unwrap().flatten().any(|entry| entry.path().is_dir()));
    }

    #[test]
    fn a_newer_or_unreadable_file_is_not_imported() {
        for json in [r#"{"version": 99}"#, "{ not json"] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("settings.json");
            std::fs::write(&file, json).unwrap();
            let hub = Hub::open(&dir.path().join("hub.db")).unwrap();
            assert!(import(&hub, &file, dir.path()).is_err());
            assert!(hub.read(|read| read.get::<crate::usage::Imported>(KIND)).unwrap().is_none());
        }
    }

    #[test]
    fn only_the_app_and_operator_change_settings() {
        let hub = Hub::in_memory().unwrap();
        let refused =
            sections::edit(&hub, &crate::Actor::Bot { id: "scout".into() }, "settings.update", |s: &mut Settings| {
                s.setup_done = true;
                Ok(())
            });
        assert!(matches!(refused, Err(Error::Refused(crate::Refused::NotAllowed(_)))));
        assert!(!settings(&hub).setup_done);
    }

    #[test]
    fn the_start_project_follows_the_choice() {
        let mut settings = Settings { projects: vec!["/a".into(), "/b".into()], ..Settings::default() };
        assert_eq!(settings.start_project(), Some("/a".into()));
        settings.last_project = Some("/b".into());
        assert_eq!(settings.start_project(), Some("/b".into()));
        settings.general =
            General { on_start: OnStart::DefaultProject, default_project: Some("/a".into()), ..General::default() };
        assert_eq!(settings.start_project(), Some("/a".into()));
        // A project no longer on the list falls back to the first.
        settings.general.default_project = Some("/gone".into());
        assert_eq!(settings.start_project(), Some("/a".into()));
    }
}
