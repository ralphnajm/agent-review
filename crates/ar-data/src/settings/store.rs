//! Read the current settings through the hub. Every write is one action.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use super::Settings;
use super::schema::{self, Def, Kind};
use crate::{Actor, Hub, Refused, sections};

/// What changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The setting with this id, from the settings page.
    Setting(String),
    /// Some part of the settings the app keeps for itself, such as the open repos.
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
    Storage(String),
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
            Self::Storage(err) => f.write_str(err),
            Self::Unknown(id) => write!(f, "No setting {id}"),
            Self::NotStored(id) => write!(f, "{id} can't be set"),
            Self::Invalid { id, reason } => write!(f, "{id}: {reason}"),
            Self::Conflict { id, with } => write!(f, "{id}: the keys are {with}'s"),
        }
    }
}

impl std::error::Error for SetError {}

type Listener = Arc<dyn Fn(&Change) + Send + Sync>;

pub struct Store {
    hub: Arc<Hub>,
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_listener: AtomicU64,
}

impl Store {
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub, listeners: Mutex::new(Vec::new()), next_listener: AtomicU64::new(0) }
    }

    /// An isolated hub for tests.
    pub fn in_memory(settings: Settings) -> Self {
        let store = Self::new(Arc::new(Hub::in_memory().expect("an in-memory hub opens")));
        store.try_update(|current| *current = settings).expect("settings can be stored in memory");
        store
    }

    pub fn settings(&self) -> Settings {
        self.hub.read(super::read).unwrap_or_else(|err| {
            tracing::error!("Could not read the settings: {err}");
            Settings::default()
        })
    }

    pub fn read<R>(&self, read: impl FnOnce(&Settings) -> R) -> R {
        read(&self.settings())
    }

    pub fn get(&self, id: &str) -> Value {
        let Some(def) = schema::def(id) else { return Value::Null };
        setting(&to_json(&self.settings()), def)
    }

    pub fn is_default(&self, id: &str) -> bool {
        schema::def(id).is_none_or(|def| self.get(id) == def.default)
    }

    pub fn set(&self, id: &str, value: Value) -> Result<bool, SetError> {
        self.set_as(&Actor::Operator, id, value)
    }

    /// Sets the setting `id` as `actor` (the user, or an agent or bot through a tool).
    pub fn set_as(&self, actor: &Actor, id: &str, value: Value) -> Result<bool, SetError> {
        let def = schema::def(id).ok_or_else(|| SetError::Unknown(id.to_owned()))?;
        let value = check(def, value)?;
        self.edit_setting(actor, def, "settings.set", |settings, json| {
            if let (Some(shortcut), Some(keys)) = (id.strip_prefix("shortcuts."), value.as_str())
                && let Some(with) = schema::shortcut_with(&settings.shortcuts, shortcut, keys)
            {
                return Err(SetError::Conflict { id: id.into(), with: format!("shortcuts.{with}") });
            }
            place(json, &def.pointer(), value);
            Ok(())
        })
    }

    /// Exchanges the keys of two shortcuts in one commit.
    pub fn swap_shortcut(&self, id: &str, keys: &str) -> Result<(), SetError> {
        let def = schema::def(id).ok_or_else(|| SetError::Unknown(id.to_owned()))?;
        let shortcut = id.strip_prefix("shortcuts.").ok_or_else(|| SetError::NotStored(id.to_owned()))?;
        let keys = check(def, Value::from(keys))?;
        let mut swapped = None;
        self.edit_setting(&Actor::Operator, def, "settings.swap_shortcut", |settings, json| {
            if let Some(other) = schema::shortcut_with(&settings.shortcuts, shortcut, keys.as_str().unwrap_or_default())
            {
                let other_id = format!("shortcuts.{other}");
                let Some(other_def) = schema::def(&other_id).filter(|other| other.stored()) else {
                    return Err(SetError::Conflict { id: id.into(), with: other_id });
                };
                let mine = schema::effective_shortcuts(&settings.shortcuts)
                    .into_iter()
                    .find(|(each, _, _)| *each == shortcut)
                    .and_then(|(_, _, keys)| keys);
                if let Some(mine) = mine {
                    place(json, &other_def.pointer(), Value::from(mine));
                } else {
                    remove(json, &other_def.pointer());
                }
                swapped = Some(other_id);
            }
            place(json, &def.pointer(), keys);
            Ok(())
        })?;
        if let Some(swapped) = swapped {
            self.notify(&Change::Setting(swapped));
        }
        Ok(())
    }

    pub fn reset(&self, id: &str) -> Result<bool, SetError> {
        let def = schema::def(id).ok_or_else(|| SetError::Unknown(id.to_owned()))?;
        if !def.stored() {
            return Err(SetError::NotStored(id.to_owned()));
        }
        self.edit_setting(&Actor::Operator, def, "settings.reset", |_, json| {
            if id.starts_with("shortcuts.") {
                // An unset shortcut follows the app's default.
                remove(json, &def.pointer());
            } else {
                place(json, &def.pointer(), def.default.clone());
            }
            Ok(())
        })
    }

    fn edit_setting(
        &self,
        actor: &Actor,
        def: &Def,
        action: &'static str,
        edit: impl FnOnce(&Settings, &mut Value) -> Result<(), SetError>,
    ) -> Result<bool, SetError> {
        let mut refused = None;
        let result = sections::edit(&self.hub, actor, action, |settings: &mut Settings| {
            let mut json = to_json(settings);
            let result = edit(settings, &mut json).and_then(|()| {
                *settings = serde_json::from_value(json)
                    .map_err(|err| SetError::Invalid { id: def.id.clone(), reason: err.to_string() })?;
                Ok(())
            });
            result.map_err(|err| {
                let why = Refused::Invalid(err.to_string());
                refused = Some(err);
                why
            })
        });
        let changed = result.map_err(|err| refused.unwrap_or_else(|| SetError::Storage(err.to_string())))?;
        if changed {
            self.notify(&Change::Setting(def.id.clone()));
        }
        Ok(changed)
    }

    /// Changes the settings, starting with what is committed by all instances.
    pub fn update(&self, change: impl FnOnce(&mut Settings)) {
        if let Err(err) = self.try_update(change) {
            tracing::error!("Could not save the settings: {err}");
        }
    }

    /// Changes the settings and reports any error committing them.
    pub fn try_update(&self, change: impl FnOnce(&mut Settings)) -> std::io::Result<()> {
        let changed = sections::edit(&self.hub, &Actor::App, "settings.update", |settings| {
            change(settings);
            Ok(())
        })
        .map_err(std::io::Error::other)?;
        if changed {
            self.notify(&Change::State);
        }
        Ok(())
    }

    fn notify(&self, change: &Change) {
        let listeners: Vec<Listener> = self.listeners().iter().map(|(_, listener)| listener.clone()).collect();
        for listener in listeners {
            listener(change);
        }
    }

    fn listeners(&self) -> MutexGuard<'_, Vec<(u64, Listener)>> {
        self.listeners.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Calls `listener` on this store's commits until unsubscribed.
    pub fn subscribe(&self, listener: impl Fn(&Change) + Send + Sync + 'static) -> u64 {
        let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
        self.listeners().push((id, Arc::new(listener)));
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.listeners().retain(|(listener, _)| *listener != id);
    }
}

