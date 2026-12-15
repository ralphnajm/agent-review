//! The threads in the data layer (`hub.db`): each thread's record, the
//! message being written in it (or in a repo's new thread), and the
//! messages waiting for its agent, as entities, changed only through
//! [`ThreadAction`]s. The conversations themselves stay in the threads'
//! logs ([`crate::threads::ThreadStore`]).
//!
//! A thread's repo is kept as its key ([`repo_key`], the path hashed),
//! which is also how the folders the threads were kept in before are named,
//! so the one-time [`import`] brings every repo's threads, its own or a
//! bot's, without knowing the path.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_agents::delivery::{NoticeBatch, Queued};
use ar_agents::transcript::Item;
use ar_data::usage::Imported;
use ar_data::{Action, Actor, Entity, Error, Hub, Reader, Refused, SeqItem, Tx};
use ar_repo::hash;

use crate::durable;
use crate::processes::Stopped;
use crate::threads::{self, Draft, Participants, ThreadMeta, ThreadState, ThreadStore, TitleSource};

/// What marks the threads imported.
pub const DOMAIN: &str = "threads";

/// The key a repo's threads are kept under: its path, hashed.
pub fn repo_key(repo: &Path) -> String {
    hash::hex(repo.as_os_str().as_encoded_bytes())
}

/// A thread's record, in its repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredThread {
    pub repo_key: String,
    #[serde(flatten)]
    pub meta: ThreadMeta,
}

impl Entity for StoredThread {
    const KIND: &'static str = "thread";
    fn id(&self) -> String {
        self.meta.id.clone()
    }
}

/// The message being written in a thread, or in its repo's new thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDraft {
    pub repo_key: String,
    /// None for the repo's new thread.
    pub thread: Option<String>,
    pub draft: Draft,
}

impl Entity for StoredDraft {
    const KIND: &'static str = "thread_draft";
    fn id(&self) -> String {
        draft_id(&self.repo_key, self.thread.as_deref())
    }
}

fn draft_id(key: &str, thread: Option<&str>) -> String {
    thread.map_or_else(|| format!("new.{key}"), str::to_owned)
}

/// The messages waiting for a thread's agent, and whether they're held (a
/// stopped or failed turn holds them until the user goes on).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredQueue {
    pub repo_key: String,
    pub thread: String,
    pub items: Vec<Queued>,
    #[serde(default)]
    pub held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notices: Option<NoticeBatch>,
}

impl Entity for StoredQueue {
    const KIND: &'static str = "thread_queue";
    fn id(&self) -> String {
        self.thread.clone()
    }
}

/// The kinds the threads' views follow.
pub const KINDS: &[&str] = &[StoredThread::KIND];

/// Every thread, of every repo.
pub fn all(read: &Reader<'_>) -> Result<Vec<StoredThread>, Error> {
    read.all::<StoredThread>()
}

/// The threads of `repo`.
pub fn threads_of(read: &Reader<'_>, repo: &Path) -> Result<Vec<ThreadMeta>, Error> {
    let key = repo_key(repo);
    let threads = read.filter::<StoredThread>("json_extract(body, '$.repo_key') = ?2", &[&key])?;
    Ok(threads.into_iter().map(|thread| thread.meta).collect())
}

/// The message being written in `thread` of `repo`, or in its new thread.
pub fn draft(read: &Reader<'_>, repo: &Path, thread: Option<&str>) -> Result<Option<Draft>, Error> {
    Ok(read.get::<StoredDraft>(&draft_id(&repo_key(repo), thread))?.map(|stored| stored.draft))
}

/// The messages waiting for `thread`, and whether they're held.
pub fn queue(read: &Reader<'_>, thread: &str) -> Result<StoredQueue, Error> {
    Ok(read.get::<StoredQueue>(thread)?.unwrap_or_default())
}

