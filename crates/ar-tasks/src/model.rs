//! What a task is: its fields, who it's for, where it stands, and the
//! threads it's worked on in.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use ar_agents::AgentKind;
use ar_routing::{Source, WorkKind};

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
    /// The kind of work it is, from which the app picks the agent, model and
    /// effort it starts with ([`ar_routing`]); none for a task whose agent is
    /// given by hand.
    #[serde(default, rename = "work_kind", skip_serializing_if = "Option::is_none")]
    pub work: Option<WorkKind>,
    /// Where `agent` came from when the app picked it as the task started;
    /// none when it was given and not resolved since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed: Option<Source>,
    #[serde(default)]
    pub status: Status,
    #[serde(default)]
    pub priority: Priority,
    /// Who made it: a person, a bot, an agent's thread or the app
    /// ([`Actor::party`] gives the party behind it).
    pub created_by: Actor,
    /// The people and bots who hear about it: its status changes and the
    /// comments others make. Shown on its page as Watching.
    #[serde(default, deserialize_with = "parties")]
    pub watchers: Vec<Party>,
    /// Task threads coordinating work that asked to hear about it, as
    /// watchers do: an internal subscription, not shown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watching_threads: Vec<ThreadRef>,
    /// The task this one is part of; subtasks are found through it.
    #[serde(default)]
    pub parent: Option<TaskId>,
    /// Tasks that must be done before this one can start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<TaskId>,
    #[serde(default)]
    pub threads: TaskThreads,
    /// The ticket it mirrors in another tracker, such as Linear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalRef>,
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

    /// Whether an agent does the work: it has one, or one is picked for its kind as it starts.
    pub fn has_agent(&self) -> bool {
        self.agent.is_some() || self.work.is_some()
    }

    /// Whether its finished work waits in review on its assignee: an agent
    /// does it on someone's behalf. Other work is done once it's completed.
    pub fn goes_to_assignee(&self) -> bool {
        self.kind == TaskKind::Work && self.has_agent() && self.assignee != Assignee::Unassigned
    }
}

/// Where a task comes from in another tracker: its source (such as
/// `linear`), its id there and its page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalRef {
    pub source: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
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

// A task is kept on its own, by id, never in a row of kinds: boxing the
// review would add an allocation and save nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskKind {
    /// Something to do.
    #[default]
    Work,
    /// A request to look at work and answer it.
    Review(ReviewRequest),
}

/// The operator's id as a person: the one using the app.
pub const OPERATOR: &str = "operator";

/// Someone a task is for or watched by, or who made it: a person or a bot.
/// People are [`crate::people::Person`]s; the operator is the first.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", from = "PartyRecord")]
pub enum Party {
    Person { id: String },
    Bot { id: String },
}

impl Party {
    /// The person using the app.
    pub fn operator() -> Self {
        Self::Person { id: OPERATOR.to_owned() }
    }

    pub fn is_operator(&self) -> bool {
        matches!(self, Self::Person { id } if id == OPERATOR)
    }

    /// Who acts as it here: the operator, or the bot. People from elsewhere don't act in the app.
    pub fn actor(&self) -> Option<Actor> {
        match self {
            Self::Person { .. } if self.is_operator() => Some(Actor::Operator),
            Self::Person { .. } => None,
            Self::Bot { id } => Some(Actor::Bot { id: id.clone() }),
        }
    }

    /// Whether `actor` acts as it.
    pub fn is(&self, actor: &Actor) -> bool {
        self.actor().as_ref() == Some(actor)
    }
}

/// A party as it's written, and as it was: the operator had a type of their own.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PartyRecord {
    Person { id: String },
    Bot { id: String },
    Operator,
}

impl From<PartyRecord> for Party {
    fn from(record: PartyRecord) -> Self {
        match record {
            PartyRecord::Person { id } => Self::Person { id },
            PartyRecord::Bot { id } => Self::Bot { id },
            PartyRecord::Operator => Self::operator(),
        }
    }
}

