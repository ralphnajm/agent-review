//! The tasks and reviews in the data layer: actions, refusals, queries and
//! the one-time import of the folders from before.

// Empty checks read best as checks.
#![allow(clippy::assert_is_empty)]

use std::path::{Path, PathBuf};

use ar_data::usage::Imported;
use ar_data::{Actor as DataActor, Error, Hub};
use ar_store::reviewed::{Mark, ReviewedStore};
use ar_store::thread_data::ThreadAction;
use ar_store::threads::{ThreadMeta, ThreadState};

use crate::data::{self, Counter, TaskAction};
use crate::history::Change;
use crate::model::{
    Assignee, Party, ReviewAnswer, ReviewItem, ReviewRequest, Status, Task, TaskId, ThreadRef, Verdict,
};
use crate::permissions::Role;
use crate::query::{AssigneeFilter, Filter};
use crate::review::{NewReview, ReviewId, ReviewRef};
use crate::reviews::{self, ReviewAction};
use crate::sync::{self, Effect};
use crate::tasks::{Applied, NewTask, Op};
use crate::{FileStore, Tasks, legacy, trash};

const REPO: &str = "/home/user/projects/demo";

fn repo() -> PathBuf {
    PathBuf::from(REPO)
}

fn thread(id: &str) -> ThreadRef {
    ThreadRef { repo: repo(), id: id.into() }
}

/// Applies `op` for `role` as its own actor.
fn apply(hub: &Hub, role: &Role, op: Op) -> Result<(Applied, Tasks), Error> {
    let action = TaskAction::new(role.clone(), op);
    hub.apply(&data::actor(role), &action)?;
    Ok(action.take().expect("an applied action says what it did"))
}

/// Puts an entity as it is, as an earlier version kept it.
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

fn create(hub: &Hub, role: &Role, new: NewTask) -> TaskId {
    apply(hub, role, Op::Create(new)).unwrap().0.created.unwrap()
}

fn work(title: &str) -> NewTask {
    NewTask { title: title.into(), repo: Some(repo()), ready: true, ..NewTask::default() }
}

fn load(hub: &Hub) -> Tasks {
    hub.read(data::load).unwrap()
}

#[test]
fn pickup_checks_the_caller_and_running_worker_before_changing_the_ticket() {
    let hub = Hub::in_memory().unwrap();
    let worker = thread("worker");
    let caller = thread("caller");
    let role = Role::Agent { thread: caller.clone() };
    for (thread, state) in [(&worker, ThreadState::Running), (&caller, ThreadState::Idle)] {
        let meta: ThreadMeta = serde_json::from_value(serde_json::json!({
            "id": thread.id, "agent": "codex", "model": "gpt", "effort": "high",
            "title": thread.id, "state": state, "created": 1, "updated": 1
        }))
        .unwrap();
        hub.apply(&DataActor::App, &ThreadAction::Create { repo: thread.repo.clone(), meta }).unwrap();
    }
    crate::participants::store_bot(&hub, "planner", "Planner");
    let party = Assignee::Bot { id: "planner".into() };
    let old_agent = crate::AgentSpec { kind: ar_agents::AgentKind::Claude, model: None, effort: None };
    let task = NewTask { assignee: party.clone(), agent: Some(old_agent), ..work("Pick up") };
    let id = create(&hub, &Role::Operator, task);
    apply(&hub, &Role::App, Op::Start { id, thread: worker.clone() }).unwrap();
    let pick_up = |thread: &ThreadRef| Op::PickUp { id, thread: thread.clone(), reported_model: None };

    let before = load(&hub);
    let history = hub.read(|read| data::history(read, id)).unwrap();
    let denied = apply(&hub, &role, pick_up(&worker)).unwrap_err();
    assert!(matches!(denied, Error::Refused(ar_data::Refused::NotAllowed(_))));
    let conflict = apply(&hub, &role, pick_up(&caller)).unwrap_err();
    assert!(conflict.to_string().contains("still working"), "{conflict}");
    assert_eq!(load(&hub), before);
    assert_eq!(hub.read(|read| data::history(read, id)).unwrap(), history);

    let stop = ThreadAction::SetState { id: worker.id.clone(), state: ThreadState::Idle, at: 2 };
    hub.apply(&DataActor::App, &stop).unwrap();
    apply(&hub, &Role::App, Op::SetIdle { id, idle: true }).unwrap();
    let (applied, tasks) = apply(&hub, &role, pick_up(&caller)).unwrap();
    let task = tasks.get(id).unwrap();
    assert_eq!((task.status, task.idle, &task.assignee), (Status::InDevelopment, false, &party));
    assert!(task.goes_to_assignee());
    let spec = task.agent.as_ref().unwrap();
    assert_eq!(spec.kind, ar_agents::AgentKind::Codex);
    assert_eq!((spec.model.as_deref(), spec.effort.as_deref()), (Some("gpt"), Some("high")));
    assert_eq!(task.threads.executing.as_ref(), Some(&caller));
    assert_eq!(task.threads.attached, [worker]);
    assert!(applied.start.is_empty());
    assert!(apply(&hub, &role, pick_up(&caller)).unwrap().0.entries.is_empty());
}

#[test]
fn actions_keep_the_tasks_their_history_and_the_next_number() {
    let hub = Hub::in_memory().unwrap();
    let one = create(&hub, &Role::Operator, work("One"));
    apply(&hub, &Role::Operator, Op::Comment { id: one, text: "Short, please".into() }).unwrap();
    let (_, after) =
        apply(&hub, &Role::Operator, Op::SetStatus { id: one, status: Status::Done, comment: None }).unwrap();
    // What the action hands back is what the data now holds.
    assert_eq!(after, load(&hub));
    assert_eq!(load(&hub).get(one).unwrap().status, Status::Done);
    let history: Vec<Change> =
        hub.read(|read| data::history(read, one)).unwrap().into_iter().map(|e| e.change).collect();
    assert_eq!(history[0], Change::Created);
    assert_eq!(history[1], Change::Comment { remote: None, text: "Short, please".into(), for_operator: false });
    assert!(matches!(history[2], Change::Status { from: Status::ToDo, to: Status::Done, .. }));
    assert_eq!(hub.read(|read| read.get::<Counter>("next")).unwrap(), Some(Counter { next: 2 }));
    assert_eq!(create(&hub, &Role::Operator, work("Two")), TaskId(2));
}

