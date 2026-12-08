//! Reviews were tasks: a task row whose `kind` is a review, a subtask of the
//! ticket it reviewed (or of none, before reviews belonged to tickets), and,
//! before a ticket had one review that stays open through updates, one
//! follow-up review per update. Each becomes a review entity of its own
//! ([`ar_tasks::legacy_reviews::ReviewsAsEntities`]): a chain of follow-ups
//! one review, on its ticket, or on the thread that asked for it when it was
//! on none (on a ticket made for it when no thread did), numbered `r1`, `r2`…
//! with the task ids it had as aliases, so links to them still open it. Its
//! threads, timeline, answer and snapshot stay; the review tasks go, and the
//! drafts and the tickets' history name the reviews by their new ids.

use ar_data::Error;
use ar_data::data_migrations::{Run, Script};
use ar_tasks::legacy_reviews::{ReviewsAsEntities, left};

pub const SCRIPT: Script = Script { name: "2026_12_08_reviews_as_their_own_entities", run };

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(left)?;
    if old > 0 {
        run.apply(&ReviewsAsEntities)?;
    }
    Ok(old)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use ar_data::{Action, Actor as DataActor, Entity, Hub, Refused, Tx};
    use ar_tasks::data::{HistoryEntry, history, load};
    use ar_tasks::history::{Cause, Change};
    use ar_tasks::legacy_reviews::ReviewRow;
    use ar_tasks::reviews::ReviewDraft;
    use ar_tasks::{ReviewId, ReviewOn, ReviewRef, ReviewStatus, Status, TaskId, ThreadRef};

    use super::super::split_task_assignments::CombinedAssignment;
    use super::*;

    /// A history entry's row, as it was kept.
    #[derive(serde::Serialize, serde::Deserialize)]
    #[serde(transparent)]
    struct EntryRow(Value);

    impl Entity for EntryRow {
        const KIND: &'static str = HistoryEntry::KIND;
        fn id(&self) -> String {
            format!("{}.{:08}", self.0["task"].as_str().unwrap_or_default(), self.0["n"].as_u64().unwrap_or_default())
        }
    }

    /// A draft's row, as it was kept: under its review's task id.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct DraftRow {
        review: String,
        draft: Value,
    }

    impl Entity for DraftRow {
        const KIND: &'static str = ReviewDraft::KIND;
        fn id(&self) -> String {
            self.review.clone()
        }
    }

    const PROJECT: &str = "/work/app";

    fn review(id: u64, parent: Option<&str>, kind: &Value, status: &str, by: &Value) -> ReviewRow {
        ReviewRow(json!({
            "id": format!("t{id}"), "title": format!("Review {id}"), "project": PROJECT, "parent": parent,
            "kind": kind, "assignee": {"type": "person", "id": "operator"}, "status": status,
            "created_by": by, "created": id * 10, "updated": id * 10 + 5
        }))
    }

    /// Reviews kept as tasks: a chain of three follow-ups on t1 and one
    /// update since, one asked for on no ticket in a thread, one asked for on
    /// none outside any thread, and one deleted on its own.
    #[derive(Debug)]
    struct ReviewsAsTasks;

    impl Action for ReviewsAsTasks {
        fn name(&self) -> &'static str {
            "test.reviews_as_tasks"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            let agent = json!({"type": "agent", "thread": {"project": PROJECT, "id": "a"}});
            let other = json!({"type": "agent", "thread": {"project": PROJECT, "id": "b"}});
            tx.put(&CombinedAssignment(json!({
                "id": "t1", "title": "Fix login", "project": PROJECT, "status": "in_review",
                "assignee": {"type": "person", "id": "operator"},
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
                let kind = json!({"type": "review", "summary": "Look", "previous": previous, "answer": answer});
                tx.put(&review(id, Some("t1"), &kind, status, &agent));
            }
            let kind = json!({"type": "review", "summary": "Parser", "timeline": [
                {"at": 60, "by": other, "event": "requested"}
            ]});
            tx.put(&review(6, None, &kind, "to_do", &other));
            let kind = json!({"type": "review", "summary": "Docs"});
            tx.put(&review(7, None, &kind, "to_do", &json!({"type": "operator"})));
            let mut gone = review(8, None, &json!({"type": "review", "summary": "Old"}), "to_do", &other);
            gone.0["deleted"] = json!(true);
            tx.put(&gone);
            tx.put(&ar_tasks::data::Counter { next: 9 });
            // What the ticket's history and the review's own said.
            let entry = |task: &str, n: u64, change: Value| {
                EntryRow(json!({"task": task, "n": n, "at": 50, "actor": {"type": "operator"}, "change": change}))
            };
            tx.put(&entry(
                "t1",
                1,
                json!({"type": "status", "from": "in_review", "to": "in_development",
                "cause": {"type": "reviewed", "review": "t4"}}),
            ));
            tx.put(&entry(
                "t1",
                2,
                json!({"type": "status", "from": "in_development", "to": "in_review",
                "cause": {"type": "followed_up"}}),
            ));
            tx.put(&entry("t5", 1, json!({"type": "answered", "verdict": {"type": "approved"}})));
            tx.put(&DraftRow { review: "t5".into(), draft: json!({"comment": "Nearly"}) });
            tx.put(&DraftRow { review: "t8".into(), draft: json!({"comment": "Gone"}) });
            Ok(())
        }
    }

    #[test]
    fn review_tasks_become_reviews_once_after_a_backup() {
        let folder = tempfile::tempdir().unwrap();
        let hub = Hub::open(&folder.path().join("hub.db")).unwrap();
        hub.apply(&DataActor::App, &ReviewsAsTasks).unwrap();
        let backups = || {
            let names = std::fs::read_dir(folder.path()).unwrap().map(|entry| entry.unwrap().file_name());
            names.filter(|name| name.to_string_lossy().ends_with(".bak")).count()
        };

        // Seven review tasks and two drafts.
        assert_eq!(super::super::run_one(&hub, SCRIPT), 9);
        assert_eq!(backups(), 1);
        let tasks = hub.read(load).unwrap();

        // The chain is one review on its ticket, open while it is, named by every id it had.
        let on_ticket = tasks.reviews_of(TaskId(1));
        assert_eq!(on_ticket.len(), 1);
        let chain = on_ticket[0];
        assert_eq!(chain.id, ReviewId(1));
        assert_eq!(chain.status, ReviewStatus::Open);
        assert_eq!(chain.request.aliases, [TaskId(5), TaskId(2), TaskId(3), TaskId(4)]);
        assert_ne!(chain.request.timeline, Vec::new());
        assert_eq!(chain.requester, Some(ThreadRef { project: PROJECT.into(), id: "a".into() }));
        for old in 2..=5 {
            assert_eq!(tasks.review_named(ReviewRef::Task(TaskId(old))).map(|review| review.id), Some(chain.id));
        }

        // Asked for in a thread on no ticket, it's on the thread.
        let on_thread = tasks.review_named("t6".parse().unwrap()).unwrap();
        assert_eq!(on_thread.on, ReviewOn::Thread { thread: ThreadRef { project: PROJECT.into(), id: "b".into() } });
        assert_eq!(on_thread.ticket(), None);

        // Asked for outside any thread, it's on a ticket of its own, in review.
        let alone = tasks.review_named("t7".parse().unwrap()).unwrap();
        let ticket = tasks.get(alone.ticket().expect("on a ticket")).unwrap();
        assert_eq!((ticket.id, ticket.status, ticket.title.as_str()), (TaskId(9), Status::InReview, "Review 7"));

        // Deleted on its own, it's gone with its draft; no review task is left.
        assert_eq!(tasks.review_named("t8".parse().unwrap()), None);
        assert_eq!(tasks.review_records().count(), 3);
        assert_eq!(tasks.all().map(|task| task.id).collect::<Vec<_>>(), [TaskId(1), TaskId(9)]);
        assert_eq!(tasks.next_review_number(), 4);

        // The ticket's history names the review; the review's own history is its timeline now.
        let entries = hub.read(|read| history(read, TaskId(1))).unwrap();
        let causes: Vec<_> = entries
            .iter()
            .map(|entry| match &entry.change {
                Change::Status { cause, .. } => cause.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(causes, [Some(Cause::Reviewed { review: ReviewId(1) }), None]);
        assert_eq!(hub.read(|read| history(read, TaskId(5))).unwrap(), Vec::new());
        #[allow(
            clippy::redundant_closure_for_method_calls,
            reason = "the method path is not general enough over the reader's lifetime"
        )]
        let drafts = hub.read(|read| read.all::<ReviewDraft>()).unwrap();
        assert_eq!(drafts, [ReviewDraft { review: ReviewId(1), draft: json!({"comment": "Nearly"}) }]);

        // Nothing is left to convert: no second backup.
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        assert_eq!(backups(), 1);
    }

    #[test]
    fn a_ticket_keeps_one_open_review() {
        #[derive(Debug)]
        struct TwoOpen;

        impl Action for TwoOpen {
            fn name(&self) -> &'static str {
                "test.two_open"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                tx.put(&CombinedAssignment(json!({
                    "id": "t1", "title": "Fix login", "project": PROJECT, "status": "in_review",
                    "assignee": {"type": "person", "id": "operator"},
                    "created_by": {"type": "operator"}, "created": 1, "updated": 2
                })));
                let by = json!({"type": "operator"});
                for id in [2, 3] {
                    let kind = json!({"type": "review", "summary": "", "timeline": [
                        {"at": id * 10, "by": by, "event": "requested"}
                    ]});
                    tx.put(&review(id, Some("t1"), &kind, "to_do", &by));
                }
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &TwoOpen).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 2);
        let tasks = hub.read(load).unwrap();
        let statuses: Vec<_> = tasks.reviews_of(TaskId(1)).iter().map(|review| review.status).collect();
        assert_eq!(statuses, [ReviewStatus::Cancelled, ReviewStatus::Open]);
        assert_eq!(tasks.open_review_of(TaskId(1)).map(|review| review.id), Some(ReviewId(2)));
    }
}