/// The people and bots of a list of watchers. One written before watchers
/// were parties held the threads watching too: those are left out here (the
/// migration moves them to [`Task::watching_threads`]).
fn parties<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Party>, D::Error> {
    let values = Vec::<serde_json::Value>::deserialize(deserializer)?;
    Ok(values.into_iter().filter_map(|value| serde_json::from_value(value).ok()).collect())
}

/// Who a task is for: one party, or nobody. Its agent works on their behalf,
/// and its finished work waits in review on them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", from = "AssigneeRecord")]
pub enum Assignee {
    #[default]
    Unassigned,
    Person {
        id: String,
    },
    Bot {
        id: String,
    },
}

/// An assignee as it's written, and as it was: the operator had a type of their own.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AssigneeRecord {
    Unassigned,
    Person { id: String },
    Bot { id: String },
    Operator,
}

impl From<AssigneeRecord> for Assignee {
    fn from(record: AssigneeRecord) -> Self {
        match record {
            AssigneeRecord::Unassigned => Self::Unassigned,
            AssigneeRecord::Person { id } => Self::Person { id },
            AssigneeRecord::Bot { id } => Self::Bot { id },
            AssigneeRecord::Operator => Self::operator(),
        }
    }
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
    /// The person using the app.
    pub fn operator() -> Self {
        Self::Person { id: OPERATOR.to_owned() }
    }

    pub fn is_operator(&self) -> bool {
        matches!(self, Self::Person { id } if id == OPERATOR)
    }

    /// The party `actor` acts as: a bot itself, anyone else the operator.
    pub fn from_actor(actor: &Actor) -> Self {
        match actor {
            Actor::Bot { id } => Self::Bot { id: id.clone() },
            _ => Self::operator(),
        }
    }

    /// Who acts as it here, as [`Party::actor`].
    pub fn actor(&self) -> Option<Actor> {
        self.party().and_then(|party| party.actor())
    }

    pub fn party(&self) -> Option<Party> {
        match self {
            Self::Unassigned => None,
            Self::Person { id } => Some(Party::Person { id: id.clone() }),
            Self::Bot { id } => Some(Party::Bot { id: id.clone() }),
        }
    }

    /// Whether `actor` acts as it.
    pub fn is(&self, actor: &Actor) -> bool {
        self.party().is_some_and(|party| party.is(actor))
    }
}

