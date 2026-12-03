//! Who a thread's agent works with: its participants (`ar_store::threads::Participants`).
//!
//! A chat the user starts has the operator; a bot's home thread has the
//! operator, talking to the bot; a thread working on a task has whoever
//! started the task: the bot that moved it into development, else the
//! operator. The operator joins any thread they write in or answer. Threads
//! kept from before participants get them by the same rules ([`migrate`]).
//!
//! What a thread's agent asks (questions, a plan, a tool to run) goes to its
//! participants: the operator if they're one, else its bot ([`asked_of`]).
//! Who may decide it from another thread: that bot, or the agent that
//! started the thread's task ([`may_decide`]).

use ar_data::{Actor as DataActor, Error, Hub};
use ar_store::bots::Bot;
use ar_store::thread_data::{self, StoredThread, ThreadAction};
use ar_store::threads::{Participant, Participants};

use crate::history::{Change, Entry};
use crate::model::{Actor, Status, ThreadRef};
use crate::permissions::Role;
use crate::tasks::Tasks;

/// Who started the work `actor` moved into development: the bot, if it was
/// one; else the operator, on whose behalf the app and agents work.
pub fn starter(actor: &Actor) -> Participant {
    match actor {
        Actor::Bot { id } => Participant::Bot(id.clone()),
        Actor::Operator | Actor::Agent { .. } | Actor::App => Participant::Operator,
    }
}

/// Who started a task, from its history: whoever last moved it into
/// development; the operator when nobody did.
pub fn started_by(history: &[Entry]) -> Participant {
    mover(history).map_or(Participant::Operator, starter)
}

/// Who last moved a task into development, from its history, if anyone did.
pub fn mover(history: &[Entry]) -> Option<&Actor> {
    history
        .iter()
        .rev()
        .find(|entry| matches!(entry.change, Change::Status { to: Status::InDevelopment, .. }))
        .map(|entry| &entry.actor)
}

/// Whom a thread's agent asks what it needs decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskedOf {
    /// Its bot, by id: a thread working for a bot, without the operator.
    Bot(String),
    /// The operator: they're a participant, or no bot can take it.
    Operator,
}

/// Whom a thread with `participants` asks: the operator when they're one;
/// else its bot, if that bot can take it now (`can_take`: it's there and
/// its agent is available); else, falling back, the operator.
pub fn asked_of(participants: &Participants, can_take: impl Fn(&str) -> bool) -> AskedOf {
    if participants.has_operator() {
        return AskedOf::Operator;
    }
    match participants.bot() {
        Some(bot) if can_take(bot) => AskedOf::Bot(bot.to_owned()),
        _ => AskedOf::Operator,
    }
}

/// Whether `role` may decide, from its own thread, what a thread with
/// `participants` asks: its bot may, and so may the agent that started its
/// task (`history`, the task's history, if it works on one).
pub fn may_decide(role: &Role, participants: &Participants, history: &[Entry]) -> bool {
    match role {
        Role::Bot { id, .. } => participants.iter().any(|who| *who == Participant::Bot(id.clone())),
        Role::Agent { thread } => matches!(mover(history), Some(Actor::Agent { thread: by }) if by == thread),
        Role::Operator | Role::App => false,
    }
}

/// The participants of `thread`, kept from before participants were: the
/// operator for a bot's home thread (one of `bots`, deleted ones too) or a
/// user's chat, and for a task's thread the bot that made the task, if a
/// bot did.
pub fn derived(thread: &ThreadRef, bots: &[Bot], tasks: &Tasks) -> Participants {
    if bots.iter().any(|bot| bot.thread == thread.id) {
        return Participants::started_by(Participant::Operator);
    }
    let made_by = tasks.all().find(|task| task.threads.executing.as_ref() == Some(thread)).map(|task| &task.created_by);
    match made_by {
        Some(Actor::Bot { id }) => Participants::started_by(Participant::Bot(id.clone())),
        _ => Participants::started_by(Participant::Operator),
    }
}

