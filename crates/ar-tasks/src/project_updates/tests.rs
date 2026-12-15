use ar_data::{Error, Hub};

use super::*;
use crate::projects::{NewProject, Op as ProjectOp, ProjectAction};

fn bot() -> Role {
    Role::Bot { id: "hubie".into() }
}

fn apply_as(hub: &Hub, role: &Role, op: Op) -> Result<ProjectUpdateId, Error> {
    let action = ProjectUpdateAction::new(role.clone(), op);
    let committed = hub.apply(&crate::data::actor(role), &action)?;
    assert_eq!(committed.effects, []);
    Ok(action.take().unwrap())
}

fn apply(hub: &Hub, op: Op) -> Result<ProjectUpdateId, Error> {
    apply_as(hub, &Role::Operator, op)
}

fn project(hub: &Hub, name: &str) -> ProjectId {
    let action = ProjectAction::new(
        Role::Operator,
        ProjectOp::Create(NewProject { name: name.into(), ..NewProject::default() }),
    );
    hub.apply(&ar_data::Actor::Operator, &action).unwrap();
    action.take().unwrap()
}

fn post(hub: &Hub, project: ProjectId, body: &str, health: Health) -> ProjectUpdateId {
    apply(hub, Op::Post { project, body: body.into(), health }).unwrap()
}

fn health(hub: &Hub, project: ProjectId) -> Option<Health> {
    hub.read(|read| super::health(read, project)).unwrap()
}

fn listed(hub: &Hub, project: ProjectId) -> Vec<ProjectUpdateId> {
    hub.read(|read| updates(read, project)).unwrap().into_iter().map(|update| update.id).collect()
}

fn stored(hub: &Hub, id: ProjectUpdateId) -> ProjectUpdate {
    hub.read(|read| update(read, id)).unwrap().unwrap()
}

#[test]
fn ids_show_as_pu_dash_and_are_stored_as_pu() {
    assert_eq!(ProjectUpdateId(3).to_string(), "PU-3");
    assert_eq!(ProjectUpdateId(3).key(), "pu3");
    for ok in ["PU-3", "pu-3", " pu3 ", "Pu3"] {
        assert_eq!(ok.parse::<ProjectUpdateId>(), Ok(ProjectUpdateId(3)), "{ok}");
    }
    for bad in ["3", "P-3", "p3", "PU-", "PU-0", "pu 3", "AH-3"] {
        assert!(bad.parse::<ProjectUpdateId>().is_err(), "{bad}");
    }
    assert_eq!(serde_json::to_string(&ProjectUpdateId(3)).unwrap(), "\"pu3\"");
}

#[test]
fn healths_are_read_by_name_or_label() {
    assert_eq!(Health::parse("at_risk"), Some(Health::AtRisk));
    assert_eq!(Health::parse("At risk"), Some(Health::AtRisk));
    assert_eq!(Health::parse(" OFF-TRACK "), Some(Health::OffTrack));
    assert_eq!(Health::parse("on_track"), Some(Health::OnTrack));
    assert_eq!(Health::parse("fine"), None);
    assert_eq!(serde_json::to_string(&Health::OffTrack).unwrap(), "\"off_track\"");
}

#[test]
fn updates_are_listed_newest_first_per_project() {
    let hub = Hub::in_memory().unwrap();
    let (a, b) = (project(&hub, "A"), project(&hub, "B"));
    let first = post(&hub, a, "One", Health::OnTrack);
    let other = post(&hub, b, "Elsewhere", Health::AtRisk);
    let second = post(&hub, a, "  Two  ", Health::AtRisk);
    // Posted in the same second, the later number is newer.
    assert_eq!(listed(&hub, a), [second, first]);
    assert_eq!(listed(&hub, b), [other]);
    assert_eq!(stored(&hub, second).body, "Two");
    assert_eq!(stored(&hub, second).author, Party::operator());
    assert_eq!(stored(&hub, second).edited, None);
    assert_eq!(second, ProjectUpdateId(3));
}

