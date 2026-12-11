//! A person's ids in other trackers (`external`: source to id) become their
//! `accounts` on hosts. Nothing set `external`, so this matches no row today; it's
//! here so none is left behind. A source that isn't a known host is dropped.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::people::Person;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const SCRIPT: Script = Script { name: "2026_12_11_person_external_as_accounts", run };

const OLD: &str = "json_type(body, '$.external') = 'object' AND json_extract(body, '$.external') <> '{}'";

/// A person's row as it is, so its other fields survive.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct RawPerson(Value);

impl Entity for RawPerson {
    const KIND: &'static str = Person::KIND;

    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| read.count_where::<RawPerson>(OLD, &[]))?;
    if count > 0 {
        run.apply(&ExternalAsAccounts)?;
    }
    Ok(count)
}

struct ExternalAsAccounts;

impl Action for ExternalAsAccounts {
    fn name(&self) -> &'static str {
        "person.external_as_accounts"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let old = tx.read().filter::<RawPerson>(OLD, &[]).map_err(|err| Refused::Invalid(err.to_string()))?;
        for mut person in old {
            let Some(object) = person.0.as_object_mut() else { continue };
            let external = object.remove("external").unwrap_or_default();
            let mut accounts = object.get("accounts").and_then(Value::as_object).cloned().unwrap_or_default();
            for (source, id) in external.as_object().into_iter().flatten() {
                if matches!(source.as_str(), "linear" | "github")
                    && let Some(id) = id.as_str()
                {
                    accounts.entry(source.clone()).or_insert_with(|| json!({"id": id}));
                }
            }
            if !accounts.is_empty() {
                object.insert("accounts".into(), Value::Object(accounts));
            }
            tx.put(&person);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_data::{Actor, Hub};

    struct Before;

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.before_person_external_as_accounts"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            tx.put(&RawPerson(json!({"id": "ada", "name": "Ada", "external": {"linear": "lin-1", "jira": "J"}})));
            tx.put(&RawPerson(json!({"id": "bo", "name": "Bo"})));
            Ok(())
        }
    }

    #[test]
    fn moves_external_ids_into_accounts_once() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(crate::migrations::run_one(&hub, SCRIPT), 1);
        assert_eq!(crate::migrations::run_one(&hub, SCRIPT), 0);
        hub.read(|read| {
            let people = read.all::<RawPerson>()?;
            assert_eq!(people[0].0["accounts"], json!({"linear": {"id": "lin-1"}}));
            assert!(people[0].0.get("external").is_none());
            assert!(people[1].0.get("accounts").is_none());
            let typed = read.all::<Person>()?;
            assert_eq!(typed[0].accounts.len(), 1);
            Ok(())
        })
        .unwrap();
    }
}
