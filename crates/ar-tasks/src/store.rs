//! Tasks on disk, one store for the whole app, through [`ar_store::durable`]:
//!
//! ```text
//! tasks/
//!   index.json   { version, next, tasks }: every task as it is now
//!   t42.jsonl    { version }, then its history entries and its record, latest record wins
//!   .lock        held by the app instance that writes
//! ```
//!
//! A change appends to the changed tasks' logs first, then rewrites the
//! index, so the logs are the truth: a lost or unreadable index is rebuilt
//! from them, and logs written after the index (a crash between the two)
//! update it when read. Logs are never rewritten, since they're the
//! history. Only one app instance writes; another opens the tasks read-only.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_store::durable::{self, Loaded, Migration};

use crate::history::Entry;
use crate::model::{Task, TaskId};
use crate::permissions::Role;
use crate::tasks::{Applied, Op, Refused, Tasks};

/// The current versions of the index and of task logs.
const INDEX_VERSION: u64 = 2;
const LOG_VERSION: u64 = 2;
/// Migrations from older versions, the one at index `n` turning version `n` into `n + 1`;
/// version 0 (before versions) never existed for tasks, so the first is the identity.
// Version 1 records have no `deleted` field. Serde supplies false when reading
// them, including old lines in a log that continues to be appended to.
const INDEX_MIGRATIONS: &[Migration] = &[identity, identity];
const LOG_MIGRATIONS: &[Migration] = &[identity, identity];

fn identity(value: Value) -> Value {
    value
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    version: u64,
    /// The number the next task gets.
    #[serde(default)]
    next: u64,
    #[serde(default)]
    tasks: Vec<Task>,
}

/// One line of a task's log.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Line {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<Entry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<Task>,
}

/// Why a change wasn't made.
#[derive(Debug)]
pub enum StoreError {
    Refused(Refused),
    /// Another instance of the app writes the tasks.
    ReadOnly,
    Io(std::io::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refused) => refused.fmt(f),
            Self::ReadOnly => f.write_str("Another Agent Hub window keeps the tasks; change them there"),
            Self::Io(err) => write!(f, "Couldn't save the tasks: {err}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<Refused> for StoreError {
    fn from(refused: Refused) -> Self {
        Self::Refused(refused)
    }
}

/// The tasks, kept in a folder.
#[derive(Debug)]
pub struct TaskStore {
    dir: PathBuf,
    /// Held while this instance writes; `None` when another one does.
    lock: Option<File>,
    tasks: Tasks,
}

impl TaskStore {
    /// Opens the tasks kept in `dir`, writable unless another instance holds them.
    pub fn open(dir: PathBuf) -> Self {
        let lock = take_lock(&dir);
        if lock.is_none() {
            tracing::warn!("The tasks in {} are open elsewhere; they're read-only here", dir.display());
        }
        let tasks = read(&dir, lock.is_some());
        Self { dir, lock, tasks }
    }

    pub fn tasks(&self) -> &Tasks {
        &self.tasks
    }

    pub fn is_writable(&self) -> bool {
        self.lock.is_some()
    }

    /// Applies `op` for `role` at `now` and saves it; on any error nothing
    /// changes in memory.
    pub fn apply(&mut self, role: &Role, op: Op, now: i64) -> Result<Applied, StoreError> {
        if !self.is_writable() {
            return Err(StoreError::ReadOnly);
        }
        let mut tasks = self.tasks.clone();
        let applied = tasks.apply(role, op, now)?;
        save(&self.dir, &tasks, &applied).map_err(StoreError::Io)?;
        self.tasks = tasks;
        Ok(applied)
    }

