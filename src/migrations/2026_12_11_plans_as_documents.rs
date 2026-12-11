//! Moves each ticket's Plan into a document. A plan used to hold every
//! version's text, author and time on the ticket; now its versions are those
//! of a document in the Plans folder, linked to the ticket as its
//! Implementation plan, and the ticket keeps only where each version stands
//! (keyed by the version's number) and how it was decided.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::TaskId;
use ar_tasks::documents::{self, Written};
use ar_tasks::plan::{self, PlanDecision, PlanRecord, PlanState, PlanStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::split_task_assignments::CombinedAssignment;

pub const SCRIPT: Script = Script { name: "2026_12_11_plans_as_documents", run };

/// A plan with its text still on the ticket: it has no document.
const LEGACY: &str = "json_type(body, '$.document') IS NULL";

/// A plan row as it was kept, read in full.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct LegacyPlan(Value);

impl Entity for LegacyPlan {
    const KIND: &'static str = "task_plan";

    fn id(&self) -> String {
        self.0["task"].as_str().unwrap_or_default().to_owned()
    }
}

/// One version of a plan as it was kept.
#[derive(Deserialize)]
struct LegacyVersion {
    text: String,
    author: ar_tasks::Actor,
    written: i64,
    state: PlanState,
    #[serde(default)]
    decided: Option<PlanDecision>,
    #[serde(default)]
    request: Option<String>,
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| read.count_where::<LegacyPlan>(LEGACY, &[]))?;
    if count > 0 {
        run.apply(&PlansToDocuments)?;
    }
    Ok(count)
}

struct PlansToDocuments;

impl Action for PlansToDocuments {
    fn name(&self) -> &'static str {
        "task.plans_as_documents"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        // Oldest ticket first, so the documents are numbered in the order the plans were made.
        let mut rows = tx.read().filter::<LegacyPlan>(LEGACY, &[]).map_err(invalid)?;
        rows.sort_by_key(|row| row.id().trim_start_matches('t').parse::<u64>().unwrap_or(u64::MAX));
        for row in rows {
            let key = row.id();
            let task: TaskId = key.parse().map_err(Refused::Invalid)?;
            let versions: Vec<LegacyVersion> = serde_json::from_value(row.0["versions"].clone())
                .map_err(|err| Refused::Invalid(format!("The plan of {task} didn't read: {err}")))?;
            if versions.is_empty() {
                // Nothing was written: there's no plan to keep.
                tx.delete::<LegacyPlan>(&key);
                continue;
            }
            let mut ticket = tx.read().get::<CombinedAssignment>(&key).map_err(invalid)?;
            let title = ticket.as_ref().and_then(|ticket| ticket.0["title"].as_str()).unwrap_or_default();
            let written: Vec<Written> = versions
                .iter()
                .map(|version| Written {
                    text: version.text.clone(),
                    author: version.author.clone(),
                    written: version.written,
                })
                .collect();
            let document = documents::keep_plan_document(tx, &plan::document_title(task, title), &written)?;
            let record = PlanRecord {
                task,
                document,
                versions: (1..)
                    .zip(versions)
                    .map(|(n, version)| PlanStatus {
                        n,
                        state: version.state,
                        decided: version.decided,
                        request: version.request,
                    })
                    .collect(),
            };
            tx.put(&record);
            // The ticket links to it, as writing a plan does (its history isn't told: nothing was done now).
            if let Some(ticket) = ticket.as_mut() {
                let link = json!({"key": document, "label": plan::LINK_LABEL});
                match ticket.0["documents"].as_array_mut() {
                    Some(links) => links.push(link),
                    None => ticket.0["documents"] = json!([link]),
                }
                tx.put(ticket);
            }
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
            "test.before_plans_as_documents"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            tx.put(&CombinedAssignment(json!({
                "id": "t1", "title": "Export the board", "created_by": {"type": "operator"},
                "created": 1, "updated": 2, "documents": []
            })));
            tx.put(&CombinedAssignment(json!({
                "id": "t2", "title": "No plan", "created_by": {"type": "operator"},
                "created": 1, "updated": 2, "documents": []
            })));
            tx.put(&LegacyPlan(json!({
                "task": "t1",
                "versions": [
                    {"n": 1, "text": "1. Read", "author": {"type": "bot", "id": "hubie"}, "written": 10,
                     "state": "superseded",
                     "decided": {"by": {"type": "operator"}, "at": 12, "approved": false, "note": "Smaller"},
                     "request": "r1"},
                    {"n": 2, "text": "1. Read\n2. Test", "author": {"type": "operator"}, "written": 20,
                     "state": "approved", "decided": {"by": {"type": "operator"}, "at": 20, "approved": true}},
                    {"n": 3, "text": "1. Ship", "author": {"type": "bot", "id": "hubie"}, "written": 30,
                     "state": "proposed"}
                ]
            })));
            Ok(())
        }
    }

    #[test]
    fn a_plan_becomes_a_document_with_every_version_and_its_decisions_once() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(crate::migrations::run_one(&hub, SCRIPT), 1);
        assert_eq!(crate::migrations::run_one(&hub, SCRIPT), 0);
        hub.read(|read| {
            let folders = documents::folders(read)?;
            assert_eq!(folders.iter().map(|folder| folder.name.as_str()).collect::<Vec<_>>(), ["Plans"]);
            let doc = documents::document(read, documents::DocId(1))?.unwrap();
            assert_eq!(doc.title, "AH-1 plan: Export the board");
            assert_eq!((doc.folder, doc.latest, doc.created, doc.updated), (Some(folders[0].id), 3, 10, 30));
            let texts: Vec<_> = documents::versions(read, doc.id)?
                .into_iter()
                .map(|version| (version.n, version.text, version.written))
                .collect();
            assert_eq!(
                texts,
                [(1, "1. Read".to_owned(), 10), (2, "1. Read\n2. Test".to_owned(), 20), (3, "1. Ship".to_owned(), 30)]
            );
            let ticket = read.get::<CombinedAssignment>("t1")?.unwrap();
            assert_eq!(ticket.0["documents"], json!([{"key": "DOC-1", "label": "Implementation plan"}]));
            assert_eq!(read.get::<CombinedAssignment>("t2")?.unwrap().0["documents"], json!([]));
            // What the ticket keeps, and what reads back as the plan.
            let tasks = ar_tasks::data::load(read)?;
            let plan = tasks.plan(TaskId(1)).unwrap();
            assert_eq!(plan.document, Some(documents::DocId(1)));
            let states: Vec<_> = plan.versions.iter().map(|version| version.state).collect();
            assert_eq!(states, [PlanState::Superseded, PlanState::Approved, PlanState::Proposed]);
            let first = &plan.versions[0];
            assert_eq!(first.author, ar_tasks::Actor::Bot { id: "hubie".into() });
            assert_eq!(first.request.as_deref(), Some("r1"));
            let decided = first.decided.as_ref().unwrap();
            assert_eq!((decided.approved, decided.note.as_deref(), decided.at), (false, Some("Smaller"), 12));
            assert_eq!(plan.for_request("r1").map(|version| version.n), Some(1));
            Ok(())
        })
        .unwrap();
    }
}