/// The changes to threads.
#[derive(Debug, Clone, PartialEq)]
pub enum ThreadAction {
    /// A new thread in `repo`; refused when there's one with its id.
    Create {
        repo: PathBuf,
        meta: ThreadMeta,
    },
    /// The thread's record as its runner has it now (made if it's new).
    Save {
        repo: PathBuf,
        meta: ThreadMeta,
    },
    /// Permanently removes a chat and its conversation, draft and queue.
    Delete {
        repo: PathBuf,
        id: String,
        worktree: Option<PathBuf>,
    },
    /// Names the thread. `source` says who: the title is cleaned to one
    /// line, and an empty one is refused. A person's or an agent's name
    /// always stands; the automatic one only names a thread nothing has
    /// named yet, so it happens once and never after a rename.
    Rename {
        id: String,
        title: String,
        source: TitleSource,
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
    /// Save the threads whose turns the app cut short, for the next start.
    RecoverRunning,
    /// The participants of threads kept from before participants were, by
    /// thread id: given only to those that have none.
    FillParticipants {
        threads: Vec<(String, Participants)>,
    },
    /// Keeps the message being written in `thread` (or the repo's new
    /// thread); an empty one is forgotten. Once a thread has started, the new
    /// thread's draft it began as is done with.
    SaveDraft {
        repo: PathBuf,
        thread: Option<String>,
        draft: Draft,
    },
    /// A message to wait for the thread's agent, after the others.
    Enqueue {
        repo: PathBuf,
        thread: String,
        message: Queued,
    },
    /// The bot notices still collecting in the thread's delivery queue.
    SaveNotices {
        repo: PathBuf,
        thread: String,
        notices: Option<NoticeBatch>,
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
            Self::Delete { .. } => "thread.delete",
            Self::Rename { .. } => "thread.rename",
            Self::SetState { .. } => "thread.set_state",
            Self::MarkDone { .. } => "thread.mark_done",
            Self::Attach { .. } => "thread.attach",
            Self::RecoverRunning => "thread.recover_running",
            Self::FillParticipants { .. } => "thread.fill_participants",
            Self::SaveDraft { .. } => "thread.save_draft",
            Self::Enqueue { .. } => "thread.enqueue",
            Self::SaveNotices { .. } => "thread.save_notices",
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
            Self::Create { repo, meta } => {
                if get::<StoredThread>(tx, &meta.id)?.is_some() {
                    return Err(Refused::Invalid(format!("There's a thread {} already", meta.id)));
                }
                tx.put(&StoredThread { repo_key: repo_key(repo), meta: meta.clone() });
            }
            Self::Save { repo, meta } => {
                let kept = get::<StoredThread>(tx, &meta.id)?;
                let mut meta = meta.clone();
                // A runner that hasn't heard of a new name doesn't take it back.
                if let Some(kept) = &kept
                    && kept.meta.title_source.rank() > meta.title_source.rank()
                {
                    meta.title.clone_from(&kept.meta.title);
                    meta.title_source = kept.meta.title_source;
                }
                let stored = StoredThread { repo_key: repo_key(repo), meta };
                if kept.as_ref() != Some(&stored) {
                    let was_done = kept.is_some_and(|kept| kept.meta.state == ThreadState::Done);
                    tx.put(&stored);
                    if stored.meta.state == ThreadState::Done && !was_done {
                        stop_processes(tx, &stored.meta.id, &Stopped::ThreadDone)?;
                    }
                }
            }
            Self::Delete { repo, id, worktree } => {
                let Some(thread) = get::<StoredThread>(tx, id)? else { return Ok(()) };
                if thread.repo_key != repo_key(repo) {
                    return Err(Refused::NotFound(format!("There's no thread {id} in this repo")));
                }
                tx.delete::<StoredThread>(id);
                tx.delete::<StoredDraft>(id);
                tx.delete::<StoredQueue>(id);
                tx.truncate::<Item>(id, 0);
                tx.delete::<crate::git_data::WorktreeRemoval>(id);
                stop_processes(tx, id, &Stopped::ThreadDeleted)?;
                if let Some(folder) = worktree {
                    crate::git_data::remove_deleted_chat_worktree(tx, id, folder)?;
                }
            }
            Self::Rename { id, title, source } => {
                let title = threads::clean_title(title);
                if title.is_empty() {
                    return Err(Refused::Invalid("A chat's name can't be empty".into()));
                }
                if *source == TitleSource::FirstLine {
                    return Err(Refused::Invalid("The first line isn't a rename".into()));
                }
                change(tx, id, |meta| {
                    if *source != TitleSource::Auto || !meta.title_source.is_named() {
                        meta.title = title;
                        meta.title_source = *source;
                    }
                })?;
            }
            Self::SetState { id, state, at } => {
                change(tx, id, |meta| {
                    meta.state = *state;
                    meta.resume_on_start = false;
                    meta.updated = *at;
                })?;
                if *state == ThreadState::Done {
                    stop_processes(tx, id, &Stopped::ThreadDone)?;
                }
            }
            Self::MarkDone { id, at } => {
                change(tx, id, |meta| {
                    if meta.state != ThreadState::Done {
                        meta.state = ThreadState::Done;
                        meta.resume_on_start = false;
                        meta.updated = *at;
                        meta.finished_at = Some(*at);
                    }
                })?;
                stop_processes(tx, id, &Stopped::ThreadDone)?;
            }
            Self::Attach { id, workspace, branch } => change(tx, id, |meta| {
                meta.workspace.clone_from(workspace);
                meta.branch.clone_from(branch);
            })?,
            Self::RecoverRunning => {
                let running = tx
                    .read()
                    .filter::<StoredThread>("json_extract(body, '$.state') = 'running'", &[])
                    .map_err(invalid)?;
                for mut thread in running {
                    thread.meta.state =
                        if thread.meta.paused.is_some() { ThreadState::Paused } else { ThreadState::Interrupted };
                    thread.meta.resume_on_start = thread.meta.paused.is_none();
                    tx.put(&thread);
                }
            }
            Self::FillParticipants { threads } => {
                for (id, participants) in threads {
                    if let Some(mut thread) = get::<StoredThread>(tx, id)?
                        && thread.meta.participants.is_empty()
                        && !participants.is_empty()
                    {
                        thread.meta.participants = participants.clone();
                        tx.put(&thread);
                    }
                }
            }
            Self::SaveDraft { repo, thread, draft } => {
                let key = repo_key(repo);
                if thread.is_some() {
                    tx.delete::<StoredDraft>(&draft_id(&key, None));
                }
                let id = draft_id(&key, thread.as_deref());
                if draft.is_empty() {
                    tx.delete::<StoredDraft>(&id);
                } else {
                    let draft = Draft { version: 0, ..draft.clone() };
                    let stored = StoredDraft { repo_key: key, thread: thread.clone(), draft };
                    if get::<StoredDraft>(tx, &id)?.as_ref() != Some(&stored) {
                        tx.put(&stored);
                    }
                }
            }
            Self::Enqueue { repo, thread, message } => {
                let mut queue = get::<StoredQueue>(tx, thread)?.unwrap_or_else(|| StoredQueue {
                    repo_key: repo_key(repo),
                    thread: thread.clone(),
                    ..StoredQueue::default()
                });
                queue.items.retain(|queued| queued.id != message.id);
                queue.items.push(message.clone());
                tx.put(&queue);
            }
            Self::SaveNotices { repo, thread, notices } => {
                let mut queue = get::<StoredQueue>(tx, thread)?.unwrap_or_else(|| StoredQueue {
                    repo_key: repo_key(repo),
                    thread: thread.clone(),
                    ..StoredQueue::default()
                });
                queue.notices.clone_from(notices);
                put_queue(tx, &queue);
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

impl ThreadStore {
    /// Removes the scratch pad and any files this chat had before the data layer.
    /// Backups taken by the database migrations are separate from live storage.
    pub fn remove_chat_files(&self, repo: &Path, id: &str) -> Result<(), ImportError> {
        let folder = self.repo_dir(repo);
        let index = folder.join("index.json");
        if let Some((mut value, _)) = read_json(&index, threads::INDEX_VERSION)? {
            let entries = if value.is_array() { Some(&mut value) } else { value.get_mut("threads") };
            if let Some(entries) = entries.and_then(Value::as_array_mut) {
                let before = entries.len();
                entries.retain(|entry| entry["id"].as_str() != Some(id));
                if entries.len() != before {
                    durable::write_atomic(&index, &serde_json::to_vec(&value).map_err(io::Error::other)?)?;
                }
            }
        }
        let id = threads::safe_id(id);
        for extension in ["jsonl", "json", "draft.json", "queue.json"] {
            ignore_missing(std::fs::remove_file(folder.join(format!("{id}.{extension}"))))?;
        }
        ignore_missing(std::fs::remove_dir_all(self.scratch_dir(repo, &id)))?;
        Ok(())
    }
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    result.or_else(|err| if err.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(err) })
}

/// Keeps `queue`, or forgets it once nothing waits and it isn't held.
fn put_queue(tx: &mut Tx<'_>, queue: &StoredQueue) {
    if queue.items.is_empty() && !queue.held && queue.notices.is_none() {
        tx.delete::<StoredQueue>(&queue.thread);
    } else {
        tx.put(queue);
    }
}

fn get<T: Entity>(tx: &Tx<'_>, id: &str) -> Result<Option<T>, Refused> {
    tx.read().get::<T>(id).map_err(invalid)
}

/// Stops thread `id`'s processes, as it's done or deleted: what it started
/// to run beyond its turns ends with it.
fn stop_processes(tx: &mut Tx<'_>, id: &str, why: &Stopped) -> Result<(), Refused> {
    crate::processes::stop_thread(tx, id, why)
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

/// The kinds a thread's conversation is filed under: what its views follow.
pub const TRANSCRIPT: &str = <Item as SeqItem>::KIND;

/// How many items thread `thread`'s conversation has.
pub fn transcript_len(read: &Reader<'_>, thread: &str) -> Result<usize, Error> {
    read.seq_len::<Item>(thread)
}

/// The items of thread `thread`'s conversation in `range`, in order.
pub fn transcript(read: &Reader<'_>, thread: &str, range: std::ops::Range<usize>) -> Result<Vec<Item>, Error> {
    Ok(read.seq_range::<Item>(thread, range)?.into_iter().map(|(_, item)| item).collect())
}

/// The newest `window` items of thread `thread`'s conversation, and where they start.
pub fn transcript_tail(read: &Reader<'_>, thread: &str, window: usize) -> Result<(usize, Vec<Item>), Error> {
    let len = transcript_len(read, thread)?;
    let from = len.saturating_sub(window);
    Ok((from, transcript(read, thread, from..len)?))
}

/// The changes to a thread's conversation: what its agent's connector
/// writes as a turn streams in, and the user taking messages back.
#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptAction {
    /// Items at their places, new or changed since the last write.
    Write { thread: String, items: Vec<(usize, Item)> },
    /// The conversation from `from` on taken back, such as to edit and resend a message.
    Truncate { thread: String, from: usize },
}

impl Action for TranscriptAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Write { .. } => "transcript.write",
            Self::Truncate { .. } => "transcript.truncate",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), Actor::Connector { .. } | Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only the agent's connector and the app write conversations".into()));
        }
        match self {
            Self::Write { thread, items } => {
                for (index, item) in items {
                    tx.put_at(thread, *index, item);
                }
            }
            Self::Truncate { thread, from } => tx.truncate::<Item>(thread, *from),
        }
        Ok(())
    }
}

