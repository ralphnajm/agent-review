//! Archives the plan of each ticket already done: a ticket's plan is archived when the ticket is
//! done, which it wasn't until now. Reads the plan records and tickets as stored, so it needs
//! nothing before it. Plans restored by hand stay active.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};
use ar_tasks::documents::{DocState, Document};

pub const SCRIPT: Script = Script { name: "2026_12_14_done_ticket_plans_archived", run };

/// Active plans on done tickets without a durable restore marker.
const TO_CHECK: &str = "json_extract(body, '$.state') = 'active'
    AND coalesce(json_extract(body, '$.restored'), 0) = 0 AND id IN (
    SELECT json_extract(plan.body, '$.document') FROM entities plan
    JOIN entities ticket ON ticket.kind = 'task' AND ticket.id = json_extract(plan.body, '$.task')
    WHERE plan.kind = 'task_plan' AND json_extract(ticket.body, '$.status') = 'done')";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| read.count_where::<Document>(TO_CHECK, &[]))?;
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
        // Keep restores made before the marker was added, even after the log is pruned.
        let restored = "SELECT changes.id FROM changes JOIN actions USING (seq)
            WHERE changes.kind = 'document' AND actions.name = 'doc.restore'";
        let read = tx.read();
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        let docs = read.filter::<Document>(&format!("{TO_CHECK} AND id NOT IN ({restored})"), &[]).map_err(invalid)?;
        let restored = read.filter::<Document>(&format!("{TO_CHECK} AND id IN ({restored})"), &[]).map_err(invalid)?;
        for mut doc in docs {
            doc.state = DocState::Archived;
            tx.put(&doc);
        }
        for mut doc in restored {
            doc.restored = true;
            tx.put(&doc);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use ar_tasks::Role;
    use ar_tasks::documents::{DocAction, DocId, Op, document};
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

        hub.apply(&Actor::Operator, &DocAction::new(Role::Operator, Op::Restore { key: DocId(1) })).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 0);
        assert_eq!(state(1), DocState::Active);
    }

    #[test]
    fn keeps_a_plan_restored_before_restores_were_marked() {
        struct LegacyRestore;

        impl Action for LegacyRestore {
            fn name(&self) -> &'static str {
                "doc.restore"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                let mut doc = document(&tx.read(), DocId(1)).unwrap().unwrap();
                doc.state = DocState::Active;
                tx.put(&doc);
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 1);
        hub.apply(&Actor::Operator, &LegacyRestore).unwrap();
        assert_eq!(run_one(&hub, SCRIPT), 1);
        assert_eq!(run_one(&hub, SCRIPT), 0);
        let doc = hub.read(|read| document(read, DocId(1))).unwrap().unwrap();
        assert_eq!(doc.state, DocState::Active);
        assert!(doc.restored);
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