    /// Everything that happened to `id`, oldest first.
    pub fn history(&self, id: TaskId) -> Vec<Entry> {
        read_log(&log_file(&self.dir, id), LOG_MIGRATIONS).1
    }
}

fn take_lock(dir: &Path) -> Option<File> {
    std::fs::create_dir_all(dir).ok()?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(".lock")).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// The tasks in `dir`: the index, brought up to date with newer logs, or
/// rebuilt from the logs (and saved, when `writable`) when there's none.
fn read(dir: &Path, writable: bool) -> Tasks {
    let path = dir.join("index.json");
    match durable::read_versioned::<Index>(&path, INDEX_MIGRATIONS) {
        Loaded::Read(index) => {
            let mut tasks = index.tasks;
            let written = modified(&path);
            for (log, task) in logs(dir) {
                if written.is_none_or(|written| modified(&log).is_some_and(|m| m >= written)) {
                    let Some(newer) = read_log(&log, LOG_MIGRATIONS).0 else { continue };
                    match tasks.iter_mut().find(|t| t.id == task) {
                        Some(known) => *known = newer,
                        None => tasks.push(newer),
                    }
                }
            }
            Tasks::new(tasks, index.next)
        }
        loaded => {
            if let Loaded::SetAside(aside) = loaded {
                tracing::warn!("The task list was unreadable, kept as {}", aside.display());
            }
            let tasks = Tasks::new(logs(dir).filter_map(|(log, _)| read_log(&log, LOG_MIGRATIONS).0), 1);
            if writable && tasks.records().next().is_some() {
                let _ = write_index(dir, &tasks);
            }
            tasks
        }
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// The task logs in `dir`, with the task each is for.
fn logs(dir: &Path) -> impl Iterator<Item = (PathBuf, TaskId)> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|entry| {
        let path = entry.path();
        let id = path.file_name()?.to_str()?.strip_suffix(".jsonl")?.parse().ok()?;
        Some((path, id))
    })
}

fn log_file(dir: &Path, id: TaskId) -> PathBuf {
    dir.join(format!("{id}.jsonl"))
}

/// Appends what `applied` changed to the logs, then rewrites the index.
fn save(dir: &Path, tasks: &Tasks, applied: &Applied) -> std::io::Result<()> {
    for id in applied.changed() {
        let log = log_file(dir, id);
        let mut lines = Vec::new();
        if !log.exists() {
            lines.push(to_line(&Line { version: Some(LOG_VERSION), ..Line::default() })?);
        }
        for (_, entry) in applied.entries.iter().filter(|(task, _)| *task == id) {
            lines.push(to_line(&Line { entry: Some(entry.clone()), ..Line::default() })?);
        }
        let task = tasks.get_including_deleted(id).cloned();
        lines.push(to_line(&Line { task, ..Line::default() })?);
        durable::append_lines(&log, &lines)?;
    }
    write_index(dir, tasks)
}

fn write_index(dir: &Path, tasks: &Tasks) -> std::io::Result<()> {
    let index = Index { version: INDEX_VERSION, next: tasks.next_number(), tasks: tasks.records().cloned().collect() };
    let json = serde_json::to_vec(&index).map_err(std::io::Error::other)?;
    durable::write_atomic(&dir.join("index.json"), &json)
}

fn to_line(line: &Line) -> std::io::Result<String> {
    serde_json::to_string(line).map_err(std::io::Error::other)
}

/// A log's latest record and its history. Each line is migrated from the
/// log's version; lines that can't be read, such as one cut off by a crash,
/// are skipped.
fn read_log(path: &Path, migrations: &[Migration]) -> (Option<Task>, Vec<Entry>) {
    let Ok(text) = std::fs::read_to_string(path) else { return (None, Vec::new()) };
    let (mut task, mut history, mut version) = (None, Vec::new(), 0);
    for (number, line) in text.lines().filter(|line| !line.trim().is_empty()).enumerate() {
        let Ok(mut value) = serde_json::from_str::<Value>(line) else { continue };
        if number == 0 {
            version = durable::version_of(&value);
            // A newer version's log is only read here, never added to.
            durable::keep_if_newer(path, version, LOG_VERSION);
            continue;
        }
        for migration in migrations.iter().skip(usize::try_from(version).unwrap_or(usize::MAX)) {
            value = migration(value);
        }
        let Ok(line) = serde_json::from_value::<Line>(value) else { continue };
        if let Some(entry) = line.entry {
            history.push(entry);
        }
        if line.task.is_some() {
            task = line.task;
        }
    }
    (task, history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Change;
    use crate::model::Status;
    use crate::tasks::NewTask;

    fn create(store: &mut TaskStore, title: &str) -> TaskId {
        let new = NewTask { title: title.into(), ready: true, ..NewTask::default() };
        store.apply(&Role::Operator, Op::Create(new), 10).unwrap().created.unwrap()
    }

    #[test]
    fn tasks_and_their_history_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(dir.path().to_path_buf());
        let id = create(&mut store, "Write the plan");
        store.apply(&Role::Operator, Op::Comment { id, text: "Short, please".into() }, 11).unwrap();
        store.apply(&Role::Operator, Op::SetStatus { id, status: Status::Done, comment: None }, 12).unwrap();
        drop(store);

        let store = TaskStore::open(dir.path().to_path_buf());
        assert_eq!(store.tasks().get(id).unwrap().status, Status::Done);
        let history: Vec<Change> = store.history(id).into_iter().map(|entry| entry.change).collect();
        assert_eq!(history[0], Change::Created);
        assert_eq!(history[1], Change::Comment { text: "Short, please".into() });
        assert!(matches!(history[2], Change::Status { from: Status::ToDo, to: Status::Done, .. }));
    }

    #[test]
    fn a_lost_index_is_rebuilt_from_the_logs_and_ids_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(dir.path().to_path_buf());
        create(&mut store, "One");
        let two = create(&mut store, "Two");
        drop(store);
        std::fs::remove_file(dir.path().join("index.json")).unwrap();

        let mut store = TaskStore::open(dir.path().to_path_buf());
        assert_eq!(store.tasks().len(), 2);
        assert_eq!(store.tasks().get(two).unwrap().title, "Two");
        assert_eq!(create(&mut store, "Three"), TaskId(3));
        assert!(dir.path().join("index.json").exists());
    }