impl From<Party> for Assignee {
    fn from(party: Party) -> Self {
        match party {
            Party::Person { id } => Self::Person { id },
            Party::Bot { id } => Self::Bot { id },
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

impl Actor {
    /// The party it is: the operator, or a bot. An agent and the app act for others.
    pub fn party(&self) -> Option<Party> {
        match self {
            Self::Operator => Some(Party::operator()),
            Self::Bot { id } => Some(Party::Bot { id: id.clone() }),
            Self::Agent { .. } | Self::App => None,
        }
    }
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
    /// The finished work waits on its assignee.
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

/// A ticket's review, as a pull request: what it asks to look at, the
/// conversation on it (comment threads and what happened, in order) and who
/// it waits on. It stays open through the author's updates until it's
/// approved or cancelled.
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
    /// Who it waits on while it's open.
    #[serde(default, skip_serializing_if = "WaitingOn::is_reviewer")]
    pub waiting_on: WaitingOn,
    /// The comment threads on it, in the order they were started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<CommentThread>,
    /// What happened to it, oldest first: asked, updated, answered, threads resolved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timeline: Vec<ReviewEvent>,
    /// What the work changed when it was last asked for: what the review
    /// shows, whatever happens to the branch since. None for a review asked
    /// before reviews kept one, until the app takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<ReviewSnapshot>,
    /// The commit its work became on the base branch, once it was merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<MergeCommit>,
    /// The follow-up reviews of before reviews stayed open, made part of
    /// this one: their ids still open it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<TaskId>,
    /// The answer that ended it: approved, or a choice.
    #[serde(default)]
    pub answer: Option<ReviewAnswer>,
    /// The review this one followed up on, before reviews stayed open
    /// through updates: only in records not merged yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<TaskId>,
    /// The comments carried over from the reviews before it: as `previous`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carried: Vec<LineComment>,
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

    pub fn thread(&self, id: u64) -> Option<&CommentThread> {
        self.threads.iter().find(|thread| thread.id == id)
    }

    /// The threads not resolved yet, outdated ones included.
    pub fn open_threads(&self) -> impl Iterator<Item = &CommentThread> {
        self.threads.iter().filter(|thread| !thread.resolved)
    }

    /// The files its work changed when it was last asked for.
    pub fn changed_files(&self) -> &[ReviewFile] {
        self.snapshot.as_ref().map_or(&[], |snapshot| snapshot.files.as_slice())
    }

    /// The head branch and target branch of the comparison.
    pub fn branches(&self) -> Option<(&str, &str)> {
        let snapshot = self.snapshot.as_ref()?;
        Some((snapshot.branch.as_deref()?, snapshot.base_branch.as_deref()?))
    }

    /// The branch pair when there's a separate branch to merge.
    pub fn merges(&self) -> Option<(&str, &str)> {
        self.branches().filter(|(branch, base)| branch != base)
    }

    /// Whether it was approved (or its merge asked for) and its work isn't merged yet.
    pub fn awaits_merge(&self) -> bool {
        self.merged.is_none() && self.merges().is_some() && self.answer.as_ref().is_some_and(|a| a.verdict.merges())
    }

    /// When something last happened to it (it was asked for, updated or
    /// answered, or something was said in a thread), in Unix seconds; none
    /// for one from before reviews kept what happened to them.
    pub fn last_activity(&self) -> Option<i64> {
        let said = self.threads.iter().flat_map(|thread| &thread.comments).map(|comment| comment.at);
        self.timeline.iter().map(|event| event.at).chain(said).max()
    }

    /// The number the next thread gets.
    pub(crate) fn next_thread(&self) -> u64 {
        self.threads.iter().map(|thread| thread.id).max().unwrap_or(0) + 1
    }
}

/// Who an open review waits on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingOn {
    /// Whoever reviews it: it was asked for, or updated since.
    #[default]
    Reviewer,
    /// Whoever asked for it: changes were requested.
    Author,
}

impl WaitingOn {
    // By reference, as serde calls it.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn is_reviewer(&self) -> bool {
        *self == Self::Reviewer
    }
}

/// Where a review stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewState {
    /// Open, and the reviewer's turn.
    WaitingOnReviewer,
    /// Open, changes requested: the author is at work on them.
    ChangesRequested,
    Approved,
    /// Ended by its work being merged without an answer.
    Merged,
    /// Answered with one of its choices.
    Chose(String),
    Cancelled,
    /// Ended without an approval, before reviews stayed open through updates.
    Closed,
}

impl ReviewState {
    pub fn label(&self) -> String {
        match self {
            Self::WaitingOnReviewer => "Review requested".into(),
            Self::ChangesRequested => "Changes requested".into(),
            Self::Approved => "Approved".into(),
            Self::Merged => "Merged".into(),
            Self::Chose(choice) => choice.clone(),
            Self::Cancelled => "Cancelled".into(),
            Self::Closed => "Closed".into(),
        }
    }

    /// Whether it still takes comments and an answer.
    pub fn is_open(&self) -> bool {
        matches!(self, Self::WaitingOnReviewer | Self::ChangesRequested)
    }
}

impl Task {
    /// The review it is, if it's one.
    pub fn review_request(&self) -> Option<&ReviewRequest> {
        match &self.kind {
            TaskKind::Review(request) => Some(request),
            TaskKind::Work => None,
        }
    }

