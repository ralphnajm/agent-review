use ar_data::{Error, Hub};

use super::*;
use crate::history::{Change, Field};
use crate::query::Filter;
use crate::{Edit, NewTask, TaskAction, TaskId, data};

fn apply(hub: &Hub, op: Op) -> Result<ProjectId, Error> {
    let action = ProjectAction::new(Role::Operator, op);
    let committed = hub.apply(&ar_data::Actor::Operator, &action)?;
    assert_eq!(committed.effects, []);
    Ok(action.take().unwrap())
}

fn new(name: &str) -> NewProject {
    NewProject { name: name.into(), ..NewProject::default() }
}

fn make(hub: &Hub, name: &str) -> ProjectId {
    apply(hub, Op::Create(new(name))).unwrap()
}

fn date(text: &str) -> Date {
    text.parse().unwrap()
}

fn rename(name: &str) -> ProjectEdit {
    ProjectEdit { name: Some(name.into()), ..ProjectEdit::default() }
}

fn task_op(hub: &Hub, op: crate::Op) -> Result<crate::Applied, Error> {
    let action = TaskAction::new(Role::Operator, op);
    hub.apply(&ar_data::Actor::Operator, &action)?;
    Ok(action.take().unwrap().0)
}

fn ticket(hub: &Hub, project: Option<ProjectId>) -> TaskId {
    let new = NewTask { title: "Launch".into(), project, ..NewTask::default() };
    task_op(hub, crate::Op::Create(new)).unwrap().created.unwrap()
}

fn put_in(hub: &Hub, id: TaskId, project: Option<ProjectId>) -> Result<crate::Applied, Error> {
    let edit = Edit { project: Some(project), ..Edit::default() };
    task_op(hub, crate::Op::Edit { id, edit })
}

fn in_project(hub: &Hub, id: TaskId) -> Option<ProjectId> {
    hub.read(|read| Ok(read.get::<Task>(&id.key())?.unwrap().project)).unwrap()
}

#[test]
fn project_ids_show_as_p_dash_and_are_stored_as_p() {
    assert_eq!(ProjectId(3).to_string(), "P-3");
    assert_eq!(ProjectId(3).key(), "p3");
    for ok in ["P-3", "p-3", " p3 ", "P3"] {
        assert_eq!(ok.parse::<ProjectId>(), Ok(ProjectId(3)), "{ok}");
    }
    for bad in ["3", "AH-3", "P-", "P-0", "P--1", "p 3", "pp3"] {
        assert!(bad.parse::<ProjectId>().is_err(), "{bad}");
    }
    assert_eq!(serde_json::to_string(&ProjectId(3)).unwrap(), "\"p3\"");
    assert_eq!(serde_json::from_str::<ProjectId>("\"p3\"").unwrap(), ProjectId(3));
}

#[test]
fn statuses_are_read_by_name_or_label() {
    assert_eq!(ProjectStatus::parse("started"), Some(ProjectStatus::Started));
    assert_eq!(ProjectStatus::parse("In progress"), Some(ProjectStatus::Started));
    assert_eq!(ProjectStatus::parse(" PAUSED "), Some(ProjectStatus::Paused));
    assert_eq!(ProjectStatus::parse("soon"), None);
}

#[test]
fn a_project_keeps_its_fields_and_dates_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let hub = Hub::open(&path).unwrap();
    let id = apply(
        &hub,
        Op::Create(NewProject {
            name: "  Website  ".into(),
            description: "Relaunch".into(),
            lead: Some(Party::operator()),
            status: ProjectStatus::Planned,
            start: Some(date("2027-01-04")),
            target: Some(date("2027-03-31")),
            ..NewProject::default()
        }),
    )
    .unwrap();
    assert_eq!(id, ProjectId(1));
    drop(hub);
    let hub = Hub::open(&path).unwrap();
    let found = hub.read(|read| project(read, id)).unwrap().unwrap();
    assert_eq!(found.name, "Website");
    assert_eq!(found.lead, Some(Party::operator()));
    assert_eq!(found.status, ProjectStatus::Planned);
    assert_eq!((found.start, found.target), (Some(date("2027-01-04")), Some(date("2027-03-31"))));
    let body = serde_json::to_string(&found).unwrap();
    assert!(body.contains("\"start\":\"2027-01-04\""), "{body}");
    assert_eq!(make(&hub, "Docs"), ProjectId(2));
}

