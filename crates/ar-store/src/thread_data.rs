//! The threads in the data layer (`hub.db`): each thread's record, the
//! message being written in it (or in a project's new thread), and the
//! messages waiting for its agent, as entities, changed only through
//! [`ThreadAction`]s. The conversations themselves stay in the threads'
//! logs ([`crate::threads::ThreadStore`]).
//!
//! A thread's project is kept as its key ([`project_key`], the path hashed),
//! which is also how the folders the threads were kept in before are named,
//! so the one-time [`import`] brings every project's threads, its own or a
//! bot's, without knowing the path.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_agents::delivery::Queued;
use ar_data::usage::Imported;
use ar_data::{Action, Actor, Entity, Error, Hub, Reader, Refused, Tx};
use ar_repo::hash;

use crate::durable;
use crate::threads::{self, Draft, ThreadMeta, ThreadState};

/// What marks the threads imported.
pub const DOMAIN: &str = "threads";

/// The key a project's threads are kept under: its path, hashed.
pub fn project_key(project: &Path) -> String {
    hash::hex(project.as_os_str().as_encoded_bytes())
}

/// A thread's record, in its project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredThread {
    pub project_key: String,
    #[serde(flatten)]
    pub meta: ThreadMeta,
}

impl Entity for StoredThread {
    const KIND: &'static str = "thread";
    fn id(&self) -> String {
        self.meta.id.clone()
    }
}

/// The message being written in a thread, or in its project's new thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDraft {
    pub project_key: String,
    /// None for the project's new thread.
    pub thread: Option<String>,
    pub draft: Draft,
}

impl Entity for StoredDraft {
    const KIND: &'static str = "thread_draft";
    fn id(&self) -> String {
        draft_id(&self.project_key, self.thread.as_deref())
    }
}

fn draft_id(key: &str, thread: Option<&str>) -> String {
    thread.map_or_else(|| format!("new.{key}"), str::to_owned)
}

/// The messages waiting for a thread's agent, and whether they're held (a
/// stopped or failed turn holds them until the user goes on).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredQueue {
    pub project_key: String,
    pub thread: String,
    pub items: Vec<Queued>,
    #[serde(default)]
    pub held: bool,
}

impl Entity for StoredQueue {
    const KIND: &'static str = "thread_queue";
    fn id(&self) -> String {
        self.thread.clone()
    }
}

/// The kinds the threads' views follow.
pub const KINDS: &[&str] = &[StoredThread::KIND];

/// Every thread, of every project.
pub fn all(read: &Reader<'_>) -> Result<Vec<StoredThread>, Error> {
    read.all::<StoredThread>()
}

/// The threads of `project`.
pub fn threads_of(read: &Reader<'_>, project: &Path) -> Result<Vec<ThreadMeta>, Error> {
    let key = project_key(project);
    let threads = read.filter::<StoredThread>("json_extract(body, '$.project_key') = ?2", &[&key])?;
    Ok(threads.into_iter().map(|thread| thread.meta).collect())
}

/// The message being written in `thread` of `project`, or in its new thread.
pub fn draft(read: &Reader<'_>, project: &Path, thread: Option<&str>) -> Result<Option<Draft>, Error> {
    Ok(read.get::<StoredDraft>(&draft_id(&project_key(project), thread))?.map(|stored| stored.draft))
}

/// The messages waiting for `thread`, and whether they're held.
pub fn queue(read: &Reader<'_>, thread: &str) -> Result<StoredQueue, Error> {
    Ok(read.get::<StoredQueue>(thread)?.unwrap_or_default())
}

