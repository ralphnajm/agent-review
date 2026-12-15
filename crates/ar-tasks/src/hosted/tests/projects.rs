//! Linear's projects and their updates: pulled into the store and pushed back through the outbox.
#![allow(clippy::redundant_closure_for_method_calls)]

use super::*;
use crate::connection::{ProjectStatusDef, Team};
use crate::hosted::linear_projects::{ProjectCreate, ProjectField, ProjectFieldEdit, UpdatePost};
use crate::model::Party;
use crate::project_updates::{self, Health, ProjectUpdateAction, ProjectUpdateId};
use crate::projects::{self, NewProject, Project, ProjectAction, ProjectEdit, ProjectId, ProjectStatus};
use crate::{Edit, NewHost, Op as TaskOp, Role, TaskAction};
use ar_data::sync::OverrideNote;

fn statuses() -> Vec<ProjectStatusDef> {
    let def = |id: &str, kind: &str, position: i64| ProjectStatusDef {
        id: id.into(),
        name: id.into(),
        kind: kind.into(),
        position,
    };
    vec![
        def("ps-back", "backlog", 0),
        def("ps-plan", "planned", 1),
        def("ps-late", "started", 3),
        def("ps-start", "started", 2),
        def("ps-pause", "paused", 4),
        def("ps-done", "completed", 5),
        def("ps-cancel", "canceled", 6),
    ]
}

fn pulled_project(id: &str, name: &str) -> PulledProject {
    PulledProject {
        id: id.into(),
        name: name.into(),
        description: "Relaunch".into(),
        url: Some(format!("https://linear.app/example/project/{id}")),
        status: Some(PulledProjectStatus { id: "ps-start".into(), kind: "started".into() }),
        lead: Some("u-grace".into()),
        start: Some("2027-01-04".into()),
        target: None,
        team: Some("team-ww".into()),
        created: 1_000,
        updated: 2_000,
        archived: false,
    }
}

fn pulled_update(id: &str, project: &str, body: &str) -> PulledProjectUpdate {
    PulledProjectUpdate {
        id: id.into(),
        project: project.into(),
        url: Some(format!("https://linear.app/example/update/{id}")),
        author: Some("u-grace".into()),
        body: body.into(),
        health: Health::OnTrack,
        created: 1_500,
        edited: None,
        updated: 1_500,
        archived: false,
    }
}

fn connected() -> Hub {
    let hub = hub();
    let verified = ConnectionAction::Verified {
        host: LINEAR,
        viewer: Account { id: "u-ada".into(), login: Some("ada".into()), url: None },
        teams: vec![Team { id: "team-ww".into(), key: "WW".into(), name: "Workgenius".into() }],
        repos: Vec::new(),
        from_cli: false,
    };
    hub.apply(&connector(), &verified).unwrap();
    let mut first = page(Vec::new());
    first.project_statuses = statuses();
    store(&hub, first);
    hub
}

fn with_projects(projects: Vec<PulledProject>) -> Pulled {
    let mut pulled = page(Vec::new());
    pulled.projects = projects;
    pulled
}

fn project_of(hub: &Hub, remote: &str) -> Project {
    hub.read(|read| project_by_remote(read, LINEAR, remote)).unwrap().unwrap()
}

fn project(hub: &Hub, id: ProjectId) -> Project {
    hub.read(|read| projects::project(read, id)).unwrap().unwrap()
}

fn act(hub: &Hub, op: projects::Op) -> Result<ProjectId, Error> {
    let action = ProjectAction::new(Role::Operator, op);
    hub.apply(&DataActor::Operator, &action)?;
    Ok(action.take().unwrap())
}

fn act_update(hub: &Hub, op: project_updates::Op) -> Result<ProjectUpdateId, Error> {
    let action = ProjectUpdateAction::new(Role::Operator, op);
    hub.apply(&DataActor::Operator, &action)?;
    Ok(action.take().unwrap())
}

