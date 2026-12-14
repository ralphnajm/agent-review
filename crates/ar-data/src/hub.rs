//! The database: one writer connection, read connections, and the
//! subscribers that hear each commit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use crate::action::{Action, Actor, Applied, Change, Changes, Op, Refused, Tx};
use crate::entity::Reader;
use crate::migrate;

/// What went wrong with the data layer.
#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    /// The action refused, and nothing was written.
    Refused(Refused),
    /// A row that doesn't read as its kind.
    Corrupt(String),
    /// The file is from a newer version of the app.
    Newer {
        found: i64,
        supported: i64,
    },
    /// A file the app kept before the data layer, to import, is from a newer
    /// version of the app; it isn't imported, so its data isn't half read.
    NewerFile {
        path: PathBuf,
        found: u64,
        supported: u64,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sql(err) => write!(f, "database error: {err}"),
            Self::Refused(why) => write!(f, "{why}"),
            Self::Corrupt(what) => write!(f, "unreadable data: {what}"),
            Self::Newer { found, supported } => write!(
                f,
                "the data is from a newer Agent Hub (version {found}; this one reads up to {supported}): update the app"
            ),
            Self::NewerFile { path, found, supported } => write!(
                f,
                "{} is from a newer Agent Hub (version {found}; this one reads up to {supported}): update the app",
                path.display()
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sql(err)
    }
}

/// Called after a commit is sent to its subscriber.
pub(crate) type Waker = Box<dyn Fn() + Send + Sync>;

struct Subscriber {
    sender: Sender<Changes>,
    wake: Option<Waker>,
}

/// The data layer: open once, shared by the app.
pub struct Hub {
    path: Option<PathBuf>,
    writer: Mutex<Connection>,
    /// The database in memory, for tests: reads go through the writer.
    in_memory: bool,
    subscribers: Mutex<Vec<Subscriber>>,
    pub(crate) sync_active: AtomicBool,
    /// The last commit the subscribers heard of (its `seq`).
    published: AtomicI64,
    /// A connection kept to notice other processes' commits (its
    /// `data_version`, and the value last seen), once [`Self::catch_up`] runs.
    watch: Mutex<Option<(Connection, i64)>>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub").field("path", &self.path).finish_non_exhaustive()
    }
}