#[test]
fn refusals_inside_the_action_write_nothing() {
    let hub = Hub::in_memory().unwrap();
    let heard = hub.subscribe();
    let agent_spec = crate::AgentSpec { kind: ar_agents::AgentKind::Claude, model: None, effort: None };
    let id = create(&hub, &Role::Operator, NewTask { agent: Some(agent_spec), ..work("The operator's") });
    assert_eq!(load(&hub).get(id).unwrap().watchers, [Party::operator()]);
    let agent = Role::Agent { thread: thread("a") };
    let before = load(&hub);
    // A task that isn't there isn't found.
    let edit = Op::Comment { id: TaskId(99), text: "Hi".into() };
    assert!(matches!(apply(&hub, &agent, edit), Err(Error::Refused(ar_data::Refused::NotFound(_)))));
    // Only the app marks a task's agent idle.
    let idle = Op::SetIdle { id, idle: true };
    assert!(matches!(apply(&hub, &agent, idle), Err(Error::Refused(ar_data::Refused::NotAllowed(_)))));
    // The rules: waiting on itself would make a cycle.
    let blocked = Op::Block { id, by: id };
    assert!(matches!(apply(&hub, &Role::Operator, blocked), Err(Error::Refused(ar_data::Refused::Invalid(_)))));
    // An actor can't act as another role.
    let action = TaskAction::new(Role::Operator, Op::Comment { id, text: "As the operator".into() });
    let as_agent = DataActor::Agent { thread: "a".into() };
    assert!(matches!(hub.apply(&as_agent, &action), Err(Error::Refused(ar_data::Refused::NotAllowed(_)))));
    assert_eq!(load(&hub), before);
    assert_eq!(hub.read(|read| data::history(read, id)).unwrap().len(), 1);
    // Only the create was committed.
    assert_eq!(heard.len(), 1);
}

#[test]
fn deleting_and_restoring_with_subtasks_goes_through_the_data() {
    let hub = Hub::in_memory().unwrap();
    let parent = create(&hub, &Role::Operator, work("Parent"));
    let child = create(&hub, &Role::Operator, NewTask { parent: Some(parent), ..work("Child") });
    apply(&hub, &Role::Operator, Op::Delete { id: parent, with_subtasks: true }).unwrap();
    let tasks = load(&hub);
    assert!(tasks.get(parent).is_none() && tasks.get(child).is_none());
    assert_eq!(tasks.deleted().len(), 2);
    assert!(hub.read(|read| data::board(read, 0)).unwrap().is_empty());
    apply(&hub, &Role::Operator, Op::Restore { id: parent, with_subtasks: true }).unwrap();
    let tasks = load(&hub);
    assert_eq!(tasks.get(child).unwrap().parent, Some(parent));
    let history = hub.read(|read| data::history(read, child)).unwrap();
    let changes: Vec<Change> = history.into_iter().map(|entry| entry.change).collect();
    assert_eq!(changes[changes.len() - 2..], [Change::Deleted, Change::Restored]);
}

#[test]
fn expired_trash_removes_a_deletion_batch_with_its_comments_and_files() {
    // Give the batches different ages without depending on the wall clock.
    struct Dates([TaskId; 3]);
    impl ar_data::Action for Dates {
        fn name(&self) -> &'static str {
            "test.deletion_dates"
        }

        fn apply(&self, tx: &mut ar_data::Tx<'_>) -> Result<(), ar_data::Refused> {
            for (id, updated) in self.0.into_iter().zip([10, 10, 11]) {
                let mut task = tx.read().get::<Task>(&id.key()).unwrap().unwrap();
                task.updated = updated;
                tx.put(&task);
            }
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(&dir.path().join("hub.db")).unwrap();
    let files = FileStore::of_hub(&hub);
    let old = create(&hub, &Role::Operator, work("Old"));
    let child = create(&hub, &Role::Operator, NewTask { parent: Some(old), ..work("Old subtask") });
    let recent = create(&hub, &Role::Operator, work("Recent"));
    let cancelled = create(&hub, &Role::Operator, work("Cancelled"));
    apply(&hub, &Role::Operator, Op::SetStatus { id: cancelled, status: Status::Cancelled, comment: None }).unwrap();
    let attachment = |id| {
        let source = dir.path().join("report.txt");
        std::fs::write(&source, b"report").unwrap();
        let file = files.add(id, &source, &crate::Actor::Operator, 1).unwrap();
        let path = files.path(id, &file);
        let comment = Some(format!("Read {}", crate::files::embed(&file.name, &file.link(), false)));
        apply(&hub, &Role::Operator, Op::AddFiles { id, files: vec![file], comment }).unwrap();
        path
    };
    let paths = [attachment(old), attachment(child), attachment(recent)];
    apply(&hub, &Role::Operator, Op::Delete { id: old, with_subtasks: true }).unwrap();
    apply(&hub, &Role::Operator, Op::Delete { id: recent, with_subtasks: false }).unwrap();
    hub.apply(&DataActor::App, &Dates([old, child, recent])).unwrap();
    let cutoff = 10 + trash::TRASH_DAYS * 24 * 60 * 60;
    trash::purge_expired(&hub, &files, cutoff - 1).unwrap();
    assert_eq!(load(&hub).deleted().len(), 3);
    assert!(paths.iter().all(|path| path.is_file()));

    trash::purge_expired(&hub, &files, cutoff).unwrap();
    let tasks = load(&hub);
    assert_eq!(tasks.deleted().iter().map(|task| task.id).collect::<Vec<_>>(), [recent]);
    assert_eq!(tasks.get(cancelled).unwrap().status, Status::Cancelled);
    for (id, path) in [old, child].into_iter().zip(&paths) {
        assert!(tasks.get_including_deleted(id).is_none());
        assert!(hub.read(|read| data::history(read, id)).unwrap().is_empty());
        assert!(!path.exists());
    }
    assert!(paths[2].is_file());
    assert!(
        hub.read(|read| data::history(read, recent))
            .unwrap()
            .iter()
            .any(|entry| matches!(entry.change, Change::Comment { .. }))
    );
    apply(&hub, &Role::Operator, Op::Restore { id: recent, with_subtasks: false }).unwrap();
    assert_eq!(load(&hub).get(recent).unwrap().files.len(), 1);
}

#[test]
fn delete_forever_removes_reviews_and_preserves_conversations_and_other_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hub.db");
    let hub = Hub::open(&db).unwrap();
    let files = FileStore::of_hub(&hub);
    let id = create(&hub, &Role::Operator, work("Ticket"));
    let child = create(&hub, &Role::Operator, NewTask { parent: Some(id), ..work("Keep this subtask") });
    let worker = thread("worker");
    let meta: ThreadMeta = serde_json::from_value(serde_json::json!({
        "id": worker.id, "agent": "codex", "title": "Conversation", "state": "idle", "created": 1, "updated": 1
    }))
    .unwrap();
    hub.apply(&DataActor::App, &ThreadAction::Create { repo: worker.repo.clone(), meta }).unwrap();
    apply(&hub, &Role::Operator, Op::Attach { id, thread: worker.clone(), executing: false }).unwrap();
    let new = NewReview {
        title: "Review".into(),
        ticket: Some(id),
        thread: Some(worker.clone()),
        request: ReviewRequest { summary: "Review the work".into(), ..ReviewRequest::default() },
        ..NewReview::default()
    };
    let op = Op::RequestReview { review: new, texts: std::collections::BTreeMap::new() };
    let review = apply(&hub, &Role::App, op).unwrap().0.review.unwrap();
    let draft = ReviewAction::Draft { review, draft: Some(serde_json::json!({ "comments": ["draft"] })) };
    hub.apply(&DataActor::Operator, &draft).unwrap();

    assert!(trash::delete_forever(&hub, &files, id).is_err());
    apply(&hub, &Role::Operator, Op::Delete { id, with_subtasks: false }).unwrap();
    assert_eq!(load(&hub).get(child).unwrap().parent, None);
    // Deleted with its ticket, the review is kept to come back with it.
    assert_eq!(load(&hub).review(review), None);
    assert_eq!(load(&hub).review_records().map(super::review::CodeReview::ticket).collect::<Vec<_>>(), [Some(id)]);
    assert!(load(&hub).links_thread(&worker));
    let next = load(&hub).next_number();
    trash::delete_forever(&hub, &files, id).unwrap();
    drop(hub);

    let hub = Hub::open(&db).unwrap();
    let tasks = load(&hub);
    assert_eq!(tasks.next_number(), next);
    assert!(tasks.get(child).is_some());
    assert!(!tasks.links_thread(&worker));
    assert!(tasks.get_including_deleted(id).is_none());
    assert!(hub.read(|read| data::history(read, id)).unwrap().is_empty());
    assert!(apply(&hub, &Role::Operator, Op::Restore { id, with_subtasks: true }).is_err());
    // Its review goes with it, and what was drafted on it.
    assert_eq!(tasks.review_records().count(), 0);
    assert!(hub.read(reviews::drafts).unwrap().is_empty());
    let kept = hub.read(|read| read.get::<ar_store::thread_data::StoredThread>(&worker.id)).unwrap().unwrap();
    assert_eq!(kept.meta.title, "Conversation");
}

