//! The status rules and permissions, applied to tasks in memory.

use std::path::PathBuf;

use ar_agents::AgentKind;

use crate::AgentSpec;

use crate::history::{Cause, Change};
use crate::model::{Actor, Assignee, Party, Priority, ReviewAnswer, ReviewRequest, Status, TaskId, ThreadRef, Verdict};
use crate::permissions::Role;
use crate::query::{AssigneeFilter, BOARD_KEEPS_CLOSED, Filter};
use crate::review::{NewReview, ReviewId};
use crate::review_threads::Texts;
use crate::tasks::{AgentChange, Edit, NewTask, Op, Refused, Tasks};

fn project() -> PathBuf {
    PathBuf::from("/work/app")
}

fn thread(id: &str) -> ThreadRef {
    ThreadRef { project: project(), id: id.into() }
}

fn agent() -> AgentSpec {
    AgentSpec { kind: AgentKind::Claude, model: Some("opus".into()), effort: None }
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

fn status(tasks: &Tasks, id: TaskId) -> Status {
    tasks.get(id).unwrap().status
}

fn set(tasks: &mut Tasks, role: &Role, id: TaskId, to: Status) -> Result<(), Refused> {
    tasks.apply(role, Op::SetStatus { id, status: to, comment: None }, 200).map(|_| ())
}

#[test]
fn deleted_tasks_leave_queries_keep_their_links_and_can_be_restored() {
    let mut tasks = Tasks::default();
    let role = Role::Operator;
    let id = create(&mut tasks, &role, NewTask { agent: Some(agent()), ..new("Running") });
    let child = create(&mut tasks, &role, NewTask { parent: Some(id), ..new("Follow-up") });
    let dependent = create(&mut tasks, &role, NewTask { blocked_by: vec![id], ..new("Next") });
    let running = thread("running");
    let attached = thread("context");
    tasks.apply(&role, Op::Start { id, thread: running.clone() }, 101).unwrap();
    tasks.apply(&role, Op::Attach { id, thread: attached.clone(), executing: false }, 102).unwrap();
    let threads = tasks.get(id).unwrap().threads.clone();

    let deletion = tasks.apply(&role, Op::Delete { id, with_subtasks: false }, 200).unwrap();
    assert!(tasks.get(id).is_none());
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks.deleted().iter().map(|task| task.id).collect::<Vec<_>>(), [id]);
    assert!(tasks.list(&Filter::default()).iter().all(|task| task.id != id));
    assert!(tasks.on_board(&Filter::default(), 200).iter().all(|task| task.id != id));
    assert!(tasks.waiting_on_operator(|_| true).iter().all(|task| task.id != id));
    assert!(tasks.children(id).next().is_none());
    assert_eq!(tasks.get(child).unwrap().parent, None);
    assert!(tasks.executed_by(&running).is_none());
    assert!(tasks.attached_to(&attached).next().is_none());
    assert_eq!(crate::sync::on_thread(&tasks, &running, &crate::sync::ThreadEvent::Running), Vec::<Op>::new());
    // The links stay on the hidden task, and nothing starts by itself.
    assert_eq!(tasks.get_including_deleted(id).unwrap().threads, threads);
    assert!(deletion.entries.iter().all(|(_, entry)| !matches!(entry.change, Change::Unlinked { .. })));
    assert_eq!(deletion.start, Vec::<TaskId>::new());
    assert!(
        !crate::sync::effects(&tasks, &deletion).iter().any(|effect| matches!(effect, crate::sync::Effect::Start(_)))
    );
    // What waited for it no longer does, in its history; its status stays.
    assert_eq!(tasks.get(dependent).unwrap().blocked_by, Vec::<TaskId>::new());
    assert_eq!(status(&tasks, dependent), Status::ToDo);
    let freed: Vec<_> =
        deletion.entries.iter().filter(|(task, _)| *task == dependent).map(|(_, entry)| &entry.change).collect();
    assert!(matches!(freed[..], [Change::Set { field: crate::history::Field::BlockedBy, .. }]));

    let restoration = tasks.apply(&role, Op::Restore { id, with_subtasks: false }, 201).unwrap();
    let restored = tasks.get(id).unwrap();
    assert_eq!(restored.title, "Running");
    assert_eq!(restored.status, Status::InDevelopment);
    assert_eq!(restored.threads, threads);
    assert_eq!(tasks.executed_by(&running).map(|task| task.id), Some(id));
    assert_eq!(tasks.attached_to(&attached).map(|task| task.id).collect::<Vec<_>>(), [id]);
    assert_eq!(restoration.entries[0].1.change, Change::Restored);
    assert_eq!(tasks.deleted().len(), 0);
}

#[test]
fn a_cascade_deletes_all_visible_descendants_and_restores_them_together() {
    let mut tasks = Tasks::default();
    let role = Role::Operator;
    let root = create(&mut tasks, &role, new("Root"));
    let child = create(&mut tasks, &role, NewTask { parent: Some(root), ..new("Child") });
    let leaf = create(&mut tasks, &role, NewTask { parent: Some(child), ..new("Leaf") });
    let previously_deleted = create(&mut tasks, &role, NewTask { parent: Some(root), ..new("Old") });
    tasks.apply(&role, Op::Delete { id: previously_deleted, with_subtasks: false }, 101).unwrap();
    let applied = tasks.apply(&role, Op::Delete { id: root, with_subtasks: true }, 102).unwrap();
    assert!(tasks.is_empty());
    assert_eq!(applied.changed(), [root, child, leaf]);
    assert_eq!(tasks.deleted_subtasks(root), [child, leaf]);
    assert_eq!(tasks.deleted()[0].id, root);

    let mut one_by_one = tasks.clone();
    one_by_one.apply(&role, Op::Restore { id: root, with_subtasks: false }, 103).unwrap();
    assert_eq!(one_by_one.all().map(|task| task.id).collect::<Vec<_>>(), [root]);
    one_by_one.apply(&role, Op::Restore { id: child, with_subtasks: false }, 104).unwrap();
    assert_eq!(one_by_one.get(child).unwrap().parent, Some(root));

    tasks.apply(&role, Op::Restore { id: root, with_subtasks: true }, 103).unwrap();
    assert_eq!(tasks.all().map(|task| task.id).collect::<Vec<_>>(), [root, child, leaf]);
    assert_eq!(tasks.get(leaf).unwrap().parent, Some(child));
    assert!(tasks.get(previously_deleted).is_none());
}

#[test]
fn restoring_a_task_whose_thread_moved_on_is_refused_until_it_is_free() {
    let mut tasks = Tasks::default();
    let role = Role::Operator;
    let runner = thread("runner");
    let first = create(&mut tasks, &role, NewTask { agent: Some(agent()), ..new("First") });
    let second = create(&mut tasks, &role, NewTask { agent: Some(agent()), ..new("Second") });
    tasks.apply(&role, Op::Start { id: first, thread: runner.clone() }, 101).unwrap();
    tasks.apply(&role, Op::Delete { id: first, with_subtasks: false }, 102).unwrap();
    tasks.apply(&role, Op::Start { id: second, thread: runner }, 103).unwrap();
    let before = tasks.clone();
    assert!(matches!(
        tasks.apply(&role, Op::Restore { id: first, with_subtasks: false }, 104),
        Err(Refused::Invalid(_))
    ));
    assert_eq!(tasks, before);
    set(&mut tasks, &role, second, Status::Done).unwrap();
    tasks.apply(&role, Op::Restore { id: first, with_subtasks: false }, 105).unwrap();
}

#[test]
fn deleting_one_blocker_keeps_other_dependencies() {
    let mut tasks = Tasks::default();
    let role = Role::Operator;
    let gone = create(&mut tasks, &role, new("Old dependency"));
    let other = create(&mut tasks, &role, new("Current dependency"));
    let waits_for_both = create(&mut tasks, &role, NewTask { blocked_by: vec![gone, other], ..new("Waiting on both") });
    set(&mut tasks, &role, gone, Status::Cancelled).unwrap();
    tasks.apply(&role, Op::Delete { id: gone, with_subtasks: false }, 201).unwrap();

    assert_eq!(tasks.open_blockers(waits_for_both), [other]);
    assert_eq!(status(&tasks, waits_for_both), Status::ToDo);
    set(&mut tasks, &role, other, Status::Done).unwrap();
    assert_eq!(status(&tasks, waits_for_both), Status::ToDo);
    assert_eq!(tasks.open_blockers(waits_for_both), Vec::<TaskId>::new());
}

