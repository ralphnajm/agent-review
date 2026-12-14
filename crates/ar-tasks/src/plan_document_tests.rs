//! A ticket's Plan kept as a document: where it's made, how its versions map to the document's,
//! and what editing the document directly does.

use ar_data::Hub;

use crate::documents::{self, DocAction, DocId, DocState, Op as DocOp};
use crate::model::{Actor, Assignee};
use crate::plan::{FOLDER, LINK_LABEL, PlanState};
use crate::{NewTask, Op, Role, TaskAction, TaskId, data};

fn task_op(hub: &Hub, role: &Role, op: Op) -> Result<crate::Applied, ar_data::Error> {
    let action = TaskAction::new(role.clone(), op);
    hub.apply(&data::actor(role), &action)?;
    Ok(action.take().unwrap().0)
}

fn doc_op(hub: &Hub, role: &Role, op: DocOp) -> Result<(), ar_data::Error> {
    hub.apply(&data::actor(role), &DocAction::new(role.clone(), op)).map(drop)
}

fn bot() -> Role {
    Role::Bot { id: "planner".into() }
}

fn ticket(hub: &Hub, plan: Option<&str>) -> TaskId {
    let new = NewTask { title: "Export the board".into(), plan: plan.map(str::to_owned), ..NewTask::default() };
    task_op(hub, &Role::Operator, Op::Create(new)).unwrap().created.unwrap()
}

fn write(hub: &Hub, role: &Role, id: TaskId, text: &str) {
    task_op(hub, role, Op::WritePlan { id, text: text.into(), request: None, note: None }).unwrap();
}

fn states(hub: &Hub, id: TaskId) -> Vec<PlanState> {
    let tasks = hub.read(data::load).unwrap();
    tasks.plan(id).unwrap().versions.iter().map(|version| version.state).collect()
}

#[test]
fn the_first_version_makes_a_document_in_the_plans_folder_linked_as_the_implementation_plan() {
    let hub = Hub::in_memory().unwrap();
    let id = ticket(&hub, Some("1. Read"));
    hub.read(|read| {
        let folders = documents::folders(read)?;
        assert_eq!(folders.len(), 1);
        assert_eq!((folders[0].name.as_str(), folders[0].parent), (FOLDER, None));
        let doc = documents::document(read, DocId(1))?.unwrap();
        assert_eq!(doc.title, format!("{id} plan: Export the board"));
        assert_eq!((doc.folder, doc.state, doc.latest), (Some(folders[0].id), DocState::Active, 1));
        let task = read.get::<crate::Task>(&id.key())?.unwrap();
        assert_eq!(task.documents.len(), 1);
        assert_eq!((task.documents[0].key, task.documents[0].label.as_deref()), (DocId(1), Some(LINK_LABEL)));
        assert_eq!(documents::version(read, DocId(1), 1)?.unwrap().text, "1. Read");
        Ok(())
    })
    .unwrap();
    // Later plans share the folder and get documents of their own; versions are the document's.
    let other = ticket(&hub, None);
    write(&hub, &Role::Operator, other, "A");
    write(&hub, &Role::Operator, other, "B");
    write(&hub, &Role::Operator, id, "1. Read\n2. Test");
    hub.read(|read| {
        assert_eq!(documents::folders(read)?.len(), 1);
        assert_eq!(documents::document(read, DocId(2))?.unwrap().latest, 2);
        assert_eq!(documents::document(read, DocId(1))?.unwrap().latest, 2);
        let tasks = data::load(read)?;
        let plan = tasks.plan(id).unwrap();
        assert_eq!(plan.document, Some(DocId(1)));
        assert_eq!(plan.versions.len(), 2);
        assert_eq!(plan.approved().map(|version| version.text.as_str()), Some("1. Read\n2. Test"));
        assert_eq!(tasks.get(id).unwrap().documents[0].label.as_deref(), Some(LINK_LABEL));
        Ok(())
    })
    .unwrap();
    assert_eq!(states(&hub, id), [PlanState::Superseded, PlanState::Approved]);
}

#[test]
fn a_decision_stays_on_the_ticket_keyed_by_the_documents_version() {
    let hub = Hub::in_memory().unwrap();
    let id = ticket(&hub, None);
    write(&hub, &bot(), id, "1. Read");
    assert_eq!(states(&hub, id), [PlanState::Proposed]);
    let decide = Op::DecidePlan { id, version: Some(1), approve: false, note: Some("Too long".into()), by: None };
    task_op(&hub, &Role::Operator, decide).unwrap();
    let plan = hub.read(data::load).unwrap();
    let version = &plan.plan(id).unwrap().versions[0];
    assert_eq!(version.state, PlanState::Rejected);
    assert_eq!(version.author, Actor::Bot { id: "planner".into() });
    assert_eq!(version.decided.as_ref().and_then(|decided| decided.note.as_deref()), Some("Too long"));
}

