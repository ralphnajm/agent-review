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

fn repo() -> PathBuf {
    PathBuf::from("/work/app")
}

fn thread(id: &str) -> ThreadRef {
    ThreadRef { repo: repo(), id: id.into() }
}

fn agent() -> AgentSpec {
    AgentSpec { kind: AgentKind::Claude, model: None, effort: None }
}

fn bot() -> Role {
    Role::Bot { id: "planner".into() }
}

fn new(title: &str) -> NewTask {
    NewTask { title: title.into(), repo: Some(repo()), ready: true, ..NewTask::default() }
}

fn create(tasks: &mut Tasks, role: &Role, task: NewTask) -> TaskId {
    tasks.apply(role, Op::Create(task), 100).unwrap().created.unwrap()
}

fn states(tasks: &Tasks, id: TaskId) -> Vec<PlanState> {
    tasks.plan(id).map_or_default(|plan| plan.versions.iter().map(|version| version.state).collect())
}

fn write(tasks: &mut Tasks, role: &Role, id: TaskId, text: &str) -> Applied {
    tasks.apply(role, Op::WritePlan { id, text: text.into(), note: None }, 300).unwrap()
}

fn decide(id: TaskId, version: Option<u32>, approve: bool) -> Op {
    Op::DecidePlan { id, version, approve, note: None }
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

fn planner_thread() -> ThreadRef {
    thread("planner")
}

fn planner() -> Role {
    Role::Agent { thread: planner_thread() }
}

/// A ticket the owner moved into Planning, its planner (thread `planner`) started on it.
fn planning(tasks: &mut Tasks, assignee: Assignee) -> TaskId {
    let id = create(tasks, &Role::Operator, NewTask { assignee, ..new("Fix the parser") });
    let moved = tasks.apply(&Role::Operator, set_status(id, Status::Planning), 200).unwrap();
    assert!(sync::effects(tasks, &moved).contains(&Effect::Plan(id)));
    tasks.apply(&Role::App, Op::StartPlanning { id, thread: planner_thread() }, 210).unwrap();
    id
}

fn set_status(id: TaskId, status: Status) -> Op {
    Op::SetStatus { id, status, comment: None }
}

fn delivered_to_planner(effects: &[Effect], needle: &str) -> bool {
    effects.iter().any(|effect| {
        matches!(effect, Effect::Deliver { thread, text, .. } if *thread == planner_thread() && text.contains(needle))
    })
}

#[test]
fn moving_a_ticket_to_planning_starts_its_planner_unless_the_app_does_it_or_it_has_no_repo() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, new("Fix the parser"));
    // The app moving it (a worker's lifecycle, say) starts nothing.
    let applied = tasks.apply(&Role::App, set_status(id, Status::Planning), 200).unwrap();
    assert_eq!(applied.plan, Vec::<TaskId>::new());
    assert_eq!(sync::effects(&tasks, &applied), Vec::<Effect>::new());
    // Its owner moving it back and in again does start it.
    tasks.apply(&Role::Operator, set_status(id, Status::ToDo), 210).unwrap();
    let applied = tasks.apply(&Role::Operator, set_status(id, Status::Planning), 220).unwrap();
    assert_eq!(sync::effects(&tasks, &applied), [Effect::Plan(id)]);
    // A planner reads the code: it needs a repo.
    let none = create(&mut tasks, &Role::Operator, NewTask { title: "No repo".into(), ..NewTask::default() });
    let refused = tasks.apply(&Role::Operator, set_status(none, Status::Planning), 230).unwrap_err();
    assert!(refused.to_string().contains("no repo"), "{refused}");
    assert_eq!(tasks.get(none).unwrap().status, Status::Backlog);
    // Already in its plan flow, it doesn't start a second planner.
    tasks.apply(&Role::App, Op::StartPlanning { id, thread: planner_thread() }, 240).unwrap();
    tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read".into(), note: None }, 250).unwrap();
    assert_eq!(tasks.get(id).unwrap().status, Status::Blocked);
    let applied = tasks.apply(&Role::Operator, set_status(id, Status::Planning), 260).unwrap();
    assert_eq!(applied.plan, Vec::<TaskId>::new());
}

