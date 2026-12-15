//! Moves tickets from the former Blocked column to To do and keeps their
//! reasons as comments. Runs before older scripts that read typed tasks or
//! history, including when a database still needs those older conversions.
//!
//! Blocked came back as waiting on someone a comment mentions: a ticket
//! blocked that way knows the status it goes back to (`unblocks_to`), which
//! the former column's tickets never had, so only those are moved. Moves
//! into and out of Blocked read as they are again, so history stays.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::data::HistoryEntry;
use ar_tasks::legacy::upgrade_blocked;

use super::split_task_assignments::{CombinedAssignment, RawEntry};

pub const SCRIPT: Script = Script { name: "2026_12_09_blocked_tasks_to_do", run };

const BLOCKED: &str = "json_extract(body, '$.status') = 'blocked' AND json_extract(body, '$.unblocks_to') IS NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let tasks = run.read(|read| read.count_where::<CombinedAssignment>(BLOCKED, &[]))?;
    if tasks > 0 {
        run.apply(&MoveBlocked)?;
    }
    Ok(tasks)
}

#[derive(Debug)]
struct MoveBlocked;

impl Action for MoveBlocked {
    fn name(&self) -> &'static str {
        "task.move_blocked_to_do"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for mut row in tx.read().filter::<CombinedAssignment>(BLOCKED, &[]).map_err(invalid)? {
            let key = row.id();
            let id = key.parse().map_err(Refused::Invalid)?;
            let rows = tx.read().filter::<RawEntry>("json_extract(body, '$.task') = ?2", &[&key]).map_err(invalid)?;
            let next = rows.last().and_then(|row| row.0["n"].as_u64()).map_or(1, |last| last + 1);
            let history: Vec<_> = rows
                .into_iter()
                .filter_map(|row| serde_json::from_value::<HistoryEntry>(row.0).ok())
                .map(|row| row.entry)
                .collect();
            if let Some(entry) = upgrade_blocked(&mut row.0, &history) {
                tx.put(&HistoryEntry { task: id, n: next, entry });
            }
            tx.put(&row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::data::{history, load};
    use ar_tasks::history::Change;
    use ar_tasks::{Actor, Status, TaskId};

    use super::*;
    use crate::migrations::run_one;

    #[test]
    fn moves_the_former_columns_tickets_and_preserves_the_reason_and_author_once() {
        #[derive(Debug)]
        struct Before;

        impl Action for Before {
            fn name(&self) -> &'static str {
                "test.before_blocked_relation"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                for (id, status, reason, blockers, deleted) in [
                    ("t1", "blocked", Some("Needs a key"), vec!["t2"], false),
                    ("t2", "backlog", None, vec![], false),
                    ("t3", "blocked", None, vec![], true),
                    ("t4", "done", None, vec![], false),
                    ("t5", "blocked", None, vec![], false),
                ] {
                    tx.put(&CombinedAssignment(json!({
                        "id": id, "title": id, "status": status, "created_by": {"type": "operator"},
                        "created": 1, "updated": 3, "blocked_by": blockers, "blocked_reason": reason, "deleted": deleted,
                    })));
                }
                // Blocked waiting on someone, as tickets are now: it stays.
                let mut waiting = tx
                    .read()
                    .get::<CombinedAssignment>("t5")
                    .map_err(|err| Refused::Invalid(err.to_string()))?
                    .unwrap();
                waiting.0["unblocks_to"] = json!("in_development");
                waiting.0["asked"] = json!([{"type": "bot", "id": "hubie"}]);
                tx.put(&waiting);
                for (task, from, to) in [("t1", "backlog", "blocked"), ("t4", "blocked", "done")] {
                    tx.put(&RawEntry(json!({
                        "task": task, "n": 1, "at": 2, "actor": {"type": "bot", "id": "planner"},
                        "change": {"type": "status", "from": from, "to": to},
                    })));
                }
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &Before).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 2);
        assert_eq!(run_one(&hub, SCRIPT), 0);
        let tasks = hub.read(load).unwrap();
        let task = tasks.get(TaskId(1)).unwrap();
        assert_eq!(task.status, Status::ToDo);
        assert_eq!(task.blocked_by, [TaskId(2)]);
        let deleted = tasks.get_including_deleted(TaskId(3)).unwrap();
        assert_eq!(deleted.status, Status::ToDo);
        assert!(deleted.deleted);
        assert_eq!(tasks.get(TaskId(4)).unwrap().status, Status::Done);
        assert_eq!(tasks.get(TaskId(5)).unwrap().status, Status::Blocked);
        let entries = hub.read(|read| history(read, TaskId(1))).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].change, Change::Status { from: Status::Backlog, to: Status::Blocked, cause: None });
        assert_eq!(entries[1].actor, Actor::Bot { id: "planner".into() });
        assert_eq!(entries[1].at, 2);
        assert_eq!(
            entries[1].change,
            Change::Comment { remote: None, text: "Blocked: Needs a key".into(), for_operator: false }
        );
        assert_eq!(hub.read(|read| history(read, TaskId(3))).unwrap(), Vec::new());
        assert_eq!(
            hub.read(|read| history(read, TaskId(4))).unwrap()[0].change,
            Change::Status { from: Status::Blocked, to: Status::Done, cause: None }
        );
    }

    /// Run with `AR_BLOCKED_DB_COPY` pointing at a disposable `hub.db` copy.
    #[test]
    #[ignore = "requires a disposable copy of hub.db"]
    #[allow(clippy::print_stdout, reason = "the operator reads the dry-run counts")]
    fn dry_run_blocked_migration() {
        let copy = std::env::var_os("AR_BLOCKED_DB_COPY").expect("path to the disposable copy");
        let hub = Hub::open(std::path::Path::new(&copy)).unwrap();
        let rows = |where_: &str| hub.read(|read| read.filter::<CombinedAssignment>(where_, &[])).unwrap();
        let all_before = rows("1 = 1");
        let blocked = rows(BLOCKED);
        let reasons = blocked.iter().filter(|row| row.0["blocked_reason"].is_string()).count();
        let links = all_before.iter().filter_map(|row| row.0["blocked_by"].as_array()).map(Vec::len).sum::<usize>();
        assert_eq!(run_one(&hub, SCRIPT), blocked.len());
        assert_eq!(rows(BLOCKED).len(), 0);
        let all_after = rows("1 = 1");
        assert_eq!(all_before.len(), all_after.len());
        for (before, after) in all_before.iter().zip(&all_after) {
            assert_eq!(before.0["id"], after.0["id"]);
            assert_eq!(before.0["blocked_by"], after.0["blocked_by"]);
            if before.0["status"] == "blocked" {
                assert_eq!(after.0["status"], "to_do");
                assert!(after.0.get("blocked_reason").is_none());
            }
        }
        let repeated = run_one(&hub, SCRIPT);
        assert_eq!(repeated, 0);
        println!(
            "{} tickets moved to To do, {reasons} reasons converted, {links} blocker links preserved across {} tickets, \
             {repeated} rows on second run",
            blocked.len(),
            all_before.len(),
        );
    }
}