#[test]
fn editing_the_document_makes_one_version_per_save_decided_by_the_tickets_rules() {
    let hub = Hub::in_memory().unwrap();
    let id = ticket(&hub, Some("1. Read"));
    let edit = |role: &Role, text: &str| {
        doc_op(&hub, role, DocOp::Update { key: DocId(1), text: text.into(), note: Some("Edited".into()) }).unwrap();
    };
    // The operator's save is approved as written, and a second save is another version.
    edit(&Role::Operator, "1. Read\n2. Change");
    edit(&Role::Operator, "1. Read\n2. Change\n3. Test");
    assert_eq!(states(&hub, id), [PlanState::Superseded, PlanState::Superseded, PlanState::Approved]);
    hub.read(|read| {
        assert_eq!(documents::document(read, DocId(1))?.unwrap().latest, 3);
        assert_eq!(documents::versions(read, DocId(1))?.len(), 3);
        let tasks = data::load(read)?;
        let latest = tasks.plan(id).unwrap().latest().unwrap();
        assert_eq!((latest.n, latest.note.as_deref()), (3, Some("Edited")));
        Ok(())
    })
    .unwrap();
    // A bot's save on a ticket that isn't its own waits for the assignee.
    edit(&bot(), "1. Rewrite it all");
    assert_eq!(states(&hub, id)[3], PlanState::Proposed);
    let tasks = hub.read(data::load).unwrap();
    assert_eq!(tasks.plan(id).unwrap().approved().map(|version| version.n), Some(3));
    // The assignee's own save is approved as written.
    crate::participants::store_bot(&hub, "planner", "Planner");
    let mine = task_op(
        &hub,
        &Role::Operator,
        Op::Create(NewTask {
            title: "Mine".into(),
            assignee: Assignee::Bot { id: "planner".into() },
            ..NewTask::default()
        }),
    )
    .unwrap()
    .created
    .unwrap();
    write(&hub, &bot(), mine, "1. Go");
    assert_eq!(states(&hub, mine), [PlanState::Approved]);
}

#[test]
fn a_plans_document_stays_linked_to_its_ticket() {
    let hub = Hub::in_memory().unwrap();
    let id = ticket(&hub, Some("1. Read"));
    let err = doc_op(&hub, &Role::Operator, DocOp::Detach { task: id, key: DocId(1) }).unwrap_err();
    assert!(err.to_string().contains("stays linked"), "{err}");
    // Linked to another ticket, it can be detached from that one.
    let other = ticket(&hub, None);
    let link = documents::DocLink { key: DocId(1), label: None };
    doc_op(&hub, &Role::Operator, DocOp::Attach { task: other, link }).unwrap();
    doc_op(&hub, &Role::Operator, DocOp::Detach { task: other, key: DocId(1) }).unwrap();
}

#[test]
fn a_done_ticket_archives_its_plan_and_nothing_else() {
    let hub = Hub::in_memory().unwrap();
    let id = ticket(&hub, Some("1. Read"));
    let _other = ticket(&hub, Some("1. Other"));
    // A second document attached to the ticket is not its plan.
    doc_op(
        &hub,
        &Role::Operator,
        DocOp::Create { title: "Notes".into(), folder: None, text: "Notes".into(), ticket: Some((id, None)) },
    )
    .unwrap();
    let state = |key: u64| hub.read(|read| Ok(documents::document(read, DocId(key))?.unwrap().state)).unwrap();
    let status = |id: TaskId, status: crate::Status| {
        task_op(&hub, &Role::Operator, Op::SetStatus { id, status, comment: None }).unwrap();
    };
    // Cancelled isn't done, and reopening restores nothing.
    status(id, crate::Status::Cancelled);
    status(id, crate::Status::ToDo);
    assert_eq!([state(1), state(2), state(3)], [DocState::Active; 3]);
    status(id, crate::Status::Done);
    assert_eq!(state(1), DocState::Archived);
    assert_eq!((state(2), state(3)), (DocState::Active, DocState::Active));
    status(id, crate::Status::ToDo);
    assert_eq!(state(1), DocState::Archived);
    // The archived plan is edited as any plan: a version of it, by its ticket's rules.
    doc_op(&hub, &Role::Operator, DocOp::Update { key: DocId(1), text: "1. Read\n2. More".into(), note: None })
        .unwrap();
    assert_eq!(state(1), DocState::Archived);
    assert_eq!(states(&hub, id).len(), 2);
}
