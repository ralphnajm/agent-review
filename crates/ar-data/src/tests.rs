// Reads in tests read best as closures, and empty checks as checks.
#![allow(clippy::redundant_closure_for_method_calls, clippy::assert_is_empty)]

use serde::{Deserialize, Serialize};

use crate::{Action, Actor, Entity, Error, Hub, Op, Refused, Tx, migrate};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Note {
    id: String,
    text: String,
    #[serde(default)]
    project: Option<String>,
}

impl Entity for Note {
    const KIND: &'static str = "note";
    fn id(&self) -> String {
        self.id.clone()
    }
}

struct Write(Vec<Note>);

impl Action for Write {
    fn name(&self) -> &'static str {
        "note.write"
    }
    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for note in &self.0 {
            if note.text.is_empty() {
                return Err(Refused::Invalid("A note needs text".into()));
            }
            tx.put(note);
        }
        Ok(())
    }
}

struct Remove(&'static str);

impl Action for Remove {
    fn name(&self) -> &'static str {
        "note.remove"
    }
    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        tx.delete::<Note>(self.0);
        tx.effect("sync", "note.removed", serde_json::json!({ "id": self.0 }));
        Ok(())
    }
}

fn note(id: &str, text: &str) -> Note {
    Note { id: id.into(), text: text.into(), project: None }
}

#[test]
fn an_action_writes_logs_its_changes_and_tells_subscribers() {
    let hub = Hub::in_memory().unwrap();
    let heard = hub.subscribe();
    let applied = hub.apply(&Actor::Operator, &Write(vec![note("a", "one"), note("b", "two")])).unwrap();
    assert_eq!(applied.changes.changes.len(), 2);
    assert!(applied.changes.touches("note"));
    let got = hub.read(|read| read.get::<Note>("a")).unwrap();
    assert_eq!(got, Some(note("a", "one")));
    assert_eq!(hub.read(|read| read.all::<Note>()).unwrap(), [note("a", "one"), note("b", "two")]);
    let changes = heard.try_recv().unwrap();
    assert_eq!(changes.seq, applied.changes.seq);
    assert_eq!(changes.changes.iter().map(|change| change.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    // The change log keeps them, for whoever missed them.
    let since = hub.changes_since(0).unwrap();
    assert_eq!(since.len(), 2);
    assert!(since.iter().all(|(_, change)| change.kind == "note" && change.op == Op::Put));
}

#[test]
fn a_refused_action_writes_nothing() {
    let hub = Hub::in_memory().unwrap();
    let heard = hub.subscribe();
    let refused = hub.apply(&Actor::Operator, &Write(vec![note("a", "one"), note("b", "")]));
    assert!(matches!(refused, Err(Error::Refused(Refused::Invalid(_)))));
    assert_eq!(hub.read(|read| read.count::<Note>()).unwrap(), 0);
    assert!(heard.try_recv().is_err());
    assert!(hub.changes_since(0).unwrap().is_empty());
}

#[test]
fn effects_go_to_the_outbox_with_their_actions_number() {
    let hub = Hub::in_memory().unwrap();
    hub.apply(&Actor::Operator, &Write(vec![note("a", "one")])).unwrap();
    let applied = hub.apply(&Actor::Connector { name: "sync".into() }, &Remove("a")).unwrap();
    assert_eq!(applied.changes.changes[0].op, Op::Delete);
    let pending = hub.pending_effects("sync").unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, format!("{}.1", applied.changes.seq));
    assert_eq!(pending[0].payload["id"], "a");
    assert!(hub.pending_effects("other").unwrap().is_empty());
}

#[test]
fn filters_read_the_entities_json() {
    let hub = Hub::in_memory().unwrap();
    let mut a = note("a", "one");
    a.project = Some("/work/demo".into());
    hub.apply(&Actor::App, &Write(vec![a.clone(), note("b", "two")])).unwrap();
    let found = hub.read(|read| read.filter::<Note>("json_extract(body, '$.project') = ?2", &[&"/work/demo"])).unwrap();
    assert_eq!(found, [a]);
}

#[test]
fn a_file_is_kept_across_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    {
        let hub = Hub::open(&path).unwrap();
        hub.apply(&Actor::Operator, &Write(vec![note("a", "one")])).unwrap();
        // Reads see the commit through their own connection.
        assert_eq!(hub.read(|read| read.count::<Note>()).unwrap(), 1);
    }
    let hub = Hub::open(&path).unwrap();
    assert_eq!(hub.read(|read| read.get::<Note>("a")).unwrap(), Some(note("a", "one")));
}