#[test]
fn bots_and_agents_delete_and_restore_any_task_they_see() {
    let mut tasks = Tasks::default();
    let operator = Role::Operator;
    let agent = Role::Agent { thread: thread("worker") };
    for role in [&bot(), &agent] {
        let theirs = create(&mut tasks, &operator, new("The operator's"));
        let child = create(&mut tasks, &operator, NewTask { parent: Some(theirs), ..new("Its subtask") });
        let dependent = create(&mut tasks, &operator, NewTask { blocked_by: vec![child], ..new("Waits on it") });

        tasks.apply(role, Op::Delete { id: theirs, with_subtasks: true }, 101).unwrap();
        assert_eq!(tasks.deleted_subtasks(theirs), [child]);
        assert_eq!(tasks.get(dependent).unwrap().blocked_by, Vec::<TaskId>::new());
        tasks.apply(role, Op::Restore { id: theirs, with_subtasks: true }, 102).unwrap();
        assert_eq!(tasks.get(child).unwrap().parent, Some(theirs));

        // Without its subtasks, they stay, on their own.
        tasks.apply(role, Op::Delete { id: theirs, with_subtasks: false }, 103).unwrap();
        assert_eq!(tasks.get(child).unwrap().parent, None);
        tasks.apply(role, Op::Restore { id: theirs, with_subtasks: false }, 104).unwrap();
        assert!(tasks.get(theirs).is_some());
    }
}

#[test]
fn bots_and_agents_delete_and_restore_tasks_in_any_project() {
    let mut tasks = Tasks::default();
    let operator = Role::Operator;
    let agent = Role::Agent { thread: thread("worker") };
    let elsewhere = |title| NewTask { project: Some("/other".into()), ..new(title) };
    for role in [&bot(), &agent] {
        let there = create(&mut tasks, &operator, elsewhere("There"));
        tasks.apply(role, Op::Delete { id: there, with_subtasks: false }, 101).unwrap();
        tasks.apply(role, Op::Restore { id: there, with_subtasks: false }, 102).unwrap();
        assert!(tasks.get(there).is_some());

        // With its subtasks in another project too.
        let root = create(&mut tasks, &operator, NewTask { project: None, ..new("Shared") });
        let child = create(&mut tasks, &operator, NewTask { parent: Some(root), ..elsewhere("Subtask") });
        tasks.apply(role, Op::Delete { id: root, with_subtasks: true }, 103).unwrap();
        assert!(tasks.get(root).is_none() && tasks.get(child).is_none());
        tasks.apply(role, Op::Restore { id: root, with_subtasks: true }, 104).unwrap();
        assert!(tasks.get(root).is_some() && tasks.get(child).is_some());
        // A task that isn't deleted can't be restored.
        assert_eq!(
            tasks.apply(role, Op::Restore { id: there, with_subtasks: false }, 105),
            Err(Refused::NotFound(there))
        );
    }
}

#[test]
fn deleting_a_blocker_never_moves_or_starts_dependents() {
    let mut tasks = Tasks::default();
    let operator = Role::Operator;
    let bot = bot();
    let blocker = create(&mut tasks, &bot, new("Blocker"));
    let dependent =
        create(&mut tasks, &bot, NewTask { blocked_by: vec![blocker], agent: Some(agent()), ..new("Pipeline step") });
    let applied = tasks.apply(&operator, Op::Delete { id: blocker, with_subtasks: false }, 101).unwrap();
    assert_eq!(applied.start, Vec::<TaskId>::new());
    assert_eq!(status(&tasks, dependent), Status::ToDo);
    assert_eq!(tasks.get(dependent).unwrap().blocked_by, Vec::<TaskId>::new());
}

#[test]
fn new_tasks_are_numbered_agent_work_goes_to_its_assignee_and_the_operator_watches_theirs() {
    let mut tasks = Tasks::default();
    let by_operator = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("A") });
    let by_bot = create(&mut tasks, &bot(), NewTask { agent: Some(agent()), ..new("B") });
    let for_operator = create(&mut tasks, &bot(), NewTask { assignee: Assignee::operator(), ..new("C") });
    assert_eq!((by_operator, by_bot, for_operator), (TaskId(1), TaskId(2), TaskId(3)));
    let task = |id| tasks.get(id).unwrap();
    assert_eq!(
        (task(by_operator).assignee.clone(), task(by_operator).goes_to_assignee()),
        (Assignee::operator(), true)
    );
    assert_eq!(task(by_bot).assignee, Assignee::Bot { id: "planner".into() });
    assert!(task(by_bot).goes_to_assignee());
    assert!(!task(for_operator).goes_to_assignee(), "plain work is done once completed");
    // The operator watches what they make and what they're given; a bot only when it asks.
    assert_eq!(task(by_operator).watchers, [Party::operator()]);
    assert_eq!(task(by_bot).watchers, []);
    assert_eq!(task(for_operator).watchers, [Party::operator()]);
    assert_eq!(tasks.get(by_bot).unwrap().created_by, Actor::Bot { id: "planner".into() });

    let backlog = create(&mut tasks, &Role::Operator, NewTask { ready: false, ..new("D") });
    assert_eq!(status(&tasks, backlog), Status::Backlog);
    let untitled = tasks.apply(&Role::Operator, Op::Create(new("  ")), 100);
    assert!(matches!(untitled, Err(Refused::Invalid(_))));
    assert_eq!(tasks.next_number(), 5, "a refused task takes no number");
}

#[test]
fn blockers_never_move_a_task() {
    let mut tasks = Tasks::default();
    let first = create(&mut tasks, &Role::Operator, new("Schema"));
    let second = create(&mut tasks, &Role::Operator, NewTask { blocked_by: vec![first], ..new("Migration") });
    let third = create(&mut tasks, &Role::Operator, NewTask { blocked_by: vec![first], ..new("Cleanup") });
    assert_eq!(status(&tasks, second), Status::ToDo);
    assert_eq!(tasks.open_blockers(second), [first]);

    let applied = tasks.apply(&Role::Operator, Op::Complete { id: first, outcome: "Added".into() }, 300).unwrap();
    assert_eq!(status(&tasks, first), Status::Done);
    assert_eq!(status(&tasks, second), Status::ToDo);
    assert_eq!(applied.start, Vec::<TaskId>::new());
    assert_eq!(applied.changed(), [first]);
    assert_eq!(tasks.open_blockers(second), Vec::<TaskId>::new());
    // Nor does one cancelled.
    let fourth = create(&mut tasks, &Role::Operator, new("D"));
    tasks.apply(&Role::Operator, Op::Block { id: third, by: fourth }, 301).unwrap();
    set(&mut tasks, &Role::Operator, fourth, Status::Cancelled).unwrap();
    assert_eq!(status(&tasks, third), Status::ToDo);
    assert_eq!(tasks.open_blockers(third), Vec::<TaskId>::new());
}

#[test]
fn waiting_cycles_are_refused() {
    let mut tasks = Tasks::default();
    let (a, b) = (create(&mut tasks, &Role::Operator, new("A")), create(&mut tasks, &Role::Operator, new("B")));
    tasks.apply(&Role::Operator, Op::Block { id: b, by: a }, 1).unwrap();
    assert_eq!(status(&tasks, b), Status::ToDo);
    assert!(matches!(tasks.apply(&Role::Operator, Op::Block { id: a, by: b }, 1), Err(Refused::Invalid(_))));
    assert!(matches!(tasks.apply(&Role::Operator, Op::Block { id: a, by: a }, 1), Err(Refused::Invalid(_))));
    tasks.apply(&Role::Operator, Op::Unblock { id: b, by: a }, 1).unwrap();
    assert_eq!(tasks.open_blockers(b), Vec::<TaskId>::new());
}

