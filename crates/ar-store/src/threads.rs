//! The user's projects and the threads in each: conversations with an agent,
//! kept so they can be read again and continued later.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

use ar_agents::delivery::Queued;
use ar_agents::transcript::Item;
use ar_agents::{AgentKind, PlanStep};
use ar_repo::hash;

use crate::durable::{self, Loaded};

/// A thread as the project's list shows it, without its conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMeta {
    pub id: String,
    /// The agent the thread talks to; it doesn't change once the thread has started.
    pub agent: AgentKind,
    /// The first message, shortened.
    pub title: String,
    /// When it started and last changed, in Unix seconds.
    pub created: i64,
    pub updated: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// The agent's id for the conversation, to continue it.
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The folder the thread works in when it isn't the project's, such as a
    /// worktree the agent moved to.
    #[serde(default)]
    pub workspace: Option<PathBuf>,
    /// The branch it last worked on.
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub state: ThreadState,
    /// The agent's plan for its work, as last set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan: Vec<PlanStep>,
    /// The agent's last message the conversation can be rewound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    /// Set while the thread waits for its agent's usage limit to reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<Pause>,
}

/// A thread paused by its agent's usage limit: it goes on by itself once the
/// limit resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// When the limit stopped it, in Unix seconds.
    pub since: i64,
    /// When the limit resets, if the agent said; else the app checks the agent's usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

impl ThreadMeta {
    pub fn finished_at(&self) -> i64 {
        self.finished_at.unwrap_or(self.updated)
    }
}

/// Where a thread stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadState {
    /// The agent is working on a request.
    Running,
    /// Waiting for the user.
    #[default]
    Idle,
    /// The agent asked the user to review its work.
    NeedsReview,
    /// The agent stopped before finishing, such as when the app quit.
    Interrupted,
    /// The agent's turn ended with an error.
    Failed,
    /// The agent's usage limit stopped it; it goes on when the limit resets.
    Paused,
    /// Marked done: archived, out of the project's active list.
    Done,
}

impl ThreadState {
    /// Whether the thread waits on the user to look at it.
    pub fn needs_user(self) -> bool {
        matches!(self, Self::NeedsReview | Self::Interrupted | Self::Failed)
    }
}

/// The projects and their threads, and which project is open.
#[derive(Debug, Default)]
pub struct Workspace {
    projects: Vec<PathBuf>,
    active: Option<PathBuf>,
    /// Each project's threads, most recently changed first.
    threads: HashMap<PathBuf, Vec<ThreadMeta>>,
}

impl Workspace {
    /// The `projects`, with `last` open if it's one of them, or else the first.
    pub fn new(projects: Vec<PathBuf>, last: Option<PathBuf>) -> Self {
        let active = last.filter(|last| projects.contains(last)).or_else(|| projects.first().cloned());
        Self { projects, active, threads: HashMap::new() }
    }

    pub fn projects(&self) -> &[PathBuf] {
        &self.projects
    }

    pub fn active(&self) -> Option<&Path> {
        self.active.as_deref()
    }

    /// Adds `project` and opens it; returns whether it's new.
    pub fn add_project(&mut self, project: PathBuf) -> bool {
        let added = !self.projects.contains(&project);
        if added {
            self.projects.push(project.clone());
        }
        self.active = Some(project);
        added
    }

    /// Removes `project` from the list, opening the next one if it was open.
    /// Its threads stay on disk.
    pub fn remove_project(&mut self, project: &Path) {
        let Some(index) = self.projects.iter().position(|p| p == project) else { return };
        self.projects.remove(index);
        self.threads.remove(project);
        if self.active.as_deref() == Some(project) {
            self.active = self.projects.get(index).or_else(|| self.projects.last()).cloned();
        }
    }

    /// Opens `project`, if it's one of the projects.
    pub fn select(&mut self, project: &Path) {
        if self.projects.iter().any(|p| p == project) {
            self.active = Some(project.to_path_buf());
        }
    }

    pub fn threads(&self, project: &Path) -> &[ThreadMeta] {
        self.threads.get(project).map_or(&[], Vec::as_slice)
    }

    pub fn has_threads_of(&self, project: &Path) -> bool {
        self.threads.contains_key(project)
    }

