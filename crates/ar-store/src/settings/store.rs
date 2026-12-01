//! The settings as the app runs: read once, changed in memory with immediate
//! effect, and written to disk shortly after, in the background.
//!
//! The settings page changes one setting at a time by id ([`Store::set`],
//! [`Store::reset`]), checked against its [`Def`]; the rest of the app
//! changes the typed [`Settings`] ([`Store::update`]). Either way the
//! store's listeners hear of it, and the file is written once changes stop
//! for a moment ([`DEBOUNCE`]), atomically, through [`durable`].

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;

use super::schema::{self, Def, Kind};
use super::{SETTINGS_VERSION, Settings};
use crate::durable;

/// How long the settings must stay unchanged before they're written.
pub const DEBOUNCE: Duration = Duration::from_millis(400);

/// What changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The setting with this id, from the settings page.
    Setting(String),
    /// Some part of the settings the app keeps for itself, such as the open projects.
    State,
}

impl Change {
    /// Whether the change may have touched the setting `id`.
    pub fn touches(&self, id: &str) -> bool {
        match self {
            Self::Setting(changed) => changed == id,
            Self::State => true,
        }
    }
}

/// Why a setting couldn't be set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetError {
    Unknown(String),
    /// The setting isn't kept, such as a button or a version.
    NotStored(String),
    /// The value doesn't fit the setting.
    Invalid {
        id: String,
        reason: String,
    },
    /// The keys are another shortcut's, `with`.
    Conflict {
        id: String,
        with: String,
    },
}

impl std::fmt::Display for SetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(id) => write!(f, "No setting {id}"),
            Self::NotStored(id) => write!(f, "{id} can't be set"),
            Self::Invalid { id, reason } => write!(f, "{id}: {reason}"),
            Self::Conflict { id, with } => write!(f, "{id}: the keys are {with}'s"),
        }
    }
}

impl std::error::Error for SetError {}

type Listener = Arc<dyn Fn(&Change) + Send + Sync>;

/// What the store holds: the settings, and the same as JSON for reading by id.
struct State {
    settings: Settings,
    json: Value,
}

pub struct Store {
    state: Mutex<State>,
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_listener: AtomicU64,
    /// Where changes are written; nowhere for a store kept in memory.
    saver: Option<Saver>,
    path: Option<PathBuf>,
}

impl Store {
    /// The settings in the file at `path`, written back there `debounce` after they change.
    pub fn open(path: PathBuf, debounce: Duration) -> Self {
        let settings = Settings::read(&path).or_default();
        let mut store = Self::new(settings, Some(Saver::start(path.clone(), debounce)));
        store.path = Some(path);
        store
    }

    /// `settings`, kept only in memory.
    pub fn in_memory(settings: Settings) -> Self {
        Self::new(settings, None)
    }