#[test]
fn a_projects_health_is_its_latest_updates() {
    let hub = Hub::in_memory().unwrap();
    let id = project(&hub, "A");
    assert_eq!(health(&hub, id), None);
    let first = post(&hub, id, "One", Health::OnTrack);
    assert_eq!(health(&hub, id), Some(Health::OnTrack));
    let second = post(&hub, id, "Two", Health::OffTrack);
    assert_eq!(health(&hub, id), Some(Health::OffTrack));

    // Changing an older one leaves it, changing the latest moves it.
    apply(&hub, Op::Edit { id: first, body: None, health: Some(Health::AtRisk) }).unwrap();
    assert_eq!(health(&hub, id), Some(Health::OffTrack));
    apply(&hub, Op::Edit { id: second, body: None, health: Some(Health::OnTrack) }).unwrap();
    assert_eq!(health(&hub, id), Some(Health::OnTrack));

    // Deleting the latest goes back to the one before, and the last gives none.
    apply(&hub, Op::Delete(second)).unwrap();
    assert_eq!(health(&hub, id), Some(Health::AtRisk));
    apply(&hub, Op::Restore(second)).unwrap();
    assert_eq!(health(&hub, id), Some(Health::OnTrack));
    apply(&hub, Op::Delete(second)).unwrap();
    apply(&hub, Op::Delete(first)).unwrap();
    assert_eq!(health(&hub, id), None);
    assert_eq!(listed(&hub, id), []);
}

#[test]
fn an_update_needs_a_project_and_something_written() {
    let hub = Hub::in_memory().unwrap();
    let id = project(&hub, "A");
    for body in ["", "  \n "] {
        let err = apply(&hub, Op::Post { project: id, body: body.into(), health: Health::OnTrack }).unwrap_err();
        assert!(err.to_string().contains("needs something written"), "{err}");
    }
    let err = apply(&hub, Op::Post { project: ProjectId(9), body: "x".into(), health: Health::OnTrack }).unwrap_err();
    assert!(err.to_string().contains("No project P-9"), "{err}");
    assert_eq!(hub.read(all).unwrap().len(), 0);
}

#[test]
fn an_archived_project_can_still_be_written_about() {
    let hub = Hub::in_memory().unwrap();
    let id = project(&hub, "A");
    let archive = ProjectAction::new(Role::Operator, ProjectOp::Archive(id));
    hub.apply(&ar_data::Actor::Operator, &archive).unwrap();
    post(&hub, id, "Wrapped up", Health::OnTrack);
    assert_eq!(health(&hub, id), Some(Health::OnTrack));
}

#[test]
fn an_edit_marks_the_update_edited_only_when_it_changes_something() {
    let hub = Hub::in_memory().unwrap();
    let id = project(&hub, "A");
    let one = post(&hub, id, "One", Health::OnTrack);
    let created = stored(&hub, one).created;

    apply(&hub, Op::Edit { id: one, body: Some("One".into()), health: Some(Health::OnTrack) }).unwrap();
    apply(&hub, Op::Edit { id: one, body: None, health: None }).unwrap();
    assert_eq!(stored(&hub, one).edited, None);

    apply(&hub, Op::Edit { id: one, body: Some(" Better ".into()), health: None }).unwrap();
    let edited = stored(&hub, one);
    assert_eq!(edited.body, "Better");
    assert!(edited.edited.is_some());
    assert_eq!(edited.created, created);

    let err = apply(&hub, Op::Edit { id: one, body: Some(" ".into()), health: None }).unwrap_err();
    assert!(err.to_string().contains("needs something written"), "{err}");
    let err = apply(&hub, Op::Edit { id: ProjectUpdateId(7), body: None, health: None }).unwrap_err();
    assert!(err.to_string().contains("No project update PU-7"), "{err}");
}