#[test]
fn delete_forever_purges_only_subtasks_deleted_with_the_ticket() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(&dir.path().join("hub.db")).unwrap();
    let files = FileStore::of_hub(&hub);
    let parent = create(&hub, &Role::Operator, work("Parent"));
    let child = create(&hub, &Role::Operator, NewTask { parent: Some(parent), ..work("Together") });
    let separate = create(&hub, &Role::Operator, NewTask { parent: Some(parent), ..work("Separately") });
    apply(&hub, &Role::Operator, Op::Delete { id: separate, with_subtasks: false }).unwrap();
    apply(&hub, &Role::Operator, Op::Delete { id: parent, with_subtasks: true }).unwrap();
    trash::delete_forever(&hub, &files, parent).unwrap();
    let tasks = load(&hub);
    assert!(tasks.get_including_deleted(parent).is_none());
    assert!(tasks.get_including_deleted(child).is_none());
    assert_eq!(tasks.deleted().iter().map(|task| task.id).collect::<Vec<_>>(), [separate]);
    apply(&hub, &Role::Operator, Op::Restore { id: separate, with_subtasks: false }).unwrap();
    assert_eq!(load(&hub).get(separate).unwrap().parent, None);
}

#[test]
fn files_stay_with_a_deleted_task_and_come_back_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(&dir.path().join("hub.db")).unwrap();
    let store = FileStore::of_hub(&hub);
    assert_eq!(store.root(), dir.path().join("tasks"));
    // A screenshot pasted into a new task's description, its original then deleted.
    let shot = store.stage_bytes("new", "shot.png", b"png").unwrap();
    let purpose = format!("Broken:\n{}", shot.embed());
    let files = store.staged("new", &purpose, &crate::Actor::Operator, 0);
    let id = create(&hub, &Role::Operator, NewTask { purpose, files: files.clone(), ..work("Layout") });
    store.adopt("new", id, &files).unwrap();
    let kept = store.path(id, &load(&hub).get(id).unwrap().files[0]);
    assert_eq!(std::fs::read(&kept).unwrap(), b"png");

    // An agent adds a PDF in a comment.
    let agent = Role::Agent { thread: thread("worker") };
    let source = dir.path().join("report.pdf");
    std::fs::write(&source, b"%PDF").unwrap();
    let pdf = store.add(id, &source, &agent.actor(), 0).unwrap();
    let comment = format!("The report:\n{}", crate::files::embed(&pdf.name, &pdf.link(), false));
    let added = Op::AddFiles { id, files: vec![pdf.clone()], comment: Some(comment.clone()) };
    apply(&hub, &agent, added).unwrap();
    let task = load(&hub).get(id).unwrap().clone();
    assert_eq!(task.files.iter().map(|file| file.name.as_str()).collect::<Vec<_>>(), ["shot.png", "report.pdf"]);
    assert_eq!(task.files[1].added_by, agent.actor());

    // Deleted, the task keeps its files, and restoring it brings them back.
    apply(&hub, &Role::Operator, Op::Delete { id, with_subtasks: false }).unwrap();
    assert!(load(&hub).get(id).is_none());
    assert!(kept.exists() && store.path(id, &pdf).exists());
    apply(&hub, &agent, Op::Restore { id, with_subtasks: false }).unwrap();
    assert_eq!(load(&hub).get(id).unwrap().files, task.files);

    // Taken off, it's gone from the task, which says so.
    apply(&hub, &Role::Operator, Op::RemoveFile { id, file: pdf.id.clone() }).unwrap();
    assert_eq!(load(&hub).get(id).unwrap().files.len(), 1);
    let refused = apply(&hub, &Role::Operator, Op::RemoveFile { id, file: pdf.id.clone() });
    assert!(refused.is_err());
    let changes: Vec<Change> =
        hub.read(|read| data::history(read, id)).unwrap().into_iter().map(|e| e.change).collect();
    assert!(changes.contains(&Change::Comment { remote: None, text: comment, for_operator: false }));
    assert_eq!(changes.last(), Some(&Change::FileRemoved { file: pdf.id, name: "report.pdf".into() }));
}