/// Gives the threads kept from before participants theirs ([`derived`]), in
/// one action; how many it gave. Threads that have them are left alone, so
/// it's safe at every start.
pub fn migrate(hub: &Hub) -> Result<usize, Error> {
    let threads = hub.read(thread_data::all)?;
    let missing: Vec<&StoredThread> = threads.iter().filter(|thread| thread.meta.participants.is_empty()).collect();
    if missing.is_empty() {
        return Ok(0);
    }
    let (bots, tasks) = hub.read(|read| Ok((ar_store::bots::all(read)?, crate::data::load(read)?)))?;
    // Tasks name a thread by its project's path, threads keep the path hashed.
    let filled: Vec<(String, Participants)> = missing
        .iter()
        .map(|thread| {
            let project = tasks
                .all()
                .filter_map(|task| task.threads.executing.as_ref())
                .find(|executing| {
                    executing.id == thread.meta.id && thread_data::project_key(&executing.project) == thread.project_key
                })
                .map_or_default(|executing| executing.project.clone());
            let thread_ref = ThreadRef { project, id: thread.meta.id.clone() };
            (thread.meta.id.clone(), derived(&thread_ref, &bots, &tasks))
        })
        .collect();
    let count = filled.len();
    hub.apply(&DataActor::App, &ThreadAction::FillParticipants { threads: filled })?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use ar_agents::AgentKind;
    use ar_store::threads::ThreadMeta;

    use super::*;
    use crate::{Assignee, NewTask, Op, Role, TaskAction};

    const PROJECT: &str = "/home/user/projects/demo";

    fn project() -> PathBuf {
        PathBuf::from(PROJECT)
    }

    fn thread(id: &str) -> ThreadRef {
        ThreadRef { project: project(), id: id.into() }
    }

    fn meta(id: &str) -> ThreadMeta {
        serde_json::from_value(serde_json::json!({
            "id": id, "agent": "claude", "title": id, "created": 1, "updated": 1
        }))
        .unwrap()
    }

    fn bot(id: &str, thread: &str) -> Bot {
        serde_json::from_value(serde_json::json!({
            "version": 3, "id": id, "name": id, "agent": "claude", "thread": thread, "created": 1
        }))
        .unwrap()
    }

    fn agent_task(title: &str) -> NewTask {
        NewTask {
            title: title.into(),
            project: Some(project()),
            assignee: Assignee::Agent { kind: AgentKind::Claude, model: None, effort: None },
            ready: true,
            ..NewTask::default()
        }
    }

    /// Makes a task as `role` and has it worked on in `thread`; its history.
    fn task_in(hub: &Hub, role: &Role, title: &str, thread: &str) -> Vec<Entry> {
        let actor = crate::data::actor(role);
        let create = TaskAction::new(role.clone(), Op::Create(agent_task(title)));
        hub.apply(&actor, &create).unwrap();
        let id = create.take().and_then(|(applied, _)| applied.created).unwrap();
        let develop = Op::SetStatus { id, status: Status::InDevelopment, comment: None };
        hub.apply(&actor, &TaskAction::new(role.clone(), develop)).unwrap();
        let start = Op::Start { id, thread: ThreadRef { project: project(), id: thread.into() } };
        hub.apply(&DataActor::App, &TaskAction::new(Role::App, start)).unwrap();
        hub.read(|read| crate::data::history(read, id)).unwrap()
    }

    #[test]
    fn a_task_is_started_by_the_bot_that_moved_it_into_development() {
        let hub = Hub::in_memory().unwrap();
        let hubie = Role::Bot { id: "hubie".into(), projects: vec![project()] };
        assert_eq!(started_by(&task_in(&hub, &hubie, "Bot's", "b")), Participant::Bot("hubie".into()));
        assert_eq!(started_by(&task_in(&hub, &Role::Operator, "Mine", "o")), Participant::Operator);
        assert_eq!(started_by(&[]), Participant::Operator);
        let agent = Actor::Agent { thread: thread("x") };
        assert_eq!((starter(&agent), starter(&Actor::App)), (Participant::Operator, Participant::Operator));
    }

    #[test]
    fn a_bots_worker_asks_its_bot_unless_the_operator_is_in_it_or_the_bot_cant_take_it() {
        let mut worker = Participants::started_by(Participant::Bot("hubie".into()));
        assert_eq!(asked_of(&worker, |_| true), AskedOf::Bot("hubie".into()));
        // The bot is gone, or its agent isn't available: the operator, after all.
        assert_eq!(asked_of(&worker, |_| false), AskedOf::Operator);
        assert_eq!(asked_of(&Participants::default(), |_| true), AskedOf::Operator);
        assert_eq!(asked_of(&Participants::started_by(Participant::Operator), |_| true), AskedOf::Operator);
        // Once the operator steps in, the thread asks them.
        worker.join(Participant::Operator);
        assert_eq!(asked_of(&worker, |_| true), AskedOf::Operator);
    }

    #[test]
    fn only_its_bot_or_the_agent_that_started_it_decides_for_a_thread() {
        let hub = Hub::in_memory().unwrap();
        let hubie = Role::Bot { id: "hubie".into(), projects: vec![project()] };
        let other = Role::Bot { id: "other".into(), projects: vec![project()] };
        let for_hubie = Participants::started_by(Participant::Bot("hubie".into()));
        let history = task_in(&hub, &hubie, "Bot's", "worker");
        assert!(may_decide(&hubie, &for_hubie, &history));
        assert!(!may_decide(&other, &for_hubie, &history));
        assert!(!may_decide(&Role::Operator, &for_hubie, &history));

        // An agent that started a task orchestrates its thread; another agent doesn't.
        let lead = Role::Agent { thread: thread("lead") };
        let history = task_in(&hub, &lead, "Agent's", "helper");
        let for_operator = Participants::started_by(Participant::Operator);
        assert!(may_decide(&lead, &for_operator, &history));
        assert!(!may_decide(&Role::Agent { thread: thread("stranger") }, &for_operator, &history));
        assert!(!may_decide(&hubie, &for_operator, &history));
        assert!(!may_decide(&lead, &for_operator, &[]));
    }

    #[test]
    fn threads_from_before_get_participants_by_the_same_rules() {
        let hub = Hub::in_memory().unwrap();
        let hubie = Role::Bot { id: "hubie".into(), projects: vec![project()] };
        task_in(&hub, &hubie, "Bot's", "worker");
        task_in(&hub, &Role::Operator, "Mine", "task");
        for id in ["chat", "worker", "task"] {
            hub.apply(&DataActor::App, &ThreadAction::Create { project: project(), meta: meta(id) }).unwrap();
        }
        // The bot's home thread, in its own folder.
        let home = Path::new("/data/bots/hubie");
        hub.apply(&DataActor::App, &ThreadAction::Create { project: home.into(), meta: meta("home") }).unwrap();
        hub.apply(&DataActor::App, &ar_store::bots::BotAction::Create(bot("hubie", "home"))).unwrap();
        // One kept since participants were.
        let kept = Participants::started_by(Participant::Bot("other".into()));
        let new = ThreadMeta { participants: kept.clone(), ..meta("new") };
        hub.apply(&DataActor::App, &ThreadAction::Create { project: project(), meta: new }).unwrap();

        assert_eq!(migrate(&hub).unwrap(), 4);
        let participants = |id: &str| hub.read(|read| read.get::<StoredThread>(id)).unwrap().unwrap().meta.participants;
        let operator = Participants::started_by(Participant::Operator);
        assert_eq!(participants("chat"), operator);
        assert_eq!(participants("home"), operator);
        assert_eq!(participants("task"), operator);
        assert_eq!(participants("worker"), Participants::started_by(Participant::Bot("hubie".into())));
        assert_eq!(participants("new"), kept);
        assert_eq!(migrate(&hub).unwrap(), 0, "once");
    }
}