#[test]
fn parents_cant_loop() {
    let mut tasks = Tasks::default();
    let parent = create(&mut tasks, &Role::Operator, new("Parent"));
    let child = create(&mut tasks, &Role::Operator, NewTask { parent: Some(parent), ..new("Child") });
    let looped = tasks.apply(&Role::Operator, Op::SetParent { id: parent, parent: Some(child) }, 1);
    assert!(matches!(looped, Err(Refused::Invalid(_))));
    let own = tasks.apply(&Role::Operator, Op::SetParent { id: parent, parent: Some(parent) }, 1);
    assert!(matches!(own, Err(Refused::Invalid(_))));
}

#[test]
fn a_plan_finishes_with_its_subtasks_and_cancelling_it_cancels_them() {
    let mut tasks = Tasks::default();
    let plan = create(&mut tasks, &bot(), new("Ship search"));
    let one = create(&mut tasks, &bot(), NewTask { parent: Some(plan), ..new("Index") });
    let two = create(&mut tasks, &bot(), NewTask { parent: Some(plan), ..new("UI") });
    let dropped = create(&mut tasks, &bot(), NewTask { parent: Some(plan), ..new("Docs") });
    set(&mut tasks, &bot(), dropped, Status::Cancelled).unwrap();
    tasks.apply(&bot(), Op::Complete { id: one, outcome: "Done".into() }, 1).unwrap();
    assert_eq!(status(&tasks, plan), Status::ToDo);
    assert_eq!(tasks.progress(plan), (1, 2));
    tasks.apply(&bot(), Op::Complete { id: two, outcome: "Done".into() }, 1).unwrap();
    assert_eq!(status(&tasks, plan), Status::Done);

    let other = create(&mut tasks, &Role::Operator, new("Other plan"));
    let child = create(&mut tasks, &Role::Operator, NewTask { parent: Some(other), ..new("Step") });
    let grandchild = create(&mut tasks, &Role::Operator, NewTask { parent: Some(child), ..new("Sub-step") });
    set(&mut tasks, &Role::Operator, other, Status::Cancelled).unwrap();
    assert_eq!(status(&tasks, child), Status::Cancelled);
    assert_eq!(status(&tasks, grandchild), Status::Cancelled);
}

#[test]
fn a_parent_worked_on_in_a_thread_doesnt_finish_by_itself() {
    let mut tasks = Tasks::default();
    let parent = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Refactor") });
    tasks.apply(&Role::Operator, Op::Start { id: parent, thread: thread("a") }, 1).unwrap();
    let child = create(&mut tasks, &Role::Agent { thread: thread("a") }, new("Part"));
    tasks.apply(&Role::Operator, Op::Complete { id: child, outcome: String::new() }, 1).unwrap();
    assert_eq!(status(&tasks, parent), Status::InDevelopment);
}

#[test]
fn starting_links_the_thread_and_one_thread_works_on_one_task() {
    let mut tasks = Tasks::default();
    let first = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("A") });
    let second = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("B") });
    let applied = tasks.apply(&Role::Operator, Op::Start { id: first, thread: thread("a") }, 1).unwrap();
    assert!(applied.entries.iter().any(|(_, e)| e.change == Change::Started { thread: thread("a") }));
    assert_eq!(status(&tasks, first), Status::InDevelopment);
    assert_eq!(tasks.executed_by(&thread("a")).unwrap().id, first);
    let busy = tasks.apply(&Role::Operator, Op::Start { id: second, thread: thread("a") }, 1);
    assert!(matches!(busy, Err(Refused::Invalid(_))));
    // Attached for context is fine.
    tasks.apply(&Role::Operator, Op::Attach { id: second, thread: thread("a"), executing: false }, 1).unwrap();
    assert_eq!(tasks.attached_to(&thread("a")).map(|t| t.id).collect::<Vec<_>>(), [second]);
    // Starting in another thread keeps the first one, attached.
    tasks.apply(&Role::Operator, Op::Start { id: first, thread: thread("b") }, 1).unwrap();
    let links = &tasks.get(first).unwrap().threads;
    assert_eq!(links.executing, Some(thread("b")));
    assert_eq!(links.attached, [thread("a")]);
}

#[test]
fn whoever_plans_the_work_starts_a_task_that_still_waits() {
    let mut tasks = Tasks::default();
    let first = create(&mut tasks, &bot(), new("A"));
    let second = create(&mut tasks, &bot(), NewTask { agent: Some(agent()), blocked_by: vec![first], ..new("B") });
    let develop = Op::SetStatus { id: second, status: Status::InDevelopment, comment: None };
    assert_eq!(tasks.apply(&bot(), develop, 1).unwrap().start, [second]);
    tasks.apply(&bot(), Op::Start { id: second, thread: thread("a") }, 1).unwrap();
    assert_eq!(status(&tasks, second), Status::InDevelopment);
}

#[test]
fn completing_reviewed_work_puts_it_in_review_for_its_reviewer() {
    let mut tasks = Tasks::default();
    let agent_role = Role::Agent { thread: thread("a") };
    let id = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Fix login") });
    tasks.apply(&Role::Operator, Op::Start { id, thread: thread("a") }, 1).unwrap();

    tasks.apply(&agent_role, Op::Complete { id, outcome: "Fixed the redirect".into() }, 2).unwrap();
    assert_eq!(status(&tasks, id), Status::InReview);
    assert_eq!(tasks.get(id).unwrap().outcome.as_deref(), Some("Fixed the redirect"));
    set(&mut tasks, &Role::Operator, id, Status::Done).unwrap();
    assert_eq!(status(&tasks, id), Status::Done);

    // A bot reviews the work it asked for.
    let by_bot = create(&mut tasks, &bot(), NewTask { agent: Some(agent()), ..new("Add search") });
    tasks.apply(&bot(), Op::Start { id: by_bot, thread: thread("b") }, 1).unwrap();
    let worker = Role::Agent { thread: thread("b") };
    tasks.apply(&worker, Op::Complete { id: by_bot, outcome: "Added".into() }, 2).unwrap();
    assert_eq!(status(&tasks, by_bot), Status::InReview);
    set(&mut tasks, &bot(), by_bot, Status::Done).unwrap();
    assert_eq!(status(&tasks, by_bot), Status::Done);
}

#[test]
fn answering_a_review_of_finished_work_moves_the_work() {
    let mut tasks = Tasks::default();
    let agent_role = Role::Agent { thread: thread("a") };
    let work = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Fix login") });
    tasks.apply(&Role::Operator, Op::Start { id: work, thread: thread("a") }, 1).unwrap();
    tasks.apply(&agent_role, Op::Complete { id: work, outcome: "Fixed".into() }, 2).unwrap();
    let ask = |summary: &str| NewReview {
        title: "Review t1".into(),
        ticket: Some(work),
        thread: Some(thread("a")),
        request: ReviewRequest { summary: summary.into(), ..ReviewRequest::default() },
        ..NewReview::default()
    };
    let asked = tasks.apply(&Role::App, Op::RequestReview { review: ask("Fixed"), texts: Texts::new() }, 2).unwrap();
    let review = asked.review.unwrap();
    assert!(asked.review_opened);

    let changes = ReviewAnswer {
        verdict: Verdict::ChangesRequested,
        comment: Some("Test it".into()),
        line_comments: vec![],
        replies: Vec::new(),
    };
    tasks.apply(&Role::Operator, Op::Answer { id: review, answer: changes }, 3).unwrap();
    // Changes requested, the review stays open and the work goes on.
    assert!(tasks.review(review).unwrap().is_open());
    assert_eq!(status(&tasks, work), Status::InDevelopment);

    tasks.apply(&agent_role, Op::Complete { id: work, outcome: "Tested".into() }, 4).unwrap();
    // Asked for again, it's the same review.
    let asked = tasks.apply(&Role::App, Op::RequestReview { review: ask("Tested"), texts: Texts::new() }, 4).unwrap();
    assert_eq!((asked.created, asked.review, asked.review_opened), (None, Some(review), false));
    let approved =
        ReviewAnswer { verdict: Verdict::Approved, comment: None, line_comments: vec![], replies: Vec::new() };
    tasks.apply(&Role::Operator, Op::Answer { id: review, answer: approved.clone() }, 5).unwrap();
    assert_eq!(status(&tasks, work), Status::Done);
    assert!(tasks.apply(&Role::Operator, Op::Answer { id: review, answer: approved }, 6).is_err());
}