/// The changes to threads.
#[derive(Debug, Clone, PartialEq)]
pub enum ThreadAction {
    /// A new thread in `project`; refused when there's one with its id.
    Create {
        project: PathBuf,
        meta: ThreadMeta,
    },
    /// The thread's record as its runner has it now (made if it's new).
    Save {
        project: PathBuf,
        meta: ThreadMeta,
    },
    Rename {
        id: String,
        title: String,
    },
    SetState {
        id: String,
        state: ThreadState,
        at: i64,
    },
    /// Marks the thread done, at `at`.
    MarkDone {
        id: String,
        at: i64,
    },
    /// The folder and branch the thread works on now.
    Attach {
        id: String,
        workspace: Option<PathBuf>,
        branch: Option<String>,
    },
    /// Threads that were running when the app stopped are interrupted.
    InterruptRunning,
    /// Keeps the message being written in `thread` (or the project's new
    /// thread); an empty one is forgotten. Once a thread has started, the new
    /// thread's draft it began as is done with.
    SaveDraft {
        project: PathBuf,
        thread: Option<String>,
        draft: Draft,
    },
    /// A message to wait for the thread's agent, after the others.
    Enqueue {
        project: PathBuf,
        thread: String,
        message: Queued,
    },
    /// A waiting message taken out: sent, or taken back.
    Dequeue {
        thread: String,
        message: String,
    },
    /// What waits is held until released.
    Hold {
        thread: String,
    },
    Release {
        thread: String,
    },
}

impl Action for ThreadAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Create { .. } => "thread.create",
            Self::Save { .. } => "thread.save",
            Self::Rename { .. } => "thread.rename",
            Self::SetState { .. } => "thread.set_state",
            Self::MarkDone { .. } => "thread.mark_done",
            Self::Attach { .. } => "thread.attach",
            Self::InterruptRunning => "thread.interrupt_running",
            Self::SaveDraft { .. } => "thread.save_draft",
            Self::Enqueue { .. } => "thread.enqueue",
            Self::Dequeue { .. } => "thread.dequeue",
            Self::Hold { .. } => "thread.hold",
            Self::Release { .. } => "thread.release",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only the app and its user change threads".into()));
        }
        match self {
            Self::Create { project, meta } => {
                if get::<StoredThread>(tx, &meta.id)?.is_some() {
                    return Err(Refused::Invalid(format!("There's a thread {} already", meta.id)));
                }
                tx.put(&StoredThread { project_key: project_key(project), meta: meta.clone() });
            }
            Self::Save { project, meta } => {
                let stored = StoredThread { project_key: project_key(project), meta: meta.clone() };
                if get::<StoredThread>(tx, &meta.id)?.as_ref() != Some(&stored) {
                    tx.put(&stored);
                }
            }
            Self::Rename { id, title } => change(tx, id, |meta| meta.title.clone_from(title))?,
            Self::SetState { id, state, at } => change(tx, id, |meta| {
                meta.state = *state;
                meta.updated = *at;
            })?,
            Self::MarkDone { id, at } => change(tx, id, |meta| {
                if meta.state != ThreadState::Done {
                    meta.state = ThreadState::Done;
                    meta.updated = *at;
                    meta.finished_at = Some(*at);
                }
            })?,
            Self::Attach { id, workspace, branch } => change(tx, id, |meta| {
                meta.workspace.clone_from(workspace);
                meta.branch.clone_from(branch);
            })?,
            Self::InterruptRunning => {
                let running = tx
                    .read()
                    .filter::<StoredThread>("json_extract(body, '$.state') = 'running'", &[])
                    .map_err(invalid)?;
                for mut thread in running {
                    thread.meta.state = ThreadState::Interrupted;
                    tx.put(&thread);
                }
            }
            Self::SaveDraft { project, thread, draft } => {
                let key = project_key(project);
                if thread.is_some() {
                    tx.delete::<StoredDraft>(&draft_id(&key, None));
                }
                let id = draft_id(&key, thread.as_deref());
                if draft.is_empty() {
                    tx.delete::<StoredDraft>(&id);
                } else {
                    let draft = Draft { version: 0, ..draft.clone() };
                    let stored = StoredDraft { project_key: key, thread: thread.clone(), draft };
                    if get::<StoredDraft>(tx, &id)?.as_ref() != Some(&stored) {
                        tx.put(&stored);
                    }
                }
            }
            Self::Enqueue { project, thread, message } => {
                let mut queue = get::<StoredQueue>(tx, thread)?.unwrap_or_else(|| StoredQueue {
                    project_key: project_key(project),
                    thread: thread.clone(),
                    ..StoredQueue::default()
                });
                queue.items.retain(|queued| queued.id != message.id);
                queue.items.push(message.clone());
                tx.put(&queue);
            }
            Self::Dequeue { thread, message } => {
                if let Some(mut queue) = get::<StoredQueue>(tx, thread)? {
                    queue.items.retain(|queued| queued.id != *message);
                    put_queue(tx, &queue);
                }
            }
            Self::Hold { thread } | Self::Release { thread } => {
                let held = matches!(self, Self::Hold { .. });
                if let Some(mut queue) = get::<StoredQueue>(tx, thread)?
                    && queue.held != held
                {
                    queue.held = held;
                    put_queue(tx, &queue);
                }
            }
        }
        Ok(())
    }
}

