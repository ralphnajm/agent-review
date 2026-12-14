//! Tickets a bot made for itself by its name (`bot:Genie`) are assigned to the name, not to
//! the bot's id: its workers' requests never reached it and its own plan wasn't approved as
//! written. Each gets the id of the one bot of that name, and its worker thread the participant
//! that follows ([`ar_tasks::participants`]). Plan versions and history stay as they are.

use ar_data::Error;
use ar_data::data_migrations::{Run, Script};
use ar_tasks::participants::{MigrateParticipants, ResolveBotAssignees, named_assignees, pending};

pub const SCRIPT: Script = Script { name: "2026_12_14_bot_assignees_by_id", run };

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let tickets = run.read(named_assignees)?.len();
    if tickets == 0 {
        return Ok(0);
    }
    run.apply(&ResolveBotAssignees)?;
    let threads = run.read(pending)?.len();
    if threads > 0 {
        run.apply(&MigrateParticipants)?;
    }
    Ok(tickets + threads)
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use ar_store::thread_data::{StoredThread, ThreadAction};
    use ar_store::threads::{Participant, Participants, ThreadMeta};
    use ar_tasks::{Assignee, NewTask, Op, Role, Status, Task, TaskAction, ThreadRef};
    use serde_json::json;

    use super::*;
    use crate::migrations::run_one;

    #[derive(Debug)]
    struct Put<E>(E);

    impl<E: ar_data::Entity> ar_data::Action for Put<E> {
        fn name(&self) -> &'static str {
            "test.put"
        }

        fn apply(&self, tx: &mut ar_data::Tx<'_>) -> Result<(), ar_data::Refused> {
            tx.put(&self.0);
            Ok(())
        }
    }

    /// A ticket assigned to the name `Genie`, as before names were resolved, started in a worker thread.
    fn before(hub: &Hub) {
        let repo = std::path::PathBuf::from("/repo");
        let meta: ThreadMeta = serde_json::from_value(
            json!({"id": "worker", "agent": "claude", "title": "w", "created": 1, "updated": 1}),
        )
        .unwrap();
        hub.apply(&Actor::App, &ThreadAction::Create { repo: repo.clone(), meta }).unwrap();
        let genie_bot: ar_store::bots::Bot = serde_json::from_value(json!({
            "version": 3, "id": "flagship-producer", "name": "Genie", "agent": "claude",
            "thread": "home", "created": 1
        }))
        .unwrap();
        hub.apply(&Actor::App, &ar_store::bots::BotAction::Create(genie_bot)).unwrap();
        let genie = Role::Bot { id: "flagship-producer".into() };
        let new = NewTask {
            title: "Review".into(),
            repo: Some(repo.clone()),
            assignee: Assignee::Bot { id: "flagship-producer".into() },
            ready: true,
            ..NewTask::default()
        };
        let create = TaskAction::new(genie.clone(), Op::Create(new));
        hub.apply(&ar_tasks::data::actor(&genie), &create).unwrap();
        let id = create.take().and_then(|(applied, _)| applied.created).unwrap();
        let develop = Op::SetStatus { id, status: Status::InDevelopment, comment: None };
        hub.apply(&ar_tasks::data::actor(&genie), &TaskAction::new(genie.clone(), develop)).unwrap();
        let start = Op::Start { id, thread: ThreadRef { repo, id: "worker".into() } };
        hub.apply(&Actor::App, &TaskAction::new(Role::App, start)).unwrap();
        // The name written over the id, as the ticket was stored.
        let mut task = hub.read(|read| read.get::<Task>(&id.key())).unwrap().unwrap();
        task.assignee = Assignee::Bot { id: "Genie".into() };
        hub.apply(&Actor::App, &Put(task)).unwrap();
        let mut stored = hub.read(|read| read.get::<StoredThread>("worker")).unwrap().unwrap();
        stored.meta.participants = Participants::started_by(Participant::Bot("Genie".into()));
        hub.apply(&Actor::App, &Put(stored)).unwrap();
    }

    #[test]
    fn a_ticket_assigned_by_name_is_its_bots_with_its_worker_once() {
        let hub = Hub::in_memory().unwrap();
        before(&hub);
        assert_eq!(run_one(&hub, SCRIPT), 2);
        assert_eq!(run_one(&hub, SCRIPT), 0);
        let tasks = hub.read(ar_tasks::data::load).unwrap();
        let task = tasks.all().next().unwrap();
        assert_eq!(task.assignee, Assignee::Bot { id: "flagship-producer".into() });
        let worker = hub.read(|read| read.get::<StoredThread>("worker")).unwrap().unwrap();
        assert_eq!(worker.meta.participants, Participants::started_by(Participant::Bot("flagship-producer".into())));
    }

    /// Run with `AR_BOT_ASSIGNEES_DB_COPY` pointing at a disposable `hub.db` copy.
    #[test]
    #[ignore = "requires a disposable copy of hub.db"]
    #[allow(clippy::print_stdout, reason = "the operator reads the dry-run counts")]
    fn dry_run_bot_assignees_migration() {
        let copy = std::env::var_os("AR_BOT_ASSIGNEES_DB_COPY").expect("path to the disposable copy");
        let hub = Hub::open(std::path::Path::new(&copy)).unwrap();
        let first = run_one(&hub, SCRIPT);
        let second = run_one(&hub, SCRIPT);
        assert_eq!(second, 0);
        println!("first run converts {first}, second run converts {second}");
    }
}
