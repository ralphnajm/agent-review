//! A Linear workflow map now records the statuses explicitly kept local.
//! Existing maps have no explicit choices, so their defaults keep working.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const SCRIPT: Script = Script { name: "2026_12_14_linear_local_status_choices", run };

const OLD: &str = "id = 'linear' AND EXISTS (
    SELECT 1 FROM json_each(body, '$.states') AS team
    WHERE team.type = 'object' AND json_type(team.value, '$.local') IS NULL
)";

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct RawConnection(Value);

impl Entity for RawConnection {
    const KIND: &'static str = ar_tasks::Connection::KIND;

    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| read.count_where::<RawConnection>(OLD, &[]))?;
    if count > 0 {
        run.apply(&LocalStatuses)?;
    }
    Ok(count)
}

struct LocalStatuses;

impl Action for LocalStatuses {
    fn name(&self) -> &'static str {
        "connection.linear_local_status_choices"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let rows = tx.read().filter::<RawConnection>(OLD, &[]).map_err(|error| Refused::Invalid(error.to_string()))?;
        for mut row in rows {
            if let Some(teams) = row.0["states"].as_object_mut() {
                for map in teams.values_mut().filter_map(Value::as_object_mut) {
                    map.entry("local").or_insert_with(|| json!([]));
                }
            }
            tx.put(&row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};

    use super::*;

    struct OldConnection;

    impl Action for OldConnection {
        fn name(&self) -> &'static str {
            "test.old_linear_connection"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            tx.put(&RawConnection(json!({
                "id": "linear", "host": "linear", "on": true,
                "states": {
                    "older": {"out": [["done", "state-id"]]},
                    "current": {"local": ["done"]}
                }
            })));
            Ok(())
        }
    }

    #[test]
    fn adds_explicit_local_choices_once_without_replacing_existing_settings() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &OldConnection).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let connection = hub.read(|read| read.get::<RawConnection>("linear")).unwrap().unwrap();
        assert_eq!(connection.0["states"]["older"], json!({"out": [["done", "state-id"]], "local": []}));
        assert_eq!(connection.0["states"]["current"]["local"], json!(["done"]));
    }
}
