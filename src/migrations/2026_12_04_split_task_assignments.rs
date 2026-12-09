//! Tasks from before a task had a party assignee and an agent working for it
//! kept the agent as their assignee (`"assignee": {"type": "agent", …}`).
//! Each is assigned to the party that started its work (the bot that moved it
//! into development, or else its creator) with the agent as its `agent`, as
//! [`ar_tasks::legacy::split_assignment`] reads the tasks folder from before.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::data::HistoryEntry;
use ar_tasks::history::Entry;
use ar_tasks::{Task, TaskId};

pub const SCRIPT: Script = Script { name: "2026_12_04_split_task_assignments", run };

/// The task rows in the old shape, read in full so their other fields survive.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub(super) struct CombinedAssignment(pub serde_json::Value);

impl Entity for CombinedAssignment {
    const KIND: &'static str = Task::KIND;

    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

/// A history entry's row, as it is.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub(super) struct RawEntry(pub serde_json::Value);

impl Entity for RawEntry {
    const KIND: &'static str = HistoryEntry::KIND;

    fn id(&self) -> String {
        format!("{}.{:08}", self.0["task"].as_str().unwrap_or_default(), self.0["n"].as_u64().unwrap_or_default())
    }
}

/// Indexed (`tasks_by_assignee`).
const COMBINED: &str = "json_extract(body, '$.assignee.type') = 'agent'";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(|read| read.count_where::<CombinedAssignment>(COMBINED, &[]))?;
    if old > 0 {
        run.apply(&SplitAssignments)?;
    }
    Ok(old)
}

#[derive(Debug)]
struct SplitAssignments;

impl Action for SplitAssignments {
    fn name(&self) -> &'static str {
        "task.split_assignments"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for row in tx.read().filter::<CombinedAssignment>(COMBINED, &[]).map_err(invalid)? {
            let id: TaskId = row.id().parse().map_err(Refused::Invalid)?;
            // Entries naming reviews as they were then don't read before they're converted, and don't matter here.
            let key = row.id();
            let rows = tx.read().filter::<RawEntry>("json_extract(body, '$.task') = ?2", &[&key]).map_err(invalid)?;
            let entries: Vec<Entry> = rows
                .into_iter()
                .filter_map(|entry| serde_json::from_value::<HistoryEntry>(entry.0).ok())
                .map(|entry| entry.entry)
                .collect();
            let kind = review_kind(&row.0);
            let task = ar_tasks::legacy::split_assignment(row.0, &entries)
                .map_err(|err| Refused::Invalid(format!("Could not migrate {id}: {err}")))?;
            put_task(tx, &task, kind)?;
        }
        Ok(())
    }
}

/// The kind of a review task's row: reviews were tasks then, and are
/// converted to reviews later ([`super::reviews_as_their_own_entities`]).
pub(super) fn review_kind(row: &serde_json::Value) -> Option<serde_json::Value> {
    Some(row["kind"].clone()).filter(|kind| kind["type"] == "review")
}

/// Puts `task`, with the review `kind` its row had, if any.
pub(super) fn put_task(tx: &mut Tx<'_>, task: &Task, kind: Option<serde_json::Value>) -> Result<(), Refused> {
    let Some(kind) = kind else {
        tx.put(task);
        return Ok(());
    };
    let mut row = serde_json::to_value(task).map_err(|err| Refused::Invalid(err.to_string()))?;
    row["kind"] = kind;
    tx.put(&CombinedAssignment(row));
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::data::{HistoryEntry, history, load, select};
    use ar_tasks::history::{Change, Entry};
    use ar_tasks::query::{AssigneeFilter, Filter};
    use ar_tasks::{Actor, Assignee, Party, Status};

    use super::*;

    #[test]
    fn splits_existing_rows_using_history_and_keeps_review_and_deleted_tasks() {
        #[derive(Debug)]
        struct BeforeTheSplit;

        impl Action for BeforeTheSplit {
            fn name(&self) -> &'static str {
                "test.old_tasks"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                for (id, creator) in [
                    ("t1", json!({"type": "bot", "id": "creator"})),
                    ("t2", json!({"type": "bot", "id": "creator"})),
                    ("t3", json!({"type": "operator"})),
                ] {
                    tx.put(&CombinedAssignment(json!({
                        "id": id, "title": id, "created_by": creator,
                        "assignee": {"type": "agent", "kind": "claude", "model": "opus", "effort": "high"},
                        "status": "in_progress", "review": {"type": "none"},
                        "created": 1, "updated": 2, "deleted": id == "t2"
                    })));
                }
                for (n, actor) in [(1, Actor::Bot { id: "starter".into() }), (2, Actor::App)] {
                    tx.put(&HistoryEntry {
                        task: TaskId(1),
                        n,
                        entry: Entry {
                            at: 2,
                            actor,
                            change: Change::Status { from: Status::ToDo, to: Status::InDevelopment, cause: None },
                        },
                    });
                }
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &BeforeTheSplit).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 3);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        let tasks = hub.read(load).unwrap();
        let owner = |id| tasks.get_including_deleted(TaskId(id)).unwrap().assignee.clone();
        assert_eq!(owner(1), Assignee::Bot { id: "starter".into() });
        assert_eq!(owner(2), Assignee::Bot { id: "creator".into() });
        assert_eq!(owner(3), Assignee::operator());
        assert!(tasks.get(TaskId(2)).is_none());
        let task = tasks.get(TaskId(1)).unwrap();
        assert_eq!(task.watchers, [Party::Bot { id: "creator".into() }]);
        // Read as tickets with people too: the operator watches the work they made.
        assert_eq!(tasks.get(TaskId(3)).unwrap().watchers, [Party::operator()]);
        let spec = task.agent.as_ref().unwrap();
        assert_eq!(
            (spec.kind, spec.model.as_deref(), spec.effort.as_deref()),
            (ar_agents::AgentKind::Claude, Some("opus"), Some("high"))
        );
        assert_eq!(task.status, Status::InDevelopment);
        assert_eq!(hub.read(|read| history(read, TaskId(1))).unwrap().len(), 2);

        let filter = Filter {
            assignee: Some(AssigneeFilter::Bot("starter".into())),
            agent: Some(spec.kind),
            ..Filter::default()
        };
        assert_eq!(hub.read(|read| select(read, &filter)).unwrap(), std::slice::from_ref(task));
    }
}
