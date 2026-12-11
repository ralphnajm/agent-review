//! A ticket's history names the field of a repo change `repo`, where it was `project`: a project
//! is its own field of a ticket now (as in Linear), so the old entries, which hold a repo's
//! folder, move to the field they're about, and still read "moved to repo …".
//!
//! Raw history rows only. An entry is old when it sets `project` and one side of the change is
//! text that isn't a project's id (`p3`): a folder. What this writes sets `repo`, and a change of
//! a ticket's project always holds ids and nulls, so neither is matched again and this stays safe
//! to run at every start.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};

pub const SCRIPT: Script = Script { name: "2026_12_11_project_history_as_repo", run };

/// Set entries of the field `project` with a folder on a side: text that is no project id.
const OLD_ENTRIES: &str = "json_extract(body, '$.change.type') = 'set' \
     AND json_extract(body, '$.change.field') = 'project' \
     AND ((json_type(body, '$.change.from') = 'text' AND json_extract(body, '$.change.from') NOT GLOB 'p[0-9]*') \
       OR (json_type(body, '$.change.to') = 'text' AND json_extract(body, '$.change.to') NOT GLOB 'p[0-9]*'))";

/// A history entry as it is, read in full so every field survives.
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
struct EntryRow(Value);

impl Entity for EntryRow {
    const KIND: &'static str = "task_entry";

    fn id(&self) -> String {
        let text = |key: &str| self.0[key].as_str().unwrap_or_default().to_owned();
        format!("{}.{:08}", text("task"), self.0["n"].as_u64().unwrap_or_default())
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let mut entries = run.read(|read| read.filter::<EntryRow>(OLD_ENTRIES, &[]))?;
    for entry in &mut entries {
        entry.0["change"]["field"] = "repo".into();
    }
    let count = entries.len();
    if count > 0 {
        run.apply(&HistoryAsRepo(entries))?;
    }
    Ok(count)
}

struct HistoryAsRepo(Vec<EntryRow>);

impl Action for HistoryAsRepo {
    fn name(&self) -> &'static str {
        "tasks.project_history_as_repo"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        self.0.iter().for_each(|row| tx.put(row));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use serde_json::json;

    use super::*;

    struct Put(Vec<Value>);

    impl Action for Put {
        fn name(&self) -> &'static str {
            "test.put"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            self.0.iter().for_each(|row| tx.put(&EntryRow(row.clone())));
            Ok(())
        }
    }

    fn set(n: u64, field: &str, from: &Value, to: &Value) -> Value {
        json!({"task": "t1", "n": n, "at": 5, "actor": {"type": "operator"},
               "change": {"type": "set", "field": field, "from": from, "to": to}})
    }

    #[test]
    fn moves_repo_changes_to_the_repo_field_and_leaves_project_changes_alone() {
        let hub = Hub::in_memory().unwrap();
        let rows = vec![
            set(1, "project", &Value::Null, &json!("/work/app")),
            set(2, "project", &json!("/work/app"), &json!("/work/wg")),
            set(3, "project", &json!("/work/wg"), &Value::Null),
            set(4, "project", &json!("C:\\work\\app"), &Value::Null),
            // A ticket's project: ids and nulls only.
            set(5, "project", &Value::Null, &json!("p3")),
            set(6, "project", &json!("p3"), &json!("p12")),
            set(7, "project", &json!("p12"), &Value::Null),
            set(8, "title", &json!("Old"), &json!("New")),
        ];
        hub.apply(&Actor::App, &Put(rows)).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 4);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        let field = |n: u64| {
            let entry = hub.read(|read| read.get::<EntryRow>(&format!("t1.{n:08}"))).unwrap().unwrap().0;
            let change = &entry["change"];
            (change["field"].as_str().unwrap().to_owned(), change["from"].clone(), change["to"].clone())
        };
        assert_eq!(field(1), ("repo".into(), Value::Null, json!("/work/app")));
        assert_eq!(field(2).0, "repo");
        assert_eq!(field(3).0, "repo");
        assert_eq!(field(4), ("repo".into(), json!("C:\\work\\app"), Value::Null));
        for n in [5, 6, 7] {
            assert_eq!(field(n).0, "project", "{n}");
        }
        assert_eq!(field(8).0, "title");
    }
}