#[test]
fn a_version_from_the_planner_blocks_the_ticket_on_its_owner_with_one_notice() {
    let mut tasks = Tasks::default();
    let id = planning(&mut tasks, Assignee::operator());
    assert_eq!(tasks.get(id).unwrap().threads.planner, Some(planner_thread()));
    // Its turns are not the ticket's worker's: nothing executes it.
    assert_eq!(tasks.get(id).unwrap().threads.executing, None);
    let applied =
        tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read\n2. Change".into(), note: None }, 300).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Proposed]);
    let task = tasks.get(id).unwrap();
    assert_eq!((task.status, task.unblocks_to), (Status::Blocked, Some(Status::Planning)));
    assert!(task.in_plan_flow());
    assert_eq!(task.waiting_on(), [crate::model::Party::operator()]);
    let effects = sync::effects(&tasks, &applied);
    let notices = effects.iter().filter(|effect| matches!(effect, Effect::NotifyOperator { .. })).count();
    assert_eq!(notices, 1, "{effects:?}");
    assert!(effects.contains(&Effect::NotifyOperator { task: id, notice: Notice::Plan }));
    // The planner itself is told nothing: its turn ends with the plan.
    assert!(!effects.iter().any(|effect| matches!(effect, Effect::Deliver { .. })), "{effects:?}");
}

#[test]
fn sending_a_plan_back_returns_to_planning_and_the_next_version_blocks_again() {
    let mut tasks = Tasks::default();
    let id = planning(&mut tasks, Assignee::operator());
    tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read".into(), note: None }, 300).unwrap();
    let send_back = Op::DecidePlan { id, version: None, approve: false, note: Some("Too small".into()) };
    let applied = tasks.apply(&Role::Operator, send_back, 400).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Rejected]);
    let task = tasks.get(id).unwrap();
    assert_eq!((task.status, task.unblocks_to, task.asked.is_empty()), (Status::Planning, None, true));
    // The note goes to the same planner thread, and no new planner starts.
    let effects = sync::effects(&tasks, &applied);
    assert!(delivered_to_planner(&effects, "Too small"), "{effects:?}");
    assert!(!effects.iter().any(|effect| matches!(effect, Effect::Plan(_) | Effect::StopTurn(_))), "{effects:?}");
    // Its next version blocks the ticket again.
    tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read\n2. Change".into(), note: None }, 500).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Rejected, PlanState::Proposed]);
    assert_eq!(tasks.get(id).unwrap().status, Status::Blocked);
    assert!(tasks.get(id).unwrap().in_plan_flow());
}

#[test]
fn the_owners_comment_while_the_plan_waits_goes_to_the_planner_and_its_next_version_blocks_again() {
    let mut tasks = Tasks::default();
    let id = planning(&mut tasks, Assignee::operator());
    tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read".into(), note: None }, 300).unwrap();
    let applied = tasks.apply(&Role::Operator, Op::Comment { id, text: "Also cover the lexer".into() }, 350).unwrap();
    let effects = sync::effects(&tasks, &applied);
    assert!(delivered_to_planner(&effects, "Also cover the lexer"), "{effects:?}");
    // It stays blocked on them, waiting for the next version.
    assert_eq!(tasks.get(id).unwrap().status, Status::Blocked);
    tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read\n2. Lexer".into(), note: None }, 400).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!((task.status, task.unblocks_to), (Status::Blocked, Some(Status::Planning)));
    assert_eq!(states(&tasks, id), [PlanState::Superseded, PlanState::Proposed]);
    assert_eq!(task.waiting_on(), [crate::model::Party::operator()]);
}