#[test]
fn a_question_is_answered_with_one_of_its_choices() {
    let mut tasks = Tasks::default();
    let request = ReviewRequest { choices: vec!["Postgres".into(), "SQLite".into()], ..ReviewRequest::default() };
    let question = NewReview { title: "Which database?".into(), request, ..NewReview::default() };
    let asking = Role::Agent { thread: thread("q") };
    let op = Op::RequestReview { review: question, texts: Texts::new() };
    let id: ReviewId = tasks.apply(&asking, op, 1).unwrap().review.unwrap();
    let wrong = ReviewAnswer {
        verdict: Verdict::Chose("Mongo".into()),
        comment: None,
        line_comments: vec![],
        replies: Vec::new(),
    };
    assert!(matches!(tasks.apply(&Role::Operator, Op::Answer { id, answer: wrong }, 1), Err(Refused::Invalid(_))));
    let right = ReviewAnswer {
        verdict: Verdict::Chose("SQLite".into()),
        comment: None,
        line_comments: vec![],
        replies: Vec::new(),
    };
    tasks.apply(&Role::Operator, Op::Answer { id, answer: right }, 1).unwrap();
    let request = &tasks.review(id).unwrap().request;
    assert_eq!(request.answer.as_ref().unwrap().verdict, Verdict::Chose("SQLite".into()));
}

#[test]
fn agents_make_subtasks_of_their_own_task_by_default_and_file_the_rest_for_triage() {
    let mut tasks = Tasks::default();
    let own = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Refactor") });
    tasks.apply(&Role::Operator, Op::Start { id: own, thread: thread("a") }, 1).unwrap();
    let agent_role = Role::Agent { thread: thread("a") };
    let sub = create(&mut tasks, &agent_role, NewTask { project: None, ..new("Split the module") });
    let sub = tasks.get(sub).unwrap();
    assert_eq!(sub.parent, Some(own));
    assert_eq!(sub.project, Some(project()));
    assert_eq!(sub.created_by, Actor::Agent { thread: thread("a") });

    let idle = Role::Agent { thread: thread("idle") };
    let filed = create(&mut tasks, &idle, new("Flaky test in CI"));
    assert_eq!(status(&tasks, filed), Status::Backlog);
    assert_eq!(tasks.get(filed).unwrap().parent, None);

    let elsewhere = NewTask { project: Some("/other".into()), ..new("X") };
    let elsewhere = create(&mut tasks, &agent_role, elsewhere);
    let elsewhere = tasks.get(elsewhere).unwrap();
    assert_eq!(elsewhere.project, Some("/other".into()));
    assert_eq!(elsewhere.parent, Some(own));

    // It makes subtasks of any task it sees, and assigns them as it likes.
    let others = create(&mut tasks, &Role::Operator, new("The operator's"));
    let under = NewTask { parent: Some(others), assignee: Assignee::Bot { id: "planner".into() }, ..new("Y") };
    let under = create(&mut tasks, &agent_role, under);
    assert_eq!(tasks.get(under).unwrap().parent, Some(others));
    assert_eq!(tasks.get(under).unwrap().assignee, Assignee::Bot { id: "planner".into() });
}

#[test]
fn agents_change_any_task_in_their_project() {
    let mut tasks = Tasks::default();
    let own = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Mine") });
    let other = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Someone else's") });
    let before = create(&mut tasks, &Role::Operator, new("Before"));
    tasks.apply(&Role::Operator, Op::Start { id: own, thread: thread("a") }, 1).unwrap();
    let agent_role = Role::Agent { thread: thread("a") };
    let refused = |tasks: &mut Tasks, op: Op| matches!(tasks.apply(&agent_role, op, 1), Err(Refused::NotAllowed(_)));

    let title = Edit { title: Some("Renamed".into()), ..Edit::default() };
    tasks.apply(&agent_role, Op::Edit { id: other, edit: title }, 1).unwrap();
    tasks
        .apply(&agent_role, Op::Assign { id: other, assignee: Some(Assignee::operator()), agent: AgentChange::Keep }, 1)
        .unwrap();
    tasks.apply(&agent_role, Op::SetParent { id: other, parent: Some(before) }, 1).unwrap();
    tasks.apply(&agent_role, Op::Block { id: other, by: before }, 1).unwrap();
    tasks.apply(&agent_role, Op::Unblock { id: other, by: before }, 1).unwrap();
    tasks.apply(&agent_role, Op::Comment { id: other, text: "I touched its module".into() }, 1).unwrap();
    tasks.apply(&agent_role, Op::Attach { id: other, thread: thread("a"), executing: false }, 1).unwrap();
    let edited = tasks.get(other).unwrap();
    assert_eq!(
        (edited.title.as_str(), &edited.assignee, edited.parent),
        ("Renamed", &Assignee::operator(), Some(before))
    );
    // It starts any task by moving it into development.
    tasks
        .apply(&agent_role, Op::Assign { id: other, assignee: None, agent: AgentChange::Set(Some(agent())) }, 1)
        .unwrap();
    let develop = Op::SetStatus { id: other, status: Status::InDevelopment, comment: None };
    assert_eq!(tasks.apply(&agent_role, develop, 1).unwrap().start, [other]);
    tasks.apply(&agent_role, Op::Complete { id: before, outcome: String::new() }, 1).unwrap();

    // What stays with the operator, the app and reviewers.
    assert!(refused(&mut tasks, Op::Start { id: other, thread: thread("z") }));
    assert!(refused(&mut tasks, Op::Attach { id: other, thread: thread("z"), executing: false }));
    assert!(refused(&mut tasks, Op::Attach { id: other, thread: thread("a"), executing: true }));
}

#[test]
fn a_task_follows_its_thread_to_another_agent() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Index the docs") });
    tasks.apply(&Role::Operator, Op::Start { id, thread: thread("worker") }, 101).unwrap();
    let codex = AgentSpec { kind: AgentKind::Codex, model: Some("gpt-6.2-sol".into()), effort: Some("high".into()) };
    let continued = |reason: Option<&str>| Op::Continue {
        id,
        agent: codex.clone(),
        with: "Codex GPT-6.2-Sol".into(),
        reason: reason.map(str::to_owned),
    };
    // Its bot, the agent that runs it and the operator may all move it; it stays where it was.
    let applied = tasks.apply(&bot(), continued(Some(" Claude Code reached its usage limit ")), 102).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!(task.agent, Some(codex.clone()));
    assert_eq!((task.status, &task.assignee), (Status::InDevelopment, &Assignee::operator()));
    assert_eq!(task.threads.executing, Some(thread("worker")));
    assert_eq!(task.updated, 102);
    // One history entry says with whom and why, by whoever did it; nothing starts or stops.
    let [(_, entry)] = &applied.entries[..] else { panic!("{:?}", applied.entries) };
    assert_eq!(entry.actor, Actor::Bot { id: "planner".into() });
    let change = Change::Continued {
        with: "Codex GPT-6.2-Sol".into(),
        reason: Some("Claude Code reached its usage limit".into()),
    };
    assert_eq!(entry.change, change);
    assert_eq!(applied.start, Vec::<TaskId>::new());
    assert_eq!(
        serde_json::to_value(&entry.change).unwrap(),
        serde_json::json!({
            "type": "continued", "with": "Codex GPT-6.2-Sol", "reason": "Claude Code reached its usage limit"
        })
    );
    assert_eq!(crate::sync::effects(&tasks, &applied), Vec::<crate::sync::Effect>::new());
    let lead = Role::Agent { thread: thread("lead") };
    let applied = tasks.apply(&lead, continued(None), 103).unwrap();
    assert_eq!(applied.entries[0].1.change, Change::Continued { with: "Codex GPT-6.2-Sol".into(), reason: None });
}

