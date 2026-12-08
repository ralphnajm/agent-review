//! A ticket's one review, as a pull request: it stays open through updates,
//! its comments are threads, and approving it merges its branch.

use std::path::PathBuf;

use ar_agents::AgentKind;
use serde_json::json;

use crate::model::{
    Actor, AgentSpec, Assignee, LineComment, ReviewAnswer, ReviewChange, ReviewFile, ReviewRequest, ReviewSnapshot,
    ReviewState, Status, Task, TaskId, TaskKind, ThreadRef, Verdict,
};
use crate::permissions::Role;
use crate::review_threads::{self, Texts};
use crate::tasks::{NewTask, Op, Refused, Tasks};

fn project() -> PathBuf {
    PathBuf::from("/work/app")
}

fn thread(id: &str) -> ThreadRef {
    ThreadRef { project: project(), id: id.into() }
}

fn worker() -> Role {
    Role::Agent { thread: thread("a") }
}

/// A ticket an agent works on in thread `a`.
fn ticket(tasks: &mut Tasks) -> TaskId {
    ticket_for(tasks, Assignee::Unassigned)
}

/// A ticket an agent works on, for `assignee` (or, unassigned, the operator who makes it).
fn ticket_for(tasks: &mut Tasks, assignee: Assignee) -> TaskId {
    let agent = Some(AgentSpec { kind: AgentKind::Claude, model: None, effort: None });
    let new = NewTask {
        title: "Fix login".into(),
        project: Some(project()),
        agent,
        assignee,
        ready: true,
        ..NewTask::default()
    };
    let id = tasks.apply(&Role::Operator, Op::Create(new), 1).unwrap().created.unwrap();
    tasks.apply(&Role::Operator, Op::Start { id, thread: thread("a") }, 2).unwrap();
    id
}

/// What the work on the branch `fix` shows at `head`: `files` as (path, blob).
fn snapshot(head: &str, files: &[(&str, &str)]) -> ReviewSnapshot {
    ReviewSnapshot {
        base: "base0".into(),
        head: head.into(),
        branch: Some("fix".into()),
        base_branch: Some("main".into()),
        files: files.iter().map(|(path, blob)| ReviewFile { path: (*path).into(), blob: (*blob).into() }).collect(),
        commits: Vec::new(),
        at: 0,
    }
}

fn request(summary: &str, snapshot: Option<ReviewSnapshot>) -> NewTask {
    let request =
        ReviewRequest { summary: summary.into(), completes_parent: true, snapshot, ..ReviewRequest::default() };
    NewTask {
        title: "Login fix".into(),
        kind: TaskKind::Review(request),
        assignee: Assignee::operator(),
        ready: true,
        ..NewTask::default()
    }
}

fn ask(tasks: &mut Tasks, summary: &str, snapshot: Option<ReviewSnapshot>, texts: &[(&str, &str)], at: i64) -> TaskId {
    let texts: Texts = texts.iter().map(|(path, text)| ((*path).to_owned(), (*text).to_owned())).collect();
    let op = Op::RequestReview { review: request(summary, snapshot), texts };
    tasks.apply(&worker(), op, at).unwrap().review.expect("a review")
}

fn on_line(path: &str, line: u32, code: &str, text: &str) -> LineComment {
    LineComment {
        path: path.into(),
        line: Some(line),
        end_line: None,
        old_side: false,
        text: text.into(),
        code: Some(code.into()),
        from: None,
    }
}

fn answer(verdict: Verdict, comment: Option<&str>, line_comments: Vec<LineComment>) -> ReviewAnswer {
    ReviewAnswer { verdict, comment: comment.map(str::to_owned), line_comments }
}

fn review(tasks: &Tasks, id: TaskId) -> &ReviewRequest {
    tasks.get(id).unwrap().review_request().unwrap()
}

fn state(tasks: &Tasks, id: TaskId) -> ReviewState {
    tasks.get(id).unwrap().review_state().unwrap()
}

fn say(id: TaskId, thread: Option<u64>, text: Option<&str>, resolve: Option<bool>) -> Op {
    Op::ReviewComment { id, thread, text: text.map(str::to_owned), resolve, path: None, line: None }
}

fn events(tasks: &Tasks, id: TaskId) -> Vec<&ReviewChange> {
    review(tasks, id).timeline.iter().map(|event| &event.what).collect()
}

