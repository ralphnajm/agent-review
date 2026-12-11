//! Tickets' Plans: who writes an approved version and who proposes one,
//! deciding them, what follows on threads, and the data layer keeping them.

use std::path::PathBuf;

use ar_agents::AgentKind;

use crate::data::{self, TaskAction};
use crate::history::{Change, PlanEvent};
use crate::model::{Actor, AgentSpec, Assignee, Status, TaskId, ThreadRef};
use crate::permissions::Role;
use crate::plan::PlanState;
use crate::sync::{self, Effect, Notice};
use crate::tasks::{Applied, NewTask, Op, Tasks};

fn project() -> PathBuf {
    PathBuf::from("/work/app")
}

fn thread(id: &str) -> ThreadRef {
    ThreadRef { project: project(), id: id.into() }
}

fn agent() -> AgentSpec {
    AgentSpec { kind: AgentKind::Claude, model: None, effort: None }
}

fn bot() -> Role {
    Role::Bot { id: "planner".into() }
}

fn new(title: &str) -> NewTask {
    NewTask { title: title.into(), project: Some(project()), ready: true, ..NewTask::default() }
}

fn create(tasks: &mut Tasks, role: &Role, task: NewTask) -> TaskId {
    tasks.apply(role, Op::Create(task), 100).unwrap().created.unwrap()
}

fn states(tasks: &Tasks, id: TaskId) -> Vec<PlanState> {
    tasks.plan(id).map_or_default(|plan| plan.versions.iter().map(|version| version.state).collect())
}

fn write(tasks: &mut Tasks, role: &Role, id: TaskId, text: &str) -> Applied {
    tasks.apply(role, Op::WritePlan { id, text: text.into(), request: None, note: None }, 300).unwrap()
}

fn decide(id: TaskId, version: Option<u32>, approve: bool) -> Op {
    Op::DecidePlan { id, version, approve, note: None, by: None }
}

#[test]
fn a_plan_set_up_front_by_the_assignee_or_the_operator_is_approved() {
    let mut tasks = Tasks::default();
    // A bot's own ticket, with its plan.
    let mine = NewTask {
        assignee: Assignee::Bot { id: "planner".into() },
        agent: Some(agent()),
        plan: Some("1. Read\n2. Change".into()),
        ..new("Fix the parser")
    };
    let id = create(&mut tasks, &bot(), mine);
    let plan = tasks.plan(id).unwrap();
    assert_eq!(plan.approved().map(|version| version.text.as_str()), Some("1. Read\n2. Change"));
    assert_eq!(plan.versions[0].author, Actor::Bot { id: "planner".into() });
    // The operator's plan on anyone's ticket.
    let other = create(&mut tasks, &bot(), NewTask { assignee: Assignee::operator(), ..new("Other") });
    let applied = write(&mut tasks, &Role::Operator, other, "1. Do it");
    assert_eq!(states(&tasks, other), [PlanState::Approved]);
    assert!(matches!(&applied.entries[0].1.change, Change::Plan { version: 1, event: PlanEvent::Written }));
    // Neither waits on anyone.
    assert_eq!(sync::effects(&tasks, &applied), Vec::<Effect>::new());
}

#[test]
fn a_plan_from_someone_else_waits_on_the_assignee_who_approves_it() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Fix the parser") });
    assert_eq!(tasks.get(id).unwrap().assignee, Assignee::operator());
    let applied = write(&mut tasks, &bot(), id, "1. Read");
    assert_eq!(states(&tasks, id), [PlanState::Proposed]);
    // The operator hears that it waits on them.
    assert!(sync::effects(&tasks, &applied).contains(&Effect::NotifyOperator { task: id, notice: Notice::Plan }));
    // Only the assignee (or the operator) decides it.
    let refused = tasks.apply(&bot(), decide(id, None, true), 400).unwrap_err();
    assert!(refused.to_string().contains("the operator's"), "{refused}");
    tasks.apply(&Role::Operator, decide(id, None, true), 400).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Approved]);

    // A bot's ticket: a plan from anyone else waits on the bot, which hears of it.
    let bots = NewTask { assignee: Assignee::Bot { id: "planner".into() }, ..new("Bot's") };
    let id = create(&mut tasks, &bot(), bots);
    let applied = write(&mut tasks, &Role::Agent { thread: thread("helper") }, id, "1. Guess");
    let told = sync::effects(&tasks, &applied);
    assert!(
        matches!(&told[..], [Effect::Notify { to: Actor::Bot { id }, text, .. }] if id == "planner" && text.contains("task_plan")),
        "{told:?}"
    );
    tasks.apply(&bot(), decide(id, Some(1), true), 500).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Approved]);
}