    #[test]
    fn a_v1_task_can_be_deleted_rebuilt_and_restored() {
        let dir = tempfile::tempdir().unwrap();
        let task = r#"{"id":"t1","title":"Old task","created_by":{"type":"operator"},"created":10,"updated":10}"#;
        let index = dir.path().join("index.json");
        std::fs::write(&index, format!(r#"{{"version":1,"next":2,"tasks":[{task}]}}"#)).unwrap();
        std::fs::write(dir.path().join("t1.jsonl"), format!("{{\"version\":1}}\n{{\"task\":{task}}}\n")).unwrap();

        let id = TaskId(1);
        let mut store = TaskStore::open(dir.path().to_owned());
        assert_eq!(store.tasks().get(id).unwrap().title, "Old task");
        store.apply(&Role::Operator, Op::Delete { id, with_subtasks: false }, 11).unwrap();
        assert!(store.tasks().is_empty());
        drop(store);

        let store = TaskStore::open(dir.path().to_owned());
        assert!(store.tasks().is_empty());
        drop(store);
        std::fs::remove_file(index).unwrap();
        let mut store = TaskStore::open(dir.path().to_owned());
        assert!(store.tasks().is_empty());
        assert_eq!(store.history(id)[0].change, Change::Deleted);
        store.apply(&Role::Operator, Op::Restore { id, with_subtasks: false }, 12).unwrap();
        assert_eq!(create(&mut store, "New task"), TaskId(2));
        drop(store);

        let store = TaskStore::open(dir.path().to_owned());
        assert_eq!(store.tasks().get(id).unwrap().title, "Old task");
        assert_eq!(store.history(id)[1].change, Change::Restored);
    }

    #[test]
    fn an_unreadable_index_is_set_aside_and_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(dir.path().to_path_buf());
        create(&mut store, "One");
        drop(store);
        std::fs::write(dir.path().join("index.json"), "{ not json").unwrap();

        let store = TaskStore::open(dir.path().to_path_buf());
        assert_eq!(store.tasks().len(), 1);
        let aside = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("index.json.unreadable-"));
        assert!(aside);
    }