#[test]
fn requesting_changes_keeps_the_review_open_and_the_next_request_updates_it() {
    let mut tasks = Tasks::default();
    let work = ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed the redirect", None, &[], 3);
    assert_eq!(state(&tasks, id), ReviewState::WaitingOnReviewer);
    assert!(tasks.get(id).unwrap().awaits_reviewer());

    let changes = answer(Verdict::ChangesRequested, Some("Nearly"), vec![on_line("a.rs", 2, "two", "Why?")]);
    tasks.apply(&Role::Operator, Op::Answer { id, answer: changes }, 4).unwrap();
    assert_eq!(state(&tasks, id), ReviewState::ChangesRequested);
    assert_eq!(tasks.get(id).unwrap().status, Status::ToDo);
    assert!(!tasks.get(id).unwrap().awaits_reviewer());
    assert_eq!(tasks.get(work).unwrap().status, Status::InDevelopment);
    assert_eq!(review(&tasks, id).threads.len(), 2, "what's said on the whole is a thread too");

    // The agent asks again: the same review, waiting on its reviewer.
    let again = ask(&mut tasks, "Explained it", None, &[], 5);
    assert_eq!(again, id);
    assert_eq!(tasks.reviews_of(work).len(), 1);
    assert_eq!(state(&tasks, id), ReviewState::WaitingOnReviewer);
    assert_eq!(tasks.get(work).unwrap().status, Status::InReview);
    assert_eq!(
        events(&tasks, id),
        [
            &ReviewChange::Requested,
            &ReviewChange::Submitted { verdict: Verdict::ChangesRequested, comment: None, threads: vec![1, 2] },
            &ReviewChange::Updated { summary: Some("Explained it".into()), changed: vec![] },
        ]
    );
    // What it first said stays its summary.
    assert_eq!(review(&tasks, id).summary, "Fixed the redirect");
    // Comments without a verdict leave it as it stands.
    let note = answer(Verdict::Commented, Some("One more thing"), vec![]);
    tasks.apply(&Role::Operator, Op::Answer { id, answer: note }, 6).unwrap();
    assert_eq!(state(&tasks, id), ReviewState::WaitingOnReviewer);
    let nothing = answer(Verdict::Commented, None, vec![]);
    assert!(tasks.apply(&Role::Operator, Op::Answer { id, answer: nothing }, 6).is_err());
}

#[test]
fn approving_and_cancelling_end_the_review() {
    let mut tasks = Tasks::default();
    let work = ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", None, &[], 3);
    tasks
        .apply(&Role::Operator, Op::Answer { id, answer: answer(Verdict::Approved, Some("Good"), vec![]) }, 4)
        .unwrap();
    assert_eq!(state(&tasks, id), ReviewState::Approved);
    assert_eq!(tasks.get(work).unwrap().status, Status::Done, "no branch of its own: approved is done");
    assert!(tasks.apply(&Role::Operator, say(id, None, Some("Late"), None), 5).is_err());
    // A closing comment isn't a thread to answer in.
    assert_eq!(review(&tasks, id).threads, Vec::new());

    let mut tasks = Tasks::default();
    let work = ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", None, &[], 3);
    tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Cancelled, comment: None }, 4).unwrap();
    assert_eq!(state(&tasks, id), ReviewState::Cancelled);
    assert_eq!(events(&tasks, id).last(), Some(&&ReviewChange::Cancelled));
    assert!(
        tasks.apply(&Role::Operator, Op::Answer { id, answer: answer(Verdict::Approved, None, vec![]) }, 5).is_err()
    );
    // The ticket can have another one after that, and the earlier one is history.
    let next = ask(&mut tasks, "Fixed, differently", None, &[], 6);
    assert_ne!(next, id);
    assert_eq!(tasks.review_of(work).map(|t| t.id), Some(next));
    assert_eq!(tasks.earlier_reviews_of(work).iter().map(|t| t.id).collect::<Vec<_>>(), [id]);
}

