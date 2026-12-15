//! The tasks as Agent Hub kept them before the data layer, imported once
//! into `hub.db` (after a copy of the folder goes to `backup-<date>/`) and
//! then left as they are, never written again:
//!
//! ```text
//! tasks/
//!   index.json   { version, next, tasks }: every task as it was, deleted ones too
//!   t42.jsonl    { version }, then its history entries and its record, latest record wins
//! ```
//!
//! The logs were written before the index, so a log's latest record is the
//! truth; the index adds the counter (and any task without a log). A file
//! from a newer version of the app stops the import, so that version's tasks
//! aren't half read; they stay where they are for it.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use ar_data::import::{ImportFailed, ImportProblem};
use ar_data::usage::Imported;
use ar_data::{Action, Actor, Hub, Refused, Tx};
use ar_store::durable::{self, Migration};

use crate::data::{Counter, HistoryEntry};
use crate::history::{Change, Entry, Field};
use crate::model::{Actor as TaskActor, AgentSpec, Assignee, OPERATOR, Status, Task, TaskId};

/// The versions of the index and of task logs this build reads.
const INDEX_VERSION: u64 = 2;
const LOG_VERSION: u64 = 2;
/// Migrations from older versions, the one at index `n` turning version `n` into `n + 1`;
/// version 0 (before versions) never existed for tasks, so the first is the identity.
// Version 1 records have no `deleted` field. Serde supplies false when reading them.
const INDEX_MIGRATIONS: &[Migration] = &[identity, identity];
const LOG_MIGRATIONS: &[Migration] = &[identity, identity];

/// What marks the tasks imported.
pub const DOMAIN: &str = "tasks";

fn identity(value: Value) -> Value {
    value
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    version: u64,
    /// The number the next task gets.
    #[serde(default)]
    next: u64,
    #[serde(default)]
    tasks: Vec<Value>,
}

/// One line of a task's log.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Line {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<Entry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<Value>,
}

/// Every task in a tasks folder, deleted ones included, with its history.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Folder {
    pub tasks: Vec<Task>,
    /// The review tasks, as they were: the data migrations make them reviews.
    pub reviews: Vec<Value>,
    pub next: u64,
    pub history: BTreeMap<TaskId, Vec<Entry>>,
}

/// Reads the tasks folder `dir` without changing it; refuses one with a
/// file from a newer version.
pub fn read(dir: &Path) -> io::Result<Folder> {
    let index_path = dir.join("index.json");
    let mut index = Index::default();
    match std::fs::read(&index_path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(mut value) => {
                let found = durable::version_of(&value);
                if durable::keep_if_newer(&index_path, found, INDEX_VERSION) {
                    return Err(newer(&index_path, found, INDEX_VERSION));
                }
                for migration in INDEX_MIGRATIONS.iter().skip(usize::try_from(found).unwrap_or(usize::MAX)) {
                    value = migration(value);
                }
                match serde_json::from_value(value) {
                    Ok(read) => index = read,
                    Err(err) => tracing::warn!("The task list was unreadable ({err}); the tasks come from their logs"),
                }
            }
            Err(err) => tracing::warn!("The task list was unreadable ({err}); the tasks come from their logs"),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let mut tasks: BTreeMap<TaskId, Value> =
        index.tasks.into_iter().filter_map(|task| Some((record_id(&task)?, task))).collect();
    let mut history = BTreeMap::new();
    for (log, id) in logs(dir) {
        let (task, entries) = read_log(&log, LOG_MIGRATIONS)?;
        if let Some(task) = task {
            tasks.insert(id, task);
        }
        if !entries.is_empty() {
            history.insert(id, entries);
        }
    }
    for (id, task) in &mut tasks {
        if let Some(comment) = upgrade_blocked(task, history.get(id).map_or(&[], Vec::as_slice)) {
            history.entry(*id).or_default().push(comment);
        }
    }
    let past_highest = tasks.keys().next_back().map_or(1, |id| id.0 + 1);
    let (reviews, tasks): (BTreeMap<TaskId, Value>, BTreeMap<TaskId, Value>) =
        tasks.into_iter().partition(|(_, body)| body["kind"]["type"] == "review");
    let reviews = reviews.into_values().collect();
    let tasks = tasks
        .into_iter()
        .map(|(id, body)| {
            split_assignment(body, history.get(&id).map_or(&[], Vec::as_slice))
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("Could not read {id}: {err}")))
        })
        .collect::<io::Result<_>>()?;
    Ok(Folder { tasks, reviews, next: index.next.max(past_highest), history })
}