fn kinds(hub: &Hub) -> Vec<String> {
    hub.pending_effects("linear").unwrap().into_iter().map(|effect| effect.kind).collect()
}

fn effects(hub: &Hub, kind: &str) -> Vec<Value> {
    hub.pending_effects("linear").unwrap().into_iter().filter(|e| e.kind == kind).map(|e| e.payload).collect()
}

fn linear_project(hub: &Hub, name: &str) -> (ProjectId, String) {
    let new = NewProject {
        name: name.into(),
        host: Some(Box::new(NewHost { host: Some(LINEAR), team: "WW".into(), ..NewHost::default() })),
        ..NewProject::default()
    };
    let id = act(hub, projects::Op::Create(new)).unwrap();
    let remote = project(hub, id).remote.unwrap().id.unwrap();
    (id, remote)
}

fn make_ticket(hub: &Hub, remote: &str) -> TaskId {
    let mut pulled = page(vec![ticket(remote, "WW-1", "s-todo")]);
    pulled.projects = Vec::new();
    store(hub, pulled);
    task_of(hub, remote).id
}

fn put_in(hub: &Hub, id: TaskId, project: Option<ProjectId>) {
    let edit = Edit { project: Some(project), ..Edit::default() };
    hub.apply(&DataActor::Operator, &TaskAction::new(Role::Operator, TaskOp::Edit { id, edit })).unwrap();
}

#[test]
fn a_project_is_stored_with_its_fields_and_a_page_pulled_again_changes_nothing() {
    let hub = connected();
    let applied = store(&hub, with_projects(vec![pulled_project("pr-1", "Website")]));
    assert_eq!(applied.changes.changes.iter().filter(|change| change.kind == Project::KIND).count(), 1);
    let found = project_of(&hub, "pr-1");
    assert_eq!(found.name, "Website");
    assert_eq!(found.status, ProjectStatus::Started);
    assert_eq!(found.start.map(|d| d.to_string()).as_deref(), Some("2027-01-04"));
    assert_eq!(found.lead, Some(Party::Person { id: "grace-hopper".into() }));
    let remote = found.remote.clone().unwrap();
    assert_eq!((remote.host, remote.scope.as_deref(), remote.remote_updated), (LINEAR, Some("team-ww"), Some(2_000)));
    assert_eq!(found.id.to_string(), "P-1");

    let again = store(&hub, with_projects(vec![pulled_project("pr-1", "Website")]));
    assert!(again.changes.changes.iter().all(|change| change.kind != Project::KIND), "{:?}", again.changes);
    assert_eq!(hub.read(|read| read.all::<Project>()).unwrap().len(), 1);

    // An older read is stale; a newer one wins.
    let mut older = pulled_project("pr-1", "Old name");
    older.updated = 1_000;
    store(&hub, with_projects(vec![older]));
    assert_eq!(project_of(&hub, "pr-1").name, "Website");
    let mut newer = pulled_project("pr-1", "Site");
    newer.updated = 3_000;
    newer.archived = true;
    store(&hub, with_projects(vec![newer]));
    let found = project_of(&hub, "pr-1");
    assert_eq!((found.name.as_str(), found.archived), ("Site", true));
}

#[test]
fn a_project_may_share_its_name_with_a_local_one_and_a_name_with_several_is_refused_with_their_ids() {
    let hub = connected();
    act(&hub, projects::Op::Create(NewProject { name: "Website".into(), ..NewProject::default() })).unwrap();
    store(&hub, with_projects(vec![pulled_project("pr-1", "Website")]));
    // Local ones stay unique among themselves, and Linear's among theirs.
    assert!(act(&hub, projects::Op::Create(NewProject { name: "website".into(), ..NewProject::default() })).is_err());
    let (_, _) = linear_project(&hub, "Other");
    let names = hub.read(|read| Ok(projects::resolve(read, "Website")));
    let error = names.unwrap().unwrap_err();
    assert!(error.contains("P-1") && error.contains("P-2"), "{error}");
}