#[test]
fn bots_change_any_task_in_any_project() {
    let mut tasks = Tasks::default();
    let other_thread = Role::Agent { thread: thread("someone") };
    let filed = create(&mut tasks, &other_thread, new("Filed by an agent"));
    let theirs = create(&mut tasks, &Role::Operator, NewTask { project: None, ..new("No project") });
    let edit = Edit { title: Some("Scheduled".into()), priority: Some(Priority::High), ..Edit::default() };
    tasks.apply(&bot(), Op::Edit { id: filed, edit }, 1).unwrap();
    tasks.apply(&bot(), Op::Assign { id: filed, assignee: None, agent: AgentChange::Set(Some(agent())) }, 1).unwrap();
    tasks.apply(&bot(), Op::SetParent { id: filed, parent: Some(theirs) }, 1).unwrap();
    tasks.apply(&bot(), Op::Start { id: filed, thread: thread("b") }, 1).unwrap();
    assert_eq!(status(&tasks, filed), Status::InDevelopment);
    tasks.apply(&bot(), Op::Edit { id: theirs, edit: Edit::default() }, 1).unwrap();
    let moved = Edit { project: Some(Some("/other".into())), ..Edit::default() };
    tasks.apply(&bot(), Op::Edit { id: theirs, edit: moved }, 1).unwrap();
    assert_eq!(tasks.get(theirs).unwrap().project, Some("/other".into()));
    // A bot belongs to no project: its tasks have none unless it names one.
    let own = create(&mut tasks, &bot(), NewTask { project: None, ..new("Plan") });
    assert_eq!(tasks.get(own).unwrap().project, None);
    let there = create(&mut tasks, &bot(), NewTask { project: Some("/other".into()), ..new("Fix there") });
    assert_eq!(tasks.get(there).unwrap().project, Some("/other".into()));
}

#[test]
fn every_role_sees_every_project() {
    let mut tasks = Tasks::default();
    let here = create(&mut tasks, &Role::Operator, new("Here"));
    let there = create(&mut tasks, &Role::Operator, NewTask { project: Some("/other".into()), ..new("There") });
    let everywhere = create(&mut tasks, &Role::Operator, NewTask { project: None, ..new("No project") });
    let agent_role = Role::Agent { thread: thread("a") };

    assert_eq!(tasks.list(&Filter::default()).len(), 3);
    // An agent reads, comments on and updates another project's tasks.
    tasks.apply(&agent_role, Op::Comment { id: there, text: "hi".into() }, 1).unwrap();
    tasks.apply(&agent_role, Op::SetParent { id: here, parent: Some(everywhere) }, 1).unwrap();
    let blocked = Op::Block { id: there, by: here };
    tasks.apply(&agent_role, blocked, 1).unwrap();
    // So does a bot.
    tasks.apply(&bot(), Op::Comment { id: there, text: "seen".into() }, 1).unwrap();
    let edit = Edit { title: Some("There, sooner".into()), ..Edit::default() };
    tasks.apply(&bot(), Op::Edit { id: there, edit }, 1).unwrap();
    assert_eq!(tasks.get(there).unwrap().title, "There, sooner");
    let moved = Edit { project: Some(Some(project())), ..Edit::default() };
    tasks.apply(&agent_role, Op::Edit { id: there, edit: moved }, 1).unwrap();
    assert_eq!(tasks.get(there).unwrap().project, Some(project()));
    let own = create(&mut tasks, &agent_role, NewTask { project: None, ..new("Follow-up") });
    assert_eq!(tasks.get(own).unwrap().project, Some(project()));
}

#[test]
fn an_agent_can_reopen_a_done_ticket() {
    let mut tasks = Tasks::default();
    let own = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("C") });
    tasks.apply(&Role::Operator, Op::Start { id: own, thread: thread("a") }, 1).unwrap();
    let agent_role = Role::Agent { thread: thread("a") };
    tasks.apply(&agent_role, Op::Complete { id: own, outcome: "Done".into() }, 1).unwrap();
    // Its work waits on its assignee, and anyone may move it on.
    assert_eq!(status(&tasks, own), Status::InReview);
    set(&mut tasks, &agent_role, own, Status::Done).unwrap();
    set(&mut tasks, &agent_role, own, Status::ToDo).unwrap();
    assert_eq!(status(&tasks, own), Status::ToDo);
}

#[test]
fn what_waits_on_the_operator() {
    let mut tasks = Tasks::default();
    let theirs = create(&mut tasks, &bot(), NewTask { assignee: Assignee::operator(), ..new("Sign the release") });
    let later =
        create(&mut tasks, &Role::Operator, NewTask { assignee: Assignee::operator(), ready: false, ..new("Someday") });
    let review = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Fix") });
    tasks.apply(&Role::Operator, Op::Start { id: review, thread: thread("a") }, 1).unwrap();
    tasks.apply(&Role::Agent { thread: thread("a") }, Op::Complete { id: review, outcome: String::new() }, 1).unwrap();
    let bots_review = create(&mut tasks, &bot(), NewTask { agent: Some(agent()), ..new("Bot's") });
    tasks.apply(&bot(), Op::Start { id: bots_review, thread: thread("b") }, 1).unwrap();
    tasks
        .apply(&Role::Agent { thread: thread("b") }, Op::Complete { id: bots_review, outcome: String::new() }, 1)
        .unwrap();
    let failed = create(&mut tasks, &bot(), NewTask { agent: Some(agent()), ..new("Crashed") });
    tasks.apply(&bot(), Op::Start { id: failed, thread: thread("c") }, 1).unwrap();
    let waiting: Vec<TaskId> = tasks.waiting_on_operator(|t| *t == thread("c")).iter().map(|t| t.id).collect();
    assert!(waiting.contains(&theirs) && waiting.contains(&review) && !waiting.contains(&failed));
    assert!(!waiting.contains(&later) && !waiting.contains(&bots_review));
}

#[test]
fn a_bots_work_can_have_a_code_review_for_the_operator() {
    let mut tasks = Tasks::default();
    let planner = Assignee::Bot { id: "planner".into() };
    // Filed for a bot from the operator's own chat.
    let chat = Role::Agent { thread: thread("chat") };
    let filed = create(&mut tasks, &chat, NewTask { assignee: planner.clone(), ..new("Filed") });
    set(&mut tasks, &Role::Operator, filed, Status::ToDo).unwrap();
    // A code review waits on the bot whose ticket it is, until the bot asks the operator too.
    let work = create(&mut tasks, &bot(), NewTask { assignee: planner, agent: Some(agent()), ..new("Work") });
    assert!(tasks.get(work).unwrap().goes_to_assignee());
    tasks.apply(&bot(), Op::Start { id: work, thread: thread("w") }, 1).unwrap();
    let ask = NewReview { title: "Look at it".into(), ..NewReview::default() };
    let asked = Op::RequestReview { review: ask, texts: Texts::new() };
    let review = tasks.apply(&Role::Agent { thread: thread("w") }, asked, 2).unwrap().review.unwrap();
    assert!(!tasks.review(review).unwrap().awaits_operator());
    let add = Op::AddReviewer { id: review, party: Party::operator(), note: None };
    tasks.apply(&bot(), add, 3).unwrap();
    assert!(tasks.review(review).unwrap().awaits_operator());
    assert_eq!(status(&tasks, work), Status::InReview);
    // The operator's own task, which the bot watches, in review: it waits on the
    // operator, its assignee; watching doesn't make it the bot's.
    let watchers = vec![Party::Bot { id: "planner".into() }];
    let mine = create(&mut tasks, &Role::Operator, NewTask { assignee: Assignee::operator(), watchers, ..new("Mine") });
    assert_eq!(tasks.get(mine).unwrap().watchers, [Party::operator(), Party::Bot { id: "planner".into() }]);
    set(&mut tasks, &Role::Operator, mine, Status::InReview).unwrap();

    let waiting: Vec<TaskId> = tasks.waiting_on_operator(|_| true).iter().map(|t| t.id).collect();
    assert!(!waiting.contains(&filed), "{waiting:?}");
    assert!(waiting.contains(&work), "{waiting:?}");
    assert!(waiting.contains(&mine), "{waiting:?}");
}