    pub fn set_threads(&mut self, project: &Path, mut threads: Vec<ThreadMeta>) {
        sort(&mut threads);
        self.threads.insert(project.to_path_buf(), threads);
    }

    /// Adds `thread` to `project`, or updates it if it's there.
    pub fn save_thread(&mut self, project: &Path, thread: ThreadMeta) {
        let threads = self.threads.entry(project.to_path_buf()).or_default();
        match threads.iter_mut().find(|t| t.id == thread.id) {
            Some(existing) => *existing = thread,
            None => threads.push(thread),
        }
        sort(threads);
    }

    pub fn thread(&self, project: &Path, id: &str) -> Option<&ThreadMeta> {
        self.threads(project).iter().find(|thread| thread.id == id)
    }
}

fn sort(threads: &mut [ThreadMeta]) {
    threads.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| b.id.cmp(&a.id)));
}

/// A new thread id, unique on this machine: the time, the process and a counter.
pub fn new_thread_id(now_millis: u128) -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{now_millis:x}-{:x}-{count:x}", std::process::id())
}

/// A name for the git worktree of the thread `id`, from its first message:
/// a few of its words and a part of the id, so it reads well as a folder and
/// a branch and doesn't clash with another thread's.
pub fn worktree_name(id: &str, message: &str) -> String {
    const MAX: usize = 32;
    let mut name = String::new();
    for word in message.split(|c: char| !c.is_ascii_alphanumeric()).filter(|word| !word.is_empty()) {
        if name.len() + word.len() + 1 > MAX {
            break;
        }
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(&word.to_ascii_lowercase());
    }
    if name.is_empty() {
        name.push_str("thread");
    }
    // The end of the id's time part changes with every thread.
    let time = id.split('-').next().unwrap_or(id);
    let tail = &time[time.len().saturating_sub(6)..];
    format!("{name}-{tail}")
}

/// A thread's title from its first message: the first line, cut at a word
/// within 60 characters.
pub fn title_from(message: &str) -> String {
    const MAX: usize = 60;
    let line = message.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    if line.chars().count() <= MAX {
        return line.to_owned();
    }
    let cut: String = line.chars().take(MAX).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head).trim_end();
    format!("{cut}…")
}

/// How long ago `then` was, the short way: now, 5m, 3h, 2d, 6w, then years.
pub fn relative_time(now: i64, then: i64) -> String {
    let seconds = (now - then).max(0);
    match seconds {
        0..60 => "now".to_owned(),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        86_400..1_209_600 => format!("{}d", seconds / 86_400),
        1_209_600..31_536_000 => format!("{}w", seconds / 604_800),
        _ => format!("{}y", seconds / 31_536_000),
    }
}

/// Where threads are kept, per project: an index of the threads, and for
/// each thread an append-only log (`<id>.jsonl`) of its record and its
/// conversation, plus its scratch pad folder.
///
/// The log's first line is its version; every other line is the thread's
/// record or one item of the conversation at its position, the latest line
/// winning. Appending never rewrites what's there, so a crash loses at most
/// the line being written; a log that has grown well past its conversation
/// is compacted when read. The index is rebuilt from the logs if it's lost.
#[derive(Debug, Clone)]
pub struct ThreadStore {
    dir: PathBuf,
}

/// The current versions of the index, of thread logs and of their queues.
/// A message being written and not sent yet: its text (with its `@path`
/// chips as written), the files attached, and its images as files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Draft {
    pub version: u64,
    pub text: String,
    pub attachments: Vec<PathBuf>,
    pub images: Vec<PathBuf>,
}

impl Draft {
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty() && self.images.is_empty()
    }
}

const INDEX_VERSION: u64 = 1;
const LOG_VERSION: u64 = 1;
const QUEUE_VERSION: u64 = 1;
const DRAFT_VERSION: u64 = 1;

/// A thread's waiting messages on disk.
#[derive(Debug, Default, Serialize, Deserialize)]
struct QueueFile {
    version: u64,
    items: Vec<Queued>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    version: u64,
    threads: Vec<ThreadMeta>,
}

/// One line of a thread's log.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Line {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    meta: Option<ThreadMeta>,
    /// The position of `value` in the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<Item>,
}