#[test]
fn approving_the_plan_moves_the_ticket_to_to_do_without_starting_it_and_ends_the_planner() {
    let mut tasks = Tasks::default();
    let id = planning(&mut tasks, Assignee::operator());
    tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read".into(), note: None }, 300).unwrap();
    let applied = tasks.apply(&Role::Operator, decide(id, None, true), 400).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Approved]);
    assert_eq!(tasks.get(id).unwrap().status, Status::ToDo);
    assert_eq!(applied.start, Vec::<TaskId>::new());
    let effects = sync::effects(&tasks, &applied);
    assert!(!effects.iter().any(|effect| matches!(effect, Effect::Start(_))), "{effects:?}");
    // The planner's run is over, as a done thread's is.
    assert!(effects.contains(&Effect::StopTurn(planner_thread())), "{effects:?}");
    assert!(effects.contains(&Effect::MarkThreadDone(planner_thread())), "{effects:?}");
}

#[test]
fn the_owner_writing_the_plan_themselves_while_it_is_made_approves_it_as_written() {
    let mut tasks = Tasks::default();
    let id = planning(&mut tasks, Assignee::operator());
    let applied = write(&mut tasks, &Role::Operator, id, "1. My own plan");
    assert_eq!(states(&tasks, id), [PlanState::Approved]);
    assert_eq!(tasks.get(id).unwrap().status, Status::ToDo);
    assert!(sync::effects(&tasks, &applied).contains(&Effect::StopTurn(planner_thread())));
}

#[test]
fn a_bots_ticket_blocks_on_the_bot_which_hears_it_and_decides_the_plan() {
    let mut tasks = Tasks::default();
    let id = planning(&mut tasks, Assignee::Bot { id: "planner".into() });
    let applied = tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read".into(), note: None }, 300).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!((task.status, task.unblocks_to), (Status::Blocked, Some(Status::Planning)));
    assert_eq!(task.waiting_on(), [crate::model::Party::Bot { id: "planner".into() }]);
    let effects = sync::effects(&tasks, &applied);
    // The bot is told in its batch; the operator is never asked about a bot's ticket.
    assert!(
        effects.iter().any(|effect| matches!(effect,
            Effect::Notify { to: Actor::Bot { id }, text, .. } if id == "planner" && text.contains("task_plan") && text.contains("blocked on you"))),
        "{effects:?}"
    );
    assert!(
        !effects.iter().any(|effect| matches!(effect, Effect::NotifyOperator { notice: Notice::Plan, .. })),
        "{effects:?}"
    );
    // Only the bot (or the operator) decides; the bot's send-back reaches the planner.
    assert!(tasks.apply(&Role::Agent { thread: thread("helper") }, decide(id, None, true), 350).is_err());
    let send_back = Op::DecidePlan { id, version: None, approve: false, note: Some("Cover errors".into()) };
    let applied = tasks.apply(&bot(), send_back, 400).unwrap();
    assert!(delivered_to_planner(&sync::effects(&tasks, &applied), "Cover errors"));
    assert_eq!(tasks.get(id).unwrap().status, Status::Planning);
    tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read\n2. Errors".into(), note: None }, 500).unwrap();
    tasks.apply(&bot(), decide(id, None, true), 600).unwrap();
    assert_eq!(tasks.get(id).unwrap().status, Status::ToDo);
}

#[test]
fn leaving_planning_for_anywhere_else_ends_the_planner() {
    for to in [Status::Backlog, Status::Cancelled, Status::InDevelopment] {
        let mut tasks = Tasks::default();
        let id = planning(&mut tasks, Assignee::operator());
        let applied = tasks.apply(&Role::Operator, set_status(id, to), 300).unwrap();
        let effects = sync::effects(&tasks, &applied);
        assert!(effects.contains(&Effect::StopTurn(planner_thread())), "{to:?}: {effects:?}");
        assert!(effects.contains(&Effect::MarkThreadDone(planner_thread())), "{to:?}: {effects:?}");
    }
}