/// What marks the conversations imported.
pub const TRANSCRIPTS: &str = "transcripts";

/// One thread's conversation from its log, put in the data unless it's there.
#[derive(Debug)]
struct ImportTranscript {
    thread: String,
    items: Vec<Item>,
}

impl Action for ImportTranscript {
    fn name(&self) -> &'static str {
        "transcript.import"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("only the app can import legacy data".into()));
        }
        if tx.read().seq_len::<Item>(&self.thread).map_err(invalid)? == 0 {
            for (index, item) in self.items.iter().enumerate() {
                tx.put_at(&self.thread, index, item);
            }
        }
        Ok(())
    }
}

/// Marks a domain imported.
#[derive(Debug)]
struct MarkImported(&'static str);

impl Action for MarkImported {
    fn name(&self) -> &'static str {
        "import.done"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("only the app can import legacy data".into()));
        }
        tx.put(&Imported { domain: self.0.into(), at: tx.now() });
        Ok(())
    }
}

/// A thread's conversation as its file kept it before the data layer.
#[derive(Debug, Default)]
pub struct LegacyTranscript {
    pub thread: String,
    pub items: Vec<Item>,
    /// The lines of its log that couldn't be read, as they were.
    pub unreadable: Vec<String>,
}

/// Every thread's conversation in the threads folder `dir`, from its log or
/// (before logs) its `<id>.json`, without changing them; refused when a log
/// is from a newer version. By repo key.
pub fn read_transcripts(dir: &Path) -> Result<Vec<(String, LegacyTranscript)>, ImportError> {
    let mut found = Vec::new();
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
        let mut files: Vec<PathBuf> = std::fs::read_dir(&folder)?.flatten().map(|entry| entry.path()).collect();
        files.sort();
        for file in &files {
            let name = file.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            if let Some(id) = name.strip_suffix(".jsonl") {
                let log = threads::read_log(file);
                if let Some(found) = log.newer {
                    return Err(ImportError::Newer { path: file.clone(), found, supported: threads::LOG_VERSION });
                }
                let transcript =
                    LegacyTranscript { thread: id.to_owned(), items: log.items, unreadable: log.unreadable };
                found.push((key.clone(), transcript));
            } else if let Some(id) = name.strip_suffix(".json")
                && !name.contains(".draft.")
                && !name.contains(".queue.")
                && name != "index.json"
                // A log made from it (once it was read again) is the newer one.
                && !folder.join(format!("{id}.jsonl")).exists()
                && let Some(items) = threads::read_v0(file)
            {
                found.push((key.clone(), LegacyTranscript { thread: id.to_owned(), items, unreadable: Vec::new() }));
            }
        }
    }
    Ok(found)
}