#[test]
fn files_added_on_their_own_show_in_the_history() {
    let hub = Hub::in_memory().unwrap();
    let id = create(&hub, &Role::Operator, work("Notes"));
    let file = |id: &str| crate::TaskFile {
        id: id.into(),
        name: format!("{id}.txt"),
        size: 1,
        media_type: "text/plain".into(),
        added_by: crate::Actor::App,
        added: 0,
    };
    let add = |files| Op::AddFiles { id, files, comment: None };
    apply(&hub, &Role::Operator, add(vec![file("a1"), file("b2")])).unwrap();
    // A file already kept isn't added again; nothing, or a bad id, isn't added at all.
    apply(&hub, &Role::Operator, add(vec![file("a1")])).unwrap();
    assert!(apply(&hub, &Role::Operator, add(Vec::new())).is_err());
    assert!(apply(&hub, &Role::Operator, add(vec![file("../x")])).is_err());
    let task = load(&hub).get(id).unwrap().clone();
    assert_eq!(task.files.len(), 2);
    assert_eq!(task.files[0].added_by, crate::Actor::Operator);
    let changes: Vec<Change> =
        hub.read(|read| data::history(read, id)).unwrap().into_iter().map(|e| e.change).collect();
    assert_eq!(
        changes[1..],
        [
            Change::FileAdded { file: "a1".into(), name: "a1.txt".into() },
            Change::FileAdded { file: "b2".into(), name: "b2.txt".into() }
        ]
    );
}

#[test]
fn the_boards_queries_answer_from_the_data() {
    let hub = Hub::in_memory().unwrap();
    let agent = crate::AgentSpec { kind: ar_agents::AgentKind::Claude, model: None, effort: None };
    let one = create(&hub, &Role::Operator, NewTask { agent: Some(agent), ..work("One") });
    let two = create(&hub, &Role::Operator, NewTask { parent: Some(one), ..work("Two") });
    let other = create(&hub, &Role::Operator, NewTask { repo: None, ..work("No repo") });
    apply(&hub, &Role::Operator, Op::SetStatus { id: two, status: Status::Done, comment: None }).unwrap();
    let ids = |tasks: Vec<Task>| tasks.into_iter().map(|task| task.id).collect::<Vec<_>>();
    let select = |filter: Filter| ids(hub.read(|read| data::select(read, &filter)).unwrap());
    assert_eq!(select(Filter { repo: Some(Some(repo())), ..Filter::default() }).len(), 2);
    assert_eq!(select(Filter { repo: Some(None), ..Filter::default() }), [other]);
    assert_eq!(select(Filter { statuses: vec![Status::Done], ..Filter::default() }), [two]);
    assert_eq!(select(Filter { parent: Some(one), ..Filter::default() }), [two]);
    let claude = AssigneeFilter::Agent(ar_agents::AgentKind::Claude);
    assert_eq!(select(Filter { assignee: Some(claude), ..Filter::default() }), [one]);
    // The same as the tasks in memory list.
    let filter = Filter { text: Some("one".into()), ..Filter::default() };
    let tasks = load(&hub);
    assert_eq!(select(filter.clone()), tasks.list(&filter).iter().map(|t| t.id).collect::<Vec<_>>());
    // The board drops what closed two weeks before.
    let now = load(&hub).get(two).unwrap().updated;
    assert_eq!(ids(hub.read(|read| data::board(read, now)).unwrap()).len(), 3);
    let later = now + crate::query::BOARD_KEEPS_CLOSED + 1;
    assert!(!ids(hub.read(|read| data::board(read, later)).unwrap()).contains(&two));
}

#[test]
fn answering_a_review_delivers_it_and_forgets_its_draft() {
    let hub = Hub::in_memory().unwrap();
    let asker = thread("asker");
    let agent = Role::Agent { thread: asker.clone() };
    let request = ReviewRequest {
        summary: "Check the parser".into(),
        items: vec![ReviewItem::File { path: "src/parse.rs".into(), line: None, diff: true, version: None }],
        ..ReviewRequest::default()
    };
    let new = NewReview { title: "Review the parser".into(), request, ..NewReview::default() };
    let op = Op::RequestReview { review: new, texts: std::collections::BTreeMap::new() };
    let review = apply(&hub, &agent, op).unwrap().0.review.unwrap();
    let draft = serde_json::json!({ "comments": [], "resolved": [] });
    let keep = ReviewAction::Draft { review, draft: Some(draft.clone()) };
    hub.apply(&DataActor::Operator, &keep).unwrap();
    assert_eq!(hub.read(reviews::drafts).unwrap()[0].draft, draft);
    // Agents don't review.
    let answer = ReviewAnswer {
        verdict: Verdict::Approved,
        comment: Some("Good".into()),
        line_comments: Vec::new(),
        replies: Vec::new(),
    };
    let by_agent = ReviewAction::answer(review, answer.clone());
    assert!(hub.apply(&DataActor::Agent { thread: "asker".into() }, &by_agent).is_err());

    let action = ReviewAction::answer(review, answer.clone());
    hub.apply(&DataActor::Operator, &action).unwrap();
    let (applied, tasks) = action.take().unwrap();
    assert_eq!(tasks.review(review).unwrap().status, crate::ReviewStatus::Closed);
    assert!(hub.read(reviews::drafts).unwrap().is_empty());
    let delivered = sync::effects(&tasks, &applied).into_iter().any(|effect| {
        matches!(effect, Effect::ReviewRound { thread, text, .. } if thread == asker && text == "Review CR-1: approved\n\nGood")
    });
    assert!(delivered);
    let [effect] = hub.pending_effects("review-delivery").unwrap().try_into().unwrap();
    let feedback: crate::review_delivery::Feedback = serde_json::from_value(effect.payload).unwrap();
    assert_eq!(feedback.kind, crate::review_delivery::Kind::Round);
    assert_eq!(feedback.thread, asker);
}