#[test]
fn an_older_file_is_backed_up_with_its_data_before_it_moves_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    drop(Hub::open(&path).unwrap());
    let hub = Hub::open(&path).unwrap();
    hub.apply(&Actor::Operator, &Write(vec![note("a", "one")])).unwrap();
    drop(hub);
    // A later build adds a version.
    let mut steps = migrate::STEPS.to_vec();
    steps.push("CREATE TABLE later (x INTEGER);");
    let mut conn = rusqlite::Connection::open(&path).unwrap();
    let backup = migrate::migrate_with(&mut conn, Some(&path), &steps).unwrap().expect("a backup");
    assert_eq!(migrate::version(&conn).unwrap(), migrate::latest() + 1);
    // The backup is the file as it was, data and version.
    let old = rusqlite::Connection::open(&backup).unwrap();
    assert_eq!(migrate::version(&old).unwrap(), migrate::latest());
    let count: i64 = old.query_row("SELECT count(*) FROM entities", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 1);
    // A new file has nothing to back up.
    let fresh = dir.path().join("new.db");
    let mut conn = rusqlite::Connection::open(&fresh).unwrap();
    assert_eq!(migrate::migrate(&mut conn, Some(&fresh)).unwrap(), None);
}

#[test]
fn a_newer_file_isnt_opened() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    drop(Hub::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", migrate::latest() + 1).unwrap();
    drop(conn);
    assert!(matches!(Hub::open(&path), Err(Error::Newer { .. })));
    assert!(matches!(Hub::read_file(&path, |read| read.count::<Note>()), Err(Error::Newer { .. })));
}

#[test]
fn another_process_reads_the_file_while_the_app_has_it_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let hub = Hub::open(&path).unwrap();
    hub.apply(&Actor::Operator, &Write(vec![note("a", "one")])).unwrap();
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(Hub::read_file(&path, |read| read.count::<Note>()).unwrap(), 1);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), before);
}

#[test]
fn another_process_commits_reach_the_subscribers_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let hub = Hub::open(&path).unwrap();
    let changes = hub.subscribe();
    assert_eq!(hub.catch_up().unwrap(), 0);
    // Its own commit is heard as it's made, not again.
    hub.apply(&Actor::Operator, &Write(vec![note("a", "one")])).unwrap();
    assert_eq!(changes.try_recv().unwrap().changes[0].id, "a");
    assert_eq!(hub.catch_up().unwrap(), 0);
    // Another process's commit is heard once caught up.
    let other = Hub::open(&path).unwrap();
    other.apply(&Actor::Operator, &Write(vec![note("b", "two")])).unwrap();
    assert!(changes.try_recv().is_err());
    assert_eq!(hub.catch_up().unwrap(), 1);
    assert_eq!(changes.try_recv().unwrap().changes[0].id, "b");
    assert_eq!(hub.catch_up().unwrap(), 0);
}

#[test]
fn the_task_queries_use_their_indexes() {
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    migrate::migrate(&mut conn, None).unwrap();
    for n in 0..200 {
        let body = format!(r#"{{"status":"s{}","task":"t{n}","project_key":"k{}"}}"#, n % 7, n % 3);
        conn.execute("INSERT INTO entities VALUES ('task', ?1, ?2, 0)", rusqlite::params![n.to_string(), body])
            .unwrap();
    }
    // As the hub does when it opens a file.
    conn.execute_batch("PRAGMA optimize = 0x10002").unwrap();
    for (field, index) in [
        ("$.status", "tasks_by_status"),
        ("$.assignee.type", "tasks_by_assignee"),
        ("$.project", "tasks_by_project"),
        ("$.parent", "tasks_by_parent"),
        ("$.task", "entries_by_task"),
        ("$.project_key", "marks_by_project"),
    ] {
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT id, body FROM entities WHERE kind = ?1 AND (json_extract(body, '{field}') = ?2)"
        );
        let plan: Vec<String> = conn
            .prepare(&sql)
            .unwrap()
            .query_map(rusqlite::params!["task", "x"], |row| row.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(plan.iter().any(|step| step.contains(index)), "{field}: {plan:?}");
    }
}