/// Imports every thread's conversation from the threads folder `dir` into
/// `hub` once, a thread at a time, after copying the logs to
/// `backup-<date>/threads` in `data_dir` (with the lines they couldn't read
/// beside them, as `<id>.jsonl.unreadable`). The logs are left as they were.
/// A log from a newer version stops the import.
pub fn import_transcripts(hub: &Hub, dir: &Path, data_dir: &Path) -> Result<(), ImportError> {
    if hub.read(|read| read.get::<Imported>(TRANSCRIPTS)).map_err(ImportError::Data)?.is_some() {
        return Ok(());
    }
    let transcripts = read_transcripts(dir)?;
    if !transcripts.is_empty() {
        backup_logs(dir, data_dir, &transcripts)?;
    }
    for (_, transcript) in transcripts {
        let action = ImportTranscript { thread: transcript.thread, items: transcript.items };
        hub.apply(&Actor::App, &action).map_err(ImportError::Data)?;
    }
    hub.apply(&Actor::App, &MarkImported(TRANSCRIPTS)).map_err(ImportError::Data)?;
    Ok(())
}

/// Copies the logs (and conversations from before logs) to the backup, with
/// the lines each couldn't read beside it.
fn backup_logs(dir: &Path, data_dir: &Path, transcripts: &[(String, LegacyTranscript)]) -> io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let scratch = tempfile::tempdir_in(data_dir)?;
    let copy = scratch.path().join(dir.file_name().unwrap_or_default());
    for folder in std::fs::read_dir(dir)?.flatten().filter(|entry| entry.path().is_dir()) {
        let target = copy.join(folder.file_name());
        std::fs::create_dir_all(&target)?;
        for file in std::fs::read_dir(folder.path())?.flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            // The app named these files itself, in lower case.
            let extension = file.path().extension().map(|ext| ext.to_string_lossy().into_owned());
            let conversation = match extension.as_deref() {
                Some("jsonl") => true,
                Some("json") => name != "index.json" && !name.contains(".draft.") && !name.contains(".queue."),
                _ => false,
            };
            if conversation && file.path().is_file() {
                std::fs::copy(file.path(), target.join(&name))?;
            }
        }
    }
    for (key, transcript) in transcripts.iter().filter(|(_, transcript)| !transcript.unreadable.is_empty()) {
        let mut text = transcript.unreadable.join("\n");
        text.push('\n');
        std::fs::write(copy.join(key).join(format!("{}.jsonl.unreadable", transcript.thread)), text)?;
    }
    if let Some(backup) = ar_data::backup_folder(&copy, data_dir)? {
        tracing::info!("Backed up the threads' conversations as {}", backup.display());
    }
    Ok(())
}

/// What a repo's folder held before the data layer.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct LegacyRepo {
    pub key: String,
    pub threads: Vec<ThreadMeta>,
    /// By thread; `None` for the repo's new thread.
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

/// Reads every repo's folder in `dir` (the threads folder) without changing it.
pub fn read_legacy(dir: &Path) -> Result<Vec<LegacyRepo>, ImportError> {
    let mut repos = Vec::new();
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
        let mut repo = LegacyRepo { key, ..LegacyRepo::default() };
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
                    repo.drafts.push(((id != "new").then(|| id.to_owned()), Draft { version: 0, ..draft }));
                }
            } else if let Some(id) = name.strip_suffix(".queue.json") {
                let Some((value, _)) = read_json(file, threads::QUEUE_VERSION)? else { continue };
                let items: Vec<Queued> = value
                    .get("items")
                    .cloned()
                    .and_then(|items| serde_json::from_value(items).ok())
                    .unwrap_or_default();
                if !items.is_empty() {
                    repo.queues.push((id.to_owned(), items));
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
        repo.threads = threads;
        if !repo.threads.is_empty() || !repo.drafts.is_empty() || !repo.queues.is_empty() {
            repos.push(repo);
        }
    }
    Ok(repos)
}

#[derive(Debug)]
struct Import(Vec<LegacyRepo>);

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
        for repo in &self.0 {
            for meta in &repo.threads {
                if get::<StoredThread>(tx, &meta.id)?.is_none() {
                    tx.put(&StoredThread { repo_key: repo.key.clone(), meta: meta.clone() });
                }
            }
            for (thread, draft) in &repo.drafts {
                tx.put(&StoredDraft { repo_key: repo.key.clone(), thread: thread.clone(), draft: draft.clone() });
            }
            for (thread, items) in &repo.queues {
                let queue = StoredQueue {
                    repo_key: repo.key.clone(),
                    thread: thread.clone(),
                    items: items.clone(),
                    held: false,
                    notices: None,
                };
                tx.put(&queue);
            }
        }
        tx.put(&Imported { domain: DOMAIN.into(), at: tx.now() });
        Ok(())
    }
}

/// Imports every repo's threads, drafts and queues from the threads
/// folder `dir` into `hub` once, after copying those files (not the
/// conversations, which stay where they are) to `backup-<date>/threads` in
/// `data_dir`. The files are left as they were. A file from a newer version
/// stops the import, so that version's threads aren't half read.
pub fn import(hub: &Hub, dir: &Path, data_dir: &Path) -> Result<(), ImportError> {
    if hub.read(|read| read.get::<Imported>(DOMAIN)).map_err(ImportError::Data)?.is_some() {
        return Ok(());
    }
    let repos = read_legacy(dir)?;
    if !repos.is_empty() {
        backup(dir, data_dir)?;
    }
    hub.apply(&Actor::App, &Import(repos)).map_err(ImportError::Data)?;
    Ok(())
}