#[test]
fn a_project_needs_a_name_nobody_else_in_the_lists_has() {
    let hub = Hub::in_memory().unwrap();
    let first = make(&hub, "Website");
    assert!(apply(&hub, Op::Create(new("   "))).is_err());
    assert!(apply(&hub, Op::Create(new("website"))).is_err());
    let other = make(&hub, "Docs");
    assert!(apply(&hub, Op::Update { id: other, edit: rename("WEBSITE") }).is_err());
    // Its own name in another case is fine, and an archived one frees its name.
    apply(&hub, Op::Update { id: first, edit: rename("WEBSITE") }).unwrap();
    apply(&hub, Op::Archive(first)).unwrap();
    make(&hub, "Website");
    assert!(apply(&hub, Op::Restore(first)).is_err());
}

#[test]
fn updating_changes_only_what_is_named_and_clears_with_none() {
    let hub = Hub::in_memory().unwrap();
    let id = apply(
        &hub,
        Op::Create(NewProject {
            name: "Website".into(),
            lead: Some(Party::operator()),
            target: Some(date("2027-03-31")),
            ..NewProject::default()
        }),
    )
    .unwrap();
    let edit = ProjectEdit {
        status: Some(ProjectStatus::Started),
        lead: Some(None),
        description: Some("Relaunch".into()),
        ..ProjectEdit::default()
    };
    apply(&hub, Op::Update { id, edit }).unwrap();
    let found = hub.read(|read| project(read, id)).unwrap().unwrap();
    assert_eq!(found.status, ProjectStatus::Started);
    assert_eq!(found.lead, None);
    assert_eq!(found.description, "Relaunch");
    assert_eq!(found.target, Some(date("2027-03-31")));
    let edit = ProjectEdit { target: Some(None), ..ProjectEdit::default() };
    apply(&hub, Op::Update { id, edit }).unwrap();
    assert_eq!(hub.read(|read| project(read, id)).unwrap().unwrap().target, None);
}

#[test]
fn the_start_can_not_be_after_the_target() {
    let hub = Hub::in_memory().unwrap();
    let late = NewProject { start: Some(date("2027-02-01")), target: Some(date("2027-01-01")), ..new("Late") };
    assert!(apply(&hub, Op::Create(late)).is_err());
    let id = apply(&hub, Op::Create(NewProject { target: Some(date("2027-01-01")), ..new("Ok") })).unwrap();
    let edit = ProjectEdit { start: Some(Some(date("2027-02-01"))), ..ProjectEdit::default() };
    assert!(apply(&hub, Op::Update { id, edit }).is_err());
}

#[test]
fn an_unknown_project_is_not_found() {
    let hub = Hub::in_memory().unwrap();
    let err = apply(&hub, Op::Archive(ProjectId(9))).unwrap_err();
    assert!(err.to_string().contains("No project P-9"), "{err}");
}

#[test]
fn archived_projects_leave_the_lists_and_come_back() {
    let hub = Hub::in_memory().unwrap();
    let done = apply(&hub, Op::Create(NewProject { status: ProjectStatus::Completed, ..new("Alpha") })).unwrap();
    let started = apply(&hub, Op::Create(NewProject { status: ProjectStatus::Started, ..new("Zed") })).unwrap();
    let backlog = make(&hub, "Beta");
    let names = |archived| {
        hub.read(|read| list(read, archived)).unwrap().into_iter().map(|project| project.id).collect::<Vec<_>>()
    };
    assert_eq!(names(false), [started, backlog, done]);
    apply(&hub, Op::Archive(started)).unwrap();
    assert_eq!(names(false), [backlog, done]);
    assert_eq!(names(true), [backlog, done, started]);
    apply(&hub, Op::Restore(started)).unwrap();
    assert_eq!(names(false), [started, backlog, done]);
}