#[test]
fn a_tickets_project_comes_with_the_ticket_and_a_local_one_survives_a_pull_that_says_none() {
    let hub = connected();
    let mut first = page(vec![]);
    first.projects = vec![pulled_project("pr-1", "Website")];
    let mut issue = ticket("i-1", "WW-1", "s-todo");
    issue.project = Some("pr-1".into());
    first.tickets = vec![issue];
    store(&hub, first);
    let id = task_of(&hub, "i-1").id;
    let in_linear = project_of(&hub, "pr-1").id;
    assert_eq!(task_of(&hub, "i-1").project, Some(in_linear));

    // An unknown project (not synced) is no project.
    let mut other = ticket("i-2", "WW-2", "s-todo");
    other.project = Some("pr-unknown".into());
    store(&hub, page(vec![other]));
    assert_eq!(task_of(&hub, "i-2").project, None);

    // A local project on a ticket Linear still has in the same (here unsynced) project stays through any pull.
    let local = act(&hub, projects::Op::Create(NewProject { name: "Local".into(), ..NewProject::default() })).unwrap();
    put_in(&hub, task_of(&hub, "i-2").id, Some(local));
    let mut again = ticket("i-2", "WW-2", "s-todo");
    again.project = Some("pr-unknown".into());
    again.updated = 5_000;
    again.title = "Renamed there".into();
    store(&hub, page(vec![again]));
    assert_eq!(task_of(&hub, "i-2").project, Some(local));
    assert_eq!(task_of(&hub, "i-2").title, "Renamed there");

    // Linear taking it out of its project, or into another, is its word.
    let mut moved = ticket("i-1", "WW-1", "s-todo");
    moved.updated = 6_000;
    store(&hub, page(vec![moved]));
    assert_eq!(task(&hub, id).project, None);
}

fn task(hub: &Hub, id: TaskId) -> Task {
    hub.read(|read| read.get::<Task>(&id.key())).unwrap().unwrap()
}

#[test]
fn a_tickets_project_is_sent_only_for_a_linear_project_of_its_connection() {
    let hub = connected();
    let (project, remote) = linear_project(&hub, "Website");
    let local = act(&hub, projects::Op::Create(NewProject { name: "Local".into(), ..NewProject::default() })).unwrap();
    let id = make_ticket(&hub, "i-1");
    let before = kinds(&hub).len();

    put_in(&hub, id, Some(local));
    assert_eq!(kinds(&hub).len(), before, "a local project isn't sent");
    put_in(&hub, id, Some(project));
    let sent = effects(&hub, "issue.update");
    assert_eq!(
        (sent.len(), sent[0]["field"].as_str(), sent[0]["value"].as_str()),
        (1, Some("project"), Some(remote.as_str()))
    );
    put_in(&hub, id, None);
    let sent = effects(&hub, "issue.update");
    assert_eq!(sent.len(), 2);
    assert!(sent[1]["value"].is_null());
}

#[test]
fn a_new_linear_ticket_in_a_linear_project_is_made_there_after_the_project() {
    let hub = connected();
    let (project, remote) = linear_project(&hub, "Website");
    let new = crate::NewTask {
        title: "Ship".into(),
        project: Some(project),
        host: Some(Box::new(NewHost { host: Some(LINEAR), team: "WW".into(), ..NewHost::default() })),
        ..crate::NewTask::default()
    };
    hub.apply(&DataActor::Operator, &TaskAction::new(Role::Operator, TaskOp::Create(new))).unwrap();
    assert_eq!(kinds(&hub), ["project.create", "issue.create"]);
    let create = &effects(&hub, "issue.create")[0];
    assert_eq!(create["project"].as_str(), Some(remote.as_str()));
}