#[test]
fn anyone_may_edit_or_delete_any_update_and_a_bot_writes_as_itself() {
    let hub = Hub::in_memory().unwrap();
    let id = project(&hub, "A");
    let mine = post(&hub, id, "Mine", Health::OnTrack);
    let theirs =
        apply_as(&hub, &bot(), Op::Post { project: id, body: "Bot's".into(), health: Health::AtRisk }).unwrap();
    assert_eq!(stored(&hub, theirs).author, Party::Bot { id: "hubie".into() });

    apply_as(&hub, &bot(), Op::Edit { id: mine, body: Some("Changed".into()), health: None }).unwrap();
    assert_eq!(stored(&hub, mine).body, "Changed");
    apply(&hub, Op::Edit { id: theirs, body: Some("Mine now".into()), health: None }).unwrap();
    assert_eq!(stored(&hub, theirs).author, Party::Bot { id: "hubie".into() });
    apply_as(&hub, &bot(), Op::Delete(mine)).unwrap();
    apply(&hub, Op::Delete(theirs)).unwrap();
    assert_eq!(hub.read(all).unwrap().len(), 0);
}

#[test]
fn the_action_must_use_the_callers_role() {
    let hub = Hub::in_memory().unwrap();
    let id = project(&hub, "A");
    let action = ProjectUpdateAction::new(bot(), Op::Post { project: id, body: "x".into(), health: Health::OnTrack });
    assert!(hub.apply(&ar_data::Actor::Operator, &action).is_err());
    assert_eq!(hub.read(all).unwrap().len(), 0);
}

#[test]
fn updates_resolve_by_id_for_tools() {
    let hub = Hub::in_memory().unwrap();
    let id = project(&hub, "A");
    let one = post(&hub, id, "One", Health::OnTrack);
    assert_eq!(hub.read(|read| Ok(resolve(read, "pu1"))).unwrap(), Ok(one));
    assert!(hub.read(|read| Ok(resolve(read, "PU-2"))).unwrap().unwrap_err().contains("No project update PU-2"));
    assert!(hub.read(|read| Ok(resolve(read, "x"))).unwrap().is_err());
}

#[test]
fn a_deleted_update_is_kept_but_hidden_and_restoring_brings_it_back() {
    let hub = Hub::in_memory().unwrap();
    let id = project(&hub, "A");
    let one = post(&hub, id, "One", Health::OnTrack);
    let two = post(&hub, id, "Two", Health::OffTrack);

    apply(&hub, Op::Delete(two)).unwrap();
    // Still stored, with when it was deleted, and left out of every reader.
    let kept = hub.read(|read| read.get::<ProjectUpdate>(&two.key())).unwrap().unwrap();
    assert!(kept.deleted.is_some());
    assert_eq!(listed(&hub, id), [one]);
    assert_eq!(hub.read(all).unwrap().len(), 1);
    assert_eq!(hub.read(|read| latest(read, id)).unwrap().unwrap().id, one);
    assert_eq!(health(&hub, id), Some(Health::OnTrack));
    assert!(hub.read(|read| update(read, two)).unwrap().is_none());
    assert!(hub.read(|read| Ok(resolve(read, "PU-2"))).unwrap().is_err());

    // A deleted one can't be edited or deleted again.
    for op in [Op::Edit { id: two, body: Some("x".into()), health: None }, Op::Delete(two)] {
        let err = apply(&hub, op).unwrap_err();
        assert!(err.to_string().contains("No project update PU-2"), "{err}");
    }

    // Restored, it's back as it was, and the health follows it.
    apply(&hub, Op::Restore(two)).unwrap();
    assert_eq!(listed(&hub, id), [two, one]);
    assert_eq!(health(&hub, id), Some(Health::OffTrack));
    let back = stored(&hub, two);
    assert_eq!((back.body.as_str(), back.deleted, back.edited), ("Two", None, None));
    // Restoring one that's there changes nothing; one that never was is refused.
    apply(&hub, Op::Restore(two)).unwrap();
    assert!(apply(&hub, Op::Restore(ProjectUpdateId(9))).is_err());
}