#[test]
fn threads_take_replies_and_are_resolved_and_reopened_by_either_side() {
    let mut tasks = Tasks::default();
    ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", None, &[], 3);
    let changes = answer(Verdict::ChangesRequested, None, vec![on_line("a.rs", 2, "two", "Why?")]);
    tasks.apply(&Role::Operator, Op::Answer { id, answer: changes }, 4).unwrap();

    tasks.apply(&worker(), say(id, Some(1), Some("Because of the redirect"), Some(true)), 5).unwrap();
    let thread = review(&tasks, id).thread(1).unwrap();
    assert_eq!(
        thread.comments.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
        ["Why?", "Because of the redirect"]
    );
    assert_eq!(thread.comments[1].by, Actor::Agent { thread: self::thread("a") });
    assert!(thread.resolved);
    assert_eq!(review(&tasks, id).open_threads().count(), 0);
    // The reviewer opens it again, and says why.
    tasks.apply(&Role::Operator, say(id, Some(1), Some("Not convinced"), Some(false)), 6).unwrap();
    assert!(!review(&tasks, id).thread(1).unwrap().resolved);
    // Either starts a thread of its own, on the review or on a file's line.
    tasks.apply(&worker(), say(id, None, Some("Should I split this?"), None), 7).unwrap();
    let on_file = Op::ReviewComment {
        id,
        thread: None,
        text: Some("This moved".into()),
        resolve: None,
        path: Some("b.rs".into()),
        line: Some(9),
    };
    tasks.apply(&worker(), on_file, 7).unwrap();
    assert_eq!(review(&tasks, id).thread(2).unwrap().place(), "the review");
    assert_eq!(review(&tasks, id).thread(3).unwrap().place(), "b.rs:9");
    assert_eq!(
        events(&tasks, id)[2..],
        [
            &ReviewChange::Resolved { thread: 1 },
            &ReviewChange::Reopened { thread: 1 },
            &ReviewChange::Commented { thread: 2 },
            &ReviewChange::Commented { thread: 3 },
        ]
    );
    // Nothing to say and nothing to do, or a thread that isn't there, is refused.
    assert!(tasks.apply(&worker(), say(id, Some(1), None, None), 8).is_err());
    assert!(tasks.apply(&worker(), say(id, Some(9), Some("?"), None), 8).is_err());
    assert!(tasks.apply(&worker(), say(id, None, None, Some(true)), 8).is_err());
}

#[test]
fn a_thread_whose_lines_changed_in_an_update_is_outdated() {
    let mut tasks = Tasks::default();
    ticket(&mut tasks);
    let first = snapshot("h1", &[("a.rs", "a1"), ("b.rs", "b1"), ("c.rs", "c1")]);
    let id = ask(&mut tasks, "Fixed", Some(first), &[], 3);
    let comments = vec![
        on_line("a.rs", 2, "let total = count + 1;", "Off by one?"),
        on_line("a.rs", 4, "return total;", "Fine"),
        on_line("b.rs", 1, "fn unchanged() {}", "Rename it"),
        LineComment { code: None, ..on_line("c.rs", 3, "", "Written before code was kept") },
        LineComment { line: None, code: None, ..on_line("a.rs", 0, "", "The whole file reads well") },
    ];
    tasks
        .apply(&Role::Operator, Op::Answer { id, answer: answer(Verdict::ChangesRequested, None, comments) }, 4)
        .unwrap();

    // The update rewrites the first line commented on, and moves the second down.
    let second = snapshot("h2", &[("a.rs", "a2"), ("b.rs", "b1"), ("c.rs", "c2")]);
    let a = "use x;\nlet total = count;\n// why\n\nreturn total;\n";
    ask(&mut tasks, "Fixed the count", Some(second), &[("a.rs", a), ("b.rs", "fn unchanged() {}\n")], 5);
    let threads = &review(&tasks, id).threads;
    assert!(threads[0].outdated, "its line changed");
    assert_eq!(threads[0].code.as_deref(), Some("let total = count + 1;"), "shown with the code it was written on");
    assert_eq!((threads[1].outdated, threads[1].line), (false, Some(5)), "its line moved, and it with it");
    assert!(!threads[2].outdated, "its file didn't change");
    assert!(threads[3].outdated, "its file changed, and what it was on isn't known");
    assert!(!threads[4].outdated, "a thread on a whole file stays");
    let ReviewChange::Updated { changed, .. } = events(&tasks, id)[2] else { panic!("an update") };
    assert_eq!(changed, &["a.rs".to_owned(), "c.rs".to_owned()]);
    assert_eq!(review(&tasks, id).snapshot.as_ref().unwrap().head, "h2", "it shows the new head");
    // Outdated, it still takes replies and is resolved.
    tasks.apply(&worker(), say(id, Some(1), Some("Fixed"), Some(true)), 6).unwrap();
    assert!(review(&tasks, id).thread(1).unwrap().is_settled());
}

