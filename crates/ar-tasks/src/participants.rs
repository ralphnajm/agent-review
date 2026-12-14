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
use ar_store::bots::Bot;
use ar_store::thread_data::{self, StoredThread};
use ar_store::threads::{Participant, Participants};

use crate::history::{Change, Entry};
use crate::model::{Actor, Assignee, Party, Status, Task, ThreadRef};
use crate::permissions::Role;
use crate::tasks::{Op, Refused as TaskRefused};

/// Stores a bot with `id` and `name` in `hub`, as tests' bots that tickets name.
#[cfg(test)]
pub(crate) fn store_bot(hub: &ar_data::Hub, id: &str, name: &str) {
    let bot: Bot = serde_json::from_value(serde_json::json!({
        "version": 3, "id": id, "name": name, "agent": "claude", "thread": format!("{id}-home"), "created": 1
    }))
    .unwrap();
    hub.apply(&ar_data::Actor::App, &ar_store::bots::BotAction::Create(bot)).unwrap();
}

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
        && stored.repo_key == thread_data::repo_key(&thread.repo)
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

/// The id of the bot `text` names: its id, else its name (in any case). Refused
/// when no bot is so named, or several are: a name two bots share isn't guessed.
pub fn resolve_bot(bots: &[Bot], text: &str) -> Result<String, TaskRefused> {
    let text = text.trim();
    if bots.iter().any(|bot| bot.id == text) {
        return Ok(text.to_owned());
    }
    let named: Vec<&str> =
        bots.iter().filter(|bot| bot.name.eq_ignore_ascii_case(text)).map(|bot| bot.id.as_str()).collect();
    match named.as_slice() {
        [id] => Ok((*id).to_owned()),
        [] => {
            let all: Vec<String> = bots.iter().map(|bot| format!("{} ({})", bot.name, bot.id)).collect();
            Err(TaskRefused::Invalid(format!("No bot {text}: give a bot's id or name, one of {}", all.join(", "))))
        }
        ids => Err(TaskRefused::Invalid(format!(
            "More than one bot is named {text}: give its id, one of {}",
            ids.join(", ")
        ))),
    }
}

