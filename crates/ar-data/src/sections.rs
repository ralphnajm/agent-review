//! Settings and UI snapshots, stored one row per top-level group or area.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::marker::PhantomData;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::{Action, Actor, Entity, Error, Hub, Reader, Refused, Tx};

pub(crate) trait Snapshot: Serialize + DeserializeOwned {
    const KIND: &'static str;

    /// Brings rows an earlier version wrote to this one's shape, before
    /// they're read. The next edit writes back the rows it changed.
    fn upgrade(_fields: &mut Map<String, Value>) {}
}

#[derive(Serialize, Deserialize)]
#[serde(bound = "")]
struct Section<S> {
    key: String,
    value: Value,
    #[serde(skip)]
    snapshot: PhantomData<S>,
}

impl<S: Snapshot> Entity for Section<S> {
    const KIND: &'static str = S::KIND;

    fn id(&self) -> String {
        self.key.clone()
    }
}

fn object(value: Value) -> Result<Map<String, Value>, Error> {
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(Error::Corrupt("expected a snapshot object".into())),
    }
}

// By value, to pass to `map_err`.
#[allow(clippy::needless_pass_by_value)]
fn json_error(err: serde_json::Error) -> Error {
    Error::Corrupt(err.to_string())
}

fn encode<S: Snapshot>(snapshot: &S) -> Result<Map<String, Value>, Error> {
    let mut fields = object(serde_json::to_value(snapshot).map_err(json_error)?)?;
    // The hub schema versions its data. This version belongs to the old file.
    fields.remove("version");
    Ok(fields)
}

/// The rows as they're stored, before [`Snapshot::upgrade`].
fn rows<S: Snapshot>(reader: &Reader<'_>) -> Result<Map<String, Value>, Error> {
    Ok(reader.all::<Section<S>>()?.into_iter().map(|section| (section.key, section.value)).collect())
}

fn upgraded<S: Snapshot>(mut fields: Map<String, Value>) -> Result<S, Error> {
    S::upgrade(&mut fields);
    serde_json::from_value(Value::Object(fields)).map_err(json_error)
}

pub(crate) fn read<S: Snapshot>(reader: &Reader<'_>) -> Result<S, Error> {
    upgraded(rows::<S>(reader)?)
}

pub(crate) fn put<S: Snapshot>(tx: &mut Tx<'_>, key: String, value: Value) {
    tx.put(&Section { key, value, snapshot: PhantomData::<S> });
}

/// Writes rows as an earlier version left them, for tests of upgrades.
#[cfg(test)]
pub(crate) fn put_rows<S: Snapshot>(hub: &Hub, rows: Map<String, Value>) {
    struct PutRows<S>(Map<String, Value>, PhantomData<S>);

    impl<S: Snapshot> Action for PutRows<S> {
        fn name(&self) -> &'static str {
            "test.put_rows"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for (key, value) in &self.0 {
                put::<S>(tx, key.clone(), value.clone());
            }
            Ok(())
        }
    }

    hub.apply(&Actor::App, &PutRows::<S>(rows, PhantomData)).expect("the rows are written");
}

pub(crate) fn import<S: Snapshot>(tx: &mut Tx<'_>, snapshot: &S) -> Result<(), Error> {
    for (key, value) in encode(snapshot)? {
        if tx.read().get::<Section<S>>(&key)?.is_none() {
            put::<S>(tx, key, value);
        }
    }
    Ok(())
}