#[test]
fn editing_a_linear_project_queues_one_effect_a_field_and_a_pull_settles_them() {
    let hub = connected();
    store(&hub, with_projects(vec![pulled_project("pr-1", "Website")]));
    let id = project_of(&hub, "pr-1").id;
    let edit = ProjectEdit {
        name: Some("Site".into()),
        status: Some(ProjectStatus::Paused),
        target: Some(Some("2027-03-31".parse().unwrap())),
        ..ProjectEdit::default()
    };
    act(&hub, projects::Op::Update { id, edit }).unwrap();
    let sent: Vec<ProjectFieldEdit> =
        effects(&hub, "project.update").into_iter().map(|payload| serde_json::from_value(payload).unwrap()).collect();
    let fields: Vec<_> = sent.iter().map(|edit| (edit.field, edit.value.clone())).collect();
    assert_eq!(
        fields,
        [
            (ProjectField::Name, serde_json::json!("Site")),
            (ProjectField::Status, serde_json::json!("ps-pause")),
            (ProjectField::Target, serde_json::json!("2027-03-31")),
        ]
    );
    assert_eq!(sent[1].was, serde_json::json!("ps-start"));

    // Linear still has the old name: the edit stays. It changed the status: that edit is
    // retired and says so.
    let mut pulled = pulled_project("pr-1", "Website");
    pulled.updated = 3_000;
    pulled.status = Some(PulledProjectStatus { id: "ps-done".into(), kind: "completed".into() });
    store(&hub, with_projects(vec![pulled]));
    let found = project(&hub, id);
    assert_eq!((found.name.as_str(), found.status), ("Site", ProjectStatus::Completed));
    assert_eq!(kinds(&hub).len(), 2);
    let notes = hub.read(|read| read.all::<OverrideNote>()).unwrap();
    assert_eq!(notes.len(), 1);
}

#[test]
fn a_local_project_queues_nothing() {
    let hub = connected();
    let local = act(&hub, projects::Op::Create(NewProject { name: "Local".into(), ..NewProject::default() })).unwrap();
    act(
        &hub,
        projects::Op::Update {
            id: local,
            edit: ProjectEdit { name: Some("Still local".into()), ..ProjectEdit::default() },
        },
    )
    .unwrap();
    assert_eq!(kinds(&hub), Vec::<String>::new());
}

#[test]
fn a_bot_leads_a_linear_project_as_the_operator_and_a_pull_of_the_operator_keeps_the_bot() {
    let hub = connected();
    let bot = Party::Bot { id: "hubie".into() };
    let new = NewProject {
        name: "Website".into(),
        lead: Some(bot.clone()),
        host: Some(Box::new(NewHost { host: Some(LINEAR), team: "WW".into(), ..NewHost::default() })),
        ..NewProject::default()
    };
    let id = act(&hub, projects::Op::Create(new)).unwrap();
    let create: ProjectCreate = serde_json::from_value(effects(&hub, "project.create")[0].clone()).unwrap();
    assert_eq!(create.lead.as_deref(), Some("u-ada"));
    assert_eq!(project(&hub, id).lead, Some(bot.clone()));

    // Linear says the viewer leads it: the bot stays. Another lead replaces it.
    let remote = project(&hub, id).remote.unwrap().id.unwrap();
    let mut same = pulled_project(&remote, "Website");
    same.lead = Some("u-ada".into());
    same.updated = 3_000;
    store(&hub, with_projects(vec![same.clone()]));
    assert_eq!(project(&hub, id).lead, Some(bot.clone()));
    same.lead = Some("u-grace".into());
    same.updated = 4_000;
    store(&hub, with_projects(vec![same]));
    assert_eq!(project(&hub, id).lead, Some(Party::Person { id: "grace-hopper".into() }));

    // Setting a bot as lead sends the viewer; unsetting it sends none.
    act(&hub, projects::Op::Update { id, edit: ProjectEdit { lead: Some(Some(bot)), ..ProjectEdit::default() } })
        .unwrap();
    act(&hub, projects::Op::Update { id, edit: ProjectEdit { lead: Some(None), ..ProjectEdit::default() } }).unwrap();
    let sent: Vec<ProjectFieldEdit> =
        effects(&hub, "project.update").into_iter().map(|p| serde_json::from_value(p).unwrap()).collect();
    let leads: Vec<_> = sent.iter().filter(|e| e.field == ProjectField::Lead).map(|e| e.value.clone()).collect();
    assert_eq!(leads, [serde_json::json!("u-ada"), serde_json::json!(null)]);
}