#[test]
fn a_tools_argument_names_a_project_by_id_or_by_name() {
    let hub = Hub::in_memory().unwrap();
    let website = make(&hub, "Website");
    let find = |text: &str| hub.read(|read| Ok(resolve(read, text))).unwrap();
    assert_eq!(find("P-1"), Ok(website));
    assert_eq!(find("p1"), Ok(website));
    assert_eq!(find(" website "), Ok(website));
    assert!(find("P-2").unwrap_err().contains("No project"));
    assert!(find("Docs").is_err());
    // A name that looks like an id still finds a project of that name.
    let odd = make(&hub, "p7");
    assert_eq!(find("p7"), Ok(odd));
    // An archived project is found by name only when no other has it.
    apply(&hub, Op::Archive(website)).unwrap();
    assert_eq!(find("website"), Ok(website));
    let again = make(&hub, "Website");
    assert_eq!(find("website"), Ok(again));
}

#[test]
fn a_ticket_is_put_in_a_project_and_taken_out_again() {
    let hub = Hub::in_memory().unwrap();
    let website = make(&hub, "Website");
    let id = ticket(&hub, Some(website));
    assert_eq!(in_project(&hub, id), Some(website));
    let plain = ticket(&hub, None);
    assert_eq!(in_project(&hub, plain), None);
    put_in(&hub, plain, Some(website)).unwrap();
    assert_eq!(in_project(&hub, plain), Some(website));
    put_in(&hub, plain, None).unwrap();
    assert_eq!(in_project(&hub, plain), None);
    let history = hub.read(|read| data::history(read, plain)).unwrap();
    let moves =
        history.iter().filter(|entry| matches!(&entry.change, Change::Set { field: Field::Project, .. })).count();
    assert_eq!(moves, 2);
}

#[test]
fn a_ticket_can_not_go_into_an_unknown_or_archived_project() {
    let hub = Hub::in_memory().unwrap();
    let website = make(&hub, "Website");
    let id = ticket(&hub, None);
    assert!(put_in(&hub, id, Some(ProjectId(9))).is_err());
    let unknown = NewTask { title: "x".into(), project: Some(ProjectId(9)), ..NewTask::default() };
    assert!(task_op(&hub, crate::Op::Create(unknown)).is_err());
    let member = ticket(&hub, Some(website));
    apply(&hub, Op::Archive(website)).unwrap();
    assert!(put_in(&hub, id, Some(website)).is_err());
    // A ticket already in it keeps it, and edits around it still go through.
    assert!(put_in(&hub, member, Some(website)).is_ok());
    assert_eq!(in_project(&hub, member), Some(website));
}

#[test]
fn tickets_are_listed_by_their_project() {
    let hub = Hub::in_memory().unwrap();
    let website = make(&hub, "Website");
    let docs = make(&hub, "Docs");
    let a = ticket(&hub, Some(website));
    let b = ticket(&hub, Some(website));
    let c = ticket(&hub, Some(docs));
    let none = ticket(&hub, None);
    let ids = |filter: &Filter| {
        let mut found: Vec<_> =
            hub.read(|read| data::select(read, filter)).unwrap().into_iter().map(|task| task.id).collect();
        found.sort();
        found
    };
    let of = |project| Filter { project: Some(project), ..Filter::default() };
    assert_eq!(ids(&of(Some(website))), [a, b]);
    assert_eq!(ids(&of(Some(docs))), [c]);
    assert_eq!(ids(&of(None)), [none]);
    assert_eq!(ids(&Filter::default()), [a, b, c, none]);
    let mut listed: Vec<_> = hub.read(|read| tickets(read, website)).unwrap().into_iter().map(|task| task.id).collect();
    listed.sort();
    assert_eq!(listed, [a, b]);
}
