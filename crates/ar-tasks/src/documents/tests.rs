use ar_data::{Error, Hub, Refused};

use super::*;
use crate::{Actor, NewTask, Role, Task, TaskAction, TaskId, ThreadRef, data};

fn apply(hub: &Hub, role: &Role, op: Op) -> Result<Applied, Error> {
    let action = DocAction::new(role.clone(), op);
    let committed = hub.apply(&data::actor(role), &action)?;
    assert_eq!(committed.effects, []);
    Ok(action.take().unwrap())
}

fn operator(hub: &Hub, op: Op) -> Applied {
    apply(hub, &Role::Operator, op).unwrap()
}

fn create(folder: Option<FolderId>, ticket: Option<(TaskId, Option<String>)>) -> Op {
    Op::Create { title: "  Zürich guide  ".into(), folder, text: "# Start\n\n".into(), ticket }
}

fn update(key: DocId, text: &str, note: Option<&str>) -> Op {
    Op::Update { key, text: text.into(), note: note.map(str::to_owned) }
}

fn folder(hub: &Hub, name: &str, parent: Option<FolderId>) -> FolderId {
    let Applied::Folder(id) = operator(hub, Op::CreateFolder { name: name.into(), parent }) else {
        panic!("expected a folder");
    };
    id
}

fn new_ticket(hub: &Hub) -> TaskId {
    let new = NewTask { title: "Launch".into(), ..NewTask::default() };
    let action = TaskAction::new(Role::Operator, crate::Op::Create(new));
    hub.apply(&ar_data::Actor::Operator, &action).unwrap();
    action.take().unwrap().0.created.unwrap()
}

#[test]
fn document_keys_round_trip_and_only_accept_document_keys() {
    assert_eq!(" doc-0012 ".parse::<DocId>(), Ok(DocId(12)));
    assert_eq!(DocId(12).key(), "DOC-12");
    let json = serde_json::to_string(&DocId(12)).unwrap();
    assert_eq!(json, "\"DOC-12\"");
    assert_eq!(serde_json::from_str::<DocId>(&json).unwrap(), DocId(12));
    for bad in ["12", "AH-12", "CR-12", "DOC-", "DOC-0", "DOC-+1", "DOC- 1", "DOC-18446744073709551616"] {
        assert!(bad.parse::<DocId>().is_err(), "{bad}");
    }
}

#[test]
fn versions_keep_their_markdown_authors_and_notes_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let hub = Hub::open(&path).unwrap();
    let key = DocId(1);
    let agent = Role::Agent { thread: ThreadRef { id: "worker".into(), repo: "/repo".into() } };
    assert_eq!(operator(&hub, create(None, None)), Applied::Document { key, version: 1 });
    assert_eq!(
        apply(&hub, &agent, update(key, "  Revised\n", Some("Spelling"))).unwrap(),
        Applied::Document { key, version: 2 },
    );
    assert_eq!(operator(&hub, update(key, "", None)), Applied::Document { key, version: 3 });
    drop(hub);

    let hub = Hub::open(&path).unwrap();
    hub.read(|read| {
        let doc = document(read, key)?.unwrap();
        let versions = versions(read, key)?;
        assert_eq!(doc.title, "Zürich guide");
        assert_eq!(doc.author, Actor::Operator);
        assert_eq!(doc.latest, 3);
        assert_eq!(versions.iter().map(|v| v.text.as_str()).collect::<Vec<_>>(), ["# Start\n\n", "  Revised\n", ""]);
        assert_eq!(versions[0].written, doc.created);
        assert_eq!(versions[1].author, agent.actor());
        assert_eq!(versions[1].note.as_deref(), Some("Spelling"));
        assert_eq!(versions[2].written, doc.updated);
        assert_eq!(version(read, key, 2)?, Some(versions[1].clone()));
        assert!(version(read, key, 4)?.is_none());
        Ok(())
    })
    .unwrap();
    assert_eq!(operator(&hub, create(None, None)), Applied::Document { key: DocId(2), version: 1 });
}

#[test]
fn archived_documents_resolve_and_keep_their_versions() {
    let hub = Hub::in_memory().unwrap();
    let key = DocId(1);
    operator(&hub, create(None, None));
    assert_eq!(hub.read(|read| list(read, FolderFilter::Root, false, "ZÜRICH")).unwrap().len(), 1);
    operator(&hub, Op::Archive { key });
    operator(&hub, Op::Archive { key });
    hub.read(|read| {
        assert_eq!(list(read, FolderFilter::All, false, "")?, []);
        assert_eq!(list(read, FolderFilter::All, true, "guide")?[0].state, DocState::Archived);
        assert_eq!(document(read, key)?.unwrap().state, DocState::Archived);
        assert_eq!(version(read, key, 1)?.unwrap().text, "# Start\n\n");
        Ok(())
    })
    .unwrap();
    // Archived, it's edited as any other, and stays archived.
    assert_eq!(operator(&hub, update(key, "New", None)), Applied::Document { key, version: 2 });
    hub.read(|read| {
        assert_eq!(document(read, key)?.unwrap().state, DocState::Archived);
        Ok(())
    })
    .unwrap();
    operator(&hub, Op::Restore { key });
    operator(&hub, Op::Restore { key });
    assert_eq!(hub.read(|read| list(read, FolderFilter::All, false, "")).unwrap()[0].state, DocState::Active);
}

