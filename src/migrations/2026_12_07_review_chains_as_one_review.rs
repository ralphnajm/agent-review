//! Before a ticket had one review that stays open through updates, each
//! update of the work asked for a follow-up review, and a review had no
//! timeline. Each chain of follow-ups becomes one review: the newest keeps its
//! id, the older ones' ids open it, their comments become its threads and
//! their answers its timeline; a review that was alone gets its thread and
//! timeline the same way ([`ar_tasks::review_threads::merge_chains`]).

use ar_data::Error;
use ar_data::data_migrations::{Run, Script};
use ar_tasks::Task;
use ar_tasks::data::MergeReviewChains;

pub const SCRIPT: Script = Script { name: "2026_12_07_review_chains_as_one_review", run };

/// The reviews kept without a timeline ([`ar_tasks::review_threads::is_legacy`]),
/// deleted ones too: one look at each task row.
const LEGACY: &str = "json_extract(body, '$.kind.type') = 'review' AND json_type(body, '$.kind.timeline') IS NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let legacy = run.read(|read| read.count_where::<Task>(LEGACY, &[]))?;
    if legacy > 0 {
        run.apply(&MergeReviewChains)?;
    }
    Ok(legacy)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use ar_data::{Action, Actor as DataActor, Hub, Refused, Tx};
    use ar_tasks::TaskId;
    use ar_tasks::data::load;

    use super::super::split_task_assignments::CombinedAssignment;
    use super::*;

    #[test]
    fn follow_up_reviews_become_one_review_once_after_a_backup() {
        #[derive(Debug)]
        struct BeforeReviewsStayedOpen;

        impl Action for BeforeReviewsStayedOpen {
            fn name(&self) -> &'static str {
                "test.old_reviews"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                let author = json!({"type": "agent", "thread": {"project": "/work/app", "id": "a"}});
                tx.put(&CombinedAssignment(json!({
                    "id": "t1", "title": "Fix login", "project": "/work/app", "status": "in_review",
                    "created_by": {"type": "operator"}, "created": 1, "updated": 2
                })));
                let changes = json!({
                    "verdict": {"type": "changes_requested"},
                    "line_comments": [{"path": "a.rs", "line": 4, "text": "Check for None"}]
                });
                for (id, previous, status, answer) in [
                    (2, None, "done", Some(changes.clone())),
                    (3, Some("t2"), "done", Some(changes.clone())),
                    (4, Some("t3"), "done", Some(changes)),
                    (5, Some("t4"), "to_do", None),
                ] {
                    tx.put(&CombinedAssignment(json!({
                        "id": format!("t{id}"), "title": "Login fix", "project": "/work/app", "parent": "t1",
                        "kind": {"type": "review", "summary": "", "previous": previous, "answer": answer},
                        "assignee": {"type": "operator"}, "status": status, "created_by": author,
                        "created": id * 10, "updated": id * 10 + 5
                    })));
                }
                Ok(())
            }
        }

        let folder = tempfile::tempdir().unwrap();
        let hub = Hub::open(&folder.path().join("hub.db")).unwrap();
        hub.apply(&DataActor::App, &BeforeReviewsStayedOpen).unwrap();
        let backups = || {
            let names = std::fs::read_dir(folder.path()).unwrap().map(|entry| entry.unwrap().file_name());
            names.filter(|name| name.to_string_lossy().ends_with(".bak")).count()
        };
        assert_eq!(backups(), 0);

        assert_eq!(super::super::run_one(&hub, SCRIPT), 4);
        assert_eq!(backups(), 1);
        let tasks = hub.read(load).unwrap();
        let reviews: Vec<&Task> = tasks.reviews_of(TaskId(1));
        assert_eq!(reviews.iter().map(|task| task.id).collect::<Vec<_>>(), [TaskId(5)]);
        let request = reviews[0].review_request().unwrap();
        assert_eq!(request.aliases, [TaskId(2), TaskId(3), TaskId(4)]);
        assert_ne!(request.timeline, Vec::new());
        // The ids the follow-ups had still name it.
        for old in [2, 3, 4] {
            assert_eq!(tasks.review(TaskId(old)).map(|task| task.id), Some(TaskId(5)));
        }

        // Nothing is left to rewrite: no second backup.
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        assert_eq!(backups(), 1);
    }
}
