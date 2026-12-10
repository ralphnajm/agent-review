//! Drops `handed_over` from tickets: Agent Hub no longer moves a ticket's
//! thread to another agent at a usage limit by itself, so there's no move to
//! keep from happening again. A ticket it moved keeps the agent it moved to,
//! and stays the app's to pick (`any_agent`) for its next thread.
//!
//! It reads raw rows only, so the typed tasks never meet the old field.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};

use super::split_task_assignments::CombinedAssignment;

pub const SCRIPT: Script = Script { name: "2026_12_10_tasks_without_handover", run };

/// A scan of the tasks, few enough to read at every start.
const HANDED_OVER: &str = "json_type(body, '$.handed_over') IS NOT NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let found = run.read(|read| read.count_where::<CombinedAssignment>(HANDED_OVER, &[]))?;
    if found > 0 {
        run.apply(&DropHandover)?;
    }
    Ok(found)
}

#[derive(Debug)]
struct DropHandover;

impl Action for DropHandover {
    fn name(&self) -> &'static str {
        "task.drop_handover"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let rows = tx
            .read()
            .filter::<CombinedAssignment>(HANDED_OVER, &[])
            .map_err(|err| Refused::Invalid(err.to_string()))?;
        for mut row in rows {
            if let Some(task) = row.0.as_object_mut() {
                task.remove("handed_over");
                tx.put(&row);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_agents::AgentKind;
    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::TaskId;
    use ar_tasks::data::load;

    use super::*;
    use crate::migrations::run_one;

    /// A ticket the app moved to Codex at Claude Code's limit, and one it didn't.
    #[derive(Debug)]
    struct Before;

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.before_tasks_without_handover"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for (id, handed_over) in [("t1", true), ("t2", false)] {
                let mut task = json!({
                    "id": id, "title": id, "status": "in_development", "created_by": {"type": "operator"},
                    "assignee": {"type": "bot", "id": "hubie"}, "created": 1, "updated": 2,
                    "agent": {"kind": "codex"}, "any_agent": true,
                    "picked_because": "Claude Code hit its 5-hour limit",
                });
                if handed_over {
                    task["handed_over"] = json!(true);
                }
                tx.put(&CombinedAssignment(task));
            }
            Ok(())
        }
    }

    #[test]
    fn a_ticket_moved_at_a_limit_keeps_its_agent_without_the_mark() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &Before).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 1);
        assert_eq!(run_one(&hub, SCRIPT), 0);

        let raw = hub.read(|read| read.filter::<CombinedAssignment>("1 = 1", &[])).unwrap();
        assert!(raw.iter().all(|row| row.0.get("handed_over").is_none()));
        let tasks = hub.read(load).unwrap();
        let moved = tasks.get(TaskId(1)).unwrap();
        assert_eq!(raw[0].0["any_agent"], true);
        assert_eq!(moved.agent.as_ref().map(|agent| agent.kind), Some(AgentKind::Codex));
        assert_eq!(raw[0].0["picked_because"], "Claude Code hit its 5-hour limit");
    }
}
