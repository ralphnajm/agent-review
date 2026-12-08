//! Who a thread's agent works with: its participants (`ar_store::threads::Participants`).
//!
//! A chat the operator starts and a bot's home thread include the operator.
//! A task's executing thread works for the task's assignee. In other threads,
//! the operator joins by writing or answering. Writing also joins a task thread.
//! What a thread's agent asks (questions, a plan, a tool to run) goes to its
//! participants: the operator if they're one, else its bot ([`asked_of`]).
//! Who may decide it from another thread: that bot, or the agent that
//! started the thread's task ([`may_decide`]).

use std::collections::{BTreeMap, BTreeSet};

use ar_data::{Action, Error, Refused, Tx};
use ar_store::thread_data::{self, StoredThread};
use ar_store::threads::{Participant, Participants};

use crate::history::{Change, Entry};
use crate::model::{Actor, Assignee, Status, ThreadRef};
use crate::permissions::Role;

/// The participant a task's agent works for. An unowned task's existing thread
/// can still be operated by the operator.
pub fn task_party(assignee: &Assignee) -> Participant {
    match assignee {
        Assignee::Bot { id } => Participant::Bot(id.clone()),
        Assignee::Person { .. } | Assignee::Unassigned => Participant::Operator,
    }
}

pub(crate) fn write_task_party(tx: &mut Tx<'_>, thread: &ThreadRef, assignee: &Assignee) -> Result<(), Refused> {
    if let Some(mut stored) = tx.read().get::<StoredThread>(&thread.id).map_err(crate::data::invalid)?
        && stored.project_key == thread_data::project_key(&thread.project)
    {
        let party = task_party(assignee);
        if stored.meta.participants.starter() != Some(&party) {
            stored.meta.participants = Participants::started_by(party);
            tx.put(&stored);
        }
    }
    Ok(())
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
        Role::Agent { thread } => {
            participants.bot().is_none() && matches!(mover(history), Some(Actor::Agent { thread: by }) if by == thread)
        }
        Role::Operator | Role::App => false,
    }
}

/// Whether `role` may have a thread with `participants` go on with another
/// agent or model (`thread_continue_with`): the operator, the thread's bot
/// (the one whose task it is), and whoever runs its task, having last moved
/// it into development (`history`, the task's, if it works on one).
pub fn may_continue(role: &Role, participants: &Participants, history: &[Entry]) -> bool {
    match role {
        Role::Operator | Role::App => true,
        Role::Bot { id, .. } => {
            participants.iter().any(|who| *who == Participant::Bot(id.clone())) || mover(history) == Some(&role.actor())
        }
        Role::Agent { .. } => mover(history) == Some(&role.actor()),
    }
}

/// Gives the threads from before participants were kept theirs, and brings
/// ticket threads in step with their tasks' assignees ([`pending`]); the
/// app's data migrations run it.
#[derive(Debug)]
pub struct MigrateParticipants;

impl Action for MigrateParticipants {
    fn name(&self) -> &'static str {
        "task.reconcile_participants"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for (mut thread, participants) in pending(&tx.read()).map_err(crate::data::invalid)? {
            thread.meta.participants = participants;
            tx.put(&thread);
        }
        Ok(())
    }
}