    /// Where it stands as a review; none for work.
    pub fn review_state(&self) -> Option<ReviewState> {
        let request = self.review_request()?;
        Some(match (self.status, request.answer.as_ref().map(|answer| &answer.verdict)) {
            (Status::Cancelled, _) => ReviewState::Cancelled,
            (Status::Done, Some(Verdict::Approved)) => ReviewState::Approved,
            (Status::Done, Some(Verdict::Merge)) => ReviewState::Merged,
            (Status::Done, Some(Verdict::Chose(choice))) => ReviewState::Chose(choice.clone()),
            (Status::Done, _) => ReviewState::Closed,
            _ if request.waiting_on == WaitingOn::Author => ReviewState::ChangesRequested,
            _ => ReviewState::WaitingOnReviewer,
        })
    }

    /// Whether it's an open review that waits on its reviewer.
    pub fn awaits_reviewer(&self) -> bool {
        !self.deleted && self.review_state() == Some(ReviewState::WaitingOnReviewer)
    }
}

/// The branch pair and the committed comparison recorded at a review request.
/// The branch refs move separately from this historical snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSnapshot {
    /// The commit the changes are compared with: where the work left its base branch.
    pub base: String,
    /// The work's head commit.
    pub head: String,
    /// The branch the work is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The branch the work left, such as `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    /// The files that differ, with their versions at the head.
    pub files: Vec<ReviewFile>,
    /// The work's commits since its base, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<ReviewCommit>,
    /// When it was taken, in Unix seconds.
    pub at: i64,
}

/// A file a review's work changed, as it was when the review was last asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFile {
    pub path: String,
    /// Its git blob id, or "deleted" for a file the work deleted.
    pub blob: String,
}

/// The one commit a review's work became on its base branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeCommit {
    pub commit: String,
    pub subject: String,
    /// When it was reported, in Unix seconds.
    pub at: i64,
}

impl MergeCommit {
    pub fn short_id(&self) -> &str {
        self.commit.get(..7).unwrap_or(&self.commit)
    }
}

/// A commit of a review's work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCommit {
    pub id: String,
    pub subject: String,
    /// Unix seconds.
    pub time: i64,
}

/// A conversation on a review: on a line or a range of lines of a file, on
/// a file, or on the review as a whole. Whoever reviews and whoever asked
/// both reply in it and resolve it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentThread {
    /// Its number in its review, from 1: how replies name it.
    pub id: u64,
    /// The file it's on; none for a thread on the review as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The line, numbered in the file as it was when written (or, on the
    /// old side, as it was before the work); none for a whole file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// The last line, when it's on a range of lines from `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// Whether it's on the old side of a diff: a removed line.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub old_side: bool,
    /// The lines it was written on, as they were then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// What was said, oldest first; never empty.
    pub comments: Vec<ThreadComment>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolved: bool,
    /// Its lines changed in an update since it was written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outdated: bool,
}

impl CommentThread {
    /// Where it is: as [`LineComment::place`], or "the review" for one on the whole.
    pub fn place(&self) -> String {
        let Some(path) = &self.path else { return "the review".into() };
        place(path, self.line, self.end_line, self.old_side)
    }

    /// The last line it's on: `end_line`, or else `line`.
    pub fn last_line(&self) -> Option<u32> {
        self.end_line.or(self.line)
    }

    /// Resolved, or outdated: shown folded away.
    pub fn is_settled(&self) -> bool {
        self.resolved || self.outdated
    }
}

/// One comment in a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadComment {
    pub by: Actor,
    /// Unix seconds.
    pub at: i64,
    pub text: String,
}