#[test]
fn a_project_made_for_linear_exists_at_once_queues_its_creation_and_takes_its_answer() {
    let hub = connected();
    let (id, remote) = linear_project(&hub, "Website");
    assert_eq!(uuid::Uuid::parse_str(&remote).unwrap().get_version_num(), 4);
    let create: ProjectCreate = serde_json::from_value(effects(&hub, "project.create")[0].clone()).unwrap();
    assert_eq!(
        (create.team.as_str(), create.name.as_str(), create.id.as_str()),
        ("team-ww", "Website", remote.as_str())
    );
    assert_eq!(create.status.as_deref(), Some("ps-back"));

    let mut answer = pulled_project(&remote, "Website");
    answer.updated = 2_500;
    hub.apply(&connector(), &linear_projects::LinearProjectAction::ProjectCreated { create, project: answer.clone() })
        .unwrap();
    let made = project(&hub, id);
    let stored = made.remote.unwrap();
    assert_eq!((stored.url, stored.remote_updated), (answer.url.clone(), Some(2_500)));
    // A pull that comes with it lands on the same row.
    store(&hub, with_projects(vec![answer]));
    assert_eq!(hub.read(|read| read.all::<Project>()).unwrap().len(), 1);
}

#[test]
fn a_new_linear_project_needs_a_connection_and_a_team() {
    let hub = hub();
    let new = |team: &str| NewProject {
        name: "Website".into(),
        host: Some(Box::new(NewHost { host: Some(LINEAR), team: team.into(), ..NewHost::default() })),
        ..NewProject::default()
    };
    assert!(act(&hub, projects::Op::Create(new("WW"))).is_err());
    let hub = connected();
    assert!(act(&hub, projects::Op::Create(new("NOPE"))).is_err());
    assert!(act(&hub, projects::Op::Create(new("WW"))).is_ok());
}

#[test]
fn a_local_project_moves_to_linear_with_its_tickets_that_are_there() {
    let hub = connected();
    let local = act(&hub, projects::Op::Create(NewProject { name: "Local".into(), ..NewProject::default() })).unwrap();
    let id = make_ticket(&hub, "i-1");
    put_in(&hub, id, Some(local));
    assert_eq!(kinds(&hub), Vec::<String>::new());
    act_update(&hub, project_updates::Op::Post { project: local, body: "Going well".into(), health: Health::OnTrack })
        .unwrap();

    act(&hub, projects::Op::MoveToLinear { id: local, team: "WW".into() }).unwrap();
    assert_eq!(kinds(&hub), ["project.create", "issue.update", "project_update.post"]);
    assert!(project(&hub, local).remote.is_some());
    assert!(act(&hub, projects::Op::MoveToLinear { id: local, team: "WW".into() }).is_err());
}

