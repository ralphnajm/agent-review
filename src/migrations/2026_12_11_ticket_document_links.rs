//! Gives existing tickets an empty document link list so old and new tickets
//! have the same shape. The document library didn't exist when they were written.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};
use serde_json::json;

use super::split_task_assignments::CombinedAssignment;

pub const SCRIPT: Script = Script { name: "2026_12_11_ticket_document_links", run };

const MISSING: &str = "json_type(body, '$.documents') IS NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| read.count_where::<CombinedAssignment>(MISSING, &[]))?;
    if count > 0 {
        run.apply(&AddLinks)?;
    }
    Ok(count)
}

struct AddLinks;

impl Action for AddLinks {
    fn name(&self) -> &'static str {
        "task.add_document_links"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let old =
            tx.read().filter::<CombinedAssignment>(MISSING, &[]).map_err(|err| Refused::Invalid(err.to_string()))?;
        for mut ticket in old {
            ticket.0["documents"] = json!([]);
            tx.put(&ticket);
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
            "test.before_ticket_document_links"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            tx.put(&CombinedAssignment(json!({
                "id": "t1", "title": "Old ticket", "created_by": {"type": "operator"}, "created": 1, "updated": 2
            })));
            tx.put(&CombinedAssignment(json!({
                "id": "t2", "title": "Linked ticket", "created_by": {"type": "operator"}, "created": 1, "updated": 2,
                "documents": [{"key":"DOC-1","label":"Implementation plan"}]
            })));
            Ok(())
        }
    }

    #[test]
    fn adds_the_empty_list_once_and_keeps_existing_links() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(crate::migrations::run_one(&hub, SCRIPT), 1);
        assert_eq!(crate::migrations::run_one(&hub, SCRIPT), 0);
        hub.read(|read| {
            let rows = read.all::<CombinedAssignment>()?;
            assert_eq!(rows[0].0["documents"], json!([]));
            assert_eq!(rows[0].0["updated"], 2);
            assert_eq!(rows[1].0["documents"], json!([{"key":"DOC-1","label":"Implementation plan"}]));
            Ok(())
        })
        .unwrap();
    }
}
