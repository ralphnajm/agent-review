#![allow(clippy::redundant_closure_for_method_calls)]

use std::cell::Cell;
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Action, Actor, Effect, Entity, Hub, Refused, Tx};

use super::store::OutboxAction;
use super::*;

const CONNECTOR: &str = "fake";

#[derive(Default)]
struct Remote {
    online: AtomicBool,
    pulls: Mutex<Vec<Option<Value>>>,
    pushes: Mutex<Vec<String>>,
    applied: Mutex<BTreeSet<String>>,
    replies: Mutex<VecDeque<Result<Outcome, SyncError>>>,
    waiting_for_shutdown: AtomicBool,
    dropped: AtomicBool,
    status_checks: std::sync::atomic::AtomicUsize,
    /// What `next_pull` answers; each pull sets it to an hour.
    next_pull: Mutex<Option<Instant>>,
}

struct FakeConnector {
    remote: Arc<Remote>,
    schedule: Schedule,
    pull_title: Option<&'static str>,
    block_pull: bool,
}

impl FakeConnector {
    fn new() -> Self {
        let remote = Arc::new(Remote::default());
        remote.online.store(true, Ordering::Release);
        Self { remote, schedule: Schedule::default(), pull_title: None, block_pull: false }
    }

    fn start(self, hub: &Arc<Hub>) -> Engine {
        Engine::start(hub, vec![Box::new(self)]).unwrap()
    }
}

impl Connector for FakeConnector {
    fn name(&self) -> &str {
        CONNECTOR
    }

    fn schedule(&self) -> Schedule {
        self.schedule.clone()
    }

    fn status(&self) -> ConnectorStatus {
        self.remote.status_checks.fetch_add(1, Ordering::AcqRel);
        if self.remote.online.load(Ordering::Acquire) {
            ConnectorStatus::Synced { at: 0 }
        } else {
            ConnectorStatus::Offline
        }
    }

    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let mut pulls = self.remote.pulls.lock().unwrap();
        pulls.push(ctx.cursor().cloned());
        ctx.set_cursor(Some(json!(pulls.len())));
        drop(pulls);
        let mut next = self.remote.next_pull.lock().unwrap();
        if next.is_some() {
            *next = Some(Instant::now() + Duration::from_secs(3600));
        }
        drop(next);
        if self.block_pull {
            self.remote.waiting_for_shutdown.store(true, Ordering::Release);
            while !ctx.is_stopping() {
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(self.pull_title.map_or_else(Vec::new, |title| vec![Box::new(PullTitle(title)) as Box<dyn Action>]))
    }

    fn next_pull(&self, _: &Context<'_>) -> Option<Instant> {
        *self.remote.next_pull.lock().unwrap()
    }

    fn push(&self, effect: &Effect, _: &Context<'_>) -> Result<Outcome, SyncError> {
        self.remote.pushes.lock().unwrap().push(effect.id.clone());
        if let Some(reply) = self.remote.replies.lock().unwrap().pop_front() {
            return reply;
        }
        if self.remote.applied.lock().unwrap().insert(effect.id.clone()) {
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::AlreadyApplied)
        }
    }
}

impl Drop for FakeConnector {
    fn drop(&mut self) {
        self.remote.dropped.store(true, Ordering::Release);
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    title: String,
}

impl Entity for Record {
    const KIND: &'static str = "sync_test_record";

    fn id(&self) -> String {
        "a".into()
    }
}

fn title_field() -> RemoteField {
    RemoteField::new::<Record>("a", "title")
}

struct PullTitle(&'static str);

impl Action for PullTitle {
    fn name(&self) -> &'static str {
        "record.pull"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        tx.reconcile_remote_field(&title_field(), &json!(self.0))?;
        tx.put(&Record { title: self.0.into() });
        Ok(())
    }
}

struct WriteTitle(&'static str);

impl Action for WriteTitle {
    fn name(&self) -> &'static str {
        "record.edit"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        tx.put(&Record { title: self.0.into() });
        tx.sync_field_effect(CONNECTOR, "title", json!({ "title": self.0 }), title_field(), json!(self.0));
        Ok(())
    }
}

struct Queue(usize);

impl Action for Queue {
    fn name(&self) -> &'static str {
        "effect.queue"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for index in 0..self.0 {
            tx.effect(CONNECTOR, "effect", json!({ "index": index }));
        }
        Ok(())
    }
}

fn eventually(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for the sync worker");
        thread::sleep(Duration::from_millis(5));
    }
}