#[test]
fn approving_work_on_a_branch_waits_for_its_merge_which_finishes_the_ticket() {
    let mut tasks = Tasks::default();
    let work = ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", Some(snapshot("h1", &[("a.rs", "a1")])), &[], 3);
    assert_eq!(review(&tasks, id).merges(), Some(("fix", "main")));
    tasks.apply(&Role::Operator, Op::Answer { id, answer: answer(Verdict::Approved, None, vec![]) }, 4).unwrap();
    assert_eq!(state(&tasks, id), ReviewState::Approved);
    assert!(review(&tasks, id).awaits_merge());
    assert_eq!(tasks.get(work).unwrap().status, Status::InReview);

    // The squash didn't apply: the agent rebased and asks again, and the approval is void.
    let rebased = ask(&mut tasks, "Rebased on main", Some(snapshot("h2", &[("a.rs", "a2")])), &[], 5);
    assert_eq!(rebased, id);
    assert_eq!(state(&tasks, id), ReviewState::WaitingOnReviewer);
    assert_eq!(review(&tasks, id).answer, None);
    tasks.apply(&Role::Operator, Op::Answer { id, answer: answer(Verdict::Approved, None, vec![]) }, 6).unwrap();

    let merged = Op::ReviewMerged { id, commit: "0123456789abcdef".into(), subject: "Fix the login redirect".into() };
    tasks.apply(&worker(), merged.clone(), 7).unwrap();
    assert_eq!(tasks.get(work).unwrap().status, Status::Done);
    assert_eq!(state(&tasks, id), ReviewState::Approved);
    let merge = review(&tasks, id).merged.as_ref().unwrap();
    assert_eq!((merge.short_id(), merge.subject.as_str()), ("0123456", "Fix the login redirect"));
    let last = review(&tasks, id).timeline.last().unwrap();
    assert_eq!(last.by, Actor::Agent { thread: thread("a") });
    assert!(matches!(&last.what, ReviewChange::Merged { commit, .. } if commit == "0123456789abcdef"));
    // Once.
    assert!(matches!(tasks.apply(&worker(), merged, 8), Err(Refused::Invalid(_))));
    // What it showed stays pinned.
    assert_eq!(review(&tasks, id).snapshot.as_ref().unwrap().head, "h2");
}

#[test]
fn work_merged_without_an_answer_closes_its_review_as_merged() {
    let mut tasks = Tasks::default();
    let work = ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", Some(snapshot("h1", &[("a.rs", "a1")])), &[], 3);
    // The operator asks for the merge without reviewing.
    let unreviewed = answer(Verdict::Merge, None, vec![]);
    tasks.apply(&Role::Operator, Op::Answer { id, answer: unreviewed.clone() }, 4).unwrap();
    assert!(review(&tasks, id).awaits_merge());
    assert_eq!(tasks.get(work).unwrap().status, Status::InReview);
    let merged = |id| Op::ReviewMerged { id, commit: "abcdef0123".into(), subject: "Fix".into() };
    tasks.apply(&worker(), merged(id), 5).unwrap();
    assert_eq!((state(&tasks, id), tasks.get(work).unwrap().status), (ReviewState::Merged, Status::Done));

    // The app finds an open review's work on the base branch: the review follows the branch.
    let mut tasks = Tasks::default();
    let work = ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", Some(snapshot("h1", &[("a.rs", "a1")])), &[], 3);
    tasks.apply(&Role::App, merged(id), 4).unwrap();
    assert_eq!((state(&tasks, id), tasks.get(work).unwrap().status), (ReviewState::Merged, Status::Done));
    // Nobody asked for the merge in the app: the timeline only says it was merged.
    assert_eq!(events(&tasks, id)[1..], [&ReviewChange::Merged { commit: "abcdef0123".into(), subject: "Fix".into() }]);
    assert!(review(&tasks, id).snapshot.is_some(), "its diff is still there to show");

    // A review of work with no branch of its own has nothing to merge.
    let mut tasks = Tasks::default();
    ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", None, &[], 3);
    assert!(tasks.apply(&Role::Operator, Op::Answer { id, answer: unreviewed }, 4).is_err());
}