#[test]
fn updates_are_pulled_by_their_remote_id_and_an_unsent_edit_is_kept_until_linear_changes_it() {
    let hub = connected();
    let mut page = with_projects(vec![pulled_project("pr-1", "Website")]);
    page.project_updates = vec![pulled_update("pu-1", "pr-1", "All good")];
    store(&hub, page.clone());
    store(&hub, page);
    let project = project_of(&hub, "pr-1").id;
    let updates = hub.read(|read| project_updates::updates(read, project)).unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(
        (updates[0].body.as_str(), updates[0].author.clone()),
        ("All good", Party::Person { id: "grace-hopper".into() })
    );
    let id = updates[0].id;

    act_update(&hub, project_updates::Op::Edit { id, body: Some("Better".into()), health: Some(Health::AtRisk) })
        .unwrap();
    assert_eq!(kinds(&hub), ["project_update.edit", "project_update.edit"]);
    // Linear unchanged: ours stays. Linear edited the body: it wins, with a note.
    let mut same = with_projects(vec![]);
    same.project_updates = vec![pulled_update("pu-1", "pr-1", "All good")];
    store(&hub, same);
    assert_eq!(hub.read(|read| project_updates::update(read, id)).unwrap().unwrap().body, "Better");
    let mut changed = with_projects(vec![]);
    changed.project_updates = vec![pulled_update("pu-1", "pr-1", "Edited there")];
    store(&hub, changed);
    let now = hub.read(|read| project_updates::update(read, id)).unwrap().unwrap();
    assert_eq!((now.body.as_str(), now.health), ("Edited there", Health::AtRisk));
    assert_eq!(kinds(&hub), ["project_update.edit"]);
}

#[test]
fn posting_deleting_and_restoring_an_update_follow_linear_and_a_restore_of_an_unsent_delete_sends_nothing() {
    let hub = connected();
    store(&hub, with_projects(vec![pulled_project("pr-1", "Website")]));
    let project = project_of(&hub, "pr-1").id;
    let id =
        act_update(&hub, project_updates::Op::Post { project, body: "Hello".into(), health: Health::OnTrack }).unwrap();
    let post: UpdatePost = serde_json::from_value(effects(&hub, "project_update.post")[0].clone()).unwrap();
    assert_eq!((post.project_remote.as_str(), post.body.as_str()), ("pr-1", "Hello"));
    let stored = hub.read(|read| project_updates::update(read, id)).unwrap().unwrap();
    assert_eq!(stored.remote.unwrap().id.as_deref(), Some(post.id.as_str()));

    act_update(&hub, project_updates::Op::Delete(id)).unwrap();
    assert_eq!(kinds(&hub), ["project_update.post", "project_update.delete"]);
    act_update(&hub, project_updates::Op::Restore(id)).unwrap();
    assert_eq!(kinds(&hub), ["project_update.post"]);

    // Linear says it's archived there, which we haven't asked for: ours is deleted.
    let mut page = with_projects(vec![]);
    let mut archived = pulled_update(&post.id, "pr-1", "Hello");
    archived.archived = true;
    archived.updated = 2_000;
    page.project_updates = vec![archived];
    store(&hub, page);
    assert!(hub.read(|read| project_updates::update(read, id)).unwrap().is_none());
}

#[test]
fn a_project_linear_no_longer_returns_is_archived_here() {
    let hub = connected();
    store(&hub, with_projects(vec![pulled_project("pr-1", "Website")]));
    let mut gone = page(vec![]);
    gone.missing_projects = vec!["pr-1".into()];
    store(&hub, gone);
    assert!(project_of(&hub, "pr-1").archived);
}

#[test]
fn giving_up_on_a_project_creation_keeps_it_local_and_drops_what_waited_behind_it() {
    let hub = connected();
    let (id, _) = linear_project(&hub, "Website");
    act_update(&hub, project_updates::Op::Post { project: id, body: "Hi".into(), health: Health::OnTrack }).unwrap();
    assert_eq!(kinds(&hub), ["project.create", "project_update.post"]);
    let effect = hub.pending_effects("linear").unwrap().remove(0);
    hub.apply(&DataActor::Operator, &linear_edits::LinearEditAction::Discard { id: effect.id }).unwrap();
    assert_eq!(kinds(&hub), Vec::<String>::new());
    assert!(project(&hub, id).remote.is_none());
}