/// Writes the bots `op` names by their ids: a bot may be given by its name
/// (`bot:Genie`), but a ticket's assignee, watchers and reviewers are kept by
/// id, which is what its threads' participants and the acting role match.
pub(crate) fn resolve_bots(op: &mut Op, bots: &[Bot]) -> Result<(), TaskRefused> {
    let party = |party: &mut Party| -> Result<(), TaskRefused> {
        if let Party::Bot { id } = party {
            *id = resolve_bot(bots, id)?;
        }
        Ok(())
    };
    let assignee = |assignee: &mut Assignee| -> Result<(), TaskRefused> {
        if let Assignee::Bot { id } = assignee {
            *id = resolve_bot(bots, id)?;
        }
        Ok(())
    };
    match op {
        Op::Create(new) => {
            assignee(&mut new.assignee)?;
            new.watchers.iter_mut().try_for_each(party)
        }
        Op::Assign { assignee: Some(named), .. } => assignee(named),
        Op::SetWatcher { party: named, .. } | Op::AddReviewer { party: named, .. } => party(named),
        _ => Ok(()),
    }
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

/// The open and closed tickets assigned to a bot by a name that isn't an id
/// (`bot:Genie` before the data layer resolved names), each with the id of
/// the one bot of that name. A name no bot or several bots bear stays.
pub fn named_assignees(read: &ar_data::Reader<'_>) -> Result<Vec<(Task, String)>, Error> {
    let bots = ar_store::bots::all(read)?;
    Ok(read
        .all::<Task>()?
        .into_iter()
        .filter_map(|task| {
            let Assignee::Bot { id } = &task.assignee else { return None };
            if bots.iter().any(|bot| bot.id == *id) {
                return None;
            }
            let resolved = resolve_bot(&bots, id).ok()?;
            Some((task, resolved))
        })
        .collect())
}

/// Keeps the tickets [`named_assignees`] finds by their bots' ids; a ticket's
/// worker thread then follows its assignee ([`MigrateParticipants`]).
#[derive(Debug)]
pub struct ResolveBotAssignees;

impl Action for ResolveBotAssignees {
    fn name(&self) -> &'static str {
        "task.resolve_bot_assignees"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for (mut task, id) in named_assignees(&tx.read()).map_err(crate::data::invalid)? {
            task.assignee = Assignee::Bot { id };
            tx.put(&task);
        }
        Ok(())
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
    let mut tickets = BTreeMap::<_, &Task>::new();
    for task in tasks.all() {
        let Some(executing) = &task.threads.executing else { continue };
        let key = (executing.id.as_str(), thread_data::repo_key(&executing.repo));
        let rank = |task: &Task| (task.is_open(), task.updated, task.id);
        let owner = tickets.entry(key).or_insert(task);
        if rank(task) > rank(owner) {
            *owner = task;
        }
    }
    Ok(thread_data::all(read)?
        .into_iter()
        .filter_map(|thread| {
            let party = tickets
                .get(&(thread.meta.id.as_str(), thread.repo_key.clone()))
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

    const REPO: &str = "/home/user/repos/demo";

    fn repo() -> PathBuf {
        PathBuf::from(REPO)
    }

    fn thread(id: &str) -> ThreadRef {
        ThreadRef { repo: repo(), id: id.into() }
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
            repo: Some(repo()),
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
        let start = Op::Start { id, thread: ThreadRef { repo: repo(), id: thread.into() } };
        hub.apply(&DataActor::App, &TaskAction::new(Role::App, start)).unwrap();
        hub.read(|read| crate::data::history(read, id)).unwrap()
    }

    /// AH-290: a ticket for `bot:Genie` and one for `bot:flagship-producer` reach the same bot.
    #[test]
    fn a_ticket_for_a_bot_by_name_or_id_is_one_assignment_of_that_bot_told_with_who_made_it() {
        let hub = Hub::in_memory().unwrap();
        store_bot(&hub, "flagship-producer", "Genie");
        store_bot(&hub, "hubie", "Hubie");
        let before = hub.read(crate::data::load).map(|tasks| crate::sync::bot_assignments(&tasks)).unwrap();
        let hubie = Role::Bot { id: "hubie".into() };
        let make = |assignee: &str| {
            let new = NewTask { assignee: Assignee::Bot { id: assignee.into() }, agent: None, ..agent_task("Work") };
            let create = TaskAction::new(hubie.clone(), Op::Create(new));
            hub.apply(&crate::data::actor(&hubie), &create).unwrap();
            create.take().and_then(|(applied, _)| applied.created).unwrap()
        };
        let (by_name, by_id) = (make("Genie"), make("flagship-producer"));
        let tasks = hub.read(crate::data::load).unwrap();
        let now = crate::sync::bot_assignments(&tasks);
        let told = crate::sync::new_bot_assignments(&before, &now, |id| {
            hub.read(|read| crate::data::history(read, id)).unwrap()
        });
        let by = Actor::Bot { id: "hubie".into() };
        let genie = "flagship-producer".to_owned();
        assert_eq!(told, [(by_name, genie.clone(), by.clone()), (by_id, genie, by)]);
    }

    #[test]
    fn reassigning_a_running_ticket_replaces_its_participant_and_request_recipient() {
        let hub = Hub::in_memory().unwrap();
        let hubie = Role::Bot { id: "hubie".into() };
        let reassigned =
            |assignee| Op::Assign { id: crate::TaskId(1), assignee: Some(assignee), agent: AgentChange::Keep };
        hub.apply(&DataActor::App, &ThreadAction::Create { repo: repo(), meta: meta("worker") }).unwrap();
        store_bot(&hub, "manager", "Manager");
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
    fn a_bot_named_by_its_name_is_found_by_its_id_and_never_guessed() {
        let named = |id: &str, name: &str| Bot { name: name.into(), ..bot(id, "h") };
        let bots = [named("flagship-producer", "Genie"), named("hubie", "Hubie"), named("copy", "hubie")];
        assert_eq!(resolve_bot(&bots, "flagship-producer").unwrap(), "flagship-producer");
        assert_eq!(resolve_bot(&bots, "genie").unwrap(), "flagship-producer");
        assert_eq!(resolve_bot(&bots, " Genie ").unwrap(), "flagship-producer");
        // An id is an id even when it's another bot's name.
        assert_eq!(resolve_bot(&bots, "hubie").unwrap().as_str(), "hubie");
        // A name two bots bear is refused, with their ids, on one line.
        let twice = [named("a", "Twin"), named("b", "twin")];
        let refused = resolve_bot(&twice, "TWIN").unwrap_err().to_string();
        assert_eq!(refused, "More than one bot is named TWIN: give its id, one of a, b");
        let unknown = resolve_bot(&bots, "Nobody").unwrap_err().to_string();
        assert!(unknown.starts_with("No bot Nobody: give a bot's id or name"), "{unknown}");
        assert!(!unknown.contains('\n'));
    }

    /// AH-280: Genie (id `flagship-producer`) made a ticket for itself as `bot:Genie`, with its plan.
    #[test]
    fn a_bots_own_ticket_by_its_name_is_assigned_to_its_id_so_its_plan_is_approved_and_its_worker_asks_it() {
        let hub = Hub::in_memory().unwrap();
        store_bot(&hub, "flagship-producer", "Genie");
        hub.apply(&DataActor::App, &ThreadAction::Create { repo: repo(), meta: meta("worker") }).unwrap();
        let genie = Role::Bot { id: "flagship-producer".into() };
        let by_name = Assignee::Bot { id: "Genie".into() };
        let new = NewTask { assignee: by_name.clone(), plan: Some("1. Cherry-pick".into()), ..agent_task("Review") };
        let create = TaskAction::new(genie.clone(), Op::Create(new));
        hub.apply(&crate::data::actor(&genie), &create).unwrap();
        let id = create.take().and_then(|(applied, _)| applied.created).unwrap();
        let develop = Op::SetStatus { id, status: Status::InDevelopment, comment: None };
        hub.apply(&crate::data::actor(&genie), &TaskAction::new(genie.clone(), develop)).unwrap();
        let start = Op::Start { id, thread: thread("worker") };
        hub.apply(&DataActor::App, &TaskAction::new(Role::App, start)).unwrap();

        let tasks = hub.read(crate::data::load).unwrap();
        let task = tasks.get(id).unwrap();
        assert_eq!(task.assignee, Assignee::Bot { id: "flagship-producer".into() });
        // Its plan v1 is approved as written, by its assignee: nothing waits on approval.
        let plan = tasks.plan(id).unwrap();
        assert_eq!(plan.approved().map(|version| version.n), Some(1));
        assert!(plan.proposed().is_none());
        // Its worker's requests go to the bot, which is there to take them.
        let worker = hub.read(|read| read.get::<StoredThread>("worker")).unwrap().unwrap().meta.participants;
        assert_eq!(worker, Participants::started_by(Participant::Bot("flagship-producer".into())));
        assert_eq!(asked_of(&worker, |id| id == "flagship-producer"), AskedOf::Bot("flagship-producer".into()));
        assert!(may_decide(&genie, &worker, &[]));
    }

    #[test]
    fn a_plan_written_later_by_the_bot_on_its_own_ticket_is_approved_too() {
        let hub = Hub::in_memory().unwrap();
        store_bot(&hub, "flagship-producer", "Genie");
        let genie = Role::Bot { id: "flagship-producer".into() };
        let new = NewTask { assignee: Assignee::Bot { id: "Genie".into() }, ..agent_task("Later") };
        let create = TaskAction::new(genie.clone(), Op::Create(new));
        hub.apply(&crate::data::actor(&genie), &create).unwrap();
        let id = create.take().and_then(|(applied, _)| applied.created).unwrap();
        let write = Op::WritePlan { id, text: "1. Do it".into(), request: None, note: None };
        hub.apply(&crate::data::actor(&genie), &TaskAction::new(genie.clone(), write)).unwrap();
        let plan = hub.read(crate::data::load).unwrap().plan(id).cloned().unwrap();
        assert_eq!(plan.approved().map(|version| version.n), Some(1));
        // Reassigned by name later, it resolves the same way; a name no bot bears is refused.
        let assign = |named: &str| Op::Assign {
            id,
            assignee: Some(Assignee::Bot { id: named.into() }),
            agent: AgentChange::Keep,
        };
        store_bot(&hub, "hubie", "Hubie");
        hub.apply(&DataActor::Operator, &TaskAction::new(Role::Operator, assign("HUBIE"))).unwrap();
        let tasks = hub.read(crate::data::load).unwrap();
        assert_eq!(tasks.get(id).unwrap().assignee, Assignee::Bot { id: "hubie".into() });
        let refused = hub.apply(&DataActor::Operator, &TaskAction::new(Role::Operator, assign("Nobody")));
        assert!(refused.unwrap_err().to_string().contains("No bot Nobody"));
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
        let hubie = Role::Bot { id: "hubie".into() };
        let other = Role::Bot { id: "other".into() };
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
        let hubie = Role::Bot { id: "hubie".into() };
        let other = Role::Bot { id: "other".into() };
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
        let hubie = Role::Bot { id: "hubie".into() };
        task_in(&hub, &hubie, "Bot's", "worker");
        task_in(&hub, &Role::Operator, "Mine", "task");
        for id in ["chat", "worker", "task"] {
            hub.apply(&DataActor::App, &ThreadAction::Create { repo: repo(), meta: meta(id) }).unwrap();
        }
        // The bot's home thread, in its own folder.
        let home = Path::new("/data/bots/hubie");
        hub.apply(&DataActor::App, &ThreadAction::Create { repo: home.into(), meta: meta("home") }).unwrap();
        hub.apply(&DataActor::App, &ar_store::bots::BotAction::Create(bot("hubie", "home"))).unwrap();
        // One kept since participants were.
        let kept = Participants::started_by(Participant::Bot("other".into()));
        let new = ThreadMeta { participants: kept.clone(), ..meta("new") };
        hub.apply(&DataActor::App, &ThreadAction::Create { repo: repo(), meta: new }).unwrap();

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