/// Keeps `queue`, or forgets it once nothing waits and it isn't held.
fn put_queue(tx: &mut Tx<'_>, queue: &StoredQueue) {
    if queue.items.is_empty() && !queue.held {
        tx.delete::<StoredQueue>(&queue.thread);
    } else {
        tx.put(queue);
    }
}

fn get<T: Entity>(tx: &Tx<'_>, id: &str) -> Result<Option<T>, Refused> {
    tx.read().get::<T>(id).map_err(invalid)
}

/// Changes the record of thread `id` with `change`.
fn change(tx: &mut Tx<'_>, id: &str, change: impl FnOnce(&mut ThreadMeta)) -> Result<(), Refused> {
    let mut thread =
        get::<StoredThread>(tx, id)?.ok_or_else(|| Refused::NotFound(format!("There's no thread {id}")))?;
    let before = thread.clone();
    change(&mut thread.meta);
    if thread != before {
        tx.put(&thread);
    }
    Ok(())
}

// By value, to pass to `map_err`.
#[allow(clippy::needless_pass_by_value)]
fn invalid(err: Error) -> Refused {
    Refused::Invalid(err.to_string())
}

/// What a project's folder held before the data layer.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct LegacyProject {
    pub key: String,
    pub threads: Vec<ThreadMeta>,
    /// By thread; `None` for the project's new thread.
    pub drafts: Vec<(Option<String>, Draft)>,
    pub queues: Vec<(String, Vec<Queued>)>,
}

/// Why the threads weren't imported.
#[derive(Debug)]
pub enum ImportError {
    /// A file from a newer version of the app: its threads stay for it.
    Newer {
        path: PathBuf,
        found: u64,
        supported: u64,
    },
    Io(io::Error),
    Data(Error),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Newer { path, found, supported } => write!(
                f,
                "{} is from a newer Agent Hub (version {found}; this one reads up to {supported})",
                path.display()
            ),
            Self::Io(err) => err.fmt(f),
            Self::Data(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for ImportError {}

impl From<io::Error> for ImportError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Reads `file`'s JSON and its version, refusing one newer than `supported`;
/// none when it can't be read as JSON.
fn read_json(file: &Path, supported: u64) -> Result<Option<(Value, u64)>, ImportError> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        tracing::warn!("Skipped the unreadable {}", file.display());
        return Ok(None);
    };
    // Version 0 of the index was a bare list.
    let found = if value.is_array() { 0 } else { durable::version_of(&value) };
    if durable::keep_if_newer(file, found, supported) {
        return Err(ImportError::Newer { path: file.to_path_buf(), found, supported });
    }
    Ok(Some((value, found)))
}