fn newer(path: &Path, found: u64, supported: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{} is from a newer Agent Hub (version {found}; this one reads up to {supported})", path.display()),
    )
}

/// The task logs in `dir`, with the task each is for.
fn logs(dir: &Path) -> Vec<(PathBuf, TaskId)> {
    let mut logs: Vec<(PathBuf, TaskId)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let id = path.file_name()?.to_str()?.strip_suffix(".jsonl")?.parse().ok()?;
            Some((path, id))
        })
        .collect();
    logs.sort_by_key(|(_, id)| *id);
    logs
}

/// A log's latest record and its history. Each line is migrated from the
/// log's version; lines that can't be read, such as one cut off by a crash,
/// are skipped.
fn read_log(path: &Path, migrations: &[Migration]) -> io::Result<(Option<Value>, Vec<Entry>)> {
    let text = std::fs::read_to_string(path)?;
    let (mut task, mut history, mut version) = (None, Vec::new(), 0);
    for (number, line) in text.lines().filter(|line| !line.trim().is_empty()).enumerate() {
        let Ok(mut value) = serde_json::from_str::<Value>(line) else { continue };
        if number == 0 {
            version = durable::version_of(&value);
            if durable::keep_if_newer(path, version, LOG_VERSION) {
                return Err(newer(path, version, LOG_VERSION));
            }
            continue;
        }
        for migration in migrations.iter().skip(usize::try_from(version).unwrap_or(usize::MAX)) {
            value = migration(value);
        }
        if let Some(change) = value.get_mut("entry").and_then(|entry| entry.get_mut("change")) {
            upgrade_blocked_change(change);
        }
        let Ok(line) = serde_json::from_value::<Line>(value) else { continue };
        if let Some(entry) = line.entry {
            history.push(entry);
        }
        if line.task.as_ref().and_then(record_id).is_some() {
            task = line.task;
        }
    }
    Ok((task, history))
}

fn record_id(value: &Value) -> Option<TaskId> {
    let mut value = value.clone();
    upgrade_blocked(&mut value, &[]);
    split_assignment(value, &[]).ok().map(|task| task.id)
}

/// Converts the old status and returns the comment for a stored reason.
pub fn upgrade_blocked(task: &mut Value, history: &[Entry]) -> Option<Entry> {
    let task = task.as_object_mut()?;
    let reason = task.remove("blocked_reason");
    if task.get("status").and_then(Value::as_str) != Some("blocked") {
        return None;
    }
    task.insert("status".into(), json!("to_do"));
    let reason = reason?.as_str()?.to_owned();
    let changed = history.iter().rev().find(|entry| {
        matches!(&entry.change, Change::Set { field: Field::BlockedReason, to, .. }
            if to.as_str() == Some(&reason))
    });
    let blocked = history.iter().rev().find(|entry| {
        matches!(entry.change, Change::LegacyBlocked { .. } | Change::Status { to: Status::Blocked, .. })
    });
    let author = blocked.or(changed);
    Some(Entry {
        at: author.map_or_else(|| task.get("updated").and_then(Value::as_i64).unwrap_or_default(), |entry| entry.at),
        actor: author.map_or(TaskActor::App, |entry| entry.actor.clone()),
        change: Change::Comment { remote: None, text: format!("Blocked: {reason}"), for_operator: false },
    })
}