#[test]
fn lists_filter_and_sort_by_priority_then_change() {
    let mut tasks = Tasks::default();
    let old = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Fix the login page") });
    let urgent = create(
        &mut tasks,
        &Role::Operator,
        NewTask { priority: Priority::Urgent, assignee: Assignee::operator(), ..new("Renew the cert") },
    );
    tasks.apply(&Role::Operator, Op::Comment { id: old, text: "bump".into() }, 500).unwrap();
    let newer = create(&mut tasks, &Role::Operator, new("Login copy"));

    let all: Vec<TaskId> = tasks.list(&Filter::default()).iter().map(|t| t.id).collect();
    assert_eq!(all, [urgent, old, newer]);
    let login = Filter { text: Some("LOGIN fix".into()), ..Filter::default() };
    assert_eq!(tasks.list(&login).iter().map(|t| t.id).collect::<Vec<_>>(), [old]);
    let claude = Filter { assignee: Some(AssigneeFilter::Agent(AgentKind::Claude)), ..Filter::default() };
    assert_eq!(tasks.list(&claude).iter().map(|t| t.id).collect::<Vec<_>>(), [old]);
    let to_do = Filter { statuses: vec![Status::ToDo], project: Some(Some(project())), ..Filter::default() };
    assert_eq!(tasks.list(&to_do).len(), 3);
}

#[test]
fn the_board_lets_go_of_closed_tasks_after_two_weeks() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, new("Old"));
    let open = create(&mut tasks, &Role::Operator, new("Open"));
    tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Done, comment: None }, 1_000).unwrap();
    let filter = Filter::default();
    assert_eq!(tasks.on_board(&filter, 1_000 + BOARD_KEEPS_CLOSED).len(), 2);
    let later: Vec<TaskId> = tasks.on_board(&filter, 1_001 + BOARD_KEEPS_CLOSED).iter().map(|t| t.id).collect();
    assert_eq!(later, [open]);
}

#[test]
fn history_says_who_changed_what() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, new("Title"));
    let edit = Edit { title: Some("Better title".into()), purpose: Some(String::new()), ..Edit::default() };
    let applied = tasks.apply(&Role::Operator, Op::Edit { id, edit }, 7).unwrap();
    // An unchanged field isn't recorded.
    assert_eq!(applied.entries.len(), 1);
    let (_, entry) = &applied.entries[0];
    assert_eq!(entry.actor, Actor::Operator);
    assert_eq!(entry.at, 7);
    assert_eq!(
        entry.change,
        Change::Set { field: crate::history::Field::Title, from: "Title".into(), to: "Better title".into() }
    );
    assert_eq!(tasks.get(id).unwrap().updated, 7);
}

#[test]
fn a_deleted_bots_open_tasks_become_unassigned_with_a_history_entry() {
    let mut tasks = Tasks::default();
    let operator = Role::Operator;
    let planner = || Assignee::Bot { id: "planner".into() };
    let open = create(&mut tasks, &operator, NewTask { assignee: planner(), ..new("Open") });
    let done = create(&mut tasks, &operator, NewTask { assignee: planner(), ..new("Done") });
    set(&mut tasks, &operator, done, Status::Done).unwrap();
    let other = create(&mut tasks, &operator, NewTask { assignee: Assignee::Bot { id: "other".into() }, ..new("B") });
    let ops = tasks.unassigning_bot("planner");
    assert_eq!(ops.len(), 1);
    for op in ops {
        let applied = tasks.apply(&operator, op, 300).unwrap();
        let (id, entry) = &applied.entries[0];
        assert_eq!(*id, open);
        assert_eq!(entry.actor, Actor::Operator);
        assert!(matches!(
            &entry.change,
            Change::Set { field: crate::history::Field::Assignee, to, .. } if *to == serde_json::json!({"type": "unassigned"})
        ));
    }
    assert_eq!(tasks.get(open).unwrap().assignee, Assignee::Unassigned);
    assert_eq!(tasks.get(done).unwrap().assignee, planner());
    assert_eq!(tasks.get(other).unwrap().assignee, Assignee::Bot { id: "other".into() });
    assert_eq!(tasks.unassigning_bot("planner"), []);
}

#[test]
fn configuring_an_agent_sets_the_party_and_keeps_the_watchers() {
    let mut tasks = Tasks::default();
    let planner = Assignee::Bot { id: "planner".into() };
    let other = Assignee::Bot { id: "other".into() };
    let plain = create(&mut tasks, &Role::Operator, NewTask { assignee: Assignee::operator(), ..new("Plain") });
    assert!(set(&mut tasks, &Role::Operator, plain, Status::InDevelopment).is_err());
    let assign_agent = |id| Op::Assign { id, assignee: None, agent: AgentChange::Set(Some(agent())) };
    let reassign = |id, assignee| Op::Assign { id, assignee: Some(assignee), agent: AgentChange::Keep };

    // Giving an agent to a ticket already held by the operator leaves it with them.
    tasks.apply(&bot(), assign_agent(plain), 2).unwrap();
    let task = tasks.get(plain).unwrap();
    assert_eq!(task.assignee, Assignee::operator());
    assert_eq!(task.agent, Some(agent()));
    assert!(task.goes_to_assignee());

    let ticket = create(&mut tasks, &Role::Operator, NewTask { assignee: other.clone(), ..new("Delegated") });
    tasks.apply(&bot(), assign_agent(ticket), 3).unwrap();
    assert_eq!(tasks.get(ticket).unwrap().assignee, planner);
    assert_eq!(tasks.get(ticket).unwrap().watchers, [Party::operator()]);
    tasks.apply(&Role::Operator, reassign(ticket, other.clone()), 4).unwrap();
    tasks.apply(&Role::Operator, assign_agent(ticket), 5).unwrap();
    assert_eq!(tasks.get(ticket).unwrap().assignee, other);
    let start = Op::SetStatus { id: ticket, status: Status::InDevelopment, comment: None };
    assert_eq!(tasks.apply(&bot(), start, 6).unwrap().start, [ticket]);
    assert_eq!(tasks.get(ticket).unwrap().assignee, other, "starting leaves the existing party in place");

    let new_ticket = create(&mut tasks, &Role::Operator, new("Unowned"));
    tasks.apply(&Role::Operator, assign_agent(new_ticket), 7).unwrap();
    assert_eq!(tasks.get(new_ticket).unwrap().assignee, Assignee::operator());
    tasks.apply(&Role::Operator, reassign(new_ticket, Assignee::Unassigned), 8).unwrap();
    assert_eq!(tasks.get(new_ticket).unwrap().agent, None);
}

#[test]
fn finished_work_waits_in_review_on_its_assignee() {
    let mut tasks = Tasks::default();
    // A bot's worker ticket: the bot assigns it to itself, its agent does it.
    let planner = Assignee::Bot { id: "planner".into() };
    let work = create(&mut tasks, &bot(), NewTask { assignee: planner, agent: Some(agent()), ..new("Index") });
    tasks.apply(&bot(), Op::Start { id: work, thread: thread("w") }, 1).unwrap();
    let worker = Role::Agent { thread: thread("w") };
    tasks.apply(&worker, Op::Complete { id: work, outcome: "Indexed".into() }, 2).unwrap();
    assert_eq!(status(&tasks, work), Status::InReview);
    // It waits on the bot, not in the operator's list, and the worker may still finish it.
    assert_eq!(tasks.waiting_on_operator(|_| false).len(), 0);
    set(&mut tasks, &worker, work, Status::Done).unwrap();

    // The operator's ticket, made by a bot, waits on the operator.
    let mine = NewTask { assignee: Assignee::operator(), agent: Some(agent()), ..new("Mine") };
    let mine = create(&mut tasks, &bot(), mine);
    tasks.apply(&Role::Operator, Op::Start { id: mine, thread: thread("m") }, 3).unwrap();
    tasks.apply(&Role::Agent { thread: thread("m") }, Op::Complete { id: mine, outcome: String::new() }, 4).unwrap();
    assert_eq!(status(&tasks, mine), Status::InReview);
    let waiting: Vec<TaskId> = tasks.waiting_on_operator(|_| false).iter().map(|t| t.id).collect();
    assert_eq!(waiting, [mine]);
    // Anyone may mark it done, as in Linear: a bot finishes the operator's ticket.
    set(&mut tasks, &bot(), mine, Status::Done).unwrap();
    assert_eq!(status(&tasks, mine), Status::Done);
    // A bot completing its own ticket itself finishes it.
    let own = create(&mut tasks, &bot(), NewTask { agent: Some(agent()), ..new("Own") });
    tasks.apply(&bot(), Op::Complete { id: own, outcome: String::new() }, 5).unwrap();
    assert_eq!(status(&tasks, own), Status::Done);
}