#[test]
fn reviewed_marks_are_kept_by_repo_and_cleared() {
    let hub = Hub::in_memory().unwrap();
    let mark = |blob: &str, reviewed: bool| Mark {
        path: "a.rs".into(),
        blob: blob.into(),
        reviewed,
        by: None,
        at: 1,
        review: Some("t1".into()),
    };
    for (blob, reviewed) in [("b1", true), ("b2", true), ("b2", false)] {
        hub.apply(&DataActor::Operator, &ReviewAction::Mark { repo: repo(), mark: mark(blob, reviewed) }).unwrap();
    }
    let other = Path::new("/elsewhere");
    hub.apply(&DataActor::Operator, &ReviewAction::Mark { repo: other.into(), mark: mark("b1", true) }).unwrap();
    let marks = hub.read(|read| reviews::marks(read, &repo())).unwrap();
    assert!(marks.reviewed("a.rs", "b1").is_some() && marks.reviewed("a.rs", "b2").is_none());
    assert_eq!(marks.history("a.rs").count(), 3);
    let by_agent = ReviewAction::Mark { repo: repo(), mark: mark("b3", true) };
    assert!(hub.apply(&DataActor::Agent { thread: "a".into() }, &by_agent).is_err());
    hub.apply(&DataActor::Operator, &ReviewAction::ClearMarks { repo: repo() }).unwrap();
    assert_eq!(hub.read(|read| reviews::marks(read, &repo())).unwrap().files(), 0);
    assert_eq!(hub.read(|read| reviews::marks(read, other)).unwrap().files(), 1);
}

/// A copy of the fixture folder `name`, to import from.
fn fixture(name: &str, into: &Path) -> PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
    let to = into.join(name);
    copy(&from, &to);
    to
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &to.join(entry.file_name()));
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

/// Every file under `dir` with its bytes.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if entry.file_type().unwrap().is_dir() {
            files.extend(snapshot(&entry.path()));
        } else {
            files.push((entry.path(), std::fs::read(entry.path()).unwrap()));
        }
    }
    files.sort();
    files
}

fn backups(data: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(data)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("backup-")))
        .collect()
}

#[test]
fn a_v1_folder_is_imported_once_after_a_backup_and_left_as_it_was() {
    let data = tempfile::tempdir().unwrap();
    let dir = fixture("tasks-v1", data.path());
    let before = snapshot(&dir);
    let hub = Hub::in_memory().unwrap();
    legacy::import(&hub, &dir, data.path()).unwrap();
    let tasks = load(&hub);
    let (one, two) = (tasks.get(TaskId(1)).unwrap(), tasks.get(TaskId(2)).unwrap());
    // The logs' latest records, without `deleted` in version 1.
    assert_eq!((one.status, one.outcome.as_deref(), one.deleted), (Status::Done, Some("Planned"), false));
    assert_eq!(two.threads.executing.as_ref().map(|t| t.id.as_str()), Some("19a0c1f2e3d-4b5a6c-0"));
    assert_eq!(two.parent, Some(TaskId(1)));
    // Written `in_progress` then, it's in development now.
    assert_eq!(two.status, Status::InDevelopment);
    let developing = Filter { statuses: vec![Status::InDevelopment], ..Filter::default() };
    let found = hub.read(|read| data::select(read, &developing)).unwrap();
    assert_eq!(found.iter().map(|task| task.id).collect::<Vec<_>>(), [TaskId(2)]);
    assert_eq!(hub.read(|read| data::history(read, TaskId(2))).unwrap().len(), 3);
    assert_eq!(tasks.next_number(), 3);
    assert!(hub.read(|read| read.get::<Imported>(legacy::DOMAIN)).unwrap().is_some());
    assert_eq!(snapshot(&dir), before);
    let backup = backups(data.path());
    assert_eq!(backup.len(), 1);
    assert_eq!(
        std::fs::read(backup[0].join("tasks-v1/t2.jsonl")).unwrap(),
        std::fs::read(dir.join("t2.jsonl")).unwrap()
    );

    // Once: what changes since stays.
    apply(&hub, &Role::Operator, Op::Comment { id: TaskId(1), text: "Since".into() }).unwrap();
    legacy::import(&hub, &dir, data.path()).unwrap();
    assert_eq!(hub.read(|read| data::history(read, TaskId(1))).unwrap().len(), 3);
}

#[test]
fn a_v2_folder_brings_deleted_tasks_restore_data_and_the_latest_logs() {
    let data = tempfile::tempdir().unwrap();
    let dir = fixture("tasks-v2", data.path());
    let hub = Hub::in_memory().unwrap();
    legacy::import(&hub, &dir, data.path()).unwrap();
    let tasks = load(&hub);
    // The log written after the index wins; its cut-off last line is skipped.
    assert_eq!(tasks.get(TaskId(6)).unwrap().title, "Ship it today");
    assert_eq!(hub.read(|read| data::history(read, TaskId(6))).unwrap().len(), 2);
    // Its review task is kept as it was, for the migration that makes it a review.
    assert_eq!(hub.read(crate::legacy_reviews::left).unwrap(), 1);
    hub.apply(&DataActor::App, &crate::legacy_reviews::ReviewsAsEntities).unwrap();
    let tasks = load(&hub);
    let review = tasks.review_named(ReviewRef::Task(TaskId(5))).expect("t5 names its review");
    // Its answer's comments are its threads now.
    assert_eq!(review.request.threads[1].comments[0].text, "Why unwrap?");
    assert_eq!(tasks.get_including_deleted(TaskId(5)), None);
    assert_eq!(tasks.deleted().iter().map(|task| task.id).collect::<Vec<_>>(), [TaskId(3), TaskId(4)]);
    assert_eq!(tasks.deleted_subtasks(TaskId(3)), [TaskId(4)]);
    assert_eq!(tasks.next_number(), 7);
    // Restoring brings the subtask deleted with it back.
    apply(&hub, &Role::Operator, Op::Restore { id: TaskId(3), with_subtasks: true }).unwrap();
    assert!(load(&hub).get(TaskId(4)).is_some());
    assert_eq!(create(&hub, &Role::Operator, work("New")), TaskId(7));
}