/// Which settings changed between two snapshots read by a live query.
pub fn changes(was: &Settings, now: &Settings) -> Vec<Change> {
    let (before, after) = (to_json(was), to_json(now));
    schema::defs()
        .iter()
        .filter(|def| match &def.kind {
            // The enabled agents are one list, so a switch changes with it.
            Kind::AgentSwitch(kind) => was.agent_enabled(*kind) != now.agent_enabled(*kind),
            _ => def.stored() && setting(&before, def) != setting(&after, def),
        })
        .map(|def| Change::Setting(def.id.clone()))
        .collect()
}

fn setting(json: &Value, def: &Def) -> Value {
    json.pointer(&def.pointer()).cloned().unwrap_or_else(|| def.default.clone())
}

fn to_json(settings: &Settings) -> Value {
    serde_json::to_value(settings).unwrap_or_default()
}

/// `value`, if it fits the setting `def`, as the settings file keeps it.
///
/// # Errors
/// [`SetError::NotStored`] for a setting that isn't kept (a secret too), [`SetError::Invalid`] for a value that doesn't fit.
pub fn validate(def: &Def, value: Value) -> Result<Value, SetError> {
    check(def, value)
}

fn check(def: &Def, value: Value) -> Result<Value, SetError> {
    let invalid = |reason: &str| Err(SetError::Invalid { id: def.id.clone(), reason: reason.to_owned() });
    let optional_text = |value: Value| match value {
        Value::String(text) if text.trim().is_empty() => Ok(Value::Null),
        Value::String(_) | Value::Null => Ok(value),
        _ => invalid("expected text or nothing"),
    };
    match &def.kind {
        Kind::Action { .. }
        | Kind::Info
        | Kind::AgentSwitch(_)
        | Kind::Secret { .. }
        | Kind::Integration(_)
        | Kind::Shortcut { rebindable: false } => Err(SetError::NotStored(def.id.clone())),
        Kind::Toggle if value.is_boolean() => Ok(value),
        Kind::Toggle => invalid("expected on or off"),
        Kind::Choice(options) if options.iter().any(|option| option.value == value) => Ok(value),
        Kind::Choice(_) => invalid("not one of the options"),
        Kind::Pick(_) | Kind::Path { .. } => optional_text(value),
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::{OnStart, ThemeMode, WindowGeometry};
    use super::*;

    #[test]
    fn turning_an_agent_off_is_a_change() {
        let on =
            Settings { agents: vec![ar_agents::AgentKind::Claude, ar_agents::AgentKind::Codex], ..Settings::default() };
        let mut off = on.clone();
        off.agents.retain(|agent| *agent != ar_agents::AgentKind::Claude);
        assert_eq!(changes(&on, &off), [Change::Setting("agents.claude.enabled".to_owned())]);
        assert_eq!(changes(&off, &off), []);
    }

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

        store.set("general.on_start", "default_repo".into()).unwrap();
        store.set("general.default_repo", "/p".into()).unwrap();
        let general = store.read(|settings| settings.general.clone());
        assert_eq!((general.on_start, general.default_repo), (OnStart::DefaultRepo, Some("/p".into())));
        // Empty text clears an optional setting.
        store.set("general.default_repo", "  ".into()).unwrap();
        assert_eq!(store.get("general.default_repo"), Value::Null);
    }

    #[test]
    fn agents_and_bots_set_settings_but_connectors_cannot() {
        let store = Store::in_memory(Settings::default());
        let agent = Actor::Agent { thread: "t1".into() };
        let bot = Actor::Bot { id: "hubie".into() };
        assert_eq!(store.set_as(&agent, "appearance.theme", "light".into()), Ok(true));
        assert_eq!(store.set_as(&bot, "appearance.theme", "dark".into()), Ok(true));
        assert!(matches!(store.set_as(&agent, "appearance.theme", "purple".into()), Err(SetError::Invalid { .. })));
        // A secret is never stored through the settings.
        assert!(matches!(store.set_as(&agent, "voice.openai_key", "sk-1".into()), Err(SetError::NotStored(_))));
        let connector = Actor::Connector { name: "linear".into() };
        assert!(store.set_as(&connector, "appearance.theme", "light".into()).is_err());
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
    fn agent_command_and_shortcuts_set_and_reset() {
        let store = Store::in_memory(Settings::default());
        store.set("agent_defaults.codex.path", "/custom-codex".into()).unwrap();
        store.set("permission_mode", "full_access".into()).unwrap();
        store.set("shortcuts.new_thread", "ctrl-shift-n".into()).unwrap();
        let settings = store.settings();
        assert_eq!(settings.permission_mode, ar_agents::PermissionMode::FullAccess);
        assert_eq!(settings.agent_defaults(ar_agents::AgentKind::Codex).path, Some("/custom-codex".into()));
        assert_eq!(settings.shortcuts.get("new_thread").map(String::as_str), Some("ctrl-shift-n"));
        assert!(matches!(store.set("shortcuts.fixed.open_thread", "ctrl-9".into()), Err(SetError::NotStored(_))));

        assert_eq!(store.reset("shortcuts.new_thread"), Ok(true));
        assert!(store.settings().shortcuts.is_empty(), "a reset shortcut isn't kept");
        assert_eq!(store.get("shortcuts.new_thread"), Value::String(schema::secondary("n")));
        assert_eq!(store.reset("agent_defaults.codex.path"), Ok(true));
        assert_eq!(store.reset("agent_defaults.codex.path"), Ok(false));
        assert!(store.is_default("agent_defaults.codex.path"));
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
        store.update(|settings| settings.repos.push("/p".into()));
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
    fn two_instances_keep_each_others_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let one = Store::new(Arc::new(Hub::open(&path).unwrap()));
        let two = Store::new(Arc::new(Hub::open(&path).unwrap()));
        one.try_update(|settings| settings.repos.push("/one".into())).unwrap();
        two.try_update(|settings| settings.repos.push("/two".into())).unwrap();
        assert_eq!(one.settings().repos, [PathBuf::from("/one"), PathBuf::from("/two")]);

        let commits = one.hub.subscribe();
        one.set("appearance.theme", "light".into()).unwrap();
        let changed = commits.try_recv().unwrap();
        assert_eq!(changed.changes.len(), 1);
        assert!(changed.touches(super::super::KIND));
        assert_eq!(changed.changes[0].id, "appearance");
        assert_eq!(two.settings().appearance.theme, ThemeMode::Light);
        two.try_update(|settings| settings.main_window = Some(WindowGeometry::default())).unwrap();
        assert!(one.settings().main_window.is_some());

        one.reset("appearance.theme").unwrap();
        assert_eq!(two.settings().appearance.theme, ThemeMode::Dark);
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
}
