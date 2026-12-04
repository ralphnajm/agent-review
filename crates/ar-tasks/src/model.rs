//! What a task is: its fields, who it's for, where it stands, and the
//! threads it's worked on in.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use ar_agents::AgentKind;

/// A task's id, `t42`: short, so people and agents can say it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(pub u64);

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "t{}", self.0)
    }
}

impl FromStr for TaskId {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let digits = text.strip_prefix('t').or_else(|| text.strip_prefix('T')).unwrap_or(text);
        digits.parse().map(Self).map_err(|_| format!("{text} isn't a task id, such as t42"))
    }
}

impl Serialize for TaskId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TaskId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// One thing to do, owned by one assignee, done by working on it in threads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub title: String,
    /// What to do and why, and when it's done (markdown).
    #[serde(default)]
    pub purpose: String,
    /// The project it belongs to; none for a bot's task across projects.
    #[serde(default)]
    pub project: Option<PathBuf>,
    #[serde(default)]
    pub kind: TaskKind,
    #[serde(default)]
    pub assignee: Assignee,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentSpec>,
    #[serde(default)]
    pub status: Status,
    #[serde(default)]
    pub priority: Priority,
    pub created_by: Actor,
    /// Agents and bots who asked to hear about this task.
    #[serde(default)]
    pub watchers: Vec<Actor>,
    /// The task this one is part of; subtasks are found through it.
    #[serde(default)]
    pub parent: Option<TaskId>,
    /// Tasks that must be done before this one can start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<TaskId>,
    #[serde(default)]
    pub threads: TaskThreads,
    /// Who looks at the result before it's done.
    #[serde(default)]
    pub review: Review,
    /// Whether the reviewer follows the assignee when the agent or party changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) review_follows_assignee: bool,
    /// The files kept with it, in the order they were added: those its
    /// description and comments embed, and others (see [`crate::files`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<TaskFile>,
    /// What the work ended with.
    #[serde(default)]
    pub outcome: Option<String>,
    /// Why it's blocked.
    #[serde(default)]
    pub blocked_reason: Option<String>,
    /// Its agent ended a turn without completing it and has nothing running
    /// in the background: the work is stalled until the agent goes on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub idle: bool,
    /// When it was made and last changed, in Unix seconds.
    pub created: i64,
    pub updated: i64,
    /// Kept in the store and history, but absent from active task queries.
    #[serde(default)]
    pub deleted: bool,
    /// Identifies tasks deleted together, even across a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deletion_batch: Option<u64>,
}

impl Task {
    /// Whether it's still to be done: neither done nor cancelled.
    pub fn is_open(&self) -> bool {
        !self.deleted && self.status.is_open()
    }

    /// Whether `thread` works on it, executing it or attached.
    pub fn has_thread(&self, thread: &ThreadRef) -> bool {
        self.threads.executing.as_ref() == Some(thread) || self.threads.attached.contains(thread)
    }

    /// Whether it's a review request rather than work: a review is reached
    /// through the ticket it belongs to, not on its own.
    pub fn is_review(&self) -> bool {
        matches!(self.kind, TaskKind::Review(_))
    }
}

/// A file kept with a task: a copy in the app's data, in the task's own
/// folder ([`crate::files::FileStore`]), so it stays when the original moves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFile {
    /// Unique among the task's files: the folder it's kept in.
    pub id: String,
    /// Its name, as it was added.
    pub name: String,
    /// In bytes.
    pub size: u64,
    /// Such as `image/png`.
    pub media_type: String,
    pub added_by: Actor,
    /// When it was added, in Unix seconds.
    pub added: i64,
}

impl TaskFile {
    /// Where it is from its task's folder, as the task's text links it: `files/<id>/<name>`.
    pub fn link(&self) -> String {
        crate::files::link(&self.id, &self.name)
    }

    /// Whether it's an image the app shows.
    pub fn is_image(&self) -> bool {
        crate::files::shows_as_image(&self.media_type)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskKind {
    /// Something to do.
    #[default]
    Work,
    /// A request to look at work and answer it.
    Review(ReviewRequest),
}

/// Who a task is for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Assignee {
    #[default]
    Unassigned,
    /// The person using the app.
    Operator,
    Bot {
        id: String,
    },
}

/// The agent working on behalf of the assignee, with its optional overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub kind: AgentKind,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

impl Assignee {
    pub fn from_actor(actor: &Actor) -> Self {
        match actor {
            Actor::Bot { id } => Self::Bot { id: id.clone() },
            _ => Self::Operator,
        }
    }