#[test]
fn legacy_task_logs_split_combined_assignments() {
    let dir = tempfile::tempdir().unwrap();
    let task_dir = dir.path().join("tasks");
    std::fs::create_dir(&task_dir).unwrap();
    let log = concat!(
        r#"{"version":2}"#,
        "\n",
        r#"{"entry":{"at":2,"actor":{"type":"bot","id":"starter"},"change":{"type":"status","from":"to_do","to":"in_progress"}}}"#,
        "\n",
        r#"{"task":{"id":"t1","title":"Legacy worker","created_by":{"type":"operator"},"created":1,"updated":2,"assignee":{"type":"agent","kind":"claude","model":"opus"}}}"#,
        "\n",
        r#"{"task":{"id":"t1","created":3}}"#,
        "\n",
    );
    std::fs::write(task_dir.join("t1.jsonl"), log).unwrap();
    let hub = Hub::in_memory().unwrap();
    legacy::import(&hub, &task_dir, dir.path()).unwrap();
    let tasks = load(&hub);
    let task = tasks.get(TaskId(1)).unwrap();
    assert_eq!(task.title, "Legacy worker");
    assert_eq!(task.assignee, Assignee::Bot { id: "starter".into() });
    assert_eq!(task.agent.as_ref().and_then(|spec| spec.model.as_deref()), Some("opus"));
}

#[test]
fn a_folder_from_a_newer_version_is_refused_and_left_alone() {
    let data = tempfile::tempdir().unwrap();
    let dir = fixture("tasks-v2", data.path());
    std::fs::write(dir.join("t9.jsonl"), "{\"version\":3}\n{\"task\":{\"id\":\"t9\"}}\n").unwrap();
    let before = snapshot(&dir);
    let hub = Hub::in_memory().unwrap();
    let refused = legacy::import(&hub, &dir, data.path()).unwrap_err();
    assert!(refused.to_string().contains("newer"));
    assert!(load(&hub).is_empty());
    assert!(hub.read(|read| read.get::<Imported>(legacy::DOMAIN)).unwrap().is_none());
    assert_eq!(snapshot(&dir), before);
    // Nothing changes the tasks meanwhile, the app's or an agent's, and the problem says why.
    let problem = hub.read(|read| ar_data::import::problem(read, legacy::DOMAIN)).unwrap();
    assert!(problem.is_some_and(|why| why.contains("newer")));
    assert!(apply(&hub, &Role::Operator, Op::Create(work("Meanwhile"))).is_err());
    assert!(load(&hub).is_empty());

    let index = r#"{"version":3,"next":1,"tasks":[]}"#;
    let newer = fixture("tasks-v1", &data.path().join("newer"));
    std::fs::write(newer.join("index.json"), index).unwrap();
    assert!(legacy::import(&hub, &newer, data.path()).is_err());

    // Once the folder reads (the newer build's files gone), the import clears the problem.
    let fixed = fixture("tasks-v2", &data.path().join("fixed"));
    legacy::import(&hub, &fixed, data.path()).unwrap();
    assert_eq!(hub.read(|read| ar_data::import::problem(read, legacy::DOMAIN)).unwrap(), None);
    assert!(apply(&hub, &Role::Operator, Op::Create(work("After"))).is_ok());
}

#[test]
fn without_a_folder_the_tasks_are_marked_imported() {
    let data = tempfile::tempdir().unwrap();
    let hub = Hub::in_memory().unwrap();
    legacy::import(&hub, &data.path().join("tasks"), data.path()).unwrap();
    assert!(hub.read(|read| read.get::<Imported>(legacy::DOMAIN)).unwrap().is_some());
    assert!(backups(data.path()).is_empty());
}

#[test]
fn reviewed_marks_and_drafts_are_imported_once_and_left_as_they_were() {
    let data = tempfile::tempdir().unwrap();
    let dir = fixture("reviewed-v1", data.path());
    let before = snapshot(&dir);
    let hub = Hub::in_memory().unwrap();
    let store = ReviewedStore::new(dir.clone());
    reviews::import(&hub, &store, data.path()).unwrap();
    let marks = hub.read(|read| reviews::marks(read, &repo())).unwrap();
    assert!(marks.reviewed("src/parse.rs", "ce013625030ba8dba906f756967f9e9ca394464a").is_some());
    assert!(marks.reviewed("src/lib.rs", "8ab686eafeb1f44702738c8b0f24f2567c36da6d").is_none());
    assert_eq!(marks.history("src/lib.rs").count(), 2);
    // Filed under its review's task id, for the migration that makes reviews records to re-file.
    assert_eq!(hub.read(crate::legacy_reviews::left).unwrap(), 1);
    let review = crate::legacy_reviews::ReviewRow(serde_json::json!({
        "id": "t5", "title": "Review", "project": repo(), "kind": {"type": "review", "summary": ""},
        "status": "to_do", "created_by": {"type": "agent", "thread": {"project": repo(), "id": "a"}},
        "created": 1, "updated": 1
    }));
    hub.apply(&DataActor::App, &Put(review)).unwrap();
    hub.apply(&DataActor::App, &crate::legacy_reviews::ReviewsAsEntities).unwrap();
    let drafts = hub.read(reviews::drafts).unwrap();
    assert_eq!(drafts[0].review, ReviewId(1));
    assert_eq!(drafts[0].draft["comments"][0]["text"], "And here?");
    assert_eq!(snapshot(&dir), before);
    let backup = backups(data.path());
    assert!(backup[0].join("reviewed-v1/drafts/t5.json").exists());
    // Once.
    hub.apply(&DataActor::Operator, &ReviewAction::ClearMarks { repo: repo() }).unwrap();
    reviews::import(&hub, &store, data.path()).unwrap();
    assert_eq!(hub.read(|read| reviews::marks(read, &repo())).unwrap().files(), 0);
}