    #[test]
    fn a_log_newer_than_the_index_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(dir.path().to_path_buf());
        let id = create(&mut store, "Old title");
        let index = std::fs::read(dir.path().join("index.json")).unwrap();
        let edit = crate::tasks::Edit { title: Some("New title".into()), ..Default::default() };
        store.apply(&Role::Operator, Op::Edit { id, edit }, 11).unwrap();
        drop(store);
        // The app stopped after writing the log, before the index.
        std::fs::write(dir.path().join("index.json"), index).unwrap();
        let log = dir.path().join("t1.jsonl");
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        File::options().write(true).open(&log).unwrap().set_modified(later).unwrap();

        let store = TaskStore::open(dir.path().to_path_buf());
        assert_eq!(store.tasks().get(id).unwrap().title, "New title");
    }

    #[test]
    fn a_cut_off_line_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(dir.path().to_path_buf());
        let id = create(&mut store, "One");
        drop(store);
        let log = dir.path().join("t1.jsonl");
        let mut text = std::fs::read_to_string(&log).unwrap();
        text.push_str("{\"entry\":{\"at\":1");
        std::fs::write(&log, text).unwrap();
        std::fs::remove_file(dir.path().join("index.json")).unwrap();

        let store = TaskStore::open(dir.path().to_path_buf());
        assert_eq!(store.tasks().get(id).unwrap().title, "One");
        assert_eq!(store.history(id).len(), 1);
    }

    #[test]
    fn log_lines_are_migrated_from_the_logs_version() {
        fn rename_name_to_title(mut value: Value) -> Value {
            if let Some(task) = value.get_mut("task").and_then(Value::as_object_mut)
                && let Some(name) = task.remove("name")
            {
                task.insert("title".into(), name);
            }
            value
        }
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("t1.jsonl");
        std::fs::write(
            &log,
            "{\"version\":1}\n{\"task\":{\"id\":\"t1\",\"name\":\"Old\",\"created_by\":{\"type\":\"operator\"},\
             \"created\":1,\"updated\":1}}\n",
        )
        .unwrap();
        let (task, _) = read_log(&log, &[identity, rename_name_to_title]);
        assert_eq!(task.unwrap().title, "Old");
    }

    #[test]
    fn a_second_instance_reads_but_doesnt_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = TaskStore::open(dir.path().to_path_buf());
        create(&mut first, "One");
        let mut second = TaskStore::open(dir.path().to_path_buf());
        assert!(!second.is_writable());
        assert_eq!(second.tasks().len(), 1);
        let new = NewTask { title: "Two".into(), ..NewTask::default() };
        assert!(matches!(second.apply(&Role::Operator, Op::Create(new), 1), Err(StoreError::ReadOnly)));
        drop(first);
        assert!(TaskStore::open(dir.path().to_path_buf()).is_writable());
    }

    #[test]
    fn a_refused_change_leaves_memory_and_disk_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(dir.path().to_path_buf());
        let id = create(&mut store, "One");
        let before = std::fs::read_to_string(dir.path().join("t1.jsonl")).unwrap();
        let blocked = Op::SetStatus { id, status: Status::Blocked, comment: None };
        assert!(matches!(store.apply(&Role::Operator, blocked, 11), Err(StoreError::Refused(_))));
        assert_eq!(store.tasks().get(id).unwrap().status, Status::ToDo);
        assert_eq!(std::fs::read_to_string(dir.path().join("t1.jsonl")).unwrap(), before);
    }
}
