//! The user's projects and the threads in each: conversations with an agent,
//! kept so they can be read again and continued later.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

use crate::core::agent::AgentKind;
use crate::core::chat::Item;
use crate::core::hash;
use crate::core::store::{read_json, write_json};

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

/// Where threads are kept: an index of each project's threads, and a file per
/// thread with its conversation.
#[derive(Debug, Clone)]
pub struct ThreadStore {
    dir: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ThreadFile {
    items: Vec<Item>,
}

impl ThreadStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn list(&self, project: &Path) -> Vec<ThreadMeta> {
        read_json(&self.project_dir(project).join("index.json")).unwrap_or_default()
    }

    pub fn save_list(&self, project: &Path, threads: &[ThreadMeta]) -> std::io::Result<()> {
        write_json(&self.project_dir(project).join("index.json"), &threads)
    }

    pub fn items(&self, project: &Path, id: &str) -> Vec<Item> {
        read_json::<ThreadFile>(&self.thread_file(project, id)).unwrap_or_default().items
    }

    pub fn save_items(&self, project: &Path, id: &str, items: &[Item]) -> std::io::Result<()> {
        write_json(&self.thread_file(project, id), &ThreadFile { items: items.to_vec() })
    }

    fn project_dir(&self, project: &Path) -> PathBuf {
        self.dir.join(hash::hex(project.as_os_str().as_encoded_bytes()))
    }

    fn thread_file(&self, project: &Path, id: &str) -> PathBuf {
        // Ids are made by `new_thread_id`; keep anything else from leaving the folder.
        let id: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        self.project_dir(project).join(format!("{id}.json"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::chat::{Tool, ToolStatus};

    fn meta(id: &str, updated: i64) -> ThreadMeta {
        ThreadMeta {
            id: id.into(),
            agent: AgentKind::Claude,
            title: id.into(),
            created: 0,
            updated,
            session_id: None,
            model: None,
            effort: None,
            workspace: None,
            branch: None,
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

    #[test]
    fn keeps_threads_and_their_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(dir.path().to_path_buf());
        let project = Path::new("/projects/app");
        assert_eq!(store.list(project), []);
        let threads = vec![ThreadMeta { session_id: Some("s1".into()), ..meta("t1", 3) }];
        store.save_list(project, &threads).unwrap();
        assert_eq!(store.list(project), threads);
        assert_eq!(store.list(Path::new("/projects/other")), []);

        let items = vec![
            Item::User { text: "hi".into(), attachments: vec!["a.png".into()] },
            Item::Agent { text: "Hello".into() },
            Item::Tool(Tool {
                id: "x".into(),
                name: "Bash".into(),
                kind: crate::core::agent::ToolKind::Run,
                summary: "ls".into(),
                status: ToolStatus::Done,
                output: Some("a".into()),
            }),
            Item::Error { text: "oops".into() },
        ];
        store.save_items(project, "t1", &items).unwrap();
        assert_eq!(store.items(project, "t1"), items);
        assert_eq!(store.items(project, "missing"), []);
        assert_eq!(store.thread_file(project, "../../x"), store.thread_file(project, "x"));
    }
}
