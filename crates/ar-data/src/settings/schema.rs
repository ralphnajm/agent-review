//! What the settings page shows: every setting the user can change, with
//! its tab, label, description and kind, declared once here.
//!
//! A setting's id is its place in the settings file: `appearance.theme` is
//! the `theme` field of `appearance`. Settings whose values the app works out
//! instead of storing (a version, a folder's size) and buttons (open a
//! folder) are declared here too, so the page lists and searches them
//! alike; the app supplies their values and runs their actions by id.
//!
//! Adding a setting is adding its field to [`Settings`](super::Settings) and
//! a [`Def`] to [`defs`]. A tab shows once it has a setting.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use ar_agents::{AgentKind, PermissionMode};

use super::Settings;

/// The tabs of the settings page, in order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tab {
    #[default]
    // Where Settings opened before those tabs were removed (Profile is in General now).
    #[serde(alias = "automations", alias = "profile")]
    General,
    Appearance,
    Agents,
    Integrations,
    Tasks,
    Keyboard,
    Storage,
    About,
}

impl Tab {
    pub const ALL: [Self; 8] = [
        Self::General,
        Self::Appearance,
        Self::Agents,
        Self::Integrations,
        Self::Tasks,
        Self::Keyboard,
        Self::Storage,
        Self::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Agents => "Agents",
            Self::Integrations => "Integrations",
            Self::Tasks => "Tasks and reviews",
            Self::Keyboard => "Keyboard",
            Self::Storage => "Storage",
            Self::About => "About",
        }
    }

    /// The tabs with settings in them; the others aren't built yet.
    pub fn shown() -> Vec<Self> {
        Self::ALL.into_iter().filter(|tab| defs().iter().any(|def| def.tab == *tab)).collect()
    }
}

/// One of a choice's options.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub value: Value,
    pub label: String,
}

/// Where a choice's options come from, when the app knows them only as it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The user's repos.
    Repos,
    /// The themes from the themes folder.
    Themes,
}