#[test]
fn an_agent_records_the_answer_the_user_gave_in_its_conversation() {
    let mut tasks = Tasks::default();
    let work = ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", None, &[], 3);
    // Not without the user's words, and not a review of its own.
    let bare = answer(Verdict::Approved, None, vec![]);
    assert!(matches!(tasks.apply(&worker(), Op::Answer { id, answer: bare }, 4), Err(Refused::NotAllowed(_))));
    let comments = answer(Verdict::Commented, Some("Looks odd"), vec![]);
    assert!(tasks.apply(&worker(), Op::Answer { id, answer: comments }, 4).is_err());

    let said = answer(Verdict::Approved, Some("\"Ok you can commit to main\""), vec![]);
    tasks.apply(&worker(), Op::Answer { id, answer: said }, 5).unwrap();
    assert_eq!(state(&tasks, id), ReviewState::Approved);
    assert_eq!(tasks.get(work).unwrap().status, Status::Done);
    let last = review(&tasks, id).timeline.last().unwrap();
    // The timeline says who recorded it, and what the user said.
    assert_eq!(last.by, Actor::Agent { thread: thread("a") });
    assert_eq!(
        last.what,
        ReviewChange::Submitted {
            verdict: Verdict::Approved,
            comment: Some("\"Ok you can commit to main\"".into()),
            threads: vec![]
        }
    );

    // Closing without merging says why, and leaves the ticket where it is.
    let mut tasks = Tasks::default();
    let work = ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", Some(snapshot("h1", &[("a.rs", "a1")])), &[], 3);
    let closed = answer(Verdict::Closed, Some("\"Drop it, t9 replaces this\""), vec![]);
    tasks.apply(&worker(), Op::Answer { id, answer: closed }, 4).unwrap();
    assert_eq!(state(&tasks, id), ReviewState::Closed);
    assert!(!review(&tasks, id).awaits_merge());
    assert_eq!(tasks.get(work).unwrap().status, Status::InReview);
}

#[test]
fn a_bot_reviews_the_tickets_it_reviews_as_the_operator_does() {
    let mut tasks = Tasks::default();
    let bot = Role::Bot { id: "reviewer".into(), projects: vec![project()] };
    let other = Role::Bot { id: "planner".into(), projects: vec![project()] };
    let work = ticket_for(&mut tasks, Assignee::Bot { id: "reviewer".into() });
    let id = ask(&mut tasks, "Fixed", Some(snapshot("h1", &[("a.rs", "a1")])), &[], 3);
    // The review is the bot's to answer, not the operator's to find waiting.
    assert_eq!(tasks.get(id).unwrap().assignee, Assignee::Bot { id: "reviewer".into() });
    assert_eq!(tasks.waiting_on_operator(|_| false), Vec::<&Task>::new());
    let changes = answer(Verdict::ChangesRequested, None, vec![on_line("a.rs", 1, "x", "Name it")]);
    assert!(tasks.apply(&other, Op::Answer { id, answer: changes.clone() }, 4).is_err());
    tasks.apply(&bot, Op::Answer { id, answer: changes }, 4).unwrap();
    tasks.apply(&worker(), say(id, Some(1), Some("Named"), None), 5).unwrap();
    tasks.apply(&bot, say(id, Some(1), None, Some(true)), 6).unwrap();
    assert!(review(&tasks, id).thread(1).unwrap().resolved);
    ask(&mut tasks, "Named it", Some(snapshot("h2", &[("a.rs", "a2")])), &[], 7);
    tasks.apply(&bot, Op::Answer { id, answer: answer(Verdict::Approved, None, vec![]) }, 8).unwrap();
    // Its approval asks for the merge as the operator's does.
    assert!(review(&tasks, id).awaits_merge());
    assert_eq!(tasks.get(work).unwrap().status, Status::InReview);
}

#[test]
fn only_the_app_pins_what_an_old_review_showed() {
    let mut tasks = Tasks::default();
    ticket(&mut tasks);
    let id = ask(&mut tasks, "Fixed", None, &[], 3);
    let pin = |head: &str| Op::PinReview { id, snapshot: snapshot(head, &[("a.rs", "a1")]) };
    assert!(tasks.apply(&worker(), pin("h1"), 4).is_err());
    tasks.apply(&Role::App, pin("h1"), 4).unwrap();
    // What was pinned stays.
    tasks.apply(&Role::App, pin("h2"), 5).unwrap();
    assert_eq!(review(&tasks, id).snapshot.as_ref().unwrap().head, "h1");
}