/// Keeps historical moves into the old column visible. Moves out begin at
/// To do, the replacement for the old column, and keep their destination.
pub fn upgrade_blocked_change(change: &mut Value) {
    let Some(change) = change.as_object_mut() else { return };
    let is = |key| change.get(key).and_then(Value::as_str);
    if is("type") != Some("status") {
        return;
    }
    let from_blocked = is("from") == Some("blocked");
    let to_blocked = is("to") == Some("blocked");
    if from_blocked {
        change.insert("from".into(), json!("to_do"));
    }
    if to_blocked {
        change.insert("type".into(), json!("legacy_blocked"));
        change.remove("to");
    }
}

/// Reads an old task, upgrading its assignment and subscriptions. The
/// import reads the folder's tasks with it, and the app's data migration
/// `2026_12_04_split_task_assignments` the rows kept before the split.
pub fn split_assignment(mut value: Value, history: &[Entry]) -> serde_json::Result<Task> {
    if value["assignee"]["type"] == "agent" {
        let agent: AgentSpec = serde_json::from_value(value["assignee"].take())?;
        let creator: TaskActor = serde_json::from_value(value["created_by"].clone())?;
        // App-driven resume entries can follow the move that started the work.
        let starter = history.iter().rev().find_map(|entry| match (&entry.change, &entry.actor) {
            (Change::Status { to: Status::InDevelopment, .. }, TaskActor::Bot { .. }) => Some(&entry.actor),
            _ => None,
        });
        value["assignee"] = serde_json::to_value(Assignee::from_actor(starter.unwrap_or(&creator)))?;
        value["agent"] = serde_json::to_value(agent)?;
    }
    if value.get("watchers").is_none() && value["created_by"]["type"] == "bot" {
        value["watchers"] = json!([value["created_by"].clone()]);
    }
    upgrade_people(&mut value);
    folder_as_repo(&mut value);
    // An earlier pick in a saved ticket is superseded by the default at start,
    // unless a thread already executes it: that keeps the agent it has.
    if value["any_agent"] == true
        && value["threads"]["executing"].is_null()
        && let Some(task) = value.as_object_mut()
    {
        task.remove("agent");
    }
    serde_json::from_value(value)
}

/// A repo's folder was `project` before projects existed: moves it to `repo`.
fn folder_as_repo(value: &mut Value) {
    if let Some(task) = value.as_object_mut()
        && task.get("project").and_then(Value::as_str).is_some_and(|path| Path::new(path).is_absolute())
        && let Some(folder) = task.remove("project")
    {
        task.entry("repo").or_insert(folder);
    }
}

/// Upgrades a task written before tasks had people: the operator becomes
/// the operator person, as assignee and as watcher; the watchers split into
/// people and bots, and the threads watching; who its finished work went
/// to, when that wasn't its assignee, watches it now that it goes to the
/// assignee; and the operator watches the work they made or were given, as
/// they do new work. Nothing changes in a task written since. The import
/// reads the folder's tasks with it, and the app's data migration
/// `2026_12_08_tickets_have_people` the rows kept before people.
pub fn upgrade_people(value: &mut Value) {
    let Some(task) = value.as_object_mut() else { return };
    let operator = json!({"type": "person", "id": OPERATOR});
    if task.get("assignee").is_some_and(|assignee| assignee["type"] == "operator") {
        task.insert("assignee".into(), operator.clone());
    }
    let Some(review) = task.remove("review") else { return };
    task.remove("review_follows_assignee");
    let party = |value: &Value| match value["type"].as_str() {
        Some("operator") => Some(operator.clone()),
        Some("person" | "bot") => Some(json!({"type": value["type"], "id": value["id"]})),
        _ => None,
    };
    let mut watchers: Vec<Value> = Vec::new();
    let mut threads: Vec<Value> = task.get("watching_threads").and_then(Value::as_array).cloned().unwrap_or_default();
    for watcher in task.get("watchers").and_then(Value::as_array).into_iter().flatten() {
        match watcher["type"].as_str() {
            Some("agent") if !threads.contains(&watcher["thread"]) => threads.push(watcher["thread"].clone()),
            _ => watchers.extend(party(watcher)),
        }
    }
    let assignee = task.get("assignee").cloned().unwrap_or(Value::Null);
    watchers.extend(party(&review).filter(|reviewer| *reviewer != assignee));
    let work = task.get("kind").is_none_or(|kind| kind["type"] == "work");
    if work && (assignee == operator || task.get("created_by").is_some_and(|by| by["type"] == "operator")) {
        watchers.push(operator.clone());
    }
    let mut unique: Vec<Value> = Vec::new();
    for watcher in watchers {
        if !unique.contains(&watcher) {
            unique.push(watcher);
        }
    }
    task.insert("watchers".into(), Value::Array(unique));
    if !threads.is_empty() {
        task.insert("watching_threads".into(), Value::Array(threads));
    }
}