/// What a setting holds, and so how the page shows it.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// On or off.
    Toggle,
    /// One of a few options.
    Choice(Vec<Choice>),
    /// One of the options the app finds, or none (the default).
    Pick(Source),
    /// A number from `min` to `max`, in steps of `step`.
    Number { min: f64, max: f64, step: f64, unit: &'static str },
    /// A file or folder, or none.
    Path { placeholder: &'static str },
    /// Several lines of text.
    List,
    /// Keys, as GPUI writes them (`ctrl-shift-tab`); `rebindable` unless the
    /// app gives it no choice.
    Shortcut { rebindable: bool },
    /// A button; the app does what `id` names.
    Action { button: &'static str },
    /// A value the app works out, such as a version.
    Info,
    /// A secret, such as an API key: kept in the system's keyring by the
    /// app, never in the settings file, and never shown once saved.
    Secret { placeholder: &'static str },
    /// A service the app syncs with (the host's key: `linear`): a row with Enable or Manage,
    /// which opens its setup. Nothing of it is a setting in the file.
    Integration(&'static str),
    /// Whether the agent is on: in the enabled agents' list, which the app
    /// changes as a whole, so it's no field of its own.
    AgentSwitch(AgentKind),
}

/// A setting.
#[derive(Debug, Clone, PartialEq)]
pub struct Def {
    /// Where it is in the settings file, for stored settings.
    pub id: String,
    pub tab: Tab,
    /// The group within the tab, such as the agent it's for.
    pub group: Option<String>,
    pub label: String,
    pub description: String,
    pub kind: Kind,
    /// Its value until the user changes it.
    pub default: Value,
}

impl Def {
    fn new(id: impl Into<String>, tab: Tab, label: impl Into<String>, kind: Kind) -> Self {
        Self {
            id: id.into(),
            tab,
            group: None,
            label: label.into(),
            description: String::new(),
            kind,
            default: Value::Null,
        }
    }

    fn describe(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    fn group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    /// Whether the settings file keeps it, rather than the app working it out.
    pub fn stored(&self) -> bool {
        !matches!(
            self.kind,
            Kind::Action { .. } | Kind::Info | Kind::AgentSwitch(_) | Kind::Secret { .. } | Kind::Integration(_)
        ) && !self.fixed_shortcut()
    }

    fn fixed_shortcut(&self) -> bool {
        matches!(self.kind, Kind::Shortcut { rebindable: false })
    }

    /// Its place in the settings file's JSON.
    pub fn pointer(&self) -> String {
        format!("/{}", self.id.replace('.', "/"))
    }

    /// What a value of this setting may be, in words, for an error that says how to fix a value.
    pub fn allowed(&self) -> String {
        let number = |value: f64| if value.fract() == 0. { format!("{value:.0}") } else { value.to_string() };
        match &self.kind {
            Kind::Toggle => "true or false".into(),
            Kind::Choice(options) => {
                let values: Vec<String> = options.iter().map(|option| option.value.to_string()).collect();
                format!("one of {}", values.join(", "))
            }
            Kind::Pick(Source::Repos) => "the path of one of the open repos, or null for none".into(),
            Kind::Pick(Source::Themes) => "the name of a theme, or null for the default".into(),
            Kind::Path { .. } => "a file or folder path, or null for none".into(),
            Kind::Number { min, max, step, unit } => {
                let unit = if unit.is_empty() { String::new() } else { format!(" {unit}") };
                format!("a number from {} to {}{unit}, in steps of {}", number(*min), number(*max), number(*step))
            }
            Kind::List => "a list of text".into(),
            Kind::Shortcut { rebindable: true } => {
                "keys such as ctrl-shift-k, with a modifier unless a function key".into()
            }
            Kind::Shortcut { rebindable: false } => "fixed: it can't be changed".into(),
            Kind::Action { .. } | Kind::Info | Kind::AgentSwitch(_) | Kind::Integration(_) => {
                "nothing: it can't be set here".into()
            }
            Kind::Secret { .. } => "nothing: only the user enters it, in Settings".into(),
        }
    }

    /// Whether every word of `query` is in its label, description, group or tab.
    pub fn matches(&self, query: &str) -> bool {
        let text =
            format!("{} {} {} {}", self.label, self.description, self.group.as_deref().unwrap_or(""), self.tab.label())
                .to_lowercase();
        let query = query.to_lowercase();
        let mut words = query.split_whitespace().peekable();
        words.peek().is_some() && words.all(|word| text.contains(word))
    }
}

/// `key` with the platform's command modifier: ⌘ on macOS, Ctrl elsewhere.
pub fn secondary(key: &str) -> String {
    if cfg!(target_os = "macos") { format!("cmd-{key}") } else { format!("ctrl-{key}") }
}

/// The app's shortcuts: id, what it does, and its keys unless the user changes them.
/// Those with ids under `fixed.` can't be changed.
pub fn shortcuts() -> Vec<(&'static str, &'static str, String)> {
    vec![
        ("new_thread", "New thread", secondary("n")),
        ("focus_composer", "Focus the message box", secondary("l")),
        ("fixed.earlier_messages", "Earlier messages", "up".into()),
        ("next_thread", "Next thread", "ctrl-tab".into()),
        ("previous_thread", "Previous thread", "ctrl-shift-tab".into()),
        ("fixed.open_thread", "First to ninth thread", secondary("1")),
        ("stop_turn", "Stop the agent", "escape".into()),
        ("voice_input", "Voice input: hold to talk, or press to start and stop", secondary("shift-space")),
        ("toggle_sidebar", "Toggle sidebar", secondary("b")),
        ("toggle_terminal", "Toggle terminal", "ctrl-`".into()),
        ("show_shortcuts", "Shortcuts", secondary("/")),
        ("open_settings", "Settings", secondary(",")),
        ("next_review", "Next review waiting on you", secondary("shift-r")),
        ("quick_open", "Search", secondary("p")),
        ("fixed.filter_tasks", "Filter tasks", "f".into()),
        ("fixed.search_tasks", "Find in thread or search tasks", "ctrl-f".into()),
    ]
}

/// The keystrokes `keys` stands for, each with its modifiers in one order,
/// so the same keys written two ways compare equal. "First to ninth thread"
/// stands for its nine.
pub fn keystrokes(id: &str, keys: &str) -> Vec<String> {
    if id == "fixed.open_thread" {
        return (1..=9).map(|number| normalized(&secondary(&number.to_string()))).collect();
    }
    vec![normalized(keys)]
}

/// `keys` with each keystroke's modifiers sorted and lowercased.
fn normalized(keys: &str) -> String {
    keys.split_whitespace()
        .map(|stroke| {
            let (modifiers, key) = split_stroke(stroke);
            let mut modifiers: Vec<String> = modifiers.iter().map(|modifier| modifier.to_lowercase()).collect();
            modifiers.sort();
            modifiers.push(key.to_lowercase());
            modifiers.join("-")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A keystroke's modifiers and its key; the key may itself be `-`.
fn split_stroke(stroke: &str) -> (Vec<&str>, &str) {
    let (rest, key) = match stroke.strip_suffix("--") {
        Some(rest) => (rest, "-"),
        None => stroke.rsplit_once('-').map_or(("", stroke), |(rest, key)| (rest, key)),
    };
    (rest.split('-').filter(|modifier| !modifier.is_empty()).collect(), key)
}

/// Whether `keys` may be a shortcut the user picks: its first keystroke
/// needs a modifier (Ctrl, Alt, ⌘…), so typing never runs it, unless it's a
/// function key.
pub fn pickable_keys(keys: &str) -> bool {
    let Some(first) = keys.split_whitespace().next() else { return false };
    let (modifiers, key) = split_stroke(first);
    let function_key =
        key.len() > 1 && key.to_lowercase().starts_with('f') && key[1..].chars().all(|c| c.is_ascii_digit());
    function_key || modifiers.iter().any(|modifier| !modifier.eq_ignore_ascii_case("shift"))
}

/// Each shortcut's keys as the app binds them, with the keys the user chose
/// (`changed`, by id) in place of the defaults. No two shortcuts share a
/// keystroke: a changed shortcut that takes another's keys wins them, and a
/// later one that clashes with an earlier one keeps its default, or none.
pub fn effective_shortcuts(
    changed: &std::collections::BTreeMap<String, String>,
) -> Vec<(&'static str, &'static str, Option<String>)> {
    let all = shortcuts();
    let mut taken: Vec<String> = Vec::new();
    let mut keys: Vec<Option<String>> = vec![None; all.len()];
    let take = |id: &str, chosen: &str, taken: &mut Vec<String>| {
        let strokes = keystrokes(id, chosen);
        if strokes.iter().any(|stroke| taken.contains(stroke)) {
            return false;
        }
        taken.extend(strokes);
        true
    };
    // The user's choices first, then the defaults around them.
    for (index, (id, _, _)) in all.iter().enumerate() {
        if let Some(chosen) = changed.get(*id).filter(|_| !id.starts_with("fixed."))
            && take(id, chosen, &mut taken)
        {
            keys[index] = Some(chosen.clone());
        }
    }
    for (index, (id, _, default)) in all.iter().enumerate() {
        if keys[index].is_none() && take(id, default, &mut taken) {
            keys[index] = Some(default.clone());
        }
    }
    all.into_iter().zip(keys).map(|((id, label, _), keys)| (id, label, keys)).collect()
}

/// The shortcut other than `id` that has any keystroke of `keys` now.
pub fn shortcut_with(
    changed: &std::collections::BTreeMap<String, String>,
    id: &str,
    keys: &str,
) -> Option<&'static str> {
    let wanted = keystrokes(id, keys);
    effective_shortcuts(changed).into_iter().find_map(|(other, _, other_keys)| {
        let other_keys = other_keys?;
        (other != id && keystrokes(other, &other_keys).iter().any(|stroke| wanted.contains(stroke))).then_some(other)
    })
}

/// Every setting, in the order the page shows them.
pub fn defs() -> &'static [Def] {
    static DEFS: LazyLock<Vec<Def>> = LazyLock::new(build);
    &DEFS
}

/// The setting `id`.
pub fn def(id: &str) -> Option<&'static Def> {
    defs().iter().find(|def| def.id == id)
}

/// The settings of `tab`, in order.
pub fn of_tab(tab: Tab) -> impl Iterator<Item = &'static Def> {
    defs().iter().filter(move |def| def.tab == tab)
}

/// The settings whose label or description has every word of `query`.
pub fn search(query: &str) -> Vec<&'static Def> {
    defs().iter().filter(|def| def.matches(query)).collect()
}

fn choice(value: impl Into<Value>, label: &str) -> Choice {
    Choice { value: value.into(), label: label.to_owned() }
}

fn build() -> Vec<Def> {
    use Tab::{About, Agents, Appearance, General, Integrations, Keyboard, Storage};
    let mut defs = vec![
        // First in General; the page draws who the user is under it.
        Def::new("profile.refresh", General, "GitHub account", Kind::Action { button: "Refresh" })
            .describe("Who you are on GitHub, from the GitHub CLI's sign-in")
            .group("Profile"),
        Def::new(
            "general.on_start",
            General,
            "On start, open",
            Kind::Choice(vec![choice("last_repo", "The last repo"), choice("default_repo", "The default repo")]),
        )
        .describe("Which repo opens when the app starts")
        .group("Startup and notifications"),
        Def::new("general.default_repo", General, "Default repo", Kind::Pick(Source::Repos))
            .describe("The repo opened on start; the first one when unset")
            .group("Startup and notifications"),
        Def::new("general.desktop_notifications", General, "Desktop notifications", Kind::Toggle)
            .describe("When a thread or task needs your input")
            .group("Startup and notifications"),
        Def::new(
            "appearance.theme",
            Appearance,
            "Theme",
            Kind::Choice(vec![choice("dark", "Dark"), choice("light", "Light"), choice("system", "System")]),
        )
        .describe("Light, dark, or as the system is"),
        Def::new("theme", Appearance, "Theme file", Kind::Pick(Source::Themes))
            .describe("A theme from the themes folder, used while the app is in its mode"),
        Def::new(
            "appearance.text_scale",
            Appearance,
            "Text size",
            Kind::Number { min: 100., max: 150., step: 10., unit: "%" },
        )
        .describe("The size of all text, from the theme's sizes"),
        Def::new(
            "appearance.density",
            Appearance,
            "Density",
            Kind::Choice(vec![choice("comfortable", "Comfortable"), choice("compact", "Compact")]),
        )
        .describe("Room around rows and messages"),
        Def::new("appearance.animations", Appearance, "Animations", Kind::Toggle)
            .describe("The orbs while an agent works"),
    ];
    let modes = PermissionMode::ALL.map(|mode| choice(serde_json::to_value(mode).unwrap_or_default(), mode.label()));
    defs.push(
        Def::new("permission_mode", Agents, "Permission mode", Kind::Choice(modes.to_vec()))
            .describe("Auto: the agent judges what's safe. Full access: no checks, fewer tokens")
            .group("All agents"),
    );
    // Claude Code only: a planner reads the code in a worktree of its own, which only it starts in.
    let planners = [
        ("Claude Code, Sonnet", json!({"agent": "claude", "model": "sonnet"})),
        ("Claude Code, Opus", json!({"agent": "claude", "model": "opus"})),
        ("Claude Code, Haiku", json!({"agent": "claude", "model": "haiku"})),
        ("Claude Code, Fable", json!({"agent": "claude", "model": "fable"})),
    ];
    defs.push(
        Def::new(
            "planner",
            Agents,
            "Planner",
            Kind::Choice(planners.into_iter().map(|(label, value)| choice(value, label)).collect()),
        )
        .describe("Plans the tickets you move to Planning, which you then approve: a cheaper model than yours works")
        .group("All agents"),
    );
    defs.push(
        Def::new("voice.openai_key", Agents, "OpenAI API key (voice input)", Kind::Secret { placeholder: "sk-…" })
            .describe("Kept in the system keyring")
            .group("All agents"),
    );
    for kind in AgentKind::ALL {
        let name = kind.name();
        let key =
            serde_json::to_value(kind).ok().and_then(|value| value.as_str().map(str::to_owned)).unwrap_or_default();
        defs.extend(
            [
                Def::new(format!("agents.{key}.enabled"), Agents, "Enabled", Kind::AgentSwitch(kind))
                    .describe(format!("Use {name} in Agent Hub")),
                Def::new(
                    format!("agent_defaults.{key}.path"),
                    Agents,
                    "Command",
                    Kind::Path { placeholder: "Found on PATH" },
                )
                .describe(format!("The {name} CLI the app runs")),
                Def::new(format!("agents.{key}.version"), Agents, "Version", Kind::Info),
                Def::new(format!("agents.{key}.status"), Agents, "Sign-in", Kind::Info)
                    .describe("Whether the CLI is signed in"),
            ]
            .map(|def| def.group(name)),
        );
    }
    defs.extend([
        Def::new("integrations.linear", Integrations, "Linear", Kind::Integration("linear"))
            .describe("Sync tickets and projects with your Linear workspace"),
        Def::new("integrations.github", Integrations, "GitHub", Kind::Integration("github"))
            .describe("Pull requests and reviews from your GitHub repos"),
    ]);
    for (id, label, keys) in shortcuts() {
        let rebindable = !id.starts_with("fixed.");
        let mut def = Def::new(format!("shortcuts.{id}"), Keyboard, label, Kind::Shortcut { rebindable });
        def.default = Value::String(keys);
        defs.push(def);
    }
    defs.extend([
        Def::new("storage.data", Storage, "Data folder", Kind::Action { button: "Open" })
            .describe("Threads, tasks, reviews and bots"),
        Def::new("storage.settings", Storage, "Settings folder", Kind::Action { button: "Open" })
            .describe("Settings and themes"),
        Def::new("storage.caches", Storage, "Caches", Kind::Action { button: "Clear" })
            .describe("What the app can make again, such as the product view's web cache"),
        Def::new("about.version", About, "Version", Kind::Info),
        Def::new("about.logs", About, "Logs folder", Kind::Action { button: "Open" })
            .describe("What the app did, for bug reports"),
        Def::new("about.licenses", About, "Third-party licenses", Kind::Action { button: "Show" })
            .describe("Bundled assets and Rust dependencies"),
    ]);
    // A stored setting's default is its value in the default settings.
    let defaults = serde_json::to_value(Settings::default()).unwrap_or_default();
    for def in &mut defs {
        if def.stored() && def.default.is_null() {
            def.default = defaults.pointer(&def.pointer()).cloned().unwrap_or_default();
        }
    }
    defs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_stored_ones_are_in_the_settings() {
        let mut seen = std::collections::HashSet::new();
        // The theme file is left out of the JSON while there's none.
        let defaults = serde_json::to_value(Settings { theme: Some(String::new()), ..Settings::default() }).unwrap();
        for def in defs() {
            assert!(seen.insert(&def.id), "{} twice", def.id);
            assert_ne!(def.label, "");
            if def.stored() && !def.id.starts_with("shortcuts.") {
                assert!(defaults.pointer(&def.pointer()).is_some(), "{} isn't in Settings", def.id);
            }
        }
    }

    #[test]
    fn defaults_come_from_the_default_settings() {
        assert_eq!(def("appearance.text_scale").unwrap().default, 100);
        assert_eq!(def("appearance.animations").unwrap().default, true);
        assert_eq!(def("appearance.theme").unwrap().default, "dark");
        assert_eq!(def("agent_defaults.claude.path").unwrap().default, Value::Null);
        assert_eq!(def("shortcuts.new_thread").unwrap().default, Value::String(secondary("n")));
    }

    #[test]
    fn shortcuts_never_share_keys() {
        let mut changed = std::collections::BTreeMap::new();
        let all = effective_shortcuts(&changed);
        let mut seen = std::collections::HashSet::new();
        for (id, _, keys) in &all {
            for stroke in keystrokes(id, keys.as_deref().unwrap()) {
                assert!(seen.insert(stroke.clone()), "{stroke} twice");
            }
        }
        // A changed shortcut that takes another's keys wins them; the other has none.
        changed.insert("focus_composer".to_owned(), secondary("n"));
        let all = effective_shortcuts(&changed);
        let keys = |id: &str| all.iter().find(|(shortcut, _, _)| *shortcut == id).unwrap().2.clone();
        assert_eq!(keys("focus_composer"), Some(secondary("n")));
        assert_eq!(keys("new_thread"), None);
        // Modifiers in another order are the same keys.
        assert_eq!(
            shortcut_with(&std::collections::BTreeMap::new(), "focus_composer", "shift-ctrl-tab"),
            Some("previous_thread")
        );
        assert_eq!(
            shortcut_with(&std::collections::BTreeMap::new(), "new_thread", &secondary("5")),
            Some("fixed.open_thread")
        );
        assert_eq!(
            shortcut_with(&std::collections::BTreeMap::new(), "new_thread", &secondary("n")),
            None,
            "its own keys"
        );
        assert_eq!(shortcut_with(&std::collections::BTreeMap::new(), "new_thread", "ctrl-alt-q"), None);
    }

    #[test]
    fn a_shortcut_needs_a_modifier_unless_a_function_key() {
        for ok in ["ctrl-n", "alt-enter", "cmd-shift-p", "f5", "f12", "ctrl--", "ctrl-k ctrl-s"] {
            assert!(pickable_keys(ok), "{ok}");
        }
        for refused in ["a", "enter", "backspace", "shift-a", "escape", "f", "-", ""] {
            assert!(!pickable_keys(refused), "{refused}");
        }
    }

    #[test]
    fn each_agent_has_a_switch_the_app_keeps_as_the_enabled_list() {
        for kind in AgentKind::ALL {
            let key = serde_json::to_value(kind).unwrap();
            let switch = def(&format!("agents.{}.enabled", key.as_str().unwrap())).unwrap();
            assert_eq!(switch.kind, Kind::AgentSwitch(kind));
            assert!(!switch.stored(), "the enabled agents are one list, not a field each");
        }
    }

    #[test]
    fn the_voice_key_is_never_in_the_settings_file() {
        let key = def("voice.openai_key").unwrap();
        assert!(matches!(key.kind, Kind::Secret { .. }));
        assert!(!key.stored(), "secrets live in the keyring");
        assert_eq!(key.default, Value::Null);
        assert_eq!(search("openai").into_iter().map(|def| def.id.as_str()).collect::<Vec<_>>(), ["voice.openai_key"]);
    }

    #[test]
    fn the_integrations_are_rows_with_nothing_in_the_settings_file() {
        for (id, key) in [("integrations.linear", "linear"), ("integrations.github", "github")] {
            let integration = def(id).unwrap();
            assert_eq!(integration.kind, Kind::Integration(key));
            assert!(!integration.stored(), "{id}: the tokens are the keyring's, the choices the data layer's");
            assert_eq!(integration.tab, Tab::Integrations);
            assert_ne!(integration.description, "");
        }
        assert_eq!(
            search("linear").into_iter().map(|def| def.id.as_str()).collect::<Vec<_>>(),
            ["integrations.linear"]
        );
        assert_eq!(search("pull requests").len(), 1);
    }

    #[test]
    fn only_tabs_with_settings_show() {
        let shown = Tab::shown();
        assert_eq!(
            shown,
            [Tab::General, Tab::Appearance, Tab::Agents, Tab::Integrations, Tab::Keyboard, Tab::Storage, Tab::About]
        );
    }

    #[test]
    fn search_finds_labels_and_descriptions() {
        let ids = |query| search(query).into_iter().map(|def| def.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids("theme").first(), Some(&"appearance.theme"));
        assert_eq!(ids("light dark"), ["appearance.theme"]);
        assert_eq!(ids("ANIMATIONS"), ["appearance.animations"]);
        assert_eq!(ids("licenses"), ["about.licenses"]);
        assert_eq!(ids("codex command"), ["agent_defaults.codex.path"]);
        for query in ["Default model", "Default effort", "Extra instructions"] {
            assert!(ids(query).is_empty(), "{query} still appears in search");
        }
        assert_eq!(ids("New bots"), Vec::<&str>::new());
        assert_eq!(ids("Tasks at once"), Vec::<&str>::new());
        assert_eq!(ids("Bots and automations"), Vec::<&str>::new());
        assert_eq!(ids(""), Vec::<&str>::new());
        assert_eq!(ids("nothing like this"), Vec::<&str>::new());
    }
}