/// Copies each repo's index, drafts and queues to the backup.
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

    const REPO: &str = "/home/user/projects/demo";

    fn repo() -> PathBuf {
        PathBuf::from(REPO)
    }

    fn meta(id: &str) -> ThreadMeta {
        serde_json::from_value(serde_json::json!({
            "id": id, "agent": "claude", "title": id, "created": 1, "updated": 1
        }))
        .unwrap()
    }

    fn message(id: &str) -> Queued {
        Queued {
            id: id.into(),
            text: id.into(),
            attachments: vec![],
            images: vec![],
            origin: Origin::User,
            cards: Vec::new(),
            pauses: Vec::new(),
        }
    }

    fn apply(hub: &Hub, action: ThreadAction) -> Result<ar_data::Applied, Error> {
        hub.apply(&Actor::App, &action)
    }

    fn stored(hub: &Hub, id: &str) -> ThreadMeta {
        hub.read(|read| read.get::<StoredThread>(id)).unwrap().unwrap().meta
    }

    #[test]
    fn deleting_a_chat_removes_its_records_and_files_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.db");
        let hub = Hub::open(&db).unwrap();
        let repo = repo();
        let store = ThreadStore::new(dir.path().join("threads"));
        let folder = store.repo_dir(&repo);
        let scratch = store.scratch_dir(&repo, "a");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("note"), "scratch").unwrap();
        std::fs::write(folder.join("index.json"), r#"{"version":1,"threads":[{"id":"a"},{"id":"b"}]}"#).unwrap();
        for file in ["a.jsonl", "a.json", "a.draft.json", "a.queue.json", "b.jsonl"] {
            std::fs::write(folder.join(file), "old data").unwrap();
        }
        for id in ["a", "b"] {
            apply(&hub, ThreadAction::Create { repo: repo.clone(), meta: meta(id) }).unwrap();
            apply(&hub, ThreadAction::Enqueue { repo: repo.clone(), thread: id.into(), message: message(id) }).unwrap();
            let item = Item::Notice { text: id.into() };
            hub.apply(&Actor::App, &TranscriptAction::Write { thread: id.into(), items: vec![(0, item)] }).unwrap();
        }
        for thread in [Some("a".into()), None] {
            let draft = Draft { text: "kept while typing".into(), ..Draft::default() };
            apply(&hub, ThreadAction::SaveDraft { repo: repo.clone(), thread, draft }).unwrap();
        }
        let delete = |repo| ThreadAction::Delete { repo, id: "a".into(), worktree: None };
        assert!(apply(&hub, delete("/different/repo".into())).is_err());
        store.remove_chat_files(&repo, "a").unwrap();
        apply(&hub, delete(repo.clone())).unwrap();
        // A retry is harmless.
        store.remove_chat_files(&repo, "a").unwrap();
        assert!(apply(&hub, delete(repo.clone())).unwrap().changes.changes.is_empty());
        drop(hub);
        let hub = Hub::open(&db).unwrap();
        hub.read(|read| {
            assert_eq!(threads_of(read, &repo)?, vec![meta("b")]);
            assert_eq!(transcript_len(read, "a")?, 0);
            assert_eq!(transcript_len(read, "b")?, 1);
            assert!(read.get::<StoredQueue>("a")?.is_none());
            assert_eq!(queue(read, "b")?.items, vec![message("b")]);
            assert!(draft(read, &repo, Some("a"))?.is_none());
            assert!(draft(read, &repo, None)?.is_some());
            Ok(())
        })
        .unwrap();
        assert!(!scratch.exists());
        assert!(folder.join("b.jsonl").exists());
        for extension in ["jsonl", "json", "queue.json", "draft.json"] {
            assert!(!folder.join(format!("a.{extension}")).exists());
        }
        let (index, _) = read_json(&folder.join("index.json"), threads::INDEX_VERSION).unwrap().unwrap();
        assert_eq!(index["threads"], serde_json::json!([{"id":"b"}]));
    }

    #[test]
    fn a_threads_record_changes_only_through_its_actions() {
        let hub = Hub::in_memory().unwrap();
        apply(&hub, ThreadAction::Create { repo: repo(), meta: meta("a") }).unwrap();
        assert!(apply(&hub, ThreadAction::Create { repo: repo(), meta: meta("a") }).is_err());
        apply(&hub, ThreadAction::Rename { id: "a".into(), title: "Fix it".into(), source: TitleSource::Person })
            .unwrap();
        apply(&hub, ThreadAction::SetState { id: "a".into(), state: ThreadState::Running, at: 5 }).unwrap();
        let attach = ThreadAction::Attach { id: "a".into(), workspace: Some("/w".into()), branch: Some("b".into()) };
        apply(&hub, attach).unwrap();
        let a = stored(&hub, "a");
        assert_eq!((a.title.as_str(), a.state, a.updated), ("Fix it", ThreadState::Running, 5));
        assert_eq!((a.workspace.as_deref(), a.branch.as_deref()), (Some(Path::new("/w")), Some("b")));
        // The app stopped while it ran.
        apply(&hub, ThreadAction::RecoverRunning).unwrap();
        assert_eq!(stored(&hub, "a").state, ThreadState::Interrupted);
        assert!(stored(&hub, "a").resume_on_start);
        let again = apply(&hub, ThreadAction::RecoverRunning).unwrap();
        assert!(again.changes.changes.is_empty());
        apply(&hub, ThreadAction::MarkDone { id: "a".into(), at: 9 }).unwrap();
        assert_eq!((stored(&hub, "a").state, stored(&hub, "a").finished_at), (ThreadState::Done, Some(9)));
        assert!(!stored(&hub, "a").resume_on_start);
        // Done again changes nothing.
        let again = apply(&hub, ThreadAction::MarkDone { id: "a".into(), at: 10 }).unwrap();
        assert!(again.changes.changes.is_empty());
        assert!(matches!(
            apply(&hub, ThreadAction::Rename { id: "b".into(), title: "x".into(), source: TitleSource::Person }),
            Err(Error::Refused(Refused::NotFound(_)))
        ));
        // Agents don't write threads.
        let by_agent = hub.apply(&Actor::Agent { thread: "a".into() }, &ThreadAction::RecoverRunning);
        assert!(matches!(by_agent, Err(Error::Refused(Refused::NotAllowed(_)))));
        assert_eq!(hub.read(|read| threads_of(read, &repo())).unwrap().len(), 1);
        assert_eq!(hub.read(|read| threads_of(read, Path::new("/other"))).unwrap(), []);
    }

    fn rename(hub: &Hub, id: &str, title: &str, source: TitleSource) -> Result<ar_data::Applied, Error> {
        apply(hub, ThreadAction::Rename { id: id.into(), title: title.into(), source })
    }

    fn named(hub: &Hub, id: &str) -> (String, TitleSource) {
        let meta = stored(hub, id);
        (meta.title, meta.title_source)
    }

    #[test]
    fn a_thread_starts_with_its_first_line_as_its_name() {
        // Threads kept before names had sources read as named by their first line.
        assert_eq!(meta("a").title_source, TitleSource::FirstLine);
        assert!(!serde_json::to_string(&meta("a")).unwrap().contains("title_source"));
        let named = ThreadMeta { title_source: TitleSource::Person, ..meta("a") };
        let json = serde_json::to_string(&named).unwrap();
        assert_eq!(serde_json::from_str::<ThreadMeta>(&json).unwrap().title_source, TitleSource::Person);
    }

    #[test]
    fn the_automatic_name_is_given_once_and_never_after_a_rename() {
        let hub = Hub::in_memory().unwrap();
        for id in ["a", "b", "c"] {
            apply(&hub, ThreadAction::Create { repo: repo(), meta: meta(id) }).unwrap();
        }
        // It replaces the first line, once.
        rename(&hub, "a", "Fixing the login bug", TitleSource::Auto).unwrap();
        assert_eq!(named(&hub, "a"), ("Fixing the login bug".into(), TitleSource::Auto));
        let again = rename(&hub, "a", "Another name", TitleSource::Auto).unwrap();
        assert!(again.changes.changes.is_empty());
        assert_eq!(named(&hub, "a").0, "Fixing the login bug");
        // A person's or an agent's name is never replaced by it.
        rename(&hub, "b", "Mine", TitleSource::Person).unwrap();
        rename(&hub, "b", "Automatic", TitleSource::Auto).unwrap();
        assert_eq!(named(&hub, "b"), ("Mine".into(), TitleSource::Person));
        rename(&hub, "c", "By an agent", TitleSource::Agent).unwrap();
        rename(&hub, "c", "Automatic", TitleSource::Auto).unwrap();
        assert_eq!(named(&hub, "c"), ("By an agent".into(), TitleSource::Agent));
        // A person or an agent renames over any of them.
        rename(&hub, "a", "Renamed by me", TitleSource::Person).unwrap();
        assert_eq!(named(&hub, "a"), ("Renamed by me".into(), TitleSource::Person));
        rename(&hub, "a", "Renamed by an agent", TitleSource::Agent).unwrap();
        assert_eq!(named(&hub, "a"), ("Renamed by an agent".into(), TitleSource::Agent));
    }

    #[test]
    fn a_name_is_one_clean_line_and_never_empty() {
        let hub = Hub::in_memory().unwrap();
        apply(&hub, ThreadAction::Create { repo: repo(), meta: meta("a") }).unwrap();
        rename(&hub, "a", "  Fix \n the\tlogin   bug  ", TitleSource::Person).unwrap();
        assert_eq!(named(&hub, "a").0, "Fix the login bug");
        let long = "word ".repeat(40);
        rename(&hub, "a", &long, TitleSource::Person).unwrap();
        assert_eq!(named(&hub, "a").0.chars().count(), threads::MAX_TITLE - 1);
        for empty in ["", "  ", "\n\t"] {
            assert!(matches!(rename(&hub, "a", empty, TitleSource::Person), Err(Error::Refused(Refused::Invalid(_)))));
        }
        assert!(rename(&hub, "a", "x", TitleSource::FirstLine).is_err());
        assert_eq!(named(&hub, "a").1, TitleSource::Person);
    }

    #[test]
    fn a_runners_save_doesnt_take_back_a_better_name() {
        let hub = Hub::in_memory().unwrap();
        apply(&hub, ThreadAction::Create { repo: repo(), meta: meta("a") }).unwrap();
        rename(&hub, "a", "Mine", TitleSource::Person).unwrap();
        // The runner hasn't heard of it: it still has the first line.
        let stale = ThreadMeta { updated: 9, ..meta("a") };
        apply(&hub, ThreadAction::Save { repo: repo(), meta: stale }).unwrap();
        let kept = stored(&hub, "a");
        assert_eq!((kept.title.as_str(), kept.title_source, kept.updated), ("Mine", TitleSource::Person, 9));
        // Nor does one with the automatic name take back a person's.
        let auto = ThreadMeta { title: "Auto".into(), title_source: TitleSource::Auto, ..meta("a") };
        apply(&hub, ThreadAction::Save { repo: repo(), meta: auto }).unwrap();
        assert_eq!(named(&hub, "a"), ("Mine".into(), TitleSource::Person));
        // A save that carries the name it has changes nothing else.
        let mine = ThreadMeta { title: "Mine".into(), title_source: TitleSource::Person, ..meta("a") };
        assert!(apply(&hub, ThreadAction::Save { repo: repo(), meta: mine }).is_ok());
    }

    #[test]
    fn participants_are_kept_and_filled_only_where_missing() {
        use crate::threads::{Participant, Participants};
        let hub = Hub::in_memory().unwrap();
        let mut bots = Participants::started_by(Participant::Bot("hubie".into()));
        assert!(!bots.join(Participant::Bot("hubie".into())), "once each");
        assert!(bots.join(Participant::Operator));
        assert_eq!(serde_json::to_value(&bots).unwrap(), serde_json::json!([{ "bot": "hubie" }, "operator"]));
        assert_eq!(
            (bots.starter(), bots.bot(), bots.has_operator()),
            (Some(&Participant::Bot("hubie".into())), Some("hubie"), true)
        );
        // A record from before participants has none; one now keeps them.
        apply(&hub, ThreadAction::Create { repo: repo(), meta: meta("old") }).unwrap();
        let new = ThreadMeta { participants: bots.clone(), ..meta("new") };
        apply(&hub, ThreadAction::Create { repo: repo(), meta: new }).unwrap();
        assert!(stored(&hub, "old").participants.is_empty());
        let operator = Participants::started_by(Participant::Operator);
        let fill = ThreadAction::FillParticipants {
            threads: vec![
                ("old".into(), operator.clone()),
                ("new".into(), operator.clone()),
                ("gone".into(), operator.clone()),
            ],
        };
        apply(&hub, fill.clone()).unwrap();
        assert_eq!(stored(&hub, "old").participants, operator);
        assert_eq!(stored(&hub, "new").participants, bots, "those it has stay");
        assert!(apply(&hub, fill).unwrap().changes.changes.is_empty(), "filled once");
    }

    #[test]
    fn drafts_are_kept_per_thread_and_the_new_one_goes_once_it_starts() {
        let hub = Hub::in_memory().unwrap();
        let draft = |text: &str| Draft { text: text.into(), ..Draft::default() };
        let save = |thread: Option<&str>, draft: Draft| {
            apply(&hub, ThreadAction::SaveDraft { repo: repo(), thread: thread.map(str::to_owned), draft }).unwrap();
        };
        save(None, draft("new"));
        assert_eq!(hub.read(|read| super::draft(read, &repo(), None)).unwrap(), Some(draft("new")));
        save(Some("a"), draft("in a"));
        assert_eq!(hub.read(|read| super::draft(read, &repo(), None)).unwrap(), None);
        assert_eq!(hub.read(|read| super::draft(read, &repo(), Some("a"))).unwrap(), Some(draft("in a")));
        save(Some("a"), Draft::default());
        assert_eq!(hub.read(|read| super::draft(read, &repo(), Some("a"))).unwrap(), None);
    }

    #[test]
    fn held_messages_stay_held_across_a_restart_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        {
            let hub = Hub::open(&path).unwrap();
            for id in ["a", "b"] {
                let enqueue = ThreadAction::Enqueue { repo: repo(), thread: "t".into(), message: message(id) };
                apply(&hub, enqueue).unwrap();
            }
            apply(&hub, ThreadAction::Dequeue { thread: "t".into(), message: "a".into() }).unwrap();
            apply(&hub, ThreadAction::Enqueue { repo: repo(), thread: "t".into(), message: message("c") }).unwrap();
            apply(&hub, ThreadAction::Hold { thread: "t".into() }).unwrap();
        }
        // The app starts again: what waited is still there, still held.
        let hub = Hub::open(&path).unwrap();
        let queue = hub.read(|read| queue(read, "t")).unwrap();
        assert_eq!((queue.items.clone(), queue.held), (vec![message("b"), message("c")], true));
        let mut delivery = Delivery::restore(queue.items);
        delivery.stopped();
        // The user's waiting messages go as one.
        let joined = Queued { text: "b\nc".into(), ..message("b") };
        assert_eq!(delivery.release(), [Step::Start, Step::Send(joined)]);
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
    fn a_v0_index_is_imported_with_its_repo() {
        let data = tempfile::tempdir().unwrap();
        let dir = fixture("threads-v0", data.path());
        let hub = Hub::in_memory().unwrap();
        import(&hub, &dir, data.path()).unwrap();
        let threads = hub.read(|read| threads_of(read, &repo())).unwrap();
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
        let threads = hub.read(|read| threads_of(read, &repo())).unwrap();
        let ids: Vec<&str> = threads.iter().map(|thread| thread.id.as_str()).collect();
        // The index's, and the one only its log knew.
        assert_eq!(ids, ["19b000000aa-1-0", "19b000000bb-1-1", "19b000000cc-1-2"]);
        assert_eq!(threads[0].agent, AgentKind::Codex);
        assert_eq!(threads[0].plan.len(), 1);
        // A bot's home, known only by its key, comes too.
        let all = hub.read(all).unwrap();
        assert!(all.iter().any(|thread| thread.repo_key == "0123456789abcdef"));
        let queue = hub.read(|read| queue(read, "19b000000aa-1-0")).unwrap();
        assert_eq!(queue.items.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(), ["m1", "m2"]);
        assert!(!queue.held);
        let kept = hub.read(|read| draft(read, &repo(), Some("19b000000aa-1-0"))).unwrap().unwrap();
        assert_eq!((kept.text.as_str(), kept.images.len()), ("look at @src/main.rs", 1));
        let new = hub.read(|read| draft(read, &repo(), None)).unwrap().unwrap();
        assert_eq!(new.text, "A new idea");
        // Running when the app quit: interrupted as the app starts.
        hub.apply(&Actor::App, &ThreadAction::RecoverRunning).unwrap();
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

    fn agent(text: &str) -> Item {
        Item::Agent { text: text.into(), at: None }
    }

    fn write(hub: &Hub, thread: &str, items: Vec<(usize, Item)>) {
        let connector = Actor::Connector { name: "claude".into() };
        hub.apply(&connector, &TranscriptAction::Write { thread: thread.into(), items }).unwrap();
    }

    fn whole(hub: &Hub, thread: &str) -> Vec<Item> {
        hub.read(|read| transcript(read, thread, 0..usize::MAX)).unwrap()
    }

    #[test]
    fn a_turn_streams_in_as_its_connector_writes_it_and_a_rewind_takes_it_back() {
        let hub = Hub::in_memory().unwrap();
        let heard = hub.subscribe();
        let user = Item::User {
            text: "hi".into(),
            attachments: vec![],
            images: vec![],
            rewind: Some(ar_agents::transcript::Rewind::Start),
            origin: Origin::User,
            cards: Vec::new(),
            at: Some(1),
        };
        write(&hub, "t", vec![(0, user.clone()), (1, agent("Hel"))]);
        // The reply as it grows, saved once a second: the same place again.
        write(&hub, "t", vec![(1, agent("Hello"))]);
        write(&hub, "t", vec![(1, agent("Hello there")), (2, agent("Done"))]);
        assert_eq!(whole(&hub, "t"), [user.clone(), agent("Hello there"), agent("Done")]);
        // Each save is one change of the thread's conversation, whatever it wrote.
        let changes: Vec<_> = std::iter::from_fn(|| heard.try_recv().ok()).collect();
        assert_eq!(changes.len(), 3);
        assert!(changes.iter().all(|commit| commit.changes.len() == 1 && commit.touches(TRANSCRIPT)));
        // Edit and resend: the message and what followed go.
        hub.apply(&Actor::Operator, &TranscriptAction::Truncate { thread: "t".into(), from: 0 }).unwrap();
        assert_eq!(whole(&hub, "t"), []);
        // Agents don't write conversations.
        let by_agent = hub.apply(
            &Actor::Agent { thread: "t".into() },
            &TranscriptAction::Write { thread: "t".into(), items: vec![(0, agent("x"))] },
        );
        assert!(matches!(by_agent, Err(Error::Refused(Refused::NotAllowed(_)))));
    }

    #[test]
    fn a_5000_item_thread_opens_with_its_newest_page() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(&dir.path().join("hub.db")).unwrap();
        let tool = |n: usize| {
            Item::Tool(Box::new(ar_agents::transcript::Tool {
                id: format!("call-{n}"),
                name: "Bash".into(),
                kind: ar_agents::ToolKind::Run,
                summary: "cargo test".into(),
                status: ar_agents::transcript::ToolStatus::Done,
                output: Some("test result: ok. 61 passed; 0 failed\n".repeat(20)),
                label: String::new(),
                server: None,
                input: r#"{"command":"cargo test"}"#.into(),
                subagent: None,
                asked: None,
            }))
        };
        let items: Vec<(usize, Item)> = (0..5000)
            .map(|n| (n, if n % 2 == 0 { tool(n) } else { agent(&format!("{n}: {}", "A reply. ".repeat(40))) }))
            .collect();
        let started = std::time::Instant::now();
        write(&hub, "long", items);
        let written = started.elapsed();
        let started = std::time::Instant::now();
        let (offset, page) = hub.read(|read| transcript_tail(read, "long", 200)).unwrap();
        let opened = started.elapsed();
        let started = std::time::Instant::now();
        let earlier = hub.read(|read| transcript(read, "long", 4600..4800)).unwrap();
        let next_page = started.elapsed();
        let started = std::time::Instant::now();
        let all = whole(&hub, "long");
        let everything = started.elapsed();
        eprintln!(
            "A 5,000-item thread: written in {written:?}; opened (newest 200) in {opened:?}; \
             the page before in {next_page:?}; all of it in {everything:?}"
        );
        assert_eq!((offset, page.len(), earlier.len(), all.len()), (4800, 200, 200, 5000));
        assert!(opened < std::time::Duration::from_millis(250), "{opened:?}");
    }

    #[test]
    fn every_log_version_is_imported_once_with_what_it_couldnt_read_set_aside() {
        let data = tempfile::tempdir().unwrap();
        let hub = Hub::in_memory().unwrap();
        // Before logs: a conversation in one file.
        let v0 = fixture("threads-v0", data.path());
        import_transcripts(&hub, &v0, data.path()).unwrap();
        assert_eq!(whole(&hub, "19a0aaaaaaa-1-0")[1], agent("A reply from before logs"));
        assert_eq!(whole(&hub, "19a0c1f2e3d-4b5a6c-0").len(), 1);

        let data = tempfile::tempdir().unwrap();
        let hub = Hub::in_memory().unwrap();
        let v1 = fixture("threads-v1", data.path());
        let before = snapshot(&v1);
        import_transcripts(&hub, &v1, data.path()).unwrap();
        let items = whole(&hub, "19b000000aa-1-0");
        // The latest line for each place; the unknown and cut-off lines skipped.
        assert_eq!(items.len(), 6, "{items:?}");
        assert_eq!(items[1], Item::Thinking { text: "Where to start".into(), seconds: Some(3) });
        assert_eq!(items[2], agent("I'll outline them first."));
        let Item::Tool(task) = &items[3] else { panic!("{:?}", items[3]) };
        assert_eq!(task.subagent.as_ref().unwrap().calls.len(), 1);
        assert!(matches!(items[4], Item::Compacted { tokens_after: Some(20000), .. }));
        assert!(matches!(&items[5], Item::Error { hint: Some(_), .. }));
        // A log with only its record has no conversation.
        assert_eq!(whole(&hub, "19b000000cc-1-2"), []);
        assert_eq!(snapshot(&v1), before);
        let backup = std::fs::read_dir(data.path())
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().starts_with("backup-"))
            .unwrap()
            .path()
            .join("threads-v1/67a7917e3d9674ca");
        assert!(backup.join("19b000000aa-1-0.jsonl").exists());
        let aside = std::fs::read_to_string(backup.join("19b000000aa-1-0.jsonl.unreadable")).unwrap();
        assert_eq!(aside.lines().count(), 2, "{aside}");
        assert!(aside.contains("from_the_future") && aside.contains("cut o"));
        // Once: what's written since stays.
        write(&hub, "19b000000aa-1-0", vec![(6, agent("Later"))]);
        import_transcripts(&hub, &v1, data.path()).unwrap();
        assert_eq!(whole(&hub, "19b000000aa-1-0").len(), 7);

        // A log from a newer version stops it.
        let data = tempfile::tempdir().unwrap();
        let hub = Hub::in_memory().unwrap();
        let newer = fixture("threads-v1", data.path());
        let log = newer.join("67a7917e3d9674ca/19b000000zz-9-9.jsonl");
        std::fs::write(&log, "{\"version\":2}\n{\"item\":0,\"value\":{\"type\":\"agent\",\"text\":\"x\"}}\n").unwrap();
        match import_transcripts(&hub, &newer, data.path()) {
            Err(ImportError::Newer { path, found: 2, .. }) => assert_eq!(path, log),
            other => panic!("{other:?}"),
        }
        assert_eq!(whole(&hub, "19b000000aa-1-0"), []);
    }
}