/// Something that happened to a review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewEvent {
    /// Unix seconds.
    pub at: i64,
    pub by: Actor,
    #[serde(flatten)]
    pub what: ReviewChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ReviewChange {
    /// It was asked for.
    Requested,
    /// Its author changed the work and asked again: what they said changed,
    /// and the files that did since it was last asked for.
    Updated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changed: Vec<String>,
    },
    /// Its reviewer sent their comments, with a verdict or (`Verdict::Commented`) without.
    Submitted {
        verdict: Verdict,
        /// The comment on the whole.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        comment: Option<String>,
        /// The threads it started.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        threads: Vec<u64>,
    },
    /// A thread was started outside a reviewer's answer.
    Commented {
        thread: u64,
    },
    Resolved {
        thread: u64,
    },
    Reopened {
        thread: u64,
    },
    /// Its work is in the base branch as this commit.
    Merged {
        commit: String,
        subject: String,
    },
    Cancelled,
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
        /// An old review's saved blob id, retained when reading and writing its record.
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
    /// Comments sent without a verdict: the review stands as it did.
    Commented,
    /// Merge the work without a review.
    Merge,
    /// Closed without merging: the work was dropped, or something else replaced it.
    Closed,
}

impl Verdict {
    /// Whether it ends the review.
    pub fn ends(&self) -> bool {
        matches!(self, Self::Approved | Self::Chose(_) | Self::Merge | Self::Closed)
    }

    /// Whether it asks for the work to be merged into its base branch.
    pub fn merges(&self) -> bool {
        matches!(self, Self::Approved | Self::Merge)
    }

    /// As a review's answer reads: "approved", "changes requested".
    pub fn label(&self) -> String {
        match self {
            Self::Approved => "approved".into(),
            Self::ChangesRequested => "changes requested".into(),
            Self::Chose(choice) => format!("chose {choice}"),
            Self::Commented => "comments".into(),
            Self::Merge => "merge without review".into(),
            Self::Closed => "closed".into(),
        }
    }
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
    /// The lines it's on, as they were when it was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The review it was first made in, when it was carried over from one
    /// (before reviews stayed open through updates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<TaskId>,
}

impl LineComment {
    /// Where it is: `path:line`, `path:first-last`, `path (removed line n)`,
    /// `path (removed lines n-m)`, or the path.
    pub fn place(&self) -> String {
        place(&self.path, self.line, self.end_line, self.old_side)
    }

    /// The last line it's on: `end_line`, or else `line`.
    pub fn last_line(&self) -> Option<u32> {
        self.end_line.or(self.line)
    }
}

fn place(path: &str, line: Option<u32>, end_line: Option<u32>, old_side: bool) -> String {
    let Some(line) = line else { return path.to_owned() };
    match (end_line.filter(|end| *end != line), old_side) {
        (None, false) => format!("{path}:{line}"),
        (Some(end), false) => format!("{path}:{line}-{end}"),
        (None, true) => format!("{path} (removed line {line})"),
        (Some(end), true) => format!("{path} (removed lines {line}-{end})"),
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
        assert_eq!(task.watchers, []);
    }

    #[test]
    fn the_operator_reads_as_a_person() {
        let task: Task = serde_json::from_str(
            r#"{"id":"t1","title":"Fix it","created_by":{"type":"operator"},"created":1,"updated":2,
                "assignee":{"type":"operator"},"review":{"type":"bot","id":"hubie"},
                "watchers":[{"type":"bot","id":"hubie"},{"type":"agent","thread":{"project":"/p","id":"a"}},{"type":"operator"}]}"#,
        )
        .unwrap();
        assert_eq!(task.assignee, Assignee::operator());
        assert_eq!(task.watchers, [Party::Bot { id: "hubie".into() }, Party::operator()]);
        assert_eq!(
            serde_json::to_value(&task.assignee).unwrap(),
            serde_json::json!({"type": "person", "id": "operator"})
        );
        assert_eq!(Party::operator().actor(), Some(Actor::Operator));
        assert_eq!(Party::Person { id: "ada".into() }.actor(), None);
        assert_eq!(Actor::Bot { id: "hubie".into() }.party(), Some(Party::Bot { id: "hubie".into() }));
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
            code: None,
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