/// Run a typed edit against the latest snapshot inside the write transaction.
pub(crate) fn edit<S>(
    hub: &Hub,
    actor: &Actor,
    name: &'static str,
    change: impl FnOnce(&mut S) -> Result<(), Refused>,
) -> Result<bool, Error>
where
    S: Snapshot,
{
    struct Edit<S, F> {
        name: &'static str,
        change: RefCell<Option<F>>,
        snapshot: PhantomData<S>,
    }

    impl<S: Snapshot, F: FnOnce(&mut S) -> Result<(), Refused>> Action for Edit<S, F> {
        fn name(&self) -> &'static str {
            self.name
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            // Agents and bots change settings through the app's tools, which check each value first.
            if !matches!(tx.actor, Actor::App | Actor::Operator | Actor::Agent { .. } | Actor::Bot { .. }) {
                return Err(Refused::NotAllowed(format!(
                    "{} can only be changed by the app, the operator, an agent or a bot",
                    S::KIND
                )));
            }
            let stored = rows::<S>(&tx.read()).map_err(refuse)?;
            let mut snapshot: S = upgraded(stored.clone()).map_err(refuse)?;
            let before = encode(&snapshot).map_err(refuse)?;
            let change = self.change.take().ok_or_else(|| Refused::Invalid("edit already applied".into()))?;
            change(&mut snapshot)?;
            let after = encode(&snapshot).map_err(refuse)?;
            for key in before.keys().filter(|key| !after.contains_key(*key)) {
                // Explicit null also keeps an older file's value from being imported over a reset.
                put::<S>(tx, key.clone(), Value::Null);
            }
            for (key, value) in after {
                // Rows an upgrade changed are written too, so they're read the same way after.
                let rewritten = stored.get(&key).is_some_and(|row| !row.is_null() && *row != value);
                if before.get(&key) != Some(&value) || rewritten {
                    put::<S>(tx, key, value);
                }
            }
            Ok(())
        }
    }

    let action = Edit { name, change: RefCell::new(Some(change)), snapshot: PhantomData };
    Ok(!hub.apply(actor, &action)?.changes.changes.is_empty())
}

// By value, to pass to `map_err`.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn refuse(err: Error) -> Refused {
    Refused::Invalid(err.to_string())
}

/// Apply only keys that differ, keeping changes another instance made elsewhere.
pub(crate) fn merge<S: Snapshot>(current: &mut S, before: &S, after: &S) -> Result<(), Refused> {
    let mut fields = encode(current).map_err(refuse)?;
    merge_fields(&mut fields, &encode(before).map_err(refuse)?, &encode(after).map_err(refuse)?);
    *current = serde_json::from_value(Value::Object(fields)).map_err(json_error).map_err(refuse)?;
    Ok(())
}

fn merge_fields(current: &mut Map<String, Value>, before: &Map<String, Value>, after: &Map<String, Value>) {
    let keys: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    for key in keys {
        let (old, new) = (before.get(key), after.get(key));
        if old == new {
            continue;
        }
        match (current.get_mut(key), old, new) {
            (Some(Value::Object(current)), Some(Value::Object(old)), Some(Value::Object(new))) => {
                merge_fields(current, old, new);
            }
            (_, _, Some(new)) => {
                current.insert(key.clone(), new.clone());
            }
            (_, _, None) => {
                current.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::settings::Settings;

    /// Writes a settings row as an earlier version left it.
    struct PutRow(&'static str, Value);

    impl Action for PutRow {
        fn name(&self) -> &'static str {
            "test.put"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            put::<Settings>(tx, self.0.into(), self.1.clone());
            Ok(())
        }
    }

    #[test]
    fn rows_of_removed_settings_are_ignored() {
        let hub = Hub::in_memory().unwrap();
        // The board columns setting, since removed, with columns hidden.
        let columns = json!({"columns": {"backlog": false, "done": false}});
        hub.apply(&Actor::App, &PutRow("tasks", columns)).unwrap();
        // The repos' defaults for new threads, since removed.
        let repos = json!({"/home/user/work/app": {"agent": "codex", "worktree": true}});
        hub.apply(&Actor::App, &PutRow("project_defaults", repos)).unwrap();
        // The global defaults for new bots, since removed.
        let bots = json!({"agent": "codex", "model": "legacy", "max_workers": 1});
        hub.apply(&Actor::App, &PutRow("bots", bots)).unwrap();
        // The review defaults, since removed.
        hub.apply(&Actor::App, &PutRow("reviews", json!({"open_first_file": false}))).unwrap();
        assert_eq!(hub.read(read::<Settings>).unwrap(), Settings::default());
        // Editing the settings still works beside it.
        let edited = edit(&hub, &Actor::App, "settings.update", |settings: &mut Settings| {
            settings.setup_done = true;
            Ok(())
        });
        assert!(edited.unwrap());
        assert!(hub.read(read::<Settings>).unwrap().setup_done);
    }
}