/// Puts the tasks of a folder in the data, once.
#[derive(Debug)]
struct Import(Option<Folder>);

impl Action for Import {
    fn name(&self) -> &'static str {
        "task.import"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("only the app can import legacy data".into()));
        }
        if tx.read().get::<Imported>(DOMAIN).map_err(crate::data::invalid)?.is_some() {
            return Ok(());
        }
        tx.delete::<ImportProblem>(DOMAIN);
        if let Some(folder) = &self.0 {
            for task in &folder.tasks {
                // A task made since (there are none before the import) keeps its place.
                if tx.read().get::<Task>(&task.id.key()).map_err(crate::data::invalid)?.is_none() {
                    tx.put(task);
                }
            }
            for review in &folder.reviews {
                let mut review = review.clone();
                folder_as_repo(&mut review);
                tx.put(&crate::legacy_reviews::ReviewRow(review));
            }
            for (task, entries) in &folder.history {
                for (n, entry) in (1..).zip(entries) {
                    tx.put(&HistoryEntry { task: *task, n, entry: entry.clone() });
                }
            }
            let next = tx.read().get::<Counter>("next").map_err(crate::data::invalid)?.map_or(1, |c| c.next);
            tx.put(&Counter { next: next.max(folder.next) });
        }
        tx.put(&Imported { domain: DOMAIN.into(), at: tx.now() });
        Ok(())
    }
}

/// Imports the tasks folder `dir` into `hub` once, after copying it to
/// `backup-<date>/` in `data_dir`; the folder is left as it was. Without a
/// folder, the tasks are marked imported (there's nothing to bring).
pub fn import(hub: &Hub, dir: &Path, data_dir: &Path) -> io::Result<()> {
    if hub.read(|read| read.get::<Imported>(DOMAIN)).map_err(io::Error::other)?.is_some() {
        return Ok(());
    }
    let read_folder = || -> io::Result<Option<Folder>> {
        if !dir.is_dir() {
            return Ok(None);
        }
        let folder = read(dir)?;
        if let Some(backup) = ar_data::backup_folder(dir, data_dir)? {
            tracing::info!("Backed up the tasks as {}", backup.display());
        }
        Ok(Some(folder))
    };
    match read_folder() {
        Ok(folder) => {
            hub.apply(&Actor::App, &Import(folder)).map_err(io::Error::other)?;
            Ok(())
        }
        Err(err) => {
            // Until it works, the tasks don't change and the app says why.
            let failed = ImportFailed { domain: DOMAIN.into(), reason: err.to_string() };
            if let Err(noted) = hub.apply(&Actor::App, &failed) {
                tracing::error!("Could not note that the tasks weren't imported: {noted}");
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn old_task(threads: &Value) -> Value {
        json!({
            "id": "t1", "title": "Ship", "status": "in_development", "created_by": {"type": "operator"},
            "assignee": {"type": "bot", "id": "hubie"}, "created": 1, "updated": 2,
            "agent": {"kind": "codex"}, "any_agent": true, "threads": threads,
        })
    }

    #[test]
    fn an_any_agent_pick_is_dropped_unless_a_thread_executes_the_ticket() {
        let bare = split_assignment(old_task(&json!({})), &[]).unwrap();
        assert!(bare.agent.is_none());
        let running = old_task(&json!({"executing": {"project": "/repo", "id": "t"}}));
        let running = split_assignment(running, &[]).unwrap();
        assert_eq!(running.agent.unwrap().kind, ar_agents::AgentKind::Codex);
    }
}
