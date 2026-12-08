//! Tasks from before tickets had people kept who their finished work went to
//! (`review`, `review_follows_assignee`), the operator as `{"type":
//! "operator"}`, and the threads watching among the watchers. Each becomes
//! as [`ar_tasks::legacy::upgrade_people`] reads it: the operator is the
//! operator person, a review party other than the assignee watches it, the
//! operator watches the work they made or were given, the threads watching
//! move apart from the people, and the review fields go.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::Task;

use super::split_task_assignments::{CombinedAssignment, put_task, review_kind};

pub const SCRIPT: Script = Script { name: "2026_12_08_tickets_have_people", run };

/// The task rows in the old shape: a scan of the tasks.
const BEFORE_PEOPLE: &str =
    "json_type(body, '$.review') IS NOT NULL OR json_extract(body, '$.assignee.type') = 'operator'";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(|read| read.count_where::<CombinedAssignment>(BEFORE_PEOPLE, &[]))?;
    if old > 0 {
        run.apply(&UpgradePeople)?;
    }
    Ok(old)
}

#[derive(Debug)]
struct UpgradePeople;

impl Action for UpgradePeople {
    fn name(&self) -> &'static str {
        "task.upgrade_people"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for mut row in tx.read().filter::<CombinedAssignment>(BEFORE_PEOPLE, &[]).map_err(invalid)? {
            let id = row.id();
            ar_tasks::legacy::upgrade_people(&mut row.0);
            let kind = review_kind(&row.0);
            let task: Task = serde_json::from_value(row.0)
                .map_err(|err| Refused::Invalid(format!("Could not migrate {id}: {err}")))?;
            put_task(tx, &task, kind)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::data::{load, select};
    use ar_tasks::query::{AssigneeFilter, Filter};
    use ar_tasks::{Assignee, Party, TaskId, ThreadRef};

    use super::*;

    #[test]
    fn tasks_from_before_people_get_theirs_once() {
        #[derive(Debug)]
        struct BeforePeople;

        impl Action for BeforePeople {
            fn name(&self) -> &'static str {
                "test.before_people"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                let operator = json!({"type": "operator"});
                let hubie = json!({"type": "bot", "id": "hubie"});
                let lead = json!({"type": "agent", "thread": {"project": "/work/app", "id": "lead"}});
                for (id, assignee, created_by, review, watchers) in [
                    // The operator's work, which a bot reviewed: the bot watches it.
                    ("t1", operator.clone(), hubie.clone(), hubie.clone(), json!([hubie, lead])),
                    // A bot's work that went to the bot: nothing else watches it.
                    ("t2", hubie.clone(), hubie.clone(), hubie.clone(), json!([hubie])),
                    // A bot's work that went to the operator, who made it.
                    ("t3", hubie.clone(), operator.clone(), operator.clone(), json!([])),
                    ("t4", json!({"type": "unassigned"}), hubie.clone(), json!({"type": "none"}), json!([])),
                ] {
                    tx.put(&CombinedAssignment(json!({
                        "id": id, "title": id, "created_by": created_by, "assignee": assignee,
                        "agent": {"kind": "claude"}, "status": "in_review", "review": review,
                        "review_follows_assignee": true, "watchers": watchers, "created": 1, "updated": 2
                    })));
                }
                // A task written since stays as it is.
                tx.put(&CombinedAssignment(json!({
                    "id": "t5", "title": "t5", "created_by": operator, "assignee": {"type": "person", "id": "operator"},
                    "status": "to_do", "watchers": [], "created": 1, "updated": 2
                })));
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &BeforePeople).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 4);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        let tasks = hub.read(load).unwrap();
        let task = |id| tasks.get(TaskId(id)).unwrap();
        let hubie = Party::Bot { id: "hubie".into() };
        assert_eq!(task(1).assignee, Assignee::operator());
        assert_eq!(task(1).watchers, [hubie.clone(), Party::operator()]);
        assert_eq!(task(1).watching_threads, [ThreadRef { project: "/work/app".into(), id: "lead".into() }]);
        assert_eq!(task(2).watchers, std::slice::from_ref(&hubie));
        assert_eq!(task(3).watchers, [Party::operator()]);
        assert_eq!(task(4).watchers, []);
        assert_eq!(task(5).watchers, []);
        // Stored as people now, the operator's work is found as theirs.
        let row = hub.read(|read| read.filter::<CombinedAssignment>("json_extract(body, '$.id') = 't1'", &[])).unwrap();
        assert_eq!(row[0].0["assignee"], json!({"type": "person", "id": "operator"}));
        assert_eq!((row[0].0.get("review"), row[0].0.get("review_follows_assignee")), (None, None));
        let mine = Filter { assignee: Some(AssigneeFilter::Operator), ..Filter::default() };
        let mut found: Vec<TaskId> = hub.read(|read| select(read, &mine)).unwrap().iter().map(|task| task.id).collect();
        found.sort_unstable();
        assert_eq!(found, [TaskId(1), TaskId(5)]);
        // In review, the operator's work waits on them, the bot's on the bot.
        let waiting: Vec<TaskId> = tasks.waiting_on_operator(|_| false).iter().map(|task| task.id).collect();
        assert!(waiting.contains(&TaskId(1)) && !waiting.contains(&TaskId(2)) && !waiting.contains(&TaskId(3)));
    }
}