/// A review as it was kept before reviews stayed open: one task a round.
fn old_review(id: u64, status: &str, at: i64, extra: serde_json::Value) -> Task {
    let mut kind = json!({"type": "review", "summary": format!("Round {id}"), "completes_parent": true});
    let serde_json::Value::Object(extra) = extra else { panic!("{extra} isn't an object") };
    kind.as_object_mut().unwrap().extend(extra);
    serde_json::from_value(json!({
        "id": format!("t{id}"), "title": format!("Login fix {id}"), "project": "/work/app", "parent": "t1",
        "kind": kind, "assignee": {"type": "operator"}, "status": status,
        "created_by": {"type": "agent", "thread": {"project": "/work/app", "id": "a"}},
        "created": at, "updated": at + 5
    }))
    .unwrap()
}

fn old_ticket(status: &str) -> Task {
    serde_json::from_value(json!({
        "id": "t1", "title": "Fix login", "project": "/work/app", "status": status,
        "created_by": {"type": "operator"}, "created": 1, "updated": 2
    }))
    .unwrap()
}

/// Four follow-up reviews of one ticket: changes requested three times, the last still open.
fn chain_of_four() -> Vec<Task> {
    let comment = |text: &str, from: Option<&str>| json!({"path": "a.rs", "line": 4, "text": text, "from": from});
    let changes = |comments: Vec<serde_json::Value>, comment: Option<&str>| json!({"verdict": {"type": "changes_requested"}, "comment": comment, "line_comments": comments});
    vec![
        old_review(
            2,
            "done",
            10,
            json!({"answer": changes(vec![comment("Check for None", None), comment("Rename", None)], Some("Close"))}),
        ),
        // The second round carried both over; its answer kept one open and added another.
        old_review(
            3,
            "done",
            20,
            json!({
                "previous": "t2",
                "carried": [comment("Check for None", Some("t2")), comment("Rename", Some("t2"))],
                "answer": changes(vec![comment("Check for None", Some("t2")), comment("And test it", None)], None)
            }),
        ),
        old_review(
            4,
            "done",
            30,
            json!({
                "previous": "t3",
                "carried": [comment("Check for None", Some("t2")), comment("And test it", Some("t3"))],
                "answer": changes(vec![comment("And test it", Some("t3"))], None)
            }),
        ),
        old_review(5, "to_do", 40, json!({"previous": "t4", "carried": [comment("And test it", Some("t3"))]})),
    ]
}