/// Version 0 of the index was the bare list of threads.
fn index_v0_to_v1(value: serde_json::Value) -> serde_json::Value {
    let mut index = serde_json::Map::new();
    index.insert("version".into(), 1.into());
    index.insert("threads".into(), value);
    serde_json::Value::Object(index)
}

impl ThreadStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The threads of `project`, from its index or else from their logs. A
    /// thread that was running when the app stopped is interrupted.
    pub fn list(&self, project: &Path) -> Vec<ThreadMeta> {
        let path = self.project_dir(project).join("index.json");
        let mut threads = match durable::read_versioned::<Index>(&path, &[index_v0_to_v1]) {
            Loaded::Read(index) => index.threads,
            loaded => {
                if let Loaded::SetAside(aside) = loaded {
                    tracing::warn!("The thread list was unreadable, kept as {}", aside.display());
                }
                let threads = self.rebuild(project);
                let _ = self.save_list(project, &threads);
                threads
            }
        };
        for thread in &mut threads {
            if thread.state == ThreadState::Running {
                thread.state = ThreadState::Interrupted;
            }
        }
        threads
    }

    pub fn save_list(&self, project: &Path, threads: &[ThreadMeta]) -> std::io::Result<()> {
        let index = Index { version: INDEX_VERSION, threads: threads.to_vec() };
        let json = serde_json::to_vec_pretty(&index).map_err(std::io::Error::other)?;
        durable::write_atomic(&self.project_dir(project).join("index.json"), &json)
    }

    /// The thread records found in `project`'s logs.
    fn rebuild(&self, project: &Path) -> Vec<ThreadMeta> {
        let Ok(entries) = std::fs::read_dir(self.project_dir(project)) else { return Vec::new() };
        entries
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
            .filter_map(|entry| read_log(&entry.path()).meta)
            .collect()
    }

    /// The conversation of thread `id`.
    pub fn items(&self, project: &Path, id: &str) -> Vec<Item> {
        let log = self.log_file(project, id);
        if !log.exists() {
            self.migrate_v0(project, id);
        }
        let Log { meta, items, lines, unreadable } = read_log(&log);
        // Compact a log that has grown well past its conversation, keeping the lines it
        // couldn't read (cut off by a crash, or from another version) beside it.
        if lines > 2 * items.len() + 20 {
            let kept =
                if unreadable.is_empty() { Ok(()) } else { durable::append_lines(&unreadable_file(&log), &unreadable) };
            match kept {
                Ok(()) => {
                    let _ = write_log(&log, meta.as_ref(), &items);
                }
                Err(err) => tracing::warn!("Didn't compact {}: {err}", log.display()),
            }
        }
        items
    }

    /// Appends the thread's record and the `changed` items of its conversation.
    pub fn append(&self, project: &Path, meta: &ThreadMeta, changed: &[(usize, Item)]) -> std::io::Result<()> {
        let log = self.log_file(project, &meta.id);
        let mut lines = Vec::new();
        if !log.exists() {
            lines.push(to_line(&Line { version: Some(LOG_VERSION), ..Line::default() })?);
        }
        for (index, item) in changed {
            lines.push(to_line(&Line { item: Some(*index), value: Some(item.clone()), ..Line::default() })?);
        }
        lines.push(to_line(&Line { meta: Some(meta.clone()), ..Line::default() })?);
        durable::append_lines(&log, &lines)
    }

    /// Writes the thread's whole conversation again, such as after its end
    /// was taken back.
    pub fn rewrite(&self, project: &Path, id: &str, meta: Option<&ThreadMeta>, items: &[Item]) -> std::io::Result<()> {
        write_log(&self.log_file(project, id), meta, items)
    }

    /// The messages waiting to reach the thread's agent, saved by
    /// [`Self::save_queue`]; none when there's no file or it can't be read.
    pub fn queue(&self, project: &Path, id: &str) -> Vec<Queued> {
        durable::read_versioned::<QueueFile>(&self.queue_file(project, id), &[]).or_default().items
    }

    /// Saves the messages waiting for the thread's agent; with none, removes the file.
    pub fn save_queue<'a>(
        &self,
        project: &Path,
        id: &str,
        items: impl IntoIterator<Item = &'a Queued>,
    ) -> std::io::Result<()> {
        let path = self.queue_file(project, id);
        let items: Vec<Queued> = items.into_iter().cloned().collect();
        if items.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            };
        }
        let json = serde_json::to_vec(&QueueFile { version: QUEUE_VERSION, items }).map_err(std::io::Error::other)?;
        durable::write_atomic(&path, &json)
    }

    /// The message being written in the thread `id`, or in a new thread of
    /// the project when `id` is `None`; none when there's no file or it can't be read.
    pub fn draft(&self, project: &Path, id: Option<&str>) -> Option<Draft> {
        let draft = durable::read_versioned::<Draft>(&self.draft_file(project, id), &[]).or_default();
        (!draft.is_empty()).then_some(draft)
    }

    /// Saves the message being written; an empty one removes the file.
    pub fn save_draft(&self, project: &Path, id: Option<&str>, draft: &Draft) -> std::io::Result<()> {
        let path = self.draft_file(project, id);
        if draft.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            };
        }
        let json =
            serde_json::to_vec(&Draft { version: DRAFT_VERSION, ..draft.clone() }).map_err(std::io::Error::other)?;
        durable::write_atomic(&path, &json)
    }

    fn draft_file(&self, project: &Path, id: Option<&str>) -> PathBuf {
        let name = id.map_or_else(|| "new".to_owned(), safe_id);
        self.project_dir(project).join(format!("{name}.draft.json"))
    }

    fn queue_file(&self, project: &Path, id: &str) -> PathBuf {
        self.project_dir(project).join(format!("{}.queue.json", safe_id(id)))
    }

    /// The thread's private folder for notes, drafts and intermediate files.
    pub fn scratch_dir(&self, project: &Path, id: &str) -> PathBuf {
        self.project_dir(project).join(format!("{}.scratch", safe_id(id)))
    }

    /// Converts a thread saved before logs (`<id>.json`, all its items at once).
    fn migrate_v0(&self, project: &Path, id: &str) {
        #[derive(Deserialize)]
        struct V0 {
            items: Vec<Item>,
        }
        let old = self.project_dir(project).join(format!("{}.json", safe_id(id)));
        if let Loaded::Read(V0 { items }) = durable::read_versioned::<V0>(&old, &[])
            && write_log(&self.log_file(project, id), None, &items).is_ok()
        {
            let _ = std::fs::remove_file(&old);
        }
    }

    fn project_dir(&self, project: &Path) -> PathBuf {
        self.dir.join(hash::hex(project.as_os_str().as_encoded_bytes()))
    }

    fn log_file(&self, project: &Path, id: &str) -> PathBuf {
        self.project_dir(project).join(format!("{}.jsonl", safe_id(id)))
    }
}