#[test]
fn a_plan_mode_plan_becomes_a_proposed_version_and_approving_it_marks_it_approved() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Fix the parser") });
    let worker = thread("worker");
    tasks.apply(&Role::App, Op::Start { id, thread: worker.clone() }, 200).unwrap();
    let agent = Role::Agent { thread: worker.clone() };
    let submitted = Op::WritePlan { id, text: "1. Read\n2. Change".into(), request: Some("r1".into()), note: None };
    let applied = tasks.apply(&agent, submitted.clone(), 300).unwrap();
    let version = tasks.plan(id).unwrap().for_request("r1").unwrap();
    assert_eq!((version.n, version.state), (1, PlanState::Proposed));
    // Its request reaches the assignee as requests do: nothing more to tell.
    assert_eq!(sync::effects(&tasks, &applied), Vec::<Effect>::new());
    // Asked again (after a restart), it's the same version.
    tasks.apply(&agent, submitted, 310).unwrap();
    assert_eq!(tasks.plan(id).unwrap().versions.len(), 1);

    // Answered in the thread, the app records who approved it.
    let answered = Op::DecidePlan { id, version: Some(1), approve: true, note: None, by: Some(Actor::Operator) };
    assert!(tasks.apply(&bot(), answered.clone(), 400).is_err(), "only the app records it for someone");
    let applied = tasks.apply(&Role::App, answered, 400).unwrap();
    let version = tasks.plan(id).unwrap().version(1).unwrap();
    assert_eq!(version.state, PlanState::Approved);
    assert_eq!(version.decided.as_ref().map(|decided| (&decided.by, decided.at)), Some((&Actor::Operator, 400)));
    assert_eq!(applied.entries[0].1.actor, Actor::Operator);

    // Its next plan, sent back on the ticket, answers the request it waits on.
    tasks
        .apply(&agent, Op::WritePlan { id, text: "1. Rewrite".into(), request: Some("r2".into()), note: None }, 500)
        .unwrap();
    let sent_back = Op::DecidePlan { id, version: None, approve: false, note: Some("Too much".into()), by: None };
    let applied = tasks.apply(&Role::Operator, sent_back, 600).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Approved, PlanState::Rejected]);
    assert_eq!(
        sync::effects(&tasks, &applied),
        [Effect::AnswerPlan {
            task: id,
            thread: worker,
            request: "r2".into(),
            approve: false,
            note: Some("Too much".into())
        }]
    );
}

#[test]
fn a_new_version_supersedes_the_old_and_reaches_the_worker() {
    let mut tasks = Tasks::default();
    let with_plan = NewTask { agent: Some(agent()), plan: Some("1. Read".into()), ..new("Fix the parser") };
    let id = create(&mut tasks, &Role::Operator, with_plan);
    let worker = thread("worker");
    tasks.apply(&Role::App, Op::Start { id, thread: worker.clone() }, 200).unwrap();
    tasks.apply(&Role::App, Op::SetStatus { id, status: Status::InDevelopment, comment: None }, 210).unwrap();
    // The worker proposes a change of approach: the approved plan stands meanwhile.
    let agent = Role::Agent { thread: worker.clone() };
    write(&mut tasks, &agent, id, "1. Read\n2. Benchmark");
    assert_eq!(states(&tasks, id), [PlanState::Approved, PlanState::Proposed]);
    assert_eq!(tasks.plan(id).unwrap().approved().unwrap().n, 1);
    // Approved, it supersedes the old, and the worker goes on.
    let applied = tasks.apply(&Role::Operator, decide(id, Some(2), true), 400).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Superseded, PlanState::Approved]);
    assert!(matches!(
        &sync::effects(&tasks, &applied)[..],
        [Effect::Deliver { thread, text, .. }] if *thread == worker && text.contains("go on")
    ));
    // The operator's own new version supersedes it too, and reaches the worker with its text.
    let applied = write(&mut tasks, &Role::Operator, id, "1. Ship it");
    assert_eq!(states(&tasks, id), [PlanState::Superseded, PlanState::Superseded, PlanState::Approved]);
    assert!(matches!(
        &sync::effects(&tasks, &applied)[..],
        [Effect::Deliver { text, .. }] if text.contains("## Approved plan\n\n1. Ship it")
    ));
}

#[test]
fn a_ticket_with_an_approved_plan_starts_with_it_in_its_first_message() {
    let mut tasks = Tasks::default();
    let with_plan = NewTask { agent: Some(agent()), plan: Some("1. Read\n2. Change".into()), ..new("Fix it") };
    let id = create(&mut tasks, &Role::Operator, with_plan);
    let files = crate::FileStore::new(std::env::temp_dir().join("ar-tasks-plan-test"));
    let message = sync::task_message(&tasks, id, &files, &[]).unwrap();
    assert!(message.contains("## Approved plan\n\n1. Read\n2. Change\n\n"), "{message}");
    assert!(message.contains("without planning again"), "{message}");
    // Without one, nothing about a plan.
    let id = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Plain") });
    assert!(!sync::task_message(&tasks, id, &files, &[]).unwrap().contains("plan"));
}

#[test]
fn the_data_layer_keeps_plans_with_their_tasks() {
    let hub = ar_data::Hub::in_memory().unwrap();
    let apply = |role: &Role, op: Op| {
        let action = TaskAction::new(role.clone(), op);
        hub.apply(&data::actor(role), &action).unwrap();
        action.take().unwrap()
    };
    let with_plan = NewTask { plan: Some("1. Read".into()), ..new("Fix it") };
    let (applied, _) = apply(&Role::Operator, Op::Create(with_plan));
    let id = applied.created.unwrap();
    apply(&bot(), Op::WritePlan { id, text: "1. Read twice".into(), request: None, note: None });
    let tasks = hub.read(data::load).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Approved, PlanState::Proposed]);
    let history = hub.read(|read| data::history(read, id)).unwrap();
    let plan_events: Vec<&Change> =
        history.iter().map(|entry| &entry.change).filter(|change| matches!(change, Change::Plan { .. })).collect();
    assert_eq!(plan_events.len(), 2);
}
