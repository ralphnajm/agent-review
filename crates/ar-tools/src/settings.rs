//! MCP tools for the app's settings: the same list the Settings page shows, read and changed by id.
//!
//! A value is checked as the page checks it (`ar_data::settings::store::validate`), and a secret
//! (an API key) is never read or set here: it has no value in any answer and no way in.

use ar_data::Actor;
use ar_data::settings::schema::{self, Def, Kind, Source};
use ar_data::settings::store::{SetError, Store};
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "tool", content = "arguments", rename_all = "snake_case")]
pub enum Call {
    SettingsGet { id: Option<String>, search: Option<String> },
    SettingsSet { id: String, value: Value },
}

pub const NAMES: &[&str] = &["settings_get", "settings_set"];

pub fn parse(tool: &str, arguments: &Value) -> serde_json::Result<Call> {
    serde_json::from_value(json!({"tool": tool, "arguments": arguments}))
}

/// What the app knows of the options of the settings that pick one (`Kind::Pick`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// The folders of the open repos.
    pub repos: Vec<String>,
    /// The names of the themes in the themes folder.
    pub themes: Vec<String>,
}

/// A change that was made: what to tell the caller, and what to call it to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub text: String,
    /// `Appearance › Theme`, for "Hubie changed Appearance › Theme"; `None` when nothing changed.
    pub what: Option<String>,
}

fn kind_name(kind: &Kind) -> &'static str {
    match kind {
        Kind::Toggle => "toggle",
        Kind::Choice(_) => "choice",
        Kind::Pick(_) => "pick",
        Kind::Number { .. } => "number",
        Kind::Path { .. } => "path",
        Kind::List => "list",
        Kind::Shortcut { .. } => "shortcut",
        Kind::Action { .. } => "action",
        Kind::Info => "info",
        Kind::Secret { .. } => "secret",
        Kind::Integration(_) => "integration",
        Kind::AgentSwitch(_) => "agent_switch",
    }
}

/// Settings tools read but never change: what agents are allowed to do.
const USER_ONLY: &[&str] = &["permission_mode"];

fn settable(def: &Def) -> bool {
    def.stored() && !USER_ONLY.contains(&def.id.as_str())
}

fn is_secret(def: &Def) -> bool {
    matches!(def.kind, Kind::Secret { .. })
}

/// The setting `def` as an answer says it. A secret has no value and no default in it.
fn entry(store: &Store, options: &Options, def: &Def) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), def.id.clone().into());
    out.insert("tab".into(), def.tab.label().into());
    if let Some(group) = &def.group {
        out.insert("group".into(), group.clone().into());
    }
    out.insert("label".into(), def.label.clone().into());
    if !def.description.is_empty() {
        out.insert("description".into(), def.description.clone().into());
    }
    out.insert("kind".into(), kind_name(&def.kind).into());
    out.insert("settable".into(), settable(def).into());
    match &def.kind {
        // Never a value or a default for a key; the user enters it in Settings.
        Kind::Secret { .. } => {
            out.insert(
                "note".into(),
                "A key: only the user enters it, in Settings. It can't be read or set here.".into(),
            );
            return Value::Object(out);
        }
        Kind::Integration(key) => {
            out.insert(
                "note".into(),
                format!("Read and change it with integration_get and integration_update ({key}).").into(),
            );
            return Value::Object(out);
        }
        // What the app works out, or does: nothing to read or set.
        Kind::Info | Kind::Action { .. } => return Value::Object(out),
        Kind::AgentSwitch(kind) => {
            out.insert("value".into(), store.read(|settings| settings.agent_enabled(*kind)).into());
            return Value::Object(out);
        }
        Kind::Choice(choices) => {
            let values: Vec<Value> =
                choices.iter().map(|choice| json!({"value": choice.value, "label": choice.label})).collect();
            out.insert("choices".into(), values.into());
        }
        Kind::Pick(source) => {
            let found = match source {
                Source::Repos => &options.repos,
                Source::Themes => &options.themes,
            };
            out.insert("choices".into(), found.clone().into());
        }
        Kind::Number { min, max, step, unit } => {
            out.insert("min".into(), (*min).into());
            out.insert("max".into(), (*max).into());
            out.insert("step".into(), (*step).into());
            if !unit.is_empty() {
                out.insert("unit".into(), (*unit).into());
            }
        }
        _ => {}
    }
    out.insert("value".into(), store.get(&def.id));
    out.insert("default".into(), def.default.clone());
    if settable(def) {
        out.insert("allowed".into(), def.allowed().into());
    }
    Value::Object(out)
}

