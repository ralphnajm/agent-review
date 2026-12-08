//! Reviews from before reviews belonged to tickets are on none. Each gets a
//! ticket of its own, as old as it, in review while it's open
//! ([`ar_tasks::data::TicketReviews`]).

use ar_data::Error;
use ar_data::data_migrations::{Run, Script};
use ar_tasks::Task;
use ar_tasks::data::TicketReviews;

pub const SCRIPT: Script = Script { name: "2026_12_04_reviews_on_tickets", run };

/// The reviews on no ticket, not deleted. Indexed (`tasks_by_parent`).
const ORPHANS: &str = "json_extract(body, '$.parent') IS NULL
    AND json_extract(body, '$.kind.type') = 'review' AND json_extract(body, '$.deleted') IS NOT 1";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let orphans = run.read(|read| read.count_where::<Task>(ORPHANS, &[]))?;
    if orphans > 0 {
        run.apply(&TicketReviews)?;
    }
    Ok(orphans)
}

#[cfg(test)]
mod tests {
    use ar_data::{Action, Actor as DataActor, Hub, Refused, Tx};
    use ar_tasks::data::{Counter, history, load};
    use ar_tasks::history::Change;
    use ar_tasks::{Status, TaskId};

    use super::*;

    const PROJECT: &str = "/home/user/projects/demo";

    /// Keeps `task` as it is, as tasks from an earlier version were kept.
    struct Keep(Task);

    impl Action for Keep {
        fn name(&self) -> &'static str {
            "test.keep"
        }
        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            tx.put(&self.0);
            tx.put(&Counter { next: self.0.id.0 + 1 });
            Ok(())
        }
    }

    #[test]
    fn reviews_kept_from_before_tickets_are_put_on_tickets_once() {
        let hub = Hub::in_memory().unwrap();
        let review: Task = serde_json::from_value(serde_json::json!({
            "id": "t1", "title": "Check the parser", "project": PROJECT,
            "kind": {"type": "review", "summary": "Look", "items": [{"type": "file", "path": "src/parse.rs"}]},
            "assignee": {"type": "operator"}, "status": "to_do",
            "created_by": {"type": "agent", "thread": {"project": PROJECT, "id": "chat"}}, "created": 10, "updated": 12
        }))
        .unwrap();
        hub.apply(&DataActor::App, &Keep(review)).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        let tasks = hub.read(load).unwrap();
        let ticket = tasks.get(TaskId(1)).unwrap().parent.expect("on a ticket");
        assert_eq!(tasks.get(ticket).unwrap().status, Status::InReview);
        assert_eq!(hub.read(|read| history(read, ticket)).unwrap()[0].change, Change::Created);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        assert_eq!(hub.read(load).unwrap().len(), 2);
    }
}