#[test]
fn renaming_changes_the_title_but_not_the_versions() {
    let hub = Hub::in_memory().unwrap();
    let key = DocId(1);
    operator(&hub, create(None, None));
    operator(&hub, Op::Rename { key, title: "  Renamed  ".into() });
    let doc = hub.read(|read| document(read, key)).unwrap().unwrap();
    assert_eq!((doc.title.as_str(), doc.latest), ("Renamed", 1));
    assert!(matches!(
        apply(&hub, &Role::Operator, Op::Rename { key, title: " ".into() }),
        Err(Error::Refused(Refused::Invalid(_)))
    ));
}

#[test]
fn a_folder_is_named_by_its_path() {
    let hub = Hub::in_memory().unwrap();
    let one = folder(&hub, "Guides", None);
    let nested = folder(&hub, "Release", Some(one));
    let path = |at| hub.read(|read| folder_path(read, at)).unwrap();
    assert_eq!(path(None), "Library");
    assert_eq!(path(Some(one)), "Guides");
    assert_eq!(path(Some(nested)), "Guides / Release");
    assert_eq!(path(Some(FolderId(99))), "Library");
}

#[test]
fn folders_move_in_sibling_order_and_only_empty_folders_can_go() {
    let hub = Hub::in_memory().unwrap();
    let one = folder(&hub, "One", None);
    let two = folder(&hub, "Two", None);
    let nested = folder(&hub, "Nested", Some(one));
    let key = DocId(1);
    operator(&hub, create(Some(nested), None));
    operator(&hub, Op::Archive { key });
    for op in [
        Op::MoveFolder { id: one, parent: Some(nested) },
        Op::MoveFolder { id: one, parent: Some(one) },
        Op::DeleteFolder { id: one },
        Op::DeleteFolder { id: nested },
    ] {
        assert!(matches!(apply(&hub, &Role::Operator, op), Err(Error::Refused(Refused::Invalid(_)))));
    }
    let missing = Some(FolderId(99));
    for op in [Op::Move { key, folder: missing }, Op::MoveFolder { id: nested, parent: missing }, create(missing, None)]
    {
        assert!(matches!(apply(&hub, &Role::Operator, op), Err(Error::Refused(Refused::NotFound(_)))));
    }
    operator(&hub, Op::RenameFolder { id: nested, name: " Renamed ".into() });
    operator(&hub, Op::MoveFolder { id: nested, parent: None });
    assert_eq!(hub.read(folders).unwrap().iter().map(|f| f.id).collect::<Vec<_>>(), [one, two, nested]);
    assert_eq!(hub.read(folders).unwrap()[2].name, "Renamed");
    assert_eq!(hub.read(|read| list(read, FolderFilter::Folder(nested), true, "")).unwrap()[0].id, key);
    operator(&hub, Op::Move { key, folder: Some(two) });
    operator(&hub, Op::DeleteFolder { id: nested });
    operator(&hub, Op::Move { key, folder: None });
    operator(&hub, Op::DeleteFolder { id: two });
    assert_eq!(hub.read(|read| list(read, FolderFilter::Root, true, "")).unwrap()[0].latest, 1);
    assert_eq!(folder(&hub, "New", None), FolderId(4));
}

#[test]
fn ticket_links_are_atomic_and_derive_backlinks_even_after_archive() {
    let hub = Hub::in_memory().unwrap();
    let task = new_ticket(&hub);
    let key = DocId(1);
    assert!(apply(&hub, &Role::Operator, create(None, Some((TaskId(99), None)))).is_err());
    hub.read(|read| {
        assert!(document(read, key)?.is_none());
        assert_eq!(read.count::<DocVersion>()?, 0);
        Ok(())
    })
    .unwrap();

    operator(&hub, create(None, Some((task, Some("Implementation plan".into())))));
    operator(&hub, Op::Archive { key });
    let second = new_ticket(&hub);
    let attach = || Op::Attach { task: second, link: DocLink { key, label: None } };
    operator(&hub, attach());
    operator(&hub, attach());
    hub.read(|read| {
        let linked = backlinks(read, key)?;
        assert_eq!(linked.len(), 2);
        assert_eq!(linked[0].documents[0].label.as_deref(), Some("Implementation plan"));
        assert_eq!(linked[1].documents, [DocLink { key, label: None }]);
        assert_eq!(data::history(read, second)?.len(), 2);
        Ok(())
    })
    .unwrap();
    operator(&hub, Op::Attach { task, link: DocLink { key, label: Some("New label".into()) } });
    operator(&hub, Op::Detach { task: second, key });
    operator(&hub, Op::Detach { task: second, key });
    hub.read(|read| {
        let linked = backlinks(read, key)?;
        assert_eq!(linked[0].documents, [DocLink { key, label: Some("New label".into()) }]);
        assert_eq!(linked.len(), 1);
        assert_eq!(read.get::<Task>(&second.key())?.unwrap().documents, []);
        assert_eq!(data::history(read, second)?.len(), 3);
        assert!(document(read, key)?.is_some());
        Ok(())
    })
    .unwrap();
}

#[test]
fn simultaneous_writers_get_distinct_versions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let hub = Hub::open(&path).unwrap();
    let other = Hub::open(&path).unwrap();
    let key = DocId(1);
    operator(&hub, create(None, None));
    std::thread::scope(|scope| {
        let left = scope.spawn(|| operator(&hub, update(key, "Left", None)));
        let right = scope.spawn(|| operator(&other, update(key, "Right", None)));
        assert_ne!(left.join().unwrap(), right.join().unwrap());
    });
    let versions = hub.read(|read| versions(read, key)).unwrap();
    assert_eq!(versions.iter().map(|version| version.n).collect::<Vec<_>>(), [1, 2, 3]);
    assert!(versions[1..].iter().any(|version| version.text == "Left"));
    assert!(versions[1..].iter().any(|version| version.text == "Right"));
}