/// Reads every project's folder in `dir` (the threads folder) without changing it.
pub fn read_legacy(dir: &Path) -> Result<Vec<LegacyProject>, ImportError> {
    let mut projects = Vec::new();
    let mut folders: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.is_dir())
        .collect();
    folders.sort();
    for folder in folders {
        let Some(key) = folder.file_name().and_then(|name| name.to_str()).map(str::to_owned) else { continue };
        let mut project = LegacyProject { key, ..LegacyProject::default() };
        let index = read_json(&folder.join("index.json"), threads::INDEX_VERSION)?;
        let listed = index.map(|(value, _)| {
            let list = if value.is_array() { value } else { value.get("threads").cloned().unwrap_or_default() };
            // Each thread on its own: one that can't be read doesn't take the others with it.
            let entries = match list {
                Value::Array(entries) => entries,
                _ => Vec::new(),
            };
            entries
                .into_iter()
                .filter_map(|entry| {
                    serde_json::from_value::<ThreadMeta>(entry)
                        .inspect_err(|err| {
                            tracing::warn!("Skipped an unreadable thread in {}: {err}", folder.display());
                        })
                        .ok()
                })
                .collect::<Vec<_>>()
        });
        let mut files: Vec<PathBuf> = std::fs::read_dir(&folder)?.flatten().map(|entry| entry.path()).collect();
        files.sort();
        let mut logged = HashMap::new();
        for file in &files {
            let name = file.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            if let Some(id) = name.strip_suffix(".jsonl") {
                let (meta, newer) = threads::log_meta(file);
                if let Some(found) = newer {
                    return Err(ImportError::Newer { path: file.clone(), found, supported: threads::LOG_VERSION });
                }
                if let Some(meta) = meta {
                    logged.insert(id.to_owned(), meta);
                }
            } else if let Some(id) = name.strip_suffix(".draft.json") {
                let Some((value, _)) = read_json(file, threads::DRAFT_VERSION)? else { continue };
                let draft: Draft = serde_json::from_value(value).unwrap_or_default();
                if !draft.is_empty() {
                    project.drafts.push(((id != "new").then(|| id.to_owned()), Draft { version: 0, ..draft }));
                }
            } else if let Some(id) = name.strip_suffix(".queue.json") {
                let Some((value, _)) = read_json(file, threads::QUEUE_VERSION)? else { continue };
                let items: Vec<Queued> = value
                    .get("items")
                    .cloned()
                    .and_then(|items| serde_json::from_value(items).ok())
                    .unwrap_or_default();
                if !items.is_empty() {
                    project.queues.push((id.to_owned(), items));
                }
            }
        }
        // The index, or the logs' records when it's lost; a thread only in a log is kept too.
        let mut threads = listed.unwrap_or_default();
        for (id, meta) in logged {
            if !threads.iter().any(|thread| thread.id == id) {
                threads.push(meta);
            }
        }
        threads.sort_by(|a, b| a.id.cmp(&b.id));
        project.threads = threads;
        if !project.threads.is_empty() || !project.drafts.is_empty() || !project.queues.is_empty() {
            projects.push(project);
        }
    }
    Ok(projects)
}

#[derive(Debug)]
struct Import(Vec<LegacyProject>);

impl Action for Import {
    fn name(&self) -> &'static str {
        "thread.import"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("only the app can import legacy data".into()));
        }
        if get::<Imported>(tx, DOMAIN)?.is_some() {
            return Ok(());
        }
        for project in &self.0 {
            for meta in &project.threads {
                if get::<StoredThread>(tx, &meta.id)?.is_none() {
                    tx.put(&StoredThread { project_key: project.key.clone(), meta: meta.clone() });
                }
            }
            for (thread, draft) in &project.drafts {
                tx.put(&StoredDraft { project_key: project.key.clone(), thread: thread.clone(), draft: draft.clone() });
            }
            for (thread, items) in &project.queues {
                let queue = StoredQueue {
                    project_key: project.key.clone(),
                    thread: thread.clone(),
                    items: items.clone(),
                    held: false,
                };
                tx.put(&queue);
            }
        }
        tx.put(&Imported { domain: DOMAIN.into(), at: tx.now() });
        Ok(())
    }
}