impl Hub {
    /// Opens (or makes) the database at `path`, bringing it to this build's
    /// schema; an older file is backed up beside it first.
    pub fn open(path: &Path) -> Result<Self, Error> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut conn = Connection::open(path)?;
        configure(&conn)?;
        if let Some(backup) = migrate::migrate(&mut conn, Some(path))? {
            tracing::info!("Backed up the data layer as {}", backup.display());
        }
        // Statistics for the query planner, so the domains' indexes are used
        // (gathered when missing or stale; cheap otherwise).
        if let Err(err) = conn.execute_batch("PRAGMA optimize = 0x10002") {
            tracing::warn!("Could not gather the data layer's statistics: {err}");
        }
        let published = last_seq(&conn)?;
        Ok(Self {
            path: Some(path.to_path_buf()),
            writer: Mutex::new(conn),
            in_memory: false,
            subscribers: Mutex::new(Vec::new()),
            sync_active: AtomicBool::new(false),
            published: AtomicI64::new(published),
            watch: Mutex::new(None),
        })
    }

    /// Reads the database at `path` with `read` without writing to it (no
    /// migration), as a process beside the app does, such as its tool server.
    pub fn read_file<R>(path: &Path, read: impl FnOnce(&Reader<'_>) -> Result<R, Error>) -> Result<R, Error> {
        let conn =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let (found, supported) = (migrate::version(&conn)?, migrate::latest());
        if found > supported {
            return Err(Error::Newer { found, supported });
        }
        read(&Reader { conn: &conn })
    }

    /// A database in memory, for tests.
    pub fn in_memory() -> Result<Self, Error> {
        let mut conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", true)?;
        migrate::migrate(&mut conn, None)?;
        Ok(Self {
            path: None,
            writer: Mutex::new(conn),
            in_memory: true,
            subscribers: Mutex::new(Vec::new()),
            sync_active: AtomicBool::new(false),
            published: AtomicI64::new(0),
            watch: Mutex::new(None),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Copies the database beside itself as it is now, before a change to
    /// what it holds that its schema's version doesn't cover: the copy's
    /// path, or none for a database in memory.
    pub fn backup(&self) -> Result<Option<PathBuf>, Error> {
        let Some(path) = &self.path else { return Ok(None) };
        let conn = self.writer();
        Ok(Some(migrate::backup(&conn, path, migrate::version(&conn)?)?))
    }

    fn writer(&self) -> MutexGuard<'_, Connection> {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `action` for `actor`: in one transaction, with its changes in the
    /// change log and its effects in the outbox; then tells the subscribers.
    pub fn apply(&self, actor: &Actor, action: &dyn Action) -> Result<Applied, Error> {
        self.apply_at(actor, action, now_ms())
    }

    /// Runs an action at the given Unix time in milliseconds.
    pub(crate) fn apply_at(&self, actor: &Actor, action: &dyn Action, milliseconds: i64) -> Result<Applied, Error> {
        let now = milliseconds / 1000;
        let applied = {
            let mut conn = self.writer();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut tx =
                Tx { tx, changes: Vec::new(), effects: Vec::new(), fields: Vec::new(), actor, now, error: None };
            action.apply(&mut tx).map_err(Error::Refused)?;
            if let Some(err) = tx.error.take() {
                return Err(err);
            }
            let Tx { tx, mut changes, mut effects, fields, .. } = tx;
            let actor_json = serde_json::to_string(actor).map_err(|err| Error::Corrupt(err.to_string()))?;
            tx.execute(
                "INSERT INTO actions (at, actor, name) VALUES (?1, ?2, ?3)",
                params![now, actor_json, action.name()],
            )?;
            let seq = tx.last_insert_rowid();
            for (index, effect) in effects.iter_mut().enumerate() {
                effect.id = format!("{seq}.{}", index + 1);
                tx.execute(
                    "INSERT INTO outbox (id, connector, kind, payload, next_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![effect.id, effect.connector, effect.kind, effect.payload.to_string(), milliseconds],
                )?;
                changes.push(Change { kind: crate::sync::Unsent::KIND, id: effect.id.clone(), op: Op::Put });
            }
            for (index, field, value) in fields {
                tx.execute(
                    "INSERT INTO outbox_fields (effect_id, entity_kind, entity_id, field, value)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![effects[index].id, field.entity_kind, field.entity_id, field.field, value.to_string()],
                )?;
            }
            for change in &changes {
                let op = serde_json::to_value(change.op).ok().and_then(|op| op.as_str().map(str::to_owned));
                tx.execute(
                    "INSERT INTO changes (seq, kind, id, op) VALUES (?1, ?2, ?3, ?4)",
                    params![seq, change.kind, change.id, op],
                )?;
            }
            // Hold the writer through publication so every subscriber sees commits in order.
            tx.commit()?;
            let applied = Applied { changes: Changes { seq, changes }, effects };
            self.publish(&applied.changes);
            self.published.fetch_max(seq, Ordering::AcqRel);
            applied
        };
        Ok(applied)
    }

    /// Reads with `read`, over a read connection: never waiting on a write.
    pub fn read<R>(&self, read: impl FnOnce(&Reader<'_>) -> Result<R, Error>) -> Result<R, Error> {
        if self.in_memory {
            let conn = self.writer();
            return read(&Reader { conn: &conn });
        }
        let path = self.path.as_deref().unwrap_or(Path::new(":memory:"));
        let conn =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        read(&Reader { conn: &conn })
    }

    /// Hears every commit from now on, including actions with no entity changes.
    pub fn subscribe(&self) -> Receiver<Changes> {
        self.subscribe_waking(None)
    }

    /// [`Self::subscribe`], calling `wake` after each commit is sent, such as
    /// to unpark a thread that waits for commits without polling.
    pub(crate) fn subscribe_waking(&self, wake: Option<Waker>) -> Receiver<Changes> {
        let (sender, receiver) = async_channel::unbounded();
        self.subscribers.lock().unwrap_or_else(PoisonError::into_inner).push(Subscriber { sender, wake });
        receiver
    }

    fn publish(&self, changes: &Changes) {
        self.subscribers.lock().unwrap_or_else(PoisonError::into_inner).retain(|subscriber| {
            let sent = subscriber.sender.try_send(changes.clone()).is_ok();
            if let Some(wake) = subscriber.wake.as_ref().filter(|_| sent) {
                wake();
            }
            sent
        });
    }

    /// Tells the subscribers of the commits other processes made (an agent's
    /// tool server, another build of the app) since this last looked: cheap
    /// when there are none, so it can run every few seconds. How many it found.
    pub fn catch_up(&self) -> Result<usize, Error> {
        let Some(path) = self.path.as_deref().filter(|_| !self.in_memory) else { return Ok(0) };
        let mut watch = self.watch.lock().unwrap_or_else(PoisonError::into_inner);
        if watch.is_none() {
            let conn =
                Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            *watch = Some((conn, -1));
        }
        let Some((conn, seen)) = watch.as_mut() else { return Ok(0) };
        // It changes when any other connection commits, this process's writer included.
        let version: i64 = conn.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        if version == *seen {
            return Ok(0);
        }
        *seen = version;
        // Under the writer, so no commit of this process slips between.
        let writer = self.writer();
        let after = self.published.load(Ordering::Acquire);
        let mut commits: Vec<Changes> = Vec::new();
        for (seq, change) in changes_after(&writer, after)? {
            match commits.last_mut() {
                Some(commit) if commit.seq == seq => commit.changes.push(change),
                _ => commits.push(Changes { seq, changes: vec![change] }),
            }
        }
        for commit in &commits {
            self.publish(commit);
            self.published.fetch_max(commit.seq, Ordering::AcqRel);
        }
        Ok(commits.len())
    }

    /// The time as actions are stamped with it (Unix seconds).
    pub fn now(&self) -> i64 {
        now_ms() / 1000
    }

    /// Forgets old actions and their changes, so the log stays bounded: the
    /// operator's, agents' and bots' after [`KEEP_PEOPLE`], everything else
    /// (connectors' reads, the app's own asks) after [`KEEP_MACHINES`]. Never
    /// one the subscribers haven't been told of ([`Self::catch_up`] reads from
    /// there). Then gives the freed pages back. How many actions it forgot.
    pub fn prune(&self) -> Result<usize, Error> {
        self.prune_at(self.now())
    }

    /// Prunes the log at the given Unix time in seconds.
    pub(crate) fn prune_at(&self, now: i64) -> Result<usize, Error> {
        let floor = self.published.load(Ordering::Acquire);
        let pruned = {
            let mut conn = self.writer();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let old = "seq <= ?1 AND (at < ?2 OR (at < ?3 AND json_extract(actor, '$.type') NOT IN ('operator', 'agent', 'bot')))";
            let values = params![floor, now - KEEP_PEOPLE, now - KEEP_MACHINES];
            tx.execute(&format!("DELETE FROM changes WHERE seq IN (SELECT seq FROM actions WHERE {old})"), values)?;
            let pruned = tx.execute(&format!("DELETE FROM actions WHERE {old}"), values)?;
            tx.commit()?;
            if pruned > 0 {
                conn.execute_batch("PRAGMA incremental_vacuum;")?;
            }
            pruned
        };
        Ok(pruned)
    }

    /// The changes after `seq`, oldest first: what a subscriber missed, or a
    /// connector hasn't seen.
    pub fn changes_since(&self, seq: i64) -> Result<Vec<(i64, Change)>, Error> {
        changes_after(&self.writer(), seq)
    }

    /// The effects waiting to be taken for `connector`, oldest first.
    pub fn pending_effects(&self, connector: &str) -> Result<Vec<crate::Effect>, Error> {
        let conn = self.writer();
        let mut statement = conn.prepare(
            "SELECT id, connector, kind, payload FROM outbox WHERE connector = ?1 AND state = 'pending' ORDER BY rowid",
        )?;
        let rows = statement.query_map([connector], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
        })?;
        let mut effects = Vec::new();
        for row in rows {
            let (id, connector, kind, payload) = row?;
            let payload = serde_json::from_str(&payload).unwrap_or_default();
            effects.push(crate::Effect { id, connector, kind, payload });
        }
        Ok(effects)
    }
}

/// How long the operator's, agents' and bots' actions stay in the log (seconds).
pub const KEEP_PEOPLE: i64 = 30 * 86_400;
/// How long everything else does: connectors' reads, the app's own asks.
pub const KEEP_MACHINES: i64 = 86_400;

pub(crate) fn now_ms() -> i64 {
    i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis())).unwrap_or(i64::MAX)
}

/// The changes after `seq` in `conn`, oldest first.
fn changes_after(conn: &Connection, seq: i64) -> Result<Vec<(i64, Change)>, Error> {
    let mut statement = conn.prepare("SELECT seq, kind, id, op FROM changes WHERE seq > ?1 ORDER BY rowid")?;
    let rows = statement.query_map([seq], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
    })?;
    let mut changes = Vec::new();
    for row in rows {
        let (seq, kind, id, op) = row?;
        let op = serde_json::from_value(serde_json::Value::String(op)).unwrap_or(Op::Put);
        // Kinds come back as owned text; they're leaked once per distinct kind.
        changes.push((seq, Change { kind: intern(&kind), id, op }));
    }
    Ok(changes)
}

/// The latest action's number in `conn`.
fn last_seq(conn: &Connection) -> Result<i64, Error> {
    Ok(conn.query_row("SELECT coalesce(max(seq), 0) FROM actions", [], |row| row.get(0))?)
}

fn configure(conn: &Connection) -> Result<(), Error> {
    conn.pragma_update(None, "journal_mode", "wal")?;
    conn.pragma_update(None, "synchronous", "normal")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(())
}

/// A kind read back from the change log, as the `&'static str` changes carry.
fn intern(kind: &str) -> &'static str {
    static KINDS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let mut kinds = KINDS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = kinds.iter().find(|known| **known == kind) {
        return known;
    }
    let leaked: &'static str = Box::leak(kind.to_owned().into_boxed_str());
    kinds.push(leaked);
    leaked
}