    pub fn actor(&self) -> Option<Actor> {
        match self {
            Self::Operator => Some(Actor::Operator),
            Self::Bot { id } => Some(Actor::Bot { id: id.clone() }),
            Self::Unassigned => None,
        }
    }
}

/// Who did something to a task.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Actor {
    Operator,
    Bot {
        id: String,
    },
    /// The agent working in `thread`.
    Agent {
        thread: ThreadRef,
    },
    /// The app itself, such as when a thread's state moved a task.
    App,
}

/// Where a task stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Not planned yet.
    #[default]
    Backlog,
    /// Ready to start.
    ToDo,
    /// Being worked on: moving an agent's task here starts its agent.
    /// Written `in_progress` before it was renamed.
    #[serde(alias = "in_progress")]
    InDevelopment,
    /// The result waits for its reviewer.
    InReview,
    /// Waits on what its reason says.
    Blocked,
    Done,
    Cancelled,
}

impl Status {
    pub const ALL: [Self; 7] =
        [Self::Backlog, Self::ToDo, Self::InDevelopment, Self::InReview, Self::Blocked, Self::Done, Self::Cancelled];

    pub fn is_open(self) -> bool {
        !matches!(self, Self::Done | Self::Cancelled)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Backlog => "Backlog",
            Self::ToDo => "To do",
            Self::InDevelopment => "In development",
            Self::InReview => "In review",
            Self::Blocked => "Blocked",
            Self::Done => "Done",
            Self::Cancelled => "Cancelled",
        }
    }
}

/// Most urgent first, so sorting by priority puts urgent work on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Urgent,
    High,
    #[default]
    Normal,
    Low,
}

/// A thread, by its project and id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ThreadRef {
    pub project: PathBuf,
    pub id: String,
}

/// The threads a task is worked on in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskThreads {
    /// The one thread whose state drives the task.
    #[serde(default)]
    pub executing: Option<ThreadRef>,
    /// Threads shown with the task for context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached: Vec<ThreadRef>,
}

/// Who looks at a task's result before it's done.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Review {
    /// Done as soon as it's completed.
    #[default]
    None,
    Operator,
    Bot {
        id: String,
    },
}

impl Review {
    /// Whether `actor` is this reviewer.
    pub fn is(&self, actor: &Actor) -> bool {
        match (self, actor) {
            (Self::Operator, Actor::Operator) => true,
            (Self::Bot { id }, Actor::Bot { id: bot }) => id == bot,
            _ => false,
        }
    }
}

/// What a review task asks to look at.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequest {
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ReviewItem>,
    /// Answers to pick from, when the request is a question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// Whether approving it finishes the parent task (the review of a
    /// finished task), rather than letting its work go on.
    #[serde(default)]
    pub completes_parent: bool,
    /// The review this one follows up on, once its comments were addressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<TaskId>,
    /// The comments of the reviews before it, still open: shown on this
    /// one until the operator resolves them or answers it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carried: Vec<LineComment>,
    #[serde(default)]
    pub answer: Option<ReviewAnswer>,
}

impl ReviewRequest {
    /// The paths of its files, each once, in order.
    pub fn files(&self) -> Vec<&str> {
        let mut paths: Vec<&str> = Vec::new();
        for item in &self.items {
            if let ReviewItem::File { path, .. } = item
                && !paths.contains(&path.as_str())
            {
                paths.push(path);
            }
        }
        paths
    }

    /// The version of `path` it asked to be reviewed (its git blob id), if known.
    pub fn version(&self, path: &str) -> Option<&str> {
        self.items.iter().find_map(|item| match item {
            ReviewItem::File { path: p, version, .. } if p == path => version.as_deref(),
            _ => None,
        })
    }
}

/// Something a review asks to look at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReviewItem {
    /// A file, or its diff, from a line.
    File {
        path: String,
        #[serde(default)]
        line: Option<u32>,
        #[serde(default)]
        diff: bool,
        /// The git blob id of the file when the review was asked, so later
        /// reviews tell what changed since.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    Link {
        url: String,
    },
    Text {
        text: String,
    },
    /// A command and what it printed.
    Output {
        command: String,
        output: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewAnswer {
    pub verdict: Verdict,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub line_comments: Vec<LineComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "choice", rename_all = "snake_case")]
pub enum Verdict {
    Approved,
    ChangesRequested,
    /// One of the request's choices.
    Chose(String),
}