#[test]
fn anyone_adds_and_removes_watchers_and_the_operator_watches_what_they_are_given() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &bot(), new("Check access"));
    assert_eq!(tasks.get(id).unwrap().watchers, []);
    let hubie = Party::Bot { id: "hubie".into() };
    let ada = Party::Person { id: "ada".into() };
    for party in [hubie.clone(), ada.clone(), hubie.clone()] {
        tasks.apply(&Role::Operator, Op::SetWatcher { id, party, watch: true }, 1).unwrap();
    }
    assert_eq!(tasks.get(id).unwrap().watchers, [hubie.clone(), ada.clone()]);
    let removed = tasks.apply(&bot(), Op::SetWatcher { id, party: ada.clone(), watch: false }, 2).unwrap();
    assert_eq!(removed.entries[0].1.change, Change::Watching { watch: false, party: Some(ada) });
    assert_eq!(tasks.get(id).unwrap().watchers, std::slice::from_ref(&hubie));
    // Given the ticket, the operator watches it too.
    let assign = Op::Assign { id, assignee: Some(Assignee::operator()), agent: AgentChange::Keep };
    tasks.apply(&bot(), assign, 3).unwrap();
    assert_eq!(tasks.get(id).unwrap().watchers, [hubie, Party::operator()]);
    // A bot watching subscribes as a party; a task thread apart from the people.
    let watch = Op::SetWatch { id, watch: true };
    tasks.apply(&bot(), watch.clone(), 4).unwrap();
    tasks.apply(&Role::Agent { thread: thread("lead") }, watch, 4).unwrap();
    let task = tasks.get(id).unwrap();
    assert!(task.watchers.contains(&Party::Bot { id: "planner".into() }));
    assert_eq!(task.watching_threads, [thread("lead")]);
}

fn hubie() -> Party {
    Party::Bot { id: "hubie".into() }
}

/// A comment that mentions `party` and asks `text`.
fn asking(party: &Party, text: &str) -> String {
    format!("{} {text}", crate::mentions::link(party, "Them"))
}

#[test]
fn blocking_asks_someone_whose_answer_leaves_it_for_its_owner_to_move() {
    let mut tasks = Tasks::default();
    let planner = Assignee::Bot { id: "planner".into() };
    let id = create(&mut tasks, &bot(), NewTask { agent: Some(agent()), assignee: planner, ..new("Ship it") });
    tasks.apply(&bot(), Op::Start { id, thread: thread("w") }, 101).unwrap();
    let worker = Role::Agent { thread: thread("w") };
    // Without someone to ask, it's refused.
    assert!(matches!(set(&mut tasks, &worker, id, Status::Blocked), Err(Refused::Invalid(_))));
    let unasked = Op::SetStatus { id, status: Status::Blocked, comment: Some("Which key?".into()) };
    assert!(matches!(tasks.apply(&worker, unasked, 102), Err(Refused::Invalid(_))));
    assert_eq!(status(&tasks, id), Status::InDevelopment);

    let block = Op::SetStatus { id, status: Status::Blocked, comment: Some(asking(&hubie(), "which key?")) };
    let applied = tasks.apply(&worker, block, 103).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!(
        (task.status, task.waiting_on(), task.unblocks_to),
        (Status::Blocked, &[hubie()][..], Some(Status::InDevelopment))
    );
    let parties = vec![hubie()];
    assert!(matches!(&applied.entries[0].1.change, Change::Comment { .. }));
    assert_eq!(
        applied.entries[1].1.change,
        Change::Status { from: Status::InDevelopment, to: Status::Blocked, cause: Some(Cause::WaitingOn { parties }) }
    );
    // Others' comments leave it waiting.
    tasks.apply(&Role::Operator, Op::Comment { id, text: "Hm".into() }, 104).unwrap();
    assert_eq!(status(&tasks, id), Status::Blocked);
    // The answer leaves it blocked: it's recorded, and it waits on its owner.
    let hubie_role = Role::Bot { id: "hubie".into() };
    let applied = tasks.apply(&hubie_role, Op::Comment { id, text: "The staging key".into() }, 105).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!(
        (task.status, task.asked.len(), task.answered(), task.waiting_on(), task.unblocks_to),
        (Status::Blocked, 0, &[hubie()][..], &[][..], Some(Status::InDevelopment))
    );
    assert_eq!(applied.answered, [(id, hubie())]);
    assert_eq!(applied.entries.len(), 1);
    assert!(matches!(&applied.entries[0].1.change, Change::Comment { .. }));
    // A second comment from them isn't another answer.
    let applied = tasks.apply(&hubie_role, Op::Comment { id, text: "Or the old one".into() }, 106).unwrap();
    assert_eq!(applied.answered, []);
    // Its worker moves it back, and its thread goes on rather than a new start.
    let develop = Op::SetStatus { id, status: Status::InDevelopment, comment: None };
    let applied = tasks.apply(&worker, develop, 107).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!((task.status, task.answered.len(), task.unblocks_to), (Status::InDevelopment, 0, None));
    assert_eq!(applied.start, []);
}

#[test]
fn the_first_of_several_answers_and_anyone_moves_it_on_by_hand() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &bot(), new("Decide the name"));
    let both = format!(
        "{} and {} pick one",
        crate::mentions::link(&Party::operator(), "You"),
        crate::mentions::link(&hubie(), "Hubie")
    );
    tasks.apply(&bot(), Op::SetStatus { id, status: Status::Blocked, comment: Some(both) }, 101).unwrap();
    assert_eq!(tasks.get(id).unwrap().waiting_on(), [Party::operator(), hubie()]);
    assert!(tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == id));
    tasks.apply(&Role::Operator, Op::Comment { id, text: "Lumen".into() }, 102).unwrap();
    // It waits on nobody it asked now, but on its owner to move it.
    let task = tasks.get(id).unwrap();
    assert_eq!(
        (task.status, task.asked.as_slice(), task.answered()),
        (Status::Blocked, &[hubie()][..], &[Party::operator()][..])
    );
    assert_eq!(task.waiting_on(), []);
    // Nobody's, it's the operator's to move on.
    assert!(tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == id));
    set(&mut tasks, &bot(), id, Status::ToDo).unwrap();
    assert!(!tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == id));
    assert_eq!(tasks.get(id).unwrap().asked, []);

    // By hand, it waits on nobody any more.
    tasks
        .apply(&bot(), Op::SetStatus { id, status: Status::Blocked, comment: Some(asking(&hubie(), "ok?")) }, 103)
        .unwrap();
    set(&mut tasks, &Role::Operator, id, Status::Backlog).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!((task.status, task.asked.len(), task.unblocks_to), (Status::Backlog, 0, None));
    // Asking only yourself, or blocking a closed ticket, is refused.
    let own = Op::SetStatus {
        id,
        status: Status::Blocked,
        comment: Some(asking(&Party::Bot { id: "planner".into() }, "hm")),
    };
    assert!(matches!(tasks.apply(&bot(), own, 104), Err(Refused::Invalid(_))));
    set(&mut tasks, &Role::Operator, id, Status::Done).unwrap();
    let closed = Op::SetStatus { id, status: Status::Blocked, comment: Some(asking(&hubie(), "reopen?")) };
    assert!(matches!(tasks.apply(&Role::Operator, closed, 105), Err(Refused::Invalid(_))));
}

