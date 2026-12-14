//! Archives the plan of each ticket already done: a ticket's plan is archived when the ticket is
//! done, which it wasn't until now. Reads the plan records and tickets as stored, so it needs
//! nothing before it; tickets Cancelled, or open again, keep their plans as they are.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};
use ar_tasks::documents::{DocState, Document};

pub const SCRIPT: Script = Script { name: "2026_12_14_done_ticket_plans_archived", run };

/// Plan documents not archived whose ticket is done.
const TO_ARCHIVE: &str = "json_extract(body, '$.state') = 'active' AND id IN (
    SELECT json_extract(plan.body, '$.document') FROM entities plan
    JOIN entities ticket ON ticket.kind = 'task' AND ticket.id = json_extract(plan.body, '$.task')
    WHERE plan.kind = 'task_plan' AND json_extract(ticket.body, '$.status') = 'done')";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| read.count_where::<Document>(TO_ARCHIVE, &[]))?;
    if count > 0 {
        run.apply(&ArchivePlans)?;
    }
    Ok(count)
}

#[derive(Debug)]
struct ArchivePlans;

impl Action for ArchivePlans {
    fn name(&self) -> &'static str {
        "doc.archive_done_plans"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let docs = tx.read().filter::<Document>(TO_ARCHIVE, &[]).map_err(|err| Refused::Invalid(err.to_string()))?;
        for mut doc in docs {
            doc.state = DocState::Archived;
            tx.put(&doc);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use ar_tasks::documents::{DocId, document};
    use serde_json::json;

    use super::*;
    use crate::migrations::run_one;
    use crate::migrations::split_task_assignments::CombinedAssignment;

    #[derive(Debug)]
    struct Before;

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.before_done_ticket_plans"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            // Tickets t1 done, t2 cancelled, t3 open: each with a plan document; DOC-4 is no plan.
            for (n, status) in [(1, "done"), (2, "cancelled"), (3, "to_do")] {
                tx.put(&CombinedAssignment(json!({
                    "id": format!("t{n}"), "title": "t", "status": status, "created_by": {"type": "operator"},
                    "created": 1, "updated": 2, "documents": [],
                })));
                tx.put(&Raw(json!({"task": format!("t{n}"), "document": format!("DOC-{n}"), "versions": []})));
            }
            for n in 1..=4 {
                tx.put(
                    &serde_json::from_value::<Document>(json!({
                        "id": format!("DOC-{n}"), "title": "d", "folder": null, "state": "active",
                        "author": {"type": "operator"}, "created": 1, "updated": 2, "latest": 1,
                    }))
                    .unwrap(),
                );
            }
            Ok(())
        }
    }

    /// A plan record as stored, written without the typed model.
    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    #[serde(transparent)]
    struct Raw(serde_json::Value);

    impl ar_data::Entity for Raw {
        const KIND: &'static str = "task_plan";

        fn id(&self) -> String {
            self.0["task"].as_str().unwrap_or_default().to_owned()
        }
    }

    #[test]
    fn archives_the_plans_of_done_tickets_once() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 1);
        assert_eq!(run_one(&hub, SCRIPT), 0);
        let state = |n: u64| hub.read(|read| Ok(document(read, DocId(n))?.unwrap().state)).unwrap();
        assert_eq!(state(1), DocState::Archived);
        assert_eq!([state(2), state(3), state(4)], [DocState::Active; 3]);
    }

    /// Run with `AR_DONE_PLANS_DB_COPY` pointing at a disposable `hub.db` copy.
    #[test]
    #[ignore = "requires a disposable copy of hub.db"]
    #[allow(clippy::print_stdout, reason = "the operator reads the dry-run counts")]
    fn dry_run_done_plans_migration() {
        let copy = std::env::var_os("AR_DONE_PLANS_DB_COPY").expect("path to the disposable copy");
        let hub = Hub::open(std::path::Path::new(&copy)).unwrap();
        let first = run_one(&hub, SCRIPT);
        let second = run_one(&hub, SCRIPT);
        assert_eq!(second, 0);
        println!("first run converts {first}, second run converts {second}");
    }
}