#[test]
fn start_uses_assignment_then_settings_even_when_another_agent_has_more_usage_left() {
    use ar_agents::AgentKind::{Claude, Codex};
    use ar_agents::usage::{UsageUpdate, UsageWindow};
    use ar_data::settings::store::Store;
    use ar_data::usage::UsageAction;

    let hub = std::sync::Arc::new(Hub::in_memory().unwrap());
    let settings = Store::new(hub.clone());
    settings.try_update(|settings| settings.agents = vec![Claude, Codex]).unwrap();
    for (agent, id, used_percent) in [(Claude, "five_hour", 10.0), (Codex, "primary", 90.0)] {
        let window = UsageWindow { id: id.into(), label: "5-hour".into(), used_percent, resets_at: None };
        let update = UsageUpdate { windows: vec![window], ..UsageUpdate::default() };
        hub.apply(&DataActor::App, &UsageAction::Record { agent, update }).unwrap();
    }

    let named = crate::AgentSpec { kind: Codex, model: Some("gpt".into()), effort: Some("high".into()) };
    let assigned = create(&hub, &Role::Operator, NewTask { agent: Some(named.clone()), ..work("Named") });
    let implicit = create(&hub, &Role::Operator, work("Default"));
    // The Settings default at start, with both agents enabled and Claude having more room.
    let start = |id, worker| {
        let moved =
            apply(&hub, &Role::Operator, Op::SetStatus { id, status: Status::InDevelopment, comment: None }).unwrap().0;
        assert_eq!(moved.start, [id]);
        let start = Op::Start { id, thread: thread(worker) };
        apply(&hub, &Role::App, start).unwrap().1.get(id).unwrap().agent.clone().unwrap()
    };
    assert_eq!(start(assigned, "named"), named);
    settings.try_update(|settings| settings.agents = vec![Codex, Claude]).unwrap();
    assert_eq!(start(implicit, "default"), crate::AgentSpec { kind: Codex, model: None, effort: None });
    settings.try_update(|settings| settings.agents.clear()).unwrap();
    let fallback = create(&hub, &Role::Operator, work("Fallback"));
    assert_eq!(start(fallback, "fallback").kind, Claude);
}

mod routing_evidence {
    use ar_agents::{AgentKind, WorkUsage};

    use crate::routing_history::{self, ReviewResult, Turn, Work};
    use crate::{AgentChange, AgentSpec};

    use super::*;

    fn spec(agent: AgentKind) -> AgentSpec {
        let model = match agent {
            AgentKind::Claude => "claude-opus-5-5",
            AgentKind::Codex => "gpt-6.2-sol",
        };
        AgentSpec { kind: agent, model: Some(model.into()), effort: Some("medium".into()) }
    }

    fn ticket(hub: &Hub) -> TaskId {
        create(hub, &Role::Operator, NewTask { agent: Some(spec(AgentKind::Codex)), ..work("Fix it") })
    }

    fn start(hub: &Hub, task: TaskId, thread: &ThreadRef) {
        apply(hub, &Role::Operator, Op::Start { id: task, thread: thread.clone() }).unwrap();
    }

    fn status(hub: &Hub, id: TaskId, status: Status) {
        apply(hub, &Role::Operator, Op::SetStatus { id, status, comment: None }).unwrap();
    }

    fn records(hub: &Hub, id: TaskId) -> Vec<Work> {
        hub.read(|read| routing_history::for_task(read, id)).unwrap()
    }

    fn ask(hub: &Hub, id: TaskId, worker: &ThreadRef) -> ReviewId {
        let role = Role::Agent { thread: worker.clone() };
        let review = NewReview { title: "Check it".into(), ticket: Some(id), ..NewReview::default() };
        apply(hub, &role, Op::RequestReview { review, texts: std::collections::BTreeMap::new() })
            .unwrap()
            .0
            .review
            .unwrap()
    }

    fn answer(hub: &Hub, review: ReviewId, verdict: Verdict) {
        let answer = ReviewAnswer { verdict, comment: None, line_comments: vec![], replies: Vec::new() };
        hub.apply(&DataActor::Operator, &ReviewAction::answer(review, answer)).unwrap();
    }

    #[test]
    fn only_a_committed_start_creates_a_pick_and_a_late_report_stays_with_its_cycle() {
        let folder = tempfile::tempdir().unwrap();
        let db = folder.path().join("hub.db");
        let hub = Hub::open(&db).unwrap();
        let task = ticket(&hub);
        let thread = thread("worker");
        let agent = spec(AgentKind::Codex);
        assert!(records(&hub, task).is_empty());
        let op = Op::Start { id: task, thread: thread.clone() };
        let action = TaskAction::new(Role::Operator, op);
        assert!(hub.apply(&DataActor::App, &action).is_err());
        assert!(records(&hub, task).is_empty());
        hub.apply(&DataActor::Operator, &action).unwrap();
        let turn = Turn::begin(&hub, &thread, &agent, None, true).unwrap().unwrap();
        let before = records(&hub, task).pop().unwrap();
        let pick = &before.picks[0];
        assert_eq!(pick.route.model, agent.model);
        assert_eq!(pick.route.effort, agent.effort);
        assert_eq!(pick.thread, thread);
        assert_eq!(before.turns, 1);
        assert_eq!(before.outcome, None);

        apply(&hub, &Role::Agent { thread: thread.clone() }, Op::Complete { id: task, outcome: "Fixed".into() })
            .unwrap();
        status(&hub, task, Status::Done);
        status(&hub, task, Status::ToDo);
        start(&hub, task, &thread);
        let usage = WorkUsage { tokens: Some(123), cost_usd_nanos: Some(456) };
        turn.finish(&hub, usage, false, Vec::new()).unwrap();
        drop(hub);

        let reopened = Hub::open(&db).unwrap();
        let rows = records(&reopened, task);
        assert_eq!(rows.len(), 2);
        let outcome = rows[0].outcome.unwrap();
        assert!(outcome.succeeded && !outcome.needed_rework);
        assert_eq!(outcome.wall_seconds, outcome.finished_at - pick.at);
        assert_eq!(rows[0].picks[0].usage, usage);
        assert_eq!(rows[1].picks[0].usage, WorkUsage::default());
        assert_eq!(rows[1].outcome, None);
    }