#[test]
fn a_mention_asks_until_they_comment_without_blocking() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &bot(), NewTask { assignee: Assignee::Bot { id: "planner".into() }, ..new("Index") });
    let comment = Op::Comment { id, text: asking(&Party::operator(), "is this still wanted?") };
    tasks.apply(&bot(), comment, 101).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!(
        (task.status, task.asked.as_slice(), task.waiting_on()),
        (Status::ToDo, &[Party::operator()][..], &[][..])
    );
    assert!(tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == id));
    tasks.apply(&Role::Operator, Op::Comment { id, text: "Yes".into() }, 102).unwrap();
    assert_eq!(tasks.get(id).unwrap().asked, []);
    assert!(!tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == id));
}

#[test]
fn a_blocked_task_moved_back_by_hand_goes_on_in_its_thread() {
    let mut tasks = Tasks::default();
    let id = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Port") });
    tasks.apply(&Role::Operator, Op::Start { id, thread: thread("w") }, 101).unwrap();
    let block = Op::SetStatus { id, status: Status::Blocked, comment: Some(asking(&hubie(), "access?")) };
    tasks.apply(&Role::Agent { thread: thread("w") }, block, 102).unwrap();
    // The operator's own task, blocked on someone else, doesn't wait on them.
    assert!(!tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == id));
    let develop = Op::SetStatus { id, status: Status::InDevelopment, comment: None };
    let applied = tasks.apply(&Role::Operator, develop, 103).unwrap();
    assert_eq!((status(&tasks, id), applied.start), (Status::InDevelopment, vec![]));
}

#[test]
fn a_task_naming_no_agent_gets_the_apps_pick_as_it_starts_until_one_is_given() {
    use crate::routing::{Pick, Why, route_op};
    let mut tasks = Tasks::default();
    let role = bot();
    let id = create(&mut tasks, &role, NewTask { any_agent: true, ..new("Fix the typo") });
    let task = tasks.get(id).unwrap();
    // An agent does it, so it can start, and its finished work goes to its assignee.
    assert!(task.any_agent && task.agent.is_none() && task.has_agent() && task.goes_to_assignee());
    let pick = |agent| Pick { agent, why: Why::Only };
    let why = |pick: &Pick| format!("{} only", pick.agent.name());
    let op = route_op(tasks.get(id).unwrap(), Some(&pick(AgentKind::Codex)), why).unwrap();
    // Only the app picks.
    assert!(matches!(tasks.apply(&role, op.clone(), 101), Err(Refused::NotAllowed(_))));
    tasks.apply(&Role::App, op, 101).unwrap();
    let codex = AgentSpec { kind: AgentKind::Codex, model: None, effort: None };
    let task = tasks.get(id).unwrap();
    assert_eq!(task.agent, Some(codex.clone()));
    assert!(task.any_agent);
    assert_eq!(task.picked_because.as_deref(), Some("Codex only"));
    // Started in a thread, it keeps the thread's agent.
    tasks.apply(&Role::App, Op::Start { id, thread: thread("w") }, 102).unwrap();
    assert_eq!(route_op(tasks.get(id).unwrap(), Some(&pick(AgentKind::Claude)), why), None);
    // Continuing with another agent at Codex's limit, as someone asked, gives the ticket that agent.
    let claude = AgentSpec { kind: AgentKind::Claude, model: None, effort: None };
    let moved = || Op::Continue {
        id,
        agent: claude.clone(),
        with: "Claude Code".into(),
        reason: Some("Codex hit its 5-hour limit".into()),
    };
    tasks.apply(&role, moved(), 103).unwrap();
    let task = tasks.get(id).unwrap();
    assert!(!task.any_agent && task.picked_because.is_none());
    assert_eq!(task.agent.as_ref(), Some(&claude));
    // An agent given by hand is used as it is, and the app no longer picks.
    let given = AgentChange::Set(Some(agent()));
    tasks.apply(&role, Op::Assign { id, assignee: None, agent: given }, 104).unwrap();
    let task = tasks.get(id).unwrap();
    assert!(!task.any_agent && task.picked_because.is_none());
    assert_eq!(task.agent, Some(agent()));
    let pick_op = Op::Route { id, agent: codex, why: None };
    assert!(matches!(tasks.apply(&Role::App, pick_op, 105), Err(Refused::Invalid(_))));
    // Any agent again leaves the pick to the app.
    tasks.apply(&role, Op::Assign { id, assignee: None, agent: AgentChange::Any }, 106).unwrap();
    let task = tasks.get(id).unwrap();
    assert!(task.any_agent && task.agent.is_none());
    // Continuing with another agent by hand gives it.
    tasks.apply(&Role::App, moved(), 107).unwrap();
    let task = tasks.get(id).unwrap();
    assert!(!task.any_agent && task.picked_because.is_none());
}

#[test]
fn the_strongest_model_is_a_choice_of_the_task() {
    let mut tasks = Tasks::default();
    let role = Role::Operator;
    let id = create(&mut tasks, &role, NewTask { agent: Some(agent()), strongest: true, ..new("Rethink sync") });
    assert!(tasks.get(id).unwrap().strongest);
    let edit = Edit { strongest: Some(false), ..Edit::default() };
    let applied = tasks.apply(&role, Op::Edit { id, edit }, 101).unwrap();
    assert!(!tasks.get(id).unwrap().strongest);
    assert!(
        applied
            .entries
            .iter()
            .any(|(_, entry)| matches!(entry.change, Change::Set { field: crate::history::Field::Strongest, .. }))
    );
}

#[test]
fn to_review_is_what_waits_for_the_operators_review_and_no_more() {
    let mut tasks = Tasks::default();
    let to_review = |tasks: &Tasks| tasks.to_review_by_operator().iter().map(|t| t.id).collect::<Vec<_>>();
    let agent_role = Role::Agent { thread: thread("a") };
    let work = create(&mut tasks, &Role::Operator, NewTask { agent: Some(agent()), ..new("Fix login") });
    tasks.apply(&Role::Operator, Op::Start { id: work, thread: thread("a") }, 1).unwrap();
    assert_eq!(to_review(&tasks), []);
    // Their finished work in review, with no review asked for.
    tasks.apply(&agent_role, Op::Complete { id: work, outcome: "Fixed".into() }, 2).unwrap();
    assert_eq!(to_review(&tasks), [work]);
    // A review asked for waits on them.
    let ask = NewReview {
        title: "Review t1".into(),
        ticket: Some(work),
        thread: Some(thread("a")),
        request: ReviewRequest { summary: "Fixed".into(), ..ReviewRequest::default() },
        ..NewReview::default()
    };
    let review =
        tasks.apply(&Role::App, Op::RequestReview { review: ask, texts: Texts::new() }, 3).unwrap().review.unwrap();
    assert_eq!(to_review(&tasks), [work]);
    // Changes requested: it waits on its author.
    let changes = ReviewAnswer {
        verdict: Verdict::ChangesRequested,
        comment: Some("Test it".into()),
        line_comments: vec![],
        replies: Vec::new(),
    };
    tasks.apply(&Role::Operator, Op::Answer { id: review, answer: changes }, 4).unwrap();
    assert_eq!(to_review(&tasks), []);

    // A bot's work in review waits on the bot; a question waits on them, but not for a review.
    let planner = Assignee::Bot { id: "planner".into() };
    let theirs = create(&mut tasks, &bot(), NewTask { assignee: planner, agent: Some(agent()), ..new("Index") });
    tasks.apply(&bot(), Op::Start { id: theirs, thread: thread("w") }, 5).unwrap();
    tasks.apply(&Role::Agent { thread: thread("w") }, Op::Complete { id: theirs, outcome: String::new() }, 6).unwrap();
    let asked = create(&mut tasks, &bot(), new("Pick a name"));
    tasks.apply(&bot(), Op::Comment { id: asked, text: asking(&Party::operator(), "which?") }, 7).unwrap();
    assert_eq!(to_review(&tasks), []);
    assert!(tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == asked));
}