fn hub() -> Arc<Hub> {
    Arc::new(Hub::in_memory().unwrap())
}

fn state(hub: &Hub) -> Option<ConnectorState> {
    hub.read(|read| read.connector_states()).unwrap().into_iter().next()
}

fn effect_row(hub: &Hub, id: &str) -> (String, u32, i64, Option<String>) {
    hub.read(|read| {
        Ok(read.conn.query_row("SELECT state, attempts, next_at, error FROM outbox WHERE id = ?1", [id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?)
    })
    .unwrap()
}

#[test]
fn scheduled_pulls_persist_and_resume_the_cursor() {
    let hub = hub();
    let mut fake = FakeConnector::new();
    fake.schedule.interval = Some(Duration::from_millis(30));
    let remote = Arc::clone(&fake.remote);
    let engine = fake.start(&hub);
    eventually(|| state(&hub).and_then(|state| state.cursor).and_then(|cursor| cursor.as_u64()).unwrap_or(0) >= 2);
    engine.shutdown();
    assert_eq!(remote.pulls.lock().unwrap()[..2], [None, Some(json!(1))]);

    let cursor = state(&hub).unwrap().cursor;
    let mut fake = FakeConnector::new();
    fake.schedule.interval = Some(Duration::from_secs(60));
    let remote = Arc::clone(&fake.remote);
    let _engine = fake.start(&hub);
    eventually(|| !remote.pulls.lock().unwrap().is_empty());
    assert_eq!(remote.pulls.lock().unwrap()[0], cursor);
}

#[test]
fn action_name_and_entity_kind_triggers_run_pulls() {
    let hub = hub();
    let mut fake = FakeConnector::new();
    fake.schedule.triggers = vec![Trigger::Action("effect.queue"), Trigger::Change(Record::KIND)];
    fake.pull_title = Some("remote");
    let remote = Arc::clone(&fake.remote);
    let _engine = fake.start(&hub);

    // Matches the name even though this action writes no entities.
    hub.apply(&Actor::App, &Queue(0)).unwrap();
    eventually(|| state(&hub).and_then(|state| state.cursor) == Some(json!(1)));
    hub.apply(&Actor::Operator, &WriteTitle("local")).unwrap();
    eventually(|| state(&hub).and_then(|state| state.cursor) == Some(json!(2)));
    // Our own pulls change the matching kind, but must not trigger more pulls.
    thread::sleep(Duration::from_millis(250));
    assert_eq!(remote.pulls.lock().unwrap().len(), 2);
}

#[test]
fn push_completes_effects_in_insertion_order() {
    let hub = hub();
    let applied = hub.apply(&Actor::App, &Queue(12)).unwrap();
    let fake = FakeConnector::new();
    let remote = Arc::clone(&fake.remote);
    let _engine = fake.start(&hub);

    let ids: Vec<_> = applied.effects.into_iter().map(|effect| effect.id).collect();
    eventually(|| {
        effect_row(&hub, ids.last().unwrap()).0 == "done"
            && matches!(state(&hub).unwrap().status, ConnectorStatus::Synced { .. })
    });
    assert_eq!(*remote.pushes.lock().unwrap(), ids);
}

#[test]
fn retry_persists_exponential_backoff_and_holds_the_queue_head() {
    use crate::hub::now_ms;

    let hub = hub();
    let mut fake = FakeConnector::new();
    fake.schedule.backoff =
        Backoff { initial: Duration::from_millis(300), max_delay: Duration::from_secs(5), max_attempts: 3 };
    let remote = Arc::clone(&fake.remote);
    *remote.replies.lock().unwrap() =
        VecDeque::from([Err(SyncError::Failed("try again".into())), Err(SyncError::Failed("still busy".into()))]);
    let effects = hub.apply(&Actor::App, &Queue(2)).unwrap().effects;
    let head = effects[0].id.as_str();
    let now = now_ms();
    let _engine = fake.start(&hub);
    eventually(|| effect_row(&hub, head).1 == 1);
    let first = effect_row(&hub, head);
    assert_eq!(first.0, "pending");
    assert!(first.2 >= now + 300);
    assert_eq!(first.3.as_deref(), Some("try again"));

    eventually(|| effect_row(&hub, head).1 == 2);
    let second = effect_row(&hub, head);
    assert!(second.2 >= first.2 + 600);
    assert_eq!(*remote.pushes.lock().unwrap(), [head, head]);
    eventually(|| effect_row(&hub, &effects[1].id).0 == "done");
    assert_eq!(*remote.pushes.lock().unwrap(), [head, head, head, effects[1].id.as_str()]);
}

#[test]
fn repeated_failures_give_up() {
    let hub = hub();
    let mut fake = FakeConnector::new();
    fake.schedule.backoff =
        Backoff { initial: Duration::from_millis(10), max_delay: Duration::from_millis(10), max_attempts: 2 };
    let remote = Arc::clone(&fake.remote);
    *remote.replies.lock().unwrap() = VecDeque::from(vec![Err(SyncError::Failed("busy".into())); 2]);
    let id = hub.apply(&Actor::App, &Queue(1)).unwrap().effects.remove(0).id;
    let _engine = fake.start(&hub);
    eventually(|| {
        matches!(state(&hub).map(|state| state.status), Some(ConnectorStatus::Error { .. }))
            && effect_row(&hub, &id).0 == "failed"
    });
    assert_eq!(effect_row(&hub, &id), ("failed".into(), 2, 0, Some("busy".into())));
}

#[test]
fn an_interrupted_push_reuses_its_id() {
    let hub = hub();
    let effect = hub.apply(&Actor::App, &Queue(1)).unwrap().effects.remove(0);
    let actor = Actor::Connector { name: CONNECTOR.into() };
    let taken = Cell::new(false);
    hub.apply(&actor, &OutboxAction::Take { id: &effect.id, taken: &taken }).unwrap();
    assert!(taken.get());
    let fake = FakeConnector::new();
    let remote = Arc::clone(&fake.remote);
    let stopping = AtomicBool::new(false);
    let actor = Actor::App;
    let context = Context { hub: &hub, actor: &actor, stopping: &stopping, cursor: None };
    assert_eq!(fake.push(&effect, &context).unwrap(), Outcome::Done);
    // The remote accepted the write but the worker did not commit its completion.
    let _engine = fake.start(&hub);
    eventually(|| effect_row(&hub, &effect.id).0 == "done");
    assert_eq!(*remote.pushes.lock().unwrap(), [effect.id.as_str(); 2]);
    assert_eq!(remote.applied.lock().unwrap().len(), 1);
}

#[test]
fn offline_pauses_pulls_and_pushes_then_resumes_both() {
    let hub = hub();
    let mut fake = FakeConnector::new();
    fake.schedule.interval = Some(Duration::from_secs(60));
    let remote = Arc::clone(&fake.remote);
    remote.online.store(false, Ordering::Release);
    let id = hub.apply(&Actor::App, &Queue(1)).unwrap().effects.remove(0).id;
    let _engine = fake.start(&hub);
    eventually(|| matches!(state(&hub).map(|state| state.status), Some(ConnectorStatus::Offline)));
    assert!(remote.pulls.lock().unwrap().is_empty());
    assert!(remote.pushes.lock().unwrap().is_empty());

    remote.online.store(true, Ordering::Release);
    eventually(|| effect_row(&hub, &id).0 == "done");
    assert_eq!(remote.pulls.lock().unwrap().len(), 1);
    assert_eq!(remote.pushes.lock().unwrap().len(), 1);
}

#[test]
fn remote_owned_value_replaces_local_edit_and_records_override() {
    let hub = hub();
    let id = hub.apply(&Actor::Operator, &WriteTitle("local")).unwrap().effects.remove(0).id;
    let mut fake = FakeConnector::new();
    fake.pull_title = Some("remote");
    fake.schedule.interval = Some(Duration::from_secs(60));
    let remote = Arc::clone(&fake.remote);
    let engine = fake.start(&hub);
    eventually(|| hub.read(|read| read.count::<OverrideNote>()).unwrap() == 1);
    engine.shutdown();

    let record = hub.read(|read| read.get::<Record>("a")).unwrap().unwrap();
    assert_eq!(record.title, "remote");
    let note = hub.read(|read| read.get::<OverrideNote>(&id)).unwrap().unwrap();
    assert_eq!(note.target, title_field());
    assert_eq!(note.local, json!("local"));
    assert_eq!(note.remote, json!("remote"));
    assert_eq!(effect_row(&hub, &id).0, "overridden");
    assert!(remote.pushes.lock().unwrap().is_empty());

    let actor = Actor::Connector { name: CONNECTOR.into() };
    hub.apply(&actor, &PullTitle("remote")).unwrap();
    assert_eq!(hub.read(|read| read.count::<OverrideNote>()).unwrap(), 1);
}

#[test]
fn shutdown_joins_an_active_connector_without_advancing_its_cursor() {
    let hub = hub();
    let mut fake = FakeConnector::new();
    fake.schedule.interval = Some(Duration::from_secs(60));
    fake.block_pull = true;
    let remote = Arc::clone(&fake.remote);
    let engine = fake.start(&hub);
    eventually(|| remote.waiting_for_shutdown.load(Ordering::Acquire));
    engine.shutdown();
    assert!(remote.dropped.load(Ordering::Acquire));
    assert_eq!(state(&hub).unwrap().cursor, None);
    assert!(Engine::start(&hub, Vec::new()).is_ok());
}

#[test]
fn another_hub_on_the_same_database_cannot_take_the_sync_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let hub_a = Arc::new(Hub::open(&path).unwrap());
    let hub_b = Arc::new(Hub::open(&path).unwrap());
    let engine = Engine::start(&hub_a, Vec::new()).unwrap();
    let result = Engine::start(&hub_b, Vec::new());
    assert!(matches!(result, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
    engine.shutdown();
    assert!(Engine::start(&hub_b, Vec::new()).is_ok());
}

#[test]
fn migration_preserves_version_one_queued_effects() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let mut conn = rusqlite::Connection::open(&path).unwrap();
    crate::migrate::migrate_with(&mut conn, None, &crate::migrate::STEPS[..1]).unwrap();
    conn.execute(
        "INSERT INTO outbox (id, connector, kind, payload, next_at) VALUES ('1.1', ?1, 'old', '{}', 100)",
        [CONNECTOR],
    )
    .unwrap();
    drop(conn);

    let hub = Arc::new(Hub::open(&path).unwrap());
    assert_eq!(effect_row(&hub, "1.1").2, 100_000);
    let _engine = FakeConnector::new().start(&hub);
    eventually(|| effect_row(&hub, "1.1").0 == "done");
}

#[test]
fn an_idle_worker_waits_and_a_commit_wakes_it() {
    let hub = hub();
    let fake = FakeConnector::new();
    let remote = Arc::clone(&fake.remote);
    let _engine = fake.start(&hub);
    eventually(|| state(&hub).is_some());
    let checks = remote.status_checks.load(Ordering::Acquire);
    thread::sleep(Duration::from_millis(500));
    // Nothing due: at most one availability check, not one per few milliseconds.
    assert!(remote.status_checks.load(Ordering::Acquire) <= checks + 1);
    let queued = Instant::now();
    hub.apply(&Actor::Operator, &Queue(1)).unwrap();
    eventually(|| remote.pushes.lock().unwrap().len() == 1);
    assert!(queued.elapsed() < Duration::from_millis(500));
}

#[test]
fn the_connector_can_say_when_it_pulls_next() {
    let hub = hub();
    let mut fake = FakeConnector::new();
    fake.schedule.interval = Some(Duration::from_millis(10));
    let remote = Arc::clone(&fake.remote);
    *remote.next_pull.lock().unwrap() = Some(Instant::now() + Duration::from_secs(3600));
    let _engine = fake.start(&hub);
    eventually(|| state(&hub).is_some());
    thread::sleep(Duration::from_millis(100));
    // Its hour overrides the interval, from the start.
    assert_eq!(remote.pulls.lock().unwrap().len(), 0);
    // Its data changed: due now, and an hour after that pull.
    *remote.next_pull.lock().unwrap() = Some(Instant::now());
    hub.apply(&Actor::Operator, &WriteTitle("x")).unwrap();
    eventually(|| remote.pulls.lock().unwrap().len() == 1);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(remote.pulls.lock().unwrap().len(), 1);
}

#[test]
fn steady_writes_do_not_postpone_a_pull_deadline() {
    let hub = hub();
    let fake = FakeConnector::new();
    let remote = Arc::clone(&fake.remote);
    let _engine = fake.start(&hub);
    eventually(|| state(&hub).is_some());

    let deadline = Instant::now() + Duration::from_millis(250);
    *remote.next_pull.lock().unwrap() = Some(deadline);
    let mut titles = ["first", "second"].into_iter().cycle();
    // Keep committing well past the deadline. The worker must pull while
    // commits are still coming in, with room for scheduling under test load.
    while Instant::now() < deadline + Duration::from_millis(125) {
        hub.apply(&Actor::App, &WriteTitle(titles.next().unwrap())).unwrap();
        thread::sleep(Duration::from_millis(10));
        if !remote.pulls.lock().unwrap().is_empty() {
            assert!(Instant::now() >= deadline);
            return;
        }
    }
    panic!("the scheduled pull did not run during steady writes");
}