#[test]
fn a_chain_of_four_follow_up_reviews_becomes_one_review_and_the_old_ids_still_open_it() {
    let mut records = vec![old_ticket("in_review")];
    records.extend(chain_of_four());
    let mut waits: Task = old_ticket("to_do");
    (waits.id, waits.blocked_by) = (TaskId(6), vec![TaskId(3)]);
    records.push(waits);
    let mut tasks = Tasks::new(records, 7);

    let merged = review_threads::merge_chains(&mut tasks);
    assert_eq!(merged.kept, [TaskId(5)]);
    assert_eq!(merged.removed, [(TaskId(2), TaskId(5)), (TaskId(3), TaskId(5)), (TaskId(4), TaskId(5))]);
    // One review on the ticket: the newest's id, so what was open still is.
    assert_eq!(tasks.reviews_of(TaskId(1)).iter().map(|t| t.id).collect::<Vec<_>>(), [TaskId(5)]);
    for old in [2, 3, 4, 5] {
        assert_eq!(tasks.review(TaskId(old)).map(|t| t.id), Some(TaskId(5)), "t{old} opens it");
    }
    assert_eq!(tasks.review(TaskId(1)).map(|t| t.id), None, "a ticket isn't a review");
    assert_eq!(tasks.get(TaskId(6)).unwrap().blocked_by, [TaskId(5)]);

    let review = tasks.get(TaskId(5)).unwrap();
    let request = review.review_request().unwrap();
    assert_eq!((review.title.as_str(), review.created, request.summary.as_str()), ("Login fix 2", 10, "Round 2"));
    assert_eq!(review.review_state(), Some(ReviewState::WaitingOnReviewer));
    assert_eq!(request.aliases, [TaskId(2), TaskId(3), TaskId(4)]);
    assert_eq!((request.previous, request.carried.len()), (None, 0));
    // Its comments are threads: resolved where a later round no longer carried them, outdated otherwise.
    let threads: Vec<(u64, &str, bool, bool)> = request
        .threads
        .iter()
        .map(|thread| (thread.id, thread.comments[0].text.as_str(), thread.resolved, thread.outdated))
        .collect();
    assert_eq!(
        threads,
        [
            (1, "Close", true, false),
            (2, "Check for None", true, false),
            (3, "Rename", true, false),
            (4, "And test it", false, true),
        ]
    );
    // The answers and the follow-ups are its timeline, in order.
    let changes =
        |threads: Vec<u64>| ReviewChange::Submitted { verdict: Verdict::ChangesRequested, comment: None, threads };
    let updated = |summary: &str| ReviewChange::Updated { summary: Some(summary.into()), changed: vec![] };
    let timeline: Vec<(i64, ReviewChange)> =
        request.timeline.iter().map(|event| (event.at, event.what.clone())).collect();
    assert_eq!(
        timeline,
        [
            (10, ReviewChange::Requested),
            (15, changes(vec![1, 2, 3])),
            (20, updated("Round 3")),
            (25, changes(vec![4])),
            (30, updated("Round 4")),
            (35, changes(vec![])),
            (40, updated("Round 5")),
        ]
    );
    // Again changes nothing.
    let before = tasks.clone();
    assert_eq!(review_threads::merge_chains(&mut tasks), review_threads::ChainsMerged::default());
    assert_eq!(tasks, before);
    // And it goes on as any review: the agent's next request updates it.
    let again = NewTask { parent: Some(TaskId(1)), ..self::request("Tested", None) };
    let applied = tasks.apply(&worker(), Op::RequestReview { review: again, texts: Texts::new() }, 50).unwrap();
    assert_eq!((applied.created, applied.review), (None, Some(TaskId(5))));
}

#[test]
fn a_chain_that_ended_with_changes_requested_is_open_again_while_its_ticket_is() {
    let chain = || chain_of_four().into_iter().take(2).collect::<Vec<_>>();
    let mut records = vec![old_ticket("in_development")];
    records.extend(chain());
    let mut tasks = Tasks::new(records, 4);
    review_threads::merge_chains(&mut tasks);
    let review = tasks.get(TaskId(3)).unwrap();
    assert_eq!(review.review_state(), Some(ReviewState::ChangesRequested));
    assert_eq!(tasks.open_review_of(TaskId(1)).map(|t| t.id), Some(TaskId(3)));
    // The last round's comments are open, not outdated: nothing changed since.
    let last = review.review_request().unwrap().threads.last().unwrap();
    assert_eq!((last.comments[0].text.as_str(), last.resolved, last.outdated), ("And test it", false, false));

    // On a ticket that's over, it's closed.
    let mut records = vec![old_ticket("done")];
    records.extend(chain());
    let mut tasks = Tasks::new(records, 4);
    review_threads::merge_chains(&mut tasks);
    assert_eq!(tasks.get(TaskId(3)).unwrap().review_state(), Some(ReviewState::Closed));
}

#[test]
fn separate_reviews_of_a_ticket_stay_separate() {
    let approved = json!({"answer": {"verdict": {"type": "approved"}, "comment": "Good"}});
    let records =
        vec![old_ticket("in_review"), old_review(2, "done", 10, approved), old_review(3, "to_do", 20, json!({}))];
    let mut tasks = Tasks::new(records, 4);
    let merged = review_threads::merge_chains(&mut tasks);
    assert_eq!((merged.kept, merged.removed), (vec![TaskId(2), TaskId(3)], vec![]));
    assert_eq!(tasks.review_of(TaskId(1)).map(|t| t.id), Some(TaskId(3)));
    assert_eq!(tasks.earlier_reviews_of(TaskId(1)).iter().map(|t| t.id).collect::<Vec<_>>(), [TaskId(2)]);
    let first = tasks.get(TaskId(2)).unwrap();
    assert_eq!(first.review_state(), Some(ReviewState::Approved));
    assert_eq!(
        first.review_request().unwrap().timeline[1].what,
        ReviewChange::Submitted { verdict: Verdict::Approved, comment: Some("Good".into()), threads: vec![] }
    );
}