/// A comment on a line of a file, or on the file as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineComment {
    pub path: String,
    /// The line, numbered in the file as it is (or, on the old side, as it
    /// was); none for a comment on the whole file.
    #[serde(default)]
    pub line: Option<u32>,
    /// The last line, when it's on a range of lines from `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// Whether it's on the old side of a diff: a removed line.
    #[serde(default)]
    pub old_side: bool,
    pub text: String,
    /// The review it was first made in, when it was carried over from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<TaskId>,
}

impl LineComment {
    /// Where it is: `path:line`, `path:first-last`, `path (removed line n)`,
    /// `path (removed lines n-m)`, or the path.
    pub fn place(&self) -> String {
        let (Some(line), old_side) = (self.line, self.old_side) else { return self.path.clone() };
        match (self.end_line.filter(|end| *end != line), old_side) {
            (None, false) => format!("{}:{line}", self.path),
            (Some(end), false) => format!("{}:{line}-{end}", self.path),
            (None, true) => format!("{} (removed line {line})", self.path),
            (Some(end), true) => format!("{} (removed lines {line}-{end})", self.path),
        }
    }

    /// The last line it's on: `end_line`, or else `line`.
    pub fn last_line(&self) -> Option<u32> {
        self.end_line.or(self.line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_read_and_write_as_t_and_a_number() {
        assert_eq!(TaskId(42).to_string(), "t42");
        assert_eq!("t42".parse::<TaskId>(), Ok(TaskId(42)));
        assert_eq!(" T7 ".parse::<TaskId>(), Ok(TaskId(7)));
        assert_eq!("12".parse::<TaskId>(), Ok(TaskId(12)));
        assert!("tx".parse::<TaskId>().is_err());
        assert_eq!(serde_json::to_string(&TaskId(3)).unwrap(), "\"t3\"");
        assert_eq!(serde_json::from_str::<TaskId>("\"t3\"").unwrap(), TaskId(3));
    }

    #[test]
    fn a_task_reads_with_only_its_required_fields() {
        let task: Task = serde_json::from_str(
            r#"{"id":"t1","title":"Fix it","created_by":{"type":"operator"},"created":1,"updated":2,"later":true}"#,
        )
        .unwrap();
        assert_eq!(task.status, Status::Backlog);
        assert_eq!(task.assignee, Assignee::Unassigned);
        assert_eq!(task.kind, TaskKind::Work);
        assert_eq!(task.review, Review::None);
    }

    #[test]
    fn in_progress_reads_as_in_development() {
        assert_eq!(serde_json::from_str::<Status>("\"in_progress\"").unwrap(), Status::InDevelopment);
        assert_eq!(serde_json::to_string(&Status::InDevelopment).unwrap(), "\"in_development\"");
        // A task written with the field pipelines started by still reads.
        let task: Task = serde_json::from_str(
            r#"{"id":"t1","title":"Fix it","status":"in_progress","start_when_unblocked":true,"created_by":{"type":"operator"},"created":1,"updated":2}"#,
        )
        .unwrap();
        assert_eq!(task.status, Status::InDevelopment);
    }

    #[test]
    fn comments_say_where_they_are() {
        let comment = |line, end_line, old_side| LineComment {
            path: "src/a.rs".into(),
            line,
            end_line,
            old_side,
            text: "x".into(),
            from: None,
        };
        assert_eq!(comment(Some(4), None, false).place(), "src/a.rs:4");
        assert_eq!(comment(Some(67), Some(72), false).place(), "src/a.rs:67-72");
        assert_eq!(comment(Some(4), Some(4), false).place(), "src/a.rs:4");
        assert_eq!(comment(Some(3), None, true).place(), "src/a.rs (removed line 3)");
        assert_eq!(comment(Some(3), Some(5), true).place(), "src/a.rs (removed lines 3-5)");
        assert_eq!(comment(None, None, false).place(), "src/a.rs");
        // Written before ranges, a comment is on one line.
        let old: LineComment = serde_json::from_str(r#"{"path":"a","line":2,"text":"x"}"#).unwrap();
        assert_eq!(old.end_line, None);
    }

    #[test]
    fn priorities_sort_most_urgent_first() {
        let mut priorities = [Priority::Low, Priority::Urgent, Priority::Normal, Priority::High];
        priorities.sort();
        assert_eq!(priorities, [Priority::Urgent, Priority::High, Priority::Normal, Priority::Low]);
    }
}