#[test]
fn the_planners_own_turns_never_move_the_ticket() {
    let mut tasks = Tasks::default();
    let id = planning(&mut tasks, Assignee::operator());
    for event in [
        sync::ThreadEvent::Running,
        sync::ThreadEvent::TurnEnded { last_reply: None, more_waiting: false, background: false },
        sync::ThreadEvent::Interrupted,
        sync::ThreadEvent::Failed { error: "boom".into() },
        sync::ThreadEvent::MarkedDone,
    ] {
        assert!(sync::on_thread(&tasks, &planner_thread(), &event).is_empty(), "{event:?}");
    }
    assert_eq!(tasks.get(id).unwrap().status, Status::Planning);
}

#[test]
fn building_starts_from_the_approved_plan_and_a_ticket_without_one_starts_without() {
    let files = crate::FileStore::new(std::env::temp_dir().join("ar-tasks-plan-test"));
    let mut tasks = Tasks::default();
    let id = planning(&mut tasks, Assignee::operator());
    tasks.apply(&planner(), Op::WritePlan { id, text: "1. Read\n2. Change".into(), note: None }, 300).unwrap();
    tasks.apply(&Role::Operator, decide(id, None, true), 400).unwrap();
    // To do, then development: the worker builds it.
    let applied = tasks.apply(&Role::Operator, set_status(id, Status::InDevelopment), 500).unwrap();
    assert_eq!(sync::effects(&tasks, &applied), [Effect::Start(id)]);
    let message = sync::task_message(&tasks, id, &files, &[]).unwrap();
    assert!(message.contains("## Approved plan\n\n1. Read\n2. Change"), "{message}");
    assert!(message.contains("build it"), "{message}");
    // A ticket with no plan goes straight to development, and its message says nothing of one.
    let plain = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Plain") });
    let applied = tasks.apply(&Role::Operator, set_status(plain, Status::InDevelopment), 600).unwrap();
    assert_eq!(sync::effects(&tasks, &applied), [Effect::Start(plain)]);
    assert!(!sync::task_message(&tasks, plain, &files, &[]).unwrap().contains("plan"));
}

#[test]
fn a_proposal_nobody_approved_is_not_in_the_workers_brief() {
    let files = crate::FileStore::new(std::env::temp_dir().join("ar-tasks-plan-test"));
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Fix it") });
    write(&mut tasks, &bot(), id, "1. A guess");
    assert_eq!(states(&tasks, id), [PlanState::Proposed]);
    assert!(!sync::task_message(&tasks, id, &files, &[]).unwrap().contains("A guess"));
}

#[test]
fn the_planners_first_message_says_what_it_is_and_what_not_to_do() {
    let files = crate::FileStore::new(std::env::temp_dir().join("ar-tasks-plan-test"));
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, NewTask { purpose: "Handle trailing commas".into(), ..new("Fix it") });
    let message = sync::planner_message(&tasks, id, &files, &[]).unwrap();
    assert!(message.contains("Handle trailing commas"), "{message}");
    assert!(message.contains("planner"), "{message}");
    assert!(message.contains("task_plan"), "{message}");
    assert!(!message.contains("task_complete"), "{message}");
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
    assert!(message.contains("build it"), "{message}");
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
    apply(&bot(), Op::WritePlan { id, text: "1. Read twice".into(), note: None });
    let tasks = hub.read(data::load).unwrap();
    assert_eq!(states(&tasks, id), [PlanState::Approved, PlanState::Proposed]);
    let history = hub.read(|read| data::history(read, id)).unwrap();
    let plan_events: Vec<&Change> =
        history.iter().map(|entry| &entry.change).filter(|change| matches!(change, Change::Plan { .. })).collect();
    assert_eq!(plan_events.len(), 2);
}