/// The threads whose participants aren't those the rules give them, with those.
pub fn pending(read: &ar_data::Reader<'_>) -> Result<Vec<(StoredThread, Participants)>, Error> {
    let homes: BTreeSet<_> = ar_store::bots::all(read)?.into_iter().map(|bot| bot.thread).collect();
    let tasks = crate::data::load(read)?;
    // An open task takes precedence if the same thread was used by an earlier ticket.
    let mut tickets = BTreeMap::<_, &crate::Task>::new();
    for task in tasks.all() {
        let Some(executing) = &task.threads.executing else { continue };
        let key = (executing.id.as_str(), thread_data::project_key(&executing.project));
        let rank = |task: &crate::Task| (task.is_open(), task.updated, task.id);
        let owner = tickets.entry(key).or_insert(task);
        if rank(task) > rank(owner) {
            *owner = task;
        }
    }
    Ok(thread_data::all(read)?
        .into_iter()
        .filter_map(|thread| {
            let party = tickets
                .get(&(thread.meta.id.as_str(), thread.project_key.clone()))
                .filter(|_| !homes.contains(&thread.meta.id))
                .map(|task| task_party(&task.assignee))
                .or_else(|| thread.meta.participants.is_empty().then_some(Participant::Operator));
            let party = party?;
            (thread.meta.participants.starter() != Some(&party)).then(|| (thread, Participants::started_by(party)))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use ar_agents::AgentKind;
    use ar_store::bots::Bot;
    use ar_store::thread_data::ThreadAction;
    use ar_store::threads::ThreadMeta;

    use super::*;
    use crate::{AgentChange, AgentSpec, NewTask, Op, Role, TaskAction};
    use ar_data::{Actor as DataActor, Hub};

    /// What the app's data migration does: how many threads it gave participants.
    fn migrate(hub: &Hub) -> Result<usize, Error> {
        let count = hub.read(pending)?.len();
        if count > 0 {
            hub.apply(&DataActor::App, &MigrateParticipants)?;
        }
        Ok(count)
    }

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
            agent: Some(AgentSpec { kind: AgentKind::Claude, model: None, effort: None }),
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
    fn reassigning_a_running_ticket_replaces_its_participant_and_request_recipient() {
        let hub = Hub::in_memory().unwrap();
        let hubie = Role::Bot { id: "hubie".into(), projects: vec![project()] };
        let reassigned =
            |assignee| Op::Assign { id: crate::TaskId(1), assignee: Some(assignee), agent: AgentChange::Keep };
        hub.apply(&DataActor::App, &ThreadAction::Create { project: project(), meta: meta("worker") }).unwrap();
        task_in(&hub, &hubie, "Owned by Hubie", "worker");
        let participants = || hub.read(|read| read.get::<StoredThread>("worker")).unwrap().unwrap().meta.participants;
        assert_eq!(asked_of(&participants(), |_| true), AskedOf::Bot("hubie".into()));
        let manager = Assignee::Bot { id: "manager".into() };
        hub.apply(&DataActor::Operator, &TaskAction::new(Role::Operator, reassigned(manager))).unwrap();
        assert_eq!(asked_of(&participants(), |_| true), AskedOf::Bot("manager".into()));
        assert!(!may_decide(&hubie, &participants(), &[]));
        hub.apply(&DataActor::Operator, &TaskAction::new(Role::Operator, reassigned(Assignee::operator()))).unwrap();
        assert_eq!(participants(), Participants::started_by(Participant::Operator));
        assert_eq!(asked_of(&participants(), |_| true), AskedOf::Operator);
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
    fn a_threads_participant_or_whoever_runs_its_task_moves_it_to_another_agent() {
        let hub = Hub::in_memory().unwrap();
        let hubie = Role::Bot { id: "hubie".into(), projects: vec![project()] };
        let other = Role::Bot { id: "other".into(), projects: vec![project()] };
        let for_hubie = Participants::started_by(Participant::Bot("hubie".into()));
        let for_operator = Participants::started_by(Participant::Operator);
        // The bot whose task it is, with or without having started it; not another bot.
        let history = task_in(&hub, &hubie, "Bot's", "worker");
        assert!(may_continue(&hubie, &for_hubie, &history));
        assert!(may_continue(&hubie, &for_hubie, &[]));
        assert!(!may_continue(&other, &for_hubie, &history));
        // The operator always may, in their own threads and in a bot's.
        assert!(may_continue(&Role::Operator, &for_hubie, &history));
        assert!(may_continue(&Role::Operator, &for_operator, &[]));
        // Whoever runs the task: the bot or agent that moved it into development, even
        // when the task is the operator's.
        let history = task_in(&hub, &hubie, "Operator's, run by the bot", "second");
        assert!(may_continue(&hubie, &for_operator, &history));
        assert!(!may_continue(&other, &for_operator, &history));
        let lead = Role::Agent { thread: thread("lead") };
        let history = task_in(&hub, &lead, "Agent's", "helper");
        assert!(may_continue(&lead, &for_operator, &history));
        assert!(may_continue(&lead, &for_hubie, &history));
        assert!(!may_continue(&Role::Agent { thread: thread("stranger") }, &for_operator, &history));
        // A thread without a task is its participants' alone.
        assert!(!may_continue(&lead, &for_operator, &[]));
        assert!(!may_continue(&hubie, &for_operator, &[]));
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