    fn new(settings: Settings, saver: Option<Saver>) -> Self {
        let json = to_json(&settings);
        Self {
            state: Mutex::new(State { settings, json }),
            listeners: Mutex::new(Vec::new()),
            next_listener: AtomicU64::new(0),
            saver,
            path: None,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A copy of the settings.
    pub fn settings(&self) -> Settings {
        self.state().settings.clone()
    }

    /// Reads the settings without copying them.
    pub fn read<R>(&self, read: impl FnOnce(&Settings) -> R) -> R {
        read(&self.state().settings)
    }

    /// The value of the setting `id`: what the user set, else its default.
    pub fn get(&self, id: &str) -> Value {
        let Some(def) = schema::def(id) else { return Value::Null };
        self.state().json.pointer(&def.pointer()).cloned().unwrap_or_else(|| def.default.clone())
    }

    /// Whether the setting `id` has its default value.
    pub fn is_default(&self, id: &str) -> bool {
        schema::def(id).is_none_or(|def| self.get(id) == def.default)
    }

    /// Sets the setting `id` to `value`, which must fit its kind (numbers
    /// are brought within their range). Returns whether it changed.
    pub fn set(&self, id: &str, value: Value) -> Result<bool, SetError> {
        let def = schema::def(id).ok_or_else(|| SetError::Unknown(id.to_owned()))?;
        let value = check(def, value)?;
        if let (Some(shortcut), Some(keys)) = (id.strip_prefix("shortcuts."), value.as_str()) {
            let changed = self.read(|settings| settings.shortcuts.clone());
            if let Some(with) = schema::shortcut_with(&changed, shortcut, keys) {
                return Err(SetError::Conflict { id: id.to_owned(), with: format!("shortcuts.{with}") });
            }
        }
        self.put(def, Some(value))
    }

    /// Gives the shortcut `id` the keys `keys`, which another shortcut has,
    /// and that one the keys `id` had, so no two share them.
    pub fn swap_shortcut(&self, id: &str, keys: &str) -> Result<(), SetError> {
        let def = schema::def(id).ok_or_else(|| SetError::Unknown(id.to_owned()))?;
        let shortcut = id.strip_prefix("shortcuts.").ok_or_else(|| SetError::NotStored(id.to_owned()))?;
        let keys = check(def, Value::from(keys))?;
        let changed = self.read(|settings| settings.shortcuts.clone());
        let Some(other) = schema::shortcut_with(&changed, shortcut, keys.as_str().unwrap_or_default()) else {
            return self.set(id, keys).map(drop);
        };
        let other_id = format!("shortcuts.{other}");
        let other_def = schema::def(&other_id).filter(|other| other.stored());
        let Some(other_def) = other_def else { return Err(SetError::Conflict { id: id.to_owned(), with: other_id }) };
        let mine = schema::effective_shortcuts(&changed)
            .into_iter()
            .find(|(each, _, _)| *each == shortcut)
            .and_then(|(_, _, keys)| keys);
        // The other's first, so neither is refused for the keys the other still has.
        self.put(other_def, mine.map(Value::from))?;
        self.put(def, Some(keys))?;
        Ok(())
    }

    /// Puts the setting `id` back to its default. Returns whether it changed.
    pub fn reset(&self, id: &str) -> Result<bool, SetError> {
        let def = schema::def(id).ok_or_else(|| SetError::Unknown(id.to_owned()))?;
        if !def.stored() {
            return Err(SetError::NotStored(id.to_owned()));
        }
        // A shortcut left at its default isn't kept, so it follows the app's default.
        let value = if id.starts_with("shortcuts.") { None } else { Some(def.default.clone()) };
        self.put(def, value)
    }

    /// Sets (or with `None` removes) the setting `def` in the JSON, and the
    /// settings from it.
    fn put(&self, def: &Def, value: Option<Value>) -> Result<bool, SetError> {
        let invalid = |reason: String| SetError::Invalid { id: def.id.clone(), reason };
        let json = {
            let mut state = self.state();
            let mut json = state.json.clone();
            match value {
                Some(value) => place(&mut json, &def.pointer(), value),
                None => remove(&mut json, &def.pointer()),
            }
            if json == state.json {
                return Ok(false);
            }
            let settings: Settings = serde_json::from_value(json.clone()).map_err(|err| invalid(err.to_string()))?;
            state.json = to_json(&settings);
            state.settings = settings;
            state.json.clone()
        };
        self.changed(&Change::Setting(def.id.clone()), json, vec![def.pointer()]);
        Ok(true)
    }

    /// Changes the settings with `change`, saving them soon after.
    pub fn update(&self, change: impl FnOnce(&mut Settings)) {
        let (json, dirty) = {
            let mut state = self.state();
            let mut settings = state.settings.clone();
            change(&mut settings);
            if settings == state.settings {
                return;
            }
            let json = to_json(&settings);
            let dirty = changed_fields(&state.json, &json);
            state.json = json;
            state.settings = settings;
            (state.json.clone(), dirty)
        };
        self.changed(&Change::State, json, dirty);
    }

    /// Changes the settings with `change` and writes them now, starting
    /// from the file as it is: another instance of the app may have changed
    /// it (its projects, its window) since this one read it.
    pub fn update_file(&self, change: impl FnOnce(&mut Settings)) -> std::io::Result<()> {
        let Some(path) = self.path.clone() else {
            self.update(change);
            return Ok(());
        };
        // This instance's own changes waiting to be written go first.
        self.flush()?;
        let changed = {
            let mut state = self.state();
            let mut settings = match Settings::read(&path) {
                durable::Loaded::Read(settings) => settings,
                durable::Loaded::Missing | durable::Loaded::SetAside(_) => state.settings.clone(),
            };
            change(&mut settings);
            let json = to_json(&settings);
            let bytes = serde_json::to_vec_pretty(&json).map_err(std::io::Error::other)?;
            durable::write_atomic(&path, &bytes)?;
            let changed = settings != state.settings;
            state.json = json;
            state.settings = settings;
            changed
        };
        if changed {
            self.notify(&Change::State);
        }
        Ok(())
    }

    fn changed(&self, change: &Change, json: Value, dirty: Vec<String>) {
        if let Some(saver) = &self.saver {
            saver.save(json, dirty);
        }
        self.notify(change);
    }

    fn notify(&self, change: &Change) {
        // Copied out, so a listener may use the store.
        let listeners: Vec<Listener> = self.listeners().iter().map(|(_, listener)| listener.clone()).collect();
        for listener in listeners {
            listener(change);
        }
    }

    fn listeners(&self) -> MutexGuard<'_, Vec<(u64, Listener)>> {
        self.listeners.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Calls `listener` after each change, until [`Store::unsubscribe`]d with the id returned.
    pub fn subscribe(&self, listener: impl Fn(&Change) + Send + Sync + 'static) -> u64 {
        let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
        self.listeners().push((id, Arc::new(listener)));
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.listeners().retain(|(listener, _)| *listener != id);
    }

    /// Writes changes not written yet, and waits until they are.
    pub fn flush(&self) -> std::io::Result<()> {
        self.saver.as_ref().map_or(Ok(()), Saver::flush)
    }
}

/// The app's settings, from the settings file.
pub fn global() -> &'static Store {
    static GLOBAL: LazyLock<Store> = LazyLock::new(|| Store::open(super::settings_file(), DEBOUNCE));
    &GLOBAL
}

fn to_json(settings: &Settings) -> Value {
    serde_json::to_value(Settings { version: SETTINGS_VERSION, ..settings.clone() }).unwrap_or_default()
}

/// `value`, if it fits the setting `def`, as the settings file keeps it.
fn check(def: &Def, value: Value) -> Result<Value, SetError> {
    let invalid = |reason: &str| Err(SetError::Invalid { id: def.id.clone(), reason: reason.to_owned() });
    let optional_text = |value: Value| match value {
        Value::String(text) if text.trim().is_empty() => Ok(Value::Null),
        Value::String(_) | Value::Null => Ok(value),
        _ => invalid("expected text or nothing"),
    };
    match &def.kind {
        Kind::Action { .. } | Kind::Info | Kind::AgentSwitch(_) | Kind::Shortcut { rebindable: false } => {
            Err(SetError::NotStored(def.id.clone()))
        }
        Kind::Toggle if value.is_boolean() => Ok(value),
        Kind::Toggle => invalid("expected on or off"),
        Kind::Choice(options) if options.iter().any(|option| option.value == value) => Ok(value),
        Kind::Choice(_) => invalid("not one of the options"),
        Kind::Pick(_) | Kind::Path { .. } => optional_text(value),
        Kind::Text { .. } if value.is_string() => Ok(value),
        Kind::Text { .. } => invalid("expected text"),
        Kind::Shortcut { rebindable: true } => match value.as_str().map(str::trim) {
            // Typing a letter or pressing Enter mustn't run a shortcut; the defaults are the app's choice.
            Some(keys) if !schema::pickable_keys(keys) && def.default != keys => {
                invalid("needs Ctrl, Alt or another modifier, unless it's a function key")
            }
            Some(keys) if !keys.is_empty() => Ok(Value::String(keys.to_owned())),
            _ => invalid("expected keys"),
        },
        Kind::List => match value.as_array() {
            Some(items) if items.iter().all(Value::is_string) => Ok(value),
            _ => invalid("expected a list of text"),
        },
        Kind::Number { min, max, step, .. } => {
            let Some(number) = value.as_f64() else { return invalid("expected a number") };
            let stepped = if *step > 0. { min + ((number - min) / step).round() * step } else { number };
            let number = stepped.clamp(*min, *max);
            #[allow(clippy::cast_possible_truncation)]
            Ok(if number.fract() == 0. { Value::from(number as i64) } else { Value::from(number) })
        }
    }
}

/// Puts `value` at `pointer` in `json`, making the objects on the way.
fn place(json: &mut Value, pointer: &str, value: Value) {
    let mut at = json;
    for key in pointer.split('/').skip(1) {
        if !at.is_object() {
            *at = Value::Object(serde_json::Map::new());
        }
        let Value::Object(object) = at else { return };
        at = object.entry(key.to_owned()).or_insert(Value::Null);
    }
    *at = value;
}

fn remove(json: &mut Value, pointer: &str) {
    let Some((parent, key)) = pointer.rsplit_once('/') else { return };
    if let Some(object) = json.pointer_mut(parent).and_then(Value::as_object_mut) {
        object.remove(key);
    }
}

/// The top-level fields that differ between `before` and `after`, as pointers.
fn changed_fields(before: &Value, after: &Value) -> Vec<String> {
    let (Some(before), Some(after)) = (before.as_object(), after.as_object()) else { return vec![String::new()] };
    let keys = before.keys().chain(after.keys()).collect::<BTreeSet<_>>();
    keys.into_iter().filter(|key| before.get(*key) != after.get(*key)).map(|key| format!("/{key}")).collect()
}

/// Writes the parts of `snapshot` at `dirty` into the settings file at
/// `path`, keeping what another instance of the app wrote to the rest.
fn write_merged(path: &std::path::Path, snapshot: &Value, dirty: &BTreeSet<String>) -> std::io::Result<()> {
    let mut json = match Settings::read(path) {
        durable::Loaded::Read(settings) if !dirty.contains("") => to_json(&settings),
        _ => snapshot.clone(),
    };
    for pointer in dirty.iter().filter(|pointer| !pointer.is_empty()) {
        match snapshot.pointer(pointer) {
            Some(value) => place(&mut json, pointer, value.clone()),
            None => remove(&mut json, pointer),
        }
    }
    json["version"] = SETTINGS_VERSION.into();
    let bytes = serde_json::to_vec_pretty(&json).map_err(std::io::Error::other)?;
    durable::write_atomic(path, &bytes)
}

enum Message {
    /// The settings now, and where they changed.
    Save(Value, Vec<String>),
    /// Write now, then answer.
    Flush(mpsc::Sender<std::io::Result<()>>),
}

/// Writes the settings on a thread of its own, once they stop changing.
struct Saver {
    sender: mpsc::Sender<Message>,
}

impl Saver {
    fn start(path: PathBuf, debounce: Duration) -> Self {
        let (sender, receiver) = mpsc::channel::<Message>();
        let spawned = std::thread::Builder::new().name("settings".into()).spawn(move || {
            let write = |(json, dirty): (Value, BTreeSet<String>)| {
                let written = write_merged(&path, &json, &dirty);
                if let Err(err) = &written {
                    tracing::error!("Could not save the settings: {err}");
                }
                written
            };
            let mut pending: Option<(Value, BTreeSet<String>)> = None;
            loop {
                let message = if pending.is_some() {
                    match receiver.recv_timeout(debounce) {
                        Ok(message) => message,
                        Err(RecvTimeoutError::Timeout) => {
                            if let Some(pending) = pending.take() {
                                let _ = write(pending);
                            }
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match receiver.recv() {
                        Ok(message) => message,
                        Err(_) => break,
                    }
                };
                match message {
                    Message::Save(json, dirty) => {
                        let mut all = pending.take().map_or_else(BTreeSet::new, |(_, dirty)| dirty);
                        all.extend(dirty);
                        pending = Some((json, all));
                    }
                    Message::Flush(done) => {
                        let written = pending.take().map_or(Ok(()), write);
                        let _ = done.send(written);
                    }
                }
            }
            if let Some(pending) = pending {
                let _ = write(pending);
            }
        });
        if let Err(err) = spawned {
            tracing::error!("Could not start saving the settings: {err}");
        }
        Self { sender }
    }

    fn save(&self, json: Value, dirty: Vec<String>) {
        let _ = self.sender.send(Message::Save(json, dirty));
    }

    fn flush(&self) -> std::io::Result<()> {
        let (done, wait) = mpsc::channel();
        if self.sender.send(Message::Flush(done)).is_ok() {
            return wait.recv().unwrap_or(Ok(()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::super::{OnStart, ThemeMode};
    use super::*;

    #[test]
    fn a_new_store_has_the_defaults() {
        let store = Store::in_memory(Settings::default());
        for def in schema::defs().iter().filter(|def| def.stored()) {
            assert_eq!(store.get(&def.id), def.default, "{}", def.id);
            assert!(store.is_default(&def.id), "{}", def.id);
        }
    }

    #[test]
    fn set_checks_and_changes_the_typed_settings() {
        let store = Store::in_memory(Settings::default());
        assert_eq!(store.set("appearance.theme", "light".into()), Ok(true));
        assert_eq!(store.set("appearance.theme", "light".into()), Ok(false), "unchanged");
        assert_eq!(store.read(|settings| settings.appearance.theme), ThemeMode::Light);
        assert!(!store.is_default("appearance.theme"));

        assert!(matches!(store.set("appearance.theme", "purple".into()), Err(SetError::Invalid { .. })));
        assert!(matches!(store.set("appearance.animations", "yes".into()), Err(SetError::Invalid { .. })));
        assert!(matches!(store.set("about.version", "2".into()), Err(SetError::NotStored(_))));
        assert!(matches!(store.set("no.such", Value::Null), Err(SetError::Unknown(_))));

        store.set("general.on_start", "default_project".into()).unwrap();
        store.set("general.default_project", "/p".into()).unwrap();
        let general = store.read(|settings| settings.general.clone());
        assert_eq!((general.on_start, general.default_project), (OnStart::DefaultProject, Some("/p".into())));
        // Empty text clears an optional setting.
        store.set("general.default_project", "  ".into()).unwrap();
        assert_eq!(store.get("general.default_project"), Value::Null);
    }

    #[test]
    fn numbers_stay_in_range_and_on_steps() {
        let store = Store::in_memory(Settings::default());
        store.set("appearance.text_scale", 40.into()).unwrap();
        assert_eq!(store.read(|settings| settings.appearance.text_scale), 100);
        store.set("appearance.text_scale", 123.4.into()).unwrap();
        assert_eq!(store.read(|settings| settings.appearance.text_scale), 120);
        store.set("appearance.text_scale", 900.into()).unwrap();
        assert_eq!(store.get("appearance.text_scale"), 150);
    }

    #[test]
    fn agent_defaults_and_shortcuts_set_and_reset() {
        let store = Store::in_memory(Settings::default());
        store.set("agent_defaults.codex.model", "gpt-5".into()).unwrap();
        store.set("agent_defaults.claude.permission_mode", "plan".into()).unwrap();
        store.set("shortcuts.new_thread", "ctrl-shift-n".into()).unwrap();
        let settings = store.settings();
        assert_eq!(settings.agent_defaults(ar_agents::AgentKind::Codex).model.as_deref(), Some("gpt-5"));
        assert_eq!(
            settings.agent_defaults(ar_agents::AgentKind::Claude).permission_mode,
            Some(ar_agents::PermissionMode::Plan)
        );
        assert_eq!(settings.shortcuts.get("new_thread").map(String::as_str), Some("ctrl-shift-n"));
        assert!(matches!(store.set("shortcuts.fixed.open_thread", "ctrl-9".into()), Err(SetError::NotStored(_))));

        assert_eq!(store.reset("shortcuts.new_thread"), Ok(true));
        assert!(store.settings().shortcuts.is_empty(), "a reset shortcut isn't kept");
        assert_eq!(store.get("shortcuts.new_thread"), Value::String(schema::secondary("n")));
        assert_eq!(store.reset("agent_defaults.codex.model"), Ok(true));
        assert_eq!(store.reset("agent_defaults.codex.model"), Ok(false));
        assert!(store.is_default("agent_defaults.codex.model"));
    }

    #[test]
    fn listeners_hear_each_change() {
        let store = Arc::new(Store::in_memory(Settings::default()));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let id = store.subscribe({
            let (heard, store) = (heard.clone(), Arc::downgrade(&store));
            move |change| {
                // A listener may read the store.
                let animations = store.upgrade().unwrap().get("appearance.animations");
                heard.lock().unwrap().push((change.clone(), animations));
            }
        });
        store.set("appearance.animations", false.into()).unwrap();
        store.set("appearance.animations", false.into()).unwrap();
        store.update(|settings| settings.projects.push("/p".into()));
        store.update(|_| {});
        store.unsubscribe(id);
        store.reset("appearance.animations").unwrap();
        let heard = heard.lock().unwrap();
        assert_eq!(
            *heard,
            [
                (Change::Setting("appearance.animations".into()), Value::Bool(false)),
                (Change::State, Value::Bool(false))
            ]
        );
        assert!(heard[1].0.touches("anything"));
    }

    #[test]
    fn changes_are_saved_once_they_settle_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/settings.json");
        let store = Store::open(path.clone(), Duration::from_millis(50));
        let count = Arc::new(AtomicUsize::new(0));
        store.subscribe({
            let count = count.clone();
            move |_| {
                count.fetch_add(1, Ordering::Relaxed);
            }
        });
        store.set("appearance.text_scale", 130.into()).unwrap();
        store.set("appearance.density", "compact".into()).unwrap();
        // Not written while changes are coming.
        assert!(!path.exists());
        std::thread::sleep(Duration::from_millis(400));
        assert!(path.exists(), "written after the pause");
        store.update(|settings| settings.setup_done = true);
        store.flush().unwrap();

        let again = Store::open(path.clone(), Duration::from_millis(50));
        assert_eq!(again.get("appearance.text_scale"), 130);
        assert_eq!(again.get("appearance.density"), "compact");
        assert!(again.read(|settings| settings.setup_done));
        assert_eq!(count.load(Ordering::Relaxed), 3);
        let json: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["version"], SETTINGS_VERSION);
    }

    #[test]
    fn two_instances_keep_each_others_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let (one, two) = (
            Store::open(path.clone(), Duration::from_millis(10)),
            Store::open(path.clone(), Duration::from_millis(10)),
        );
        one.update_file(|settings| settings.projects.push("/one".into())).unwrap();
        two.update_file(|settings| settings.projects.push("/two".into())).unwrap();
        assert_eq!(two.read(|settings| settings.projects.clone()), [PathBuf::from("/one"), PathBuf::from("/two")]);
        // A setting changed in one, written later, keeps what the other wrote.
        one.set("appearance.theme", "light".into()).unwrap();
        two.update_file(|settings| settings.main_window = Some(super::super::WindowGeometry::default())).unwrap();
        one.flush().unwrap();

        let again = Store::open(path.clone(), Duration::from_millis(10));
        let settings = again.settings();
        assert_eq!(settings.projects, [PathBuf::from("/one"), PathBuf::from("/two")]);
        assert_eq!(settings.appearance.theme, ThemeMode::Light);
        assert!(settings.main_window.is_some());
    }

    #[test]
    fn update_file_reports_errors() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the settings' folder should be.
        let blocker = dir.path().join("config");
        std::fs::write(&blocker, "").unwrap();
        let store = Store::open(blocker.join("settings.json"), Duration::from_millis(10));
        assert!(store.update_file(|settings| settings.setup_done = true).is_err());
    }

    #[test]
    fn shortcuts_refuse_taken_keys_and_bare_keys() {
        let store = Store::in_memory(Settings::default());
        let taken = store.set("shortcuts.focus_composer", schema::secondary("n").into());
        assert_eq!(
            taken,
            Err(SetError::Conflict { id: "shortcuts.focus_composer".into(), with: "shortcuts.new_thread".into() })
        );
        for bare in ["a", "enter", "backspace", "shift-x"] {
            assert!(matches!(store.set("shortcuts.new_thread", bare.into()), Err(SetError::Invalid { .. })), "{bare}");
        }
        assert_eq!(store.set("shortcuts.new_thread", "f6".into()), Ok(true));
        // The default stays allowed, though it has no modifier.
        assert!(store.set("shortcuts.stop_turn", "escape".into()).is_ok());
        // The fixed thread shortcuts can't be taken.
        assert!(matches!(
            store.swap_shortcut("shortcuts.new_thread", &schema::secondary("3")),
            Err(SetError::Conflict { .. })
        ));
    }

    #[test]
    fn swapping_gives_each_the_others_keys() {
        let store = Store::in_memory(Settings::default());
        store.swap_shortcut("shortcuts.focus_composer", &schema::secondary("n")).unwrap();
        assert_eq!(store.get("shortcuts.focus_composer"), Value::from(schema::secondary("n")));
        assert_eq!(store.get("shortcuts.new_thread"), Value::from(schema::secondary("l")));
        let effective = schema::effective_shortcuts(&store.settings().shortcuts);
        let mut keys: Vec<_> = effective.iter().filter_map(|(_, _, keys)| keys.clone()).collect();
        let count = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), count, "no two share keys");
    }

    #[test]
    fn an_old_file_opens_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"version": 1, "sidebar_width": 200, "projects": ["/p"]}"#).unwrap();
        let store = Store::open(path.clone(), Duration::from_millis(10));
        assert_eq!(store.read(|settings| settings.projects.clone()), [PathBuf::from("/p")]);
        store.set("appearance.animations", false.into()).unwrap();
        store.flush().unwrap();
        let json: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["version"], 2);
        assert!(json.get("sidebar_width").is_none());
    }
}