/// `id` without anything that could leave its folder; ids come from [`new_thread_id`].
fn safe_id(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect()
}

fn to_line(line: &Line) -> std::io::Result<String> {
    serde_json::to_string(line).map_err(std::io::Error::other)
}

/// What a thread's log holds.
#[derive(Debug, Default)]
struct Log {
    meta: Option<ThreadMeta>,
    items: Vec<Item>,
    /// How many lines it has.
    lines: usize,
    /// The lines that couldn't be read, as they are.
    unreadable: Vec<String>,
}

/// Where the lines a thread's log couldn't read are kept when it's compacted.
fn unreadable_file(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(".unreadable");
    PathBuf::from(name)
}

/// Reads a thread's log: its latest record, its conversation, and how many
/// lines it has. Lines that can't be read, such as one cut off by a crash, are
/// skipped and kept aside. One from a newer version of the app is kept read-only.
fn read_log(path: &Path) -> Log {
    let Ok(text) = std::fs::read_to_string(path) else { return Log::default() };
    let (mut meta, mut items, mut lines, mut unreadable) = (None, Vec::<Item>::new(), 0, Vec::new());
    for (number, text) in text.lines().filter(|line| !line.trim().is_empty()).enumerate() {
        lines += 1;
        let Ok(line) = serde_json::from_str::<Line>(text) else {
            unreadable.push(text.to_owned());
            continue;
        };
        if number == 0
            && let Some(version) = line.version
        {
            durable::keep_if_newer(path, version, LOG_VERSION);
        }
        if let Some(record) = line.meta {
            meta = Some(record);
        }
        if let (Some(index), Some(value)) = (line.item, line.value) {
            match index.cmp(&items.len()) {
                std::cmp::Ordering::Less => items[index] = value,
                // After a gap (lost lines), what follows still goes on the end.
                std::cmp::Ordering::Equal | std::cmp::Ordering::Greater => items.push(value),
            }
        }
    }
    Log { meta, items, lines, unreadable }
}