    #[test]
    fn records_approval_changes_and_cancellation_and_counts_review_rounds_once() {
        let hub = Hub::in_memory().unwrap();
        for (verdict, expected, rounds, rework) in [
            (Verdict::Approved, ReviewResult::Approved, 1, false),
            (Verdict::ChangesRequested, ReviewResult::ChangesRequested, 1, true),
            (Verdict::Closed, ReviewResult::Cancelled, 1, false),
            (Verdict::Commented, ReviewResult::Approved, 2, true),
        ] {
            let task = ticket(&hub);
            let thread = thread(&format!("worker-{task}"));
            start(&hub, task, &thread);
            let review = ask(&hub, task, &thread);
            if verdict == Verdict::Commented {
                // A revised submission while already in review is its own round.
                assert_eq!(ask(&hub, task, &thread), review);
                answer(&hub, review, Verdict::Approved);
            } else {
                answer(&hub, review, verdict.clone());
            }
            match verdict {
                Verdict::ChangesRequested => status(&hub, task, Status::Done),
                Verdict::Closed => status(&hub, task, Status::Cancelled),
                _ => {}
            }
            let work = records(&hub, task).pop().unwrap();
            assert_eq!(work.review_rounds, rounds);
            assert_eq!(work.review, Some(expected));
            let outcome = work.outcome.unwrap();
            assert_eq!(outcome.succeeded, expected != ReviewResult::Cancelled);
            assert_eq!(outcome.needed_rework, rework);
        }
    }

    #[test]
    fn retains_requested_changes_when_the_review_is_later_approved() {
        let hub = Hub::in_memory().unwrap();
        let task = ticket(&hub);
        let thread = thread("worker");
        start(&hub, task, &thread);
        let review = ask(&hub, task, &thread);
        answer(&hub, review, Verdict::ChangesRequested);
        assert!(records(&hub, task)[0].outcome.is_none());
        assert_eq!(ask(&hub, task, &thread), review);
        answer(&hub, review, Verdict::Approved);
        let work = records(&hub, task).pop().unwrap();
        assert_eq!(work.review, Some(ReviewResult::Approved));
        assert_eq!(work.review_rounds, 2);
        assert!(work.outcome.unwrap().needed_rework);
    }

    #[test]
    fn more_than_one_work_turn_counts_as_rework_without_another_pick() {
        let hub = Hub::in_memory().unwrap();
        let task = ticket(&hub);
        let thread = thread("worker");
        start(&hub, task, &thread);
        for _ in 0..2 {
            Turn::begin(&hub, &thread, &spec(AgentKind::Codex), None, true)
                .unwrap()
                .unwrap()
                .finish(&hub, WorkUsage::default(), false, Vec::new())
                .unwrap();
        }
        status(&hub, task, Status::Done);
        let work = records(&hub, task).pop().unwrap();
        assert_eq!(work.picks.len(), 1);
        assert!(work.outcome.unwrap().needed_rework);
    }

    #[test]
    fn records_pauses_additional_turns_and_agent_swaps() {
        let hub = Hub::in_memory().unwrap();
        for switch_in_place in [true, false] {
            let task = ticket(&hub);
            let thread = thread(&format!("worker-{task}"));
            let codex = spec(AgentKind::Codex);
            let claude = spec(AgentKind::Claude);
            start(&hub, task, &thread);
            Turn::begin(&hub, &thread, &codex, None, true)
                .unwrap()
                .unwrap()
                .finish(&hub, WorkUsage::default(), true, Vec::new())
                .unwrap();
            Turn::begin(&hub, &thread, &codex, None, true)
                .unwrap()
                .unwrap()
                .finish(&hub, WorkUsage::default(), false, Vec::new())
                .unwrap();
            if switch_in_place {
                apply(
                    &hub,
                    &Role::App,
                    Op::Continue { id: task, agent: claude.clone(), with: "Claude".into(), reason: None },
                )
                .unwrap();
            } else {
                apply(
                    &hub,
                    &Role::Operator,
                    Op::Assign { id: task, assignee: None, agent: AgentChange::Set(Some(claude.clone())) },
                )
                .unwrap();
                assert!(records(&hub, task)[0].agent_swapped);
                apply(
                    &hub,
                    &Role::Operator,
                    Op::Start { id: task, thread: ThreadRef { id: format!("second-{task}"), ..thread.clone() } },
                )
                .unwrap();
            }
            status(&hub, task, Status::Done);
            let work = records(&hub, task).pop().unwrap();
            assert_eq!(work.picks.len(), 2);
            assert_eq!(work.picks[0].usage_limit_pauses, 1);
            assert_eq!(work.picks[1].route.agent, claude.kind);
            assert_eq!(work.turns, 2);
            assert!(work.agent_swapped);
            assert!(work.outcome.unwrap().needed_rework);
        }
    }

    #[test]
    fn the_task_keeps_the_models_its_agent_reported_and_its_effort() {
        let hub = Hub::in_memory().unwrap();
        let task = ticket(&hub);
        let thread = thread("worker");
        start(&hub, task, &thread);
        let codex = spec(AgentKind::Codex);
        let ran = |hub: &Hub| hub.read(|read| read.get::<Task>(&task.key())).unwrap().unwrap().ran;
        let turn = Turn::begin(&hub, &thread, &codex, Some("gpt-6.2-sol"), true).unwrap().unwrap();
        let expected = |models: &[&str]| crate::Ran {
            agent: AgentKind::Codex,
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            effort: Some("medium".into()),
        };
        assert_eq!(ran(&hub), Some(expected(&["gpt-6.2-sol"])));
        // The models used in the turn, as its end reports them, add to those, once each.
        let used = vec!["gpt-6.2-sol".to_owned(), "gpt-6.2-luna".to_owned()];
        turn.finish(&hub, WorkUsage::default(), false, used).unwrap();
        assert_eq!(ran(&hub), Some(expected(&["gpt-6.2-sol", "gpt-6.2-luna"])));
        // Another agent starts afresh.
        let claude = spec(AgentKind::Claude);
        apply(&hub, &Role::App, Op::Continue { id: task, agent: claude.clone(), with: "Claude".into(), reason: None })
            .unwrap();
        Turn::begin(&hub, &thread, &claude, Some("claude-opus-5-5"), true).unwrap().unwrap();
        let ran = ran(&hub).unwrap();
        assert_eq!((ran.agent, ran.models), (AgentKind::Claude, vec!["claude-opus-5-5".to_owned()]));
    }
}