/// Imports every project's threads, drafts and queues from the threads
/// folder `dir` into `hub` once, after copying those files (not the
/// conversations, which stay where they are) to `backup-<date>/threads` in
/// `data_dir`. The files are left as they were. A file from a newer version
/// stops the import, so that version's threads aren't half read.
pub fn import(hub: &Hub, dir: &Path, data_dir: &Path) -> Result<(), ImportError> {
    if hub.read(|read| read.get::<Imported>(DOMAIN)).map_err(ImportError::Data)?.is_some() {
        return Ok(());
    }
    let projects = read_legacy(dir)?;
    if !projects.is_empty() {
        backup(dir, data_dir)?;
    }
    hub.apply(&Actor::App, &Import(projects)).map_err(ImportError::Data)?;
    Ok(())
}

/// Copies each project's index, drafts and queues to the backup.
fn backup(dir: &Path, data_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let scratch = tempfile::tempdir_in(data_dir)?;
    let copy = scratch.path().join(dir.file_name().unwrap_or_default());
    for folder in std::fs::read_dir(dir)?.flatten().filter(|entry| entry.path().is_dir()) {
        let target = copy.join(folder.file_name());
        std::fs::create_dir_all(&target)?;
        for file in std::fs::read_dir(folder.path())?.flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            if name == "index.json" || name.ends_with(".draft.json") || name.ends_with(".queue.json") {
                std::fs::copy(file.path(), target.join(&name))?;
            }
        }
    }
    if let Some(backup) = ar_data::backup_folder(&copy, data_dir)? {
        tracing::info!("Backed up the threads' lists, drafts and queues as {}", backup.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // Empty checks read best as checks, reads as closures, and actions are made for each call.
    #![allow(clippy::assert_is_empty, clippy::redundant_closure_for_method_calls, clippy::needless_pass_by_value)]

    use ar_agents::AgentKind;
    use ar_agents::delivery::{Delivery, Origin, Step};

    use super::*;

    const PROJECT: &str = "/home/user/projects/demo";

    fn project() -> PathBuf {
        PathBuf::from(PROJECT)
    }

    fn meta(id: &str) -> ThreadMeta {
        serde_json::from_value(serde_json::json!({
            "id": id, "agent": "claude", "title": id, "created": 1, "updated": 1
        }))
        .unwrap()
    }

    fn message(id: &str) -> Queued {
        Queued { id: id.into(), text: id.into(), attachments: vec![], images: vec![], origin: Origin::User }
    }

    fn apply(hub: &Hub, action: ThreadAction) -> Result<ar_data::Applied, Error> {
        hub.apply(&Actor::App, &action)
    }

    fn stored(hub: &Hub, id: &str) -> ThreadMeta {
        hub.read(|read| read.get::<StoredThread>(id)).unwrap().unwrap().meta
    }

    #[test]
    fn a_threads_record_changes_only_through_its_actions() {
        let hub = Hub::in_memory().unwrap();
        apply(&hub, ThreadAction::Create { project: project(), meta: meta("a") }).unwrap();
        assert!(apply(&hub, ThreadAction::Create { project: project(), meta: meta("a") }).is_err());
        apply(&hub, ThreadAction::Rename { id: "a".into(), title: "Fix it".into() }).unwrap();
        apply(&hub, ThreadAction::SetState { id: "a".into(), state: ThreadState::Running, at: 5 }).unwrap();
        let attach = ThreadAction::Attach { id: "a".into(), workspace: Some("/w".into()), branch: Some("b".into()) };
        apply(&hub, attach).unwrap();
        let a = stored(&hub, "a");
        assert_eq!((a.title.as_str(), a.state, a.updated), ("Fix it", ThreadState::Running, 5));
        assert_eq!((a.workspace.as_deref(), a.branch.as_deref()), (Some(Path::new("/w")), Some("b")));
        // The app stopped while it ran.
        apply(&hub, ThreadAction::InterruptRunning).unwrap();
        assert_eq!(stored(&hub, "a").state, ThreadState::Interrupted);
        apply(&hub, ThreadAction::MarkDone { id: "a".into(), at: 9 }).unwrap();
        assert_eq!((stored(&hub, "a").state, stored(&hub, "a").finished_at), (ThreadState::Done, Some(9)));
        // Done again changes nothing.
        let again = apply(&hub, ThreadAction::MarkDone { id: "a".into(), at: 10 }).unwrap();
        assert!(again.changes.changes.is_empty());
        assert!(matches!(
            apply(&hub, ThreadAction::Rename { id: "b".into(), title: "x".into() }),
            Err(Error::Refused(Refused::NotFound(_)))
        ));
        // Agents don't write threads.
        let by_agent = hub.apply(&Actor::Agent { thread: "a".into() }, &ThreadAction::InterruptRunning);
        assert!(matches!(by_agent, Err(Error::Refused(Refused::NotAllowed(_)))));
        assert_eq!(hub.read(|read| threads_of(read, &project())).unwrap().len(), 1);
        assert_eq!(hub.read(|read| threads_of(read, Path::new("/other"))).unwrap(), []);
    }

    #[test]
    fn drafts_are_kept_per_thread_and_the_new_one_goes_once_it_starts() {
        let hub = Hub::in_memory().unwrap();
        let draft = |text: &str| Draft { text: text.into(), ..Draft::default() };
        let save = |thread: Option<&str>, draft: Draft| {
            apply(&hub, ThreadAction::SaveDraft { project: project(), thread: thread.map(str::to_owned), draft })
                .unwrap();
        };
        save(None, draft("new"));
        assert_eq!(hub.read(|read| super::draft(read, &project(), None)).unwrap(), Some(draft("new")));
        save(Some("a"), draft("in a"));
        assert_eq!(hub.read(|read| super::draft(read, &project(), None)).unwrap(), None);
        assert_eq!(hub.read(|read| super::draft(read, &project(), Some("a"))).unwrap(), Some(draft("in a")));
        save(Some("a"), Draft::default());
        assert_eq!(hub.read(|read| super::draft(read, &project(), Some("a"))).unwrap(), None);
    }

    #[test]
    fn held_messages_stay_held_across_a_restart_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        {
            let hub = Hub::open(&path).unwrap();
            for id in ["a", "b"] {
                let enqueue = ThreadAction::Enqueue { project: project(), thread: "t".into(), message: message(id) };
                apply(&hub, enqueue).unwrap();
            }
            apply(&hub, ThreadAction::Dequeue { thread: "t".into(), message: "a".into() }).unwrap();
            apply(&hub, ThreadAction::Enqueue { project: project(), thread: "t".into(), message: message("c") })
                .unwrap();
            apply(&hub, ThreadAction::Hold { thread: "t".into() }).unwrap();
        }
        // The app starts again: what waited is still there, still held.
        let hub = Hub::open(&path).unwrap();
        let queue = hub.read(|read| queue(read, "t")).unwrap();
        assert_eq!((queue.items.clone(), queue.held), (vec![message("b"), message("c")], true));
        let mut delivery = Delivery::restore(queue.items);
        delivery.stopped();
        assert_eq!(delivery.release(), [Step::Start, Step::Send(message("b"))]);
        apply(&hub, ThreadAction::Release { thread: "t".into() }).unwrap();
        apply(&hub, ThreadAction::Dequeue { thread: "t".into(), message: "b".into() }).unwrap();
        apply(&hub, ThreadAction::Dequeue { thread: "t".into(), message: "c".into() }).unwrap();
        // Nothing waits: nothing's kept.
        assert_eq!(hub.read(|read| read.count::<StoredQueue>()).unwrap(), 0);
    }

    fn fixture(name: &str, into: &Path) -> PathBuf {
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
        let to = into.join(name);
        copy(&from, &to);
        to
    }

    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &to.join(entry.file_name()));
            } else {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    }

    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                files.extend(snapshot(&entry.path()));
            } else {
                files.push((entry.path(), std::fs::read(entry.path()).unwrap()));
            }
        }
        files.sort();
        files
    }

    #[test]
    fn a_v0_index_is_imported_with_its_project() {
        let data = tempfile::tempdir().unwrap();
        let dir = fixture("threads-v0", data.path());
        let hub = Hub::in_memory().unwrap();
        import(&hub, &dir, data.path()).unwrap();
        let threads = hub.read(|read| threads_of(read, &project())).unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!((threads[0].title.as_str(), threads[0].session_id.as_deref()), ("Fix the parser", Some("s-1")));
    }

    #[test]
    fn a_v1_folder_brings_threads_drafts_and_queues_once_and_is_left_as_it_was() {
        let data = tempfile::tempdir().unwrap();
        let dir = fixture("threads-v1", data.path());
        let before = snapshot(&dir);
        let hub = Hub::in_memory().unwrap();
        import(&hub, &dir, data.path()).unwrap();
        let threads = hub.read(|read| threads_of(read, &project())).unwrap();
        let ids: Vec<&str> = threads.iter().map(|thread| thread.id.as_str()).collect();
        // The index's, and the one only its log knew.
        assert_eq!(ids, ["19b000000aa-1-0", "19b000000bb-1-1", "19b000000cc-1-2"]);
        assert_eq!(threads[0].agent, AgentKind::Codex);
        assert_eq!(threads[0].plan.len(), 1);
        // A bot's home, known only by its key, comes too.
        let all = hub.read(all).unwrap();
        assert!(all.iter().any(|thread| thread.project_key == "0123456789abcdef"));
        let queue = hub.read(|read| queue(read, "19b000000aa-1-0")).unwrap();
        assert_eq!(queue.items.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(), ["m1", "m2"]);
        assert!(!queue.held);
        let kept = hub.read(|read| draft(read, &project(), Some("19b000000aa-1-0"))).unwrap().unwrap();
        assert_eq!((kept.text.as_str(), kept.images.len()), ("look at @src/main.rs", 1));
        let new = hub.read(|read| draft(read, &project(), None)).unwrap().unwrap();
        assert_eq!(new.text, "A new idea");
        // Running when the app quit: interrupted as the app starts.
        hub.apply(&Actor::App, &ThreadAction::InterruptRunning).unwrap();
        assert_eq!(stored(&hub, "19b000000bb-1-1").state, ThreadState::Interrupted);

        assert_eq!(snapshot(&dir), before);
        let backup = std::fs::read_dir(data.path())
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().starts_with("backup-"))
            .unwrap()
            .path()
            .join("threads-v1/67a7917e3d9674ca");
        assert!(backup.join("index.json").exists() && backup.join("new.draft.json").exists());
        assert!(!backup.join("19b000000cc-1-2.jsonl").exists(), "the conversations stay where they are");
        // Once: what changed since stays.
        hub.apply(&Actor::App, &ThreadAction::MarkDone { id: "19b000000aa-1-0".into(), at: 1 }).unwrap();
        import(&hub, &dir, data.path()).unwrap();
        assert_eq!(stored(&hub, "19b000000aa-1-0").state, ThreadState::Done);
    }

    #[test]
    fn a_file_from_a_newer_version_stops_the_import_and_says_which() {
        for (file, text) in [
            ("index.json", r#"{"version":2,"threads":[]}"#),
            ("x.queue.json", r#"{"version":2,"items":[]}"#),
            ("x.draft.json", r#"{"version":2,"text":"hi"}"#),
            ("x.jsonl", "{\"version\":2}\n"),
        ] {
            let data = tempfile::tempdir().unwrap();
            let dir = fixture("threads-v1", data.path());
            let newer = dir.join("67a7917e3d9674ca").join(file);
            std::fs::write(&newer, text).unwrap();
            let before = snapshot(&dir);
            let hub = Hub::in_memory().unwrap();
            match import(&hub, &dir, data.path()) {
                Err(ImportError::Newer { path, found: 2, .. }) => assert_eq!(path, newer),
                other => panic!("{file}: {other:?}"),
            }
            assert_eq!(hub.read(all).unwrap(), []);
            assert!(hub.read(|read| read.get::<Imported>(DOMAIN)).unwrap().is_none());
            assert_eq!(snapshot(&dir), before);
        }
    }
}