/// The settings as JSON: one by `id`, or those that have every word of `search`, or all.
pub fn get(store: &Store, options: &Options, id: Option<&str>, search: Option<&str>) -> Result<String, String> {
    let listed: Vec<&Def> = match (id.map(str::trim).filter(|id| !id.is_empty()), search.map(str::trim)) {
        (Some(id), _) => {
            let def = schema::def(id).ok_or_else(|| unknown(id))?;
            return Ok(pretty(&entry(store, options, def)));
        }
        (None, Some(search)) if !search.is_empty() => schema::search(search),
        (None, _) => schema::defs().iter().collect(),
    };
    if listed.is_empty() {
        return Ok("No settings match.".to_owned());
    }
    let list: Vec<Value> = listed.into_iter().map(|def| entry(store, options, def)).collect();
    Ok(pretty(&Value::Array(list)))
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn unknown(id: &str) -> String {
    let near: Vec<&str> = schema::defs()
        .iter()
        .filter(|def| def.id.contains(id) || id.contains(&def.id))
        .map(|def| def.id.as_str())
        .take(5)
        .collect();
    if near.is_empty() {
        format!("No setting {id}: settings_get lists them, and search finds one by words")
    } else {
        format!("No setting {id}: did you mean {}?", near.join(", "))
    }
}

/// `value` read the way its setting keeps it: a number or a switch said as text is what it says.
fn coerced(def: &Def, value: Value) -> Value {
    match (&def.kind, &value) {
        (Kind::Toggle, Value::String(text)) => match text.trim().to_lowercase().as_str() {
            "true" | "on" | "yes" => Value::Bool(true),
            "false" | "off" | "no" => Value::Bool(false),
            _ => value,
        },
        (Kind::Number { .. }, Value::String(text)) => text.trim().parse::<f64>().map_or(value, Value::from),
        (Kind::List, Value::String(text)) => {
            Value::Array(text.lines().map(|line| Value::from(line.to_owned())).collect())
        }
        _ => value,
    }
}

fn say(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

/// Sets the setting `id` to `value` as `actor`.
///
/// # Errors
/// What's wrong with the id or the value, with what the setting allows; and that a secret can't be set.
pub fn set(store: &Store, actor: &Actor, id: &str, value: Value) -> Result<Changed, String> {
    let id = id.trim();
    let def = schema::def(id).ok_or_else(|| unknown(id))?;
    // Before the value is looked at: a key is never taken, nor repeated in the error.
    if is_secret(def) {
        return Err(format!(
            "{} can't be set through tools: the user enters it in Settings › {}",
            def.label,
            def.tab.label()
        ));
    }
    // What an agent may do is the user's call, never an agent's own.
    if USER_ONLY.contains(&def.id.as_str()) {
        return Err(format!("{} is the user's to change, in Settings › {}", def.label, def.tab.label()));
    }
    let wrong = |reason: String| format!("{reason}. {} (`{}`) takes {}", def.label, def.id, def.allowed());
    if !settable(def) {
        return Err(wrong(format!("{} can't be set", def.label)));
    }
    let value = coerced(def, value);
    let old = store.get(id);
    match store.set_as(actor, id, value) {
        Ok(changed) => {
            let now = store.get(id);
            let what = format!("{} › {}", def.tab.label(), def.label);
            Ok(if changed {
                Changed { text: format!("Changed {what}: {} → {}", say(&old), say(&now)), what: Some(what) }
            } else {
                Changed { text: format!("{what} is already {}", say(&now)), what: None }
            })
        }
        Err(SetError::Invalid { reason, .. }) => Err(wrong(reason)),
        Err(SetError::NotStored(_)) => Err(wrong(format!("{} can't be set", def.label))),
        Err(err) => Err(err.to_string()),
    }
}

pub fn definitions() -> Vec<Value> {
    let get_description = "Reads the app's settings, the ones the Settings page shows. With no arguments, lists every setting: id, tab, label, description, kind, current value, default and what it allows (choices, or a number's range). Give `id` for one, or `search` (words, as the Settings search takes them) to find some. Keys (such as an API key) have no value here, and integrations are read with integration_get.";
    let set_description = "Changes one setting, checked exactly as the Settings page checks it, and returns the old and new value; an invalid value is refused with what the setting allows. The user sees a note that you changed it. Keys (such as an API key) and the permission mode can't be set: the user changes them in Settings.";
    let list = [
        (
            "settings_get",
            get_description,
            json!({
                "id": {"type": "string", "description": "A setting's id, such as appearance.theme (from the list)."},
                "search": {"type": "string", "description": "Words to find in the settings' labels, descriptions, groups and tabs; every word must be there."},
            }),
            true,
        ),
        (
            "settings_set",
            set_description,
            json!({
                "id": {"type": "string", "description": "The setting's id, such as appearance.theme."},
                "value": {"description": "The new value, as settings_get shows its kind: true or false, one of its choices, a number, text or a list of text; null (or empty text) clears a path or a pick."},
            }),
            false,
        ),
    ];
    list.into_iter()
        .map(|(name, description, properties, read_only)| {
            let required: &[&str] = if name == "settings_set" { &["id", "value"] } else { &[] };
            json!({
                "name": name,
                "description": description,
                "inputSchema": {"type": "object", "properties": properties, "required": required},
                "annotations": {"readOnlyHint": read_only},
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ar_data::settings::Settings;

    use super::*;

    fn agent() -> Actor {
        Actor::Agent { thread: "t1".into() }
    }

    fn one(store: &Store, id: &str) -> Value {
        serde_json::from_str(&get(store, &Options::default(), Some(id), None).unwrap()).unwrap()
    }

    #[test]
    fn the_list_has_every_setting_with_its_value_and_what_it_allows() {
        let store = Store::in_memory(Settings::default());
        let all: Vec<Value> = serde_json::from_str(&get(&store, &Options::default(), None, None).unwrap()).unwrap();
        assert_eq!(all.len(), schema::defs().len());
        let theme = one(&store, "appearance.theme");
        assert_eq!(theme["kind"], "choice");
        assert_eq!(theme["value"], "dark");
        assert_eq!(theme["settable"], true);
        assert_eq!(theme["choices"][1], json!({"value": "light", "label": "Light"}));
        let size = one(&store, "appearance.text_scale");
        assert_eq!(
            (size["min"].as_f64(), size["max"].as_f64(), size["step"].as_f64()),
            (Some(100.), Some(150.), Some(10.))
        );
        // What the app works out has no value to read.
        let version = one(&store, "about.version");
        assert_eq!((version["kind"].clone(), version["settable"].clone()), ("info".into(), false.into()));
        assert!(version.get("value").is_none());
        assert_eq!(one(&store, "integrations.linear")["kind"], "integration");
    }

    #[test]
    fn pick_settings_list_what_the_app_found() {
        let store = Store::in_memory(Settings::default());
        let options = Options { repos: vec!["/work/a".into()], themes: vec!["Ocean".into()] };
        let one = |id| serde_json::from_str::<Value>(&get(&store, &options, Some(id), None).unwrap()).unwrap();
        assert_eq!(one("general.default_repo")["choices"], json!(["/work/a"]));
        assert_eq!(one("theme")["choices"], json!(["Ocean"]));
    }

    #[test]
    fn search_takes_every_word_as_the_page_does() {
        let store = Store::in_memory(Settings::default());
        let found = |query: &str| get(&store, &Options::default(), None, Some(query)).unwrap();
        let list: Vec<Value> = serde_json::from_str(&found("room around")).unwrap();
        assert_eq!(list.iter().map(|entry| entry["id"].as_str().unwrap()).collect::<Vec<_>>(), ["appearance.density"]);
        assert_eq!(found("no such words anywhere"), "No settings match.");
        assert!(
            get(&store, &Options::default(), Some("appearance.themes"), None).unwrap_err().contains("appearance.theme")
        );
    }

    #[test]
    fn the_permission_mode_is_the_users() {
        let store = Store::in_memory(Settings::default());
        assert_eq!(one(&store, "permission_mode")["settable"], false);
        let err = set(&store, &agent(), "permission_mode", "full_access".into()).unwrap_err();
        assert!(err.contains("the user's to change"), "{err}");
        assert_ne!(store.get("permission_mode"), Value::from("full_access"));
    }

    #[test]
    fn a_secret_has_no_value_and_cannot_be_set() {
        let store = Store::in_memory(Settings::default());
        let key = one(&store, "voice.openai_key");
        assert_eq!(key["kind"], "secret");
        assert_eq!(key["settable"], false);
        assert!(key.get("value").is_none() && key.get("default").is_none());
        let seed = "sk-secret-seed-123";
        let err = set(&store, &agent(), "voice.openai_key", seed.into()).unwrap_err();
        assert!(err.contains("can't be set through tools") && err.contains("Settings"), "{err}");
        assert!(!err.contains(seed));
        // The listing as a whole, searched or not, never has one.
        for listing in [
            get(&store, &Options::default(), None, None).unwrap(),
            get(&store, &Options::default(), None, Some("openai")).unwrap(),
        ] {
            assert!(!listing.contains(seed));
        }
        assert!(Store::in_memory(Settings::default()).get("voice.openai_key").is_null());
    }

    #[test]
    fn a_value_is_checked_by_its_kind_and_the_error_says_what_is_allowed() {
        let store = Store::in_memory(Settings::default());
        let bad = |id: &str, value: Value| set(&store, &agent(), id, value).unwrap_err();
        let err = bad("appearance.theme", "purple".into());
        assert!(err.contains("appearance.theme") && err.contains(r#"one of "dark", "light", "system""#), "{err}");
        assert!(bad("appearance.animations", "maybe".into()).contains("true or false"));
        assert!(bad("appearance.text_scale", "wide".into()).contains("a number from 100 to 150 %, in steps of 10"));
        assert!(bad("shortcuts.new_thread", "a".into()).contains("modifier"));
        assert!(bad("shortcuts.fixed.open_thread", "ctrl-9".into()).contains("can't be set"));
        assert!(bad("about.version", "2".into()).contains("can't be set"));
        assert!(bad("agents.claude.enabled", false.into()).contains("can't be set"));
        assert!(bad("no.such", Value::Null).contains("No setting no.such"));
        assert!(bad("shortcuts.focus_composer", schema::secondary("n").into()).contains("shortcuts.new_thread"));
    }

    #[test]
    fn a_valid_change_says_what_it_was_and_is_as_the_agent() {
        let store = Store::in_memory(Settings::default());
        let done = set(&store, &agent(), "appearance.density", "compact".into()).unwrap();
        assert_eq!(done.text, "Changed Appearance › Density: comfortable → compact");
        assert_eq!(done.what.as_deref(), Some("Appearance › Density"));
        assert_eq!(store.get("appearance.density"), "compact");
        let again = set(&store, &agent(), "appearance.density", "compact".into()).unwrap();
        assert_eq!((again.text.as_str(), again.what), ("Appearance › Density is already compact", None));
        // Numbers snap to their steps, and what's said as text is read as what it says.
        assert_eq!(
            set(&store, &agent(), "appearance.text_scale", "124".into()).unwrap().text,
            "Changed Appearance › Text size: 100 → 120"
        );
        set(&store, &agent(), "appearance.animations", "off".into()).unwrap();
        assert_eq!(store.get("appearance.animations"), false);
        set(&store, &Actor::Bot { id: "hubie".into() }, "general.default_repo", "/work/a".into()).unwrap();
        assert_eq!(store.get("general.default_repo"), "/work/a");
        set(&store, &agent(), "general.default_repo", Value::Null).unwrap();
        assert_eq!(store.get("general.default_repo"), Value::Null);
    }

    #[test]
    fn the_tools_are_read_and_set() {
        assert_eq!(
            parse("settings_set", &json!({"id": "x", "value": 1})).unwrap(),
            Call::SettingsSet { id: "x".into(), value: json!(1) }
        );
        assert_eq!(parse("settings_get", &json!({})).unwrap(), Call::SettingsGet { id: None, search: None });
        let names: Vec<_> = definitions().iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(names, NAMES);
    }
}