/// Writes a whole log at once, replacing what's there.
fn write_log(path: &Path, meta: Option<&ThreadMeta>, items: &[Item]) -> std::io::Result<()> {
    let mut lines = vec![to_line(&Line { version: Some(LOG_VERSION), ..Line::default() })?];
    for (index, item) in items.iter().enumerate() {
        lines.push(to_line(&Line { item: Some(index), value: Some(item.clone()), ..Line::default() })?);
    }
    if let Some(meta) = meta {
        lines.push(to_line(&Line { meta: Some(meta.clone()), ..Line::default() })?);
    }
    let mut text = lines.join("\n");
    text.push('\n');
    durable::write_atomic(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::transcript::{Tool, ToolStatus};

    #[test]
    fn worktree_names_are_short_safe_and_distinct() {
        let id = "18d3f2a9b1c-1f-0";
        assert_eq!(worktree_name(id, "Fix the login page's error (again)!"), "fix-the-login-page-s-error-again-2a9b1c");
        assert_eq!(worktree_name(id, "日本 ✨"), "thread-2a9b1c");
        let long = worktree_name(id, "Refactor the whole settings storage layer into versioned files");
        assert_eq!(long, "refactor-the-whole-settings-2a9b1c");
    }

    #[test]
    fn compacting_a_log_keeps_the_lines_it_cant_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().to_path_buf());
        let project = Path::new("/p");
        let thread = meta("t1", 1);
        let item = Item::Agent { text: "hello".into() };
        for _ in 0..30 {
            store.append(project, &thread, &[(0, item.clone())]).unwrap();
        }
        let log = store.log_file(project, "t1");
        let unknown = r#"{"item":1,"value":{"type":"from_the_future","x":1}}"#;
        durable::append_lines(&log, &[unknown.to_owned()]).unwrap();
        assert_eq!(store.items(project, "t1"), vec![item]);
        let kept = std::fs::read_to_string(unreadable_file(&log)).unwrap();
        assert_eq!(kept.trim(), unknown);
        assert!(std::fs::read_to_string(&log).unwrap().lines().count() < 5, "the log was compacted");
    }

    #[test]
    fn a_log_from_a_newer_version_is_never_compacted_or_added_to() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().to_path_buf());
        let project = Path::new("/p");
        let thread = meta("t2", 1);
        store.append(project, &thread, &[(0, Item::Agent { text: "hi".into() })]).unwrap();
        let log = store.log_file(project, "t2");
        let mut text = std::fs::read_to_string(&log).unwrap().replacen(r#"{"version":1}"#, r#"{"version":9}"#, 1);
        for _ in 0..30 {
            text.push_str(r#"{"item":0,"value":{"type":"agent","text":"hi"}}"#);
            text.push('\n');
        }
        std::fs::write(&log, &text).unwrap();
        assert_eq!(store.items(project, "t2").len(), 1);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), text, "untouched");
        assert!(store.append(project, &thread, &[]).is_err());
    }

    #[test]
    fn waiting_messages_survive_a_restart() {
        use ar_agents::delivery::{Delivery, Origin, Step};
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().to_path_buf());
        let project = Path::new("/p");
        let message = |id: &str| Queued {
            id: id.into(),
            text: id.into(),
            attachments: vec![],
            images: vec![],
            origin: Origin::Worker,
        };
        let mut delivery = Delivery::default();
        delivery.deliver(message("a"));
        delivery.deliver(message("b"));
        store.save_queue(project, "t1", delivery.pending()).unwrap();
        // The app restarts: the thread's delivery picks up where it was.
        let mut restored = Delivery::restore(store.queue(project, "t1"));
        assert_eq!(restored.release(), [Step::Start, Step::Send(message("b"))]);
        store.save_queue(project, "t1", restored.pending()).unwrap();
        assert_eq!(store.queue(project, "t1"), []);
        assert!(!store.queue_file(project, "t1").exists());
        assert_eq!(store.queue(project, "other"), []);
    }

    fn meta(id: &str, updated: i64) -> ThreadMeta {
        ThreadMeta {
            id: id.into(),
            agent: AgentKind::Claude,
            title: id.into(),
            created: 0,
            updated,
            finished_at: None,
            session_id: None,
            model: None,
            effort: None,
            workspace: None,
            branch: None,
            state: ThreadState::Idle,
            plan: Vec::new(),
            checkpoint: None,
            paused: None,
        }
    }

    #[test]
    fn opens_the_last_project_and_keeps_one_open() {
        let (a, b, c) = (PathBuf::from("/a"), PathBuf::from("/b"), PathBuf::from("/c"));
        let mut workspace = Workspace::new(vec![a.clone(), b.clone()], Some(b.clone()));
        assert_eq!(workspace.active(), Some(b.as_path()));
        assert_eq!(Workspace::new(vec![a.clone()], Some(c.clone())).active(), Some(a.as_path()));

        assert!(workspace.add_project(c.clone()));
        assert!(!workspace.add_project(c.clone()));
        assert_eq!(workspace.active(), Some(c.as_path()));
        workspace.select(&a);
        assert_eq!(workspace.active(), Some(a.as_path()));
        workspace.select(Path::new("/elsewhere"));
        assert_eq!(workspace.active(), Some(a.as_path()));

        workspace.remove_project(&a);
        assert_eq!(workspace.projects(), [b.clone(), c.clone()]);
        assert_eq!(workspace.active(), Some(b.as_path()));
        workspace.remove_project(&c);
        workspace.remove_project(&b);
        assert_eq!(workspace.active(), None);
    }

    #[test]
    fn lists_threads_most_recent_first() {
        let project = PathBuf::from("/a");
        let mut workspace = Workspace::new(vec![project.clone()], None);
        assert!(!workspace.has_threads_of(&project));
        workspace.set_threads(&project, vec![meta("old", 1), meta("new", 5)]);
        workspace.save_thread(&project, meta("newest", 9));
        workspace.save_thread(&project, ThreadMeta { title: "renamed".into(), ..meta("old", 10) });
        let ids: Vec<_> = workspace.threads(&project).iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["old", "newest", "new"]);
        assert_eq!(workspace.thread(&project, "old").unwrap().title, "renamed");
        assert_eq!(workspace.threads(Path::new("/b")), []);
    }

    #[test]
    fn titles_and_times_are_short() {
        assert_eq!(title_from("\n  Fix the login bug  \nmore detail"), "Fix the login bug");
        let long = "Refactor the review panel so that comments are grouped by file and sorted by line";
        let title = title_from(long);
        assert!(title.ends_with('…') && title.chars().count() <= 61, "{title}");
        assert_eq!(title, "Refactor the review panel so that comments are grouped by…");
        assert_eq!(title_from(""), "");

        assert_eq!(relative_time(100, 100), "now");
        assert_eq!(relative_time(100, 200), "now");
        assert_eq!(relative_time(400, 100), "5m");
        assert_eq!(relative_time(3 * 3_600 + 5, 0), "3h");
        assert_eq!(relative_time(2 * 86_400, 0), "2d");
        assert_eq!(relative_time(21 * 86_400, 0), "3w");
        assert_eq!(relative_time(800 * 86_400, 0), "2y");
        assert_ne!(new_thread_id(1), new_thread_id(1));
    }

    fn items() -> Vec<Item> {
        vec![
            Item::User {
                text: "hi".into(),
                attachments: vec!["a.png".into()],
                images: vec![],
                rewind: None,
                origin: ar_agents::delivery::Origin::User,
            },
            Item::Agent { text: "Hello".into() },
            Item::Tool(Box::new(Tool {
                id: "x".into(),
                name: "Bash".into(),
                kind: ar_agents::ToolKind::Run,
                summary: "ls".into(),
                status: ToolStatus::Running,
                output: None,
                label: String::new(),
                server: None,
                input: r#"{"command":"ls"}"#.into(),
                subagent: None,
            })),
        ]
    }

    #[test]
    fn keeps_threads_and_their_conversations_in_logs() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().to_path_buf());
        let project = Path::new("/projects/app");
        assert_eq!(store.list(project), []);
        let mut items = items();
        let record = ThreadMeta { session_id: Some("s1".into()), state: ThreadState::Running, ..meta("t1", 3) };
        let changed: Vec<_> = items.iter().cloned().enumerate().collect();
        store.append(project, &record, &changed).unwrap();
        // The tool finishes: only it is appended again.
        if let Item::Tool(tool) = &mut items[2] {
            tool.status = ToolStatus::Done;
        }
        let done = ThreadMeta { state: ThreadState::Idle, ..record.clone() };
        store.append(project, &done, &[(2, items[2].clone())]).unwrap();
        store.save_list(project, std::slice::from_ref(&done)).unwrap();

        assert_eq!(store.items(project, "t1"), items);
        assert_eq!(store.list(project), std::slice::from_ref(&done));
        assert_eq!(store.items(project, "missing"), []);
        assert_eq!(store.log_file(project, "../../x"), store.log_file(project, "x"));
        assert_eq!(store.scratch_dir(project, "t1").file_name().unwrap(), "t1.scratch");

        // A thread running when the app stopped comes back interrupted.
        store.save_list(project, &[record]).unwrap();
        assert_eq!(store.list(project)[0].state, ThreadState::Interrupted);
    }

    #[test]
    fn survives_a_cut_off_line_and_compacts() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().to_path_buf());
        let project = Path::new("/p");
        let record = meta("t1", 1);
        for _ in 0..30 {
            store.append(project, &record, &[(0, Item::Agent { text: "same".into() })]).unwrap();
        }
        let log = store.log_file(project, "t1");
        // A crash cut the last line short.
        let mut text = std::fs::read_to_string(&log).unwrap();
        text.push_str(r#"{"item":1,"value":{"type":"ag"#);
        std::fs::write(&log, text).unwrap();
        assert_eq!(store.items(project, "t1"), [Item::Agent { text: "same".into() }]);
        let compacted = std::fs::read_to_string(&log).unwrap();
        assert_eq!(compacted.lines().count(), 3, "{compacted}");
        assert_eq!(store.items(project, "t1"), [Item::Agent { text: "same".into() }]);
    }

    #[test]
    fn migrates_and_rebuilds_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().to_path_buf());
        let project = Path::new("/p");
        let folder = store.project_dir(project);
        std::fs::create_dir_all(&folder).unwrap();
        // Version 0: a bare list, and a thread's items in one JSON file.
        let old = meta("t0", 5);
        std::fs::write(folder.join("index.json"), serde_json::to_vec(&[&old]).unwrap()).unwrap();
        let old_items = serde_json::json!({"items": [{"type": "user", "text": "hi", "attachments": []}]});
        std::fs::write(folder.join("t0.json"), old_items.to_string()).unwrap();
        assert_eq!(store.list(project), std::slice::from_ref(&old));
        assert_eq!(
            store.items(project, "t0"),
            [Item::User {
                text: "hi".into(),
                attachments: vec![],
                images: vec![],
                rewind: None,
                origin: ar_agents::delivery::Origin::User
            }]
        );
        assert!(!folder.join("t0.json").exists() && folder.join("t0.jsonl").exists());

        // The index is lost: the logs have the records.
        store.append(project, &meta("t1", 7), &[]).unwrap();
        std::fs::write(folder.join("index.json"), b"{ broken").unwrap();
        let ids: Vec<_> = store.list(project).into_iter().map(|t| t.id).collect();
        assert_eq!(ids, ["t1"]);
        assert!(
            std::fs::read_dir(&folder)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains("unreadable"))
        );
    }

    #[test]
    fn drafts_are_kept_per_thread_and_removed_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().to_path_buf());
        let project = Path::new("/work/demo");
        let draft =
            Draft { text: "look at @src/main.rs".into(), images: vec!["/tmp/a.png".into()], ..Draft::default() };
        store.save_draft(project, Some("t1"), &draft).unwrap();
        store.save_draft(project, None, &Draft { text: "new".into(), ..Draft::default() }).unwrap();
        let read = store.draft(project, Some("t1")).unwrap();
        assert_eq!((read.text.as_str(), read.images.len()), ("look at @src/main.rs", 1));
        assert_eq!(store.draft(project, None).map(|draft| draft.text), Some("new".into()));
        store.save_draft(project, Some("t1"), &Draft::default()).unwrap();
        assert!(store.draft(project, Some("t1")).is_none());
        assert!(store.draft(project, Some("t2")).is_none());
    }
}
