//! What a task is: its fields, who it's for, where it stands, and the
//! threads it's worked on in.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use ar_agents::AgentKind;

use crate::remote::{Remote, RemoteId};

/// The bit that marks an id as a hosted item's (`h42`, `q42`): numbered from
/// its own counter so a hosted item never takes a local number. Kept well
/// under 2^53, so the number survives a reader that uses floats.
pub(crate) const HOSTED: u64 = 1 << 40;

/// A ticket's id: `AH-42` (Agent Hub) as people and agents see and write it,
/// a key like a tracker's. The store keys it as [`Self::key`], `t42`. A
/// hosted ticket (Linear's) has an id of its own namespace, `h42`; what shows
/// of it is [`Task::key`], its key there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(pub u64);

impl TaskId {
    /// What comes before the number where it's shown: `AH-42`.
    pub const PREFIX: &str = "AH-";

    /// The id of the `n`th hosted ticket.
    pub fn hosted(n: u64) -> Self {
        Self(HOSTED | n)
    }

    /// Whether it's in the hosted namespace.
    pub fn is_hosted(self) -> bool {
        self.0 & HOSTED != 0
    }

    /// Its number within its namespace.
    pub fn number(self) -> u64 {
        self.0 & !HOSTED
    }

    /// How the store keys it, in rows, history entries, its files' folder
    /// and what other rows say of it: `t42`, or `h42` when hosted.
    pub fn key(self) -> String {
        format!("{}{}", if self.is_hosted() { 'h' } else { 't' }, self.number())
    }

    /// The ticket a word of text names: `AH-42` in any case or, as before
    /// keys, `t42` (and `h42`, a hosted one's stored key); not a bare number.
    pub fn named(word: &str) -> Option<Self> {
        if let Some(digits) = word.strip_prefix(['h', 'H']) {
            return number(digits).map(Self::hosted);
        }
        let digits = strip_key(word, Self::PREFIX).or_else(|| word.strip_prefix(['t', 'T']))?;
        number(digits).map(Self)
    }
}

/// `AH-42`; a hosted id has no number people know, so it shows as its stored
/// key. Callers holding the ticket show [`Task::key`] instead.
impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_hosted() { f.write_str(&self.key()) } else { write!(f, "{}{}", Self::PREFIX, self.0) }
    }
}

/// Reads `AH-42` in any case, and the forms people and agents wrote before
/// keys: `t42` and `42`.
impl FromStr for TaskId {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if let Some(n) = text.strip_prefix(['h', 'H']).and_then(number) {
            return Ok(Self::hosted(n));
        }
        let digits = strip_key(text, Self::PREFIX).or_else(|| text.strip_prefix(['t', 'T'])).unwrap_or(text);
        number(digits).map(Self).ok_or_else(|| format!("{text} isn't a ticket id, such as AH-42"))
    }
}

/// `text` after `prefix` (such as `AH-`), in any case.
pub(crate) fn strip_key<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

/// An id's number: digits only, no sign.
pub(crate) fn number(digits: &str) -> Option<u64> {
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

impl Serialize for TaskId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.key())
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
    /// The repo folder it belongs to; none for a bot's task across repos.
    #[serde(default)]
    pub repo: Option<PathBuf>,
    /// The project it's part of, one at most ([`crate::projects`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<crate::projects::ProjectId>,
    #[serde(default)]
    pub assignee: Assignee,
    /// On a hosted ticket, the local party it's handed to (a bot): never synced, so the host
    /// keeps showing its assignee ([`Task::works_for`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate: Option<Party>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentSpec>,
    /// The agent and model that plan it, instead of the planner Settings names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner: Option<AgentSpec>,
    /// Runs its agent's strongest model, unless it names a model.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strongest: bool,
    /// What its agent ran with, as the agent reported it: for showing only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran: Option<Ran>,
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
    /// Who a comment mentioned and who hasn't commented since: each heard of
    /// it, the operator finds it waiting on them, and while it's
    /// [`Status::Blocked`] it waits on them (see [`crate::mentions`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asked: Vec<Party>,
    /// The status it had before it was blocked, which its owner moves it
    /// back to once they have their answer; set while it's [`Status::Blocked`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unblocks_to: Option<Status>,
    /// Those it waited on who answered while it's [`Status::Blocked`], in the
    /// order they did: it stays blocked, waiting on its owner to move it on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answered: Vec<Party>,
    #[serde(default)]
    pub threads: TaskThreads,
    /// Where it lives when it's on a host, such as Linear; none for a local one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<Remote>,
    /// Other keys that name it: those its host called it before, and its
    /// `AH-N` if it was moved there. A hosted ticket is found by them too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// The state it's in on its host, by its own name and colour (`QA`),
    /// which its status maps to: shown on hover over the status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_state: Option<RemoteState>,
    /// The files kept with it, in the order they were added: those its
    /// description and comments embed, and others (see [`crate::files`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<TaskFile>,
    /// Documents linked from this ticket. The library resolves their titles.
    #[serde(default)]
    pub documents: Vec<crate::documents::DocLink>,
    /// What the work ended with.
    #[serde(default)]
    pub outcome: Option<String>,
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
    /// What shows as its key: its key on its host (`WW-9514`), else `AH-155`.
    pub fn key(&self) -> String {
        match &self.remote {
            // Created here and not yet on its host: no key to show until the host answers.
            Some(remote) => remote.key.clone().unwrap_or_else(|| remote.host.label().to_owned()),
            None => self.id.to_string(),
        }
    }

    /// Whether it's still to be done: neither done nor cancelled.
    pub fn is_open(&self) -> bool {
        !self.deleted && self.status.is_open()
    }

    /// Whether its stalled agent is the operator's to look at: a bot's task is
    /// the bot's to follow, so it isn't marked for the operator.
    pub fn idle_for_operator(&self) -> bool {
        self.idle && !matches!(self.works_for(), Assignee::Bot { .. })
    }

    /// Whether `thread` works on it, executing it or attached.
    pub fn has_thread(&self, thread: &ThreadRef) -> bool {
        self.threads.executing.as_ref() == Some(thread)
            || self.threads.planner.as_ref() == Some(thread)
            || self.threads.attached.contains(thread)
    }

    /// Whether its plan is being made: it's in Planning, or blocked on its owner's decision
    /// on the plan (which goes back to Planning when they send it back).
    pub fn in_plan_flow(&self) -> bool {
        self.status == Status::Planning
            || (self.status == Status::Blocked && self.unblocks_to == Some(Status::Planning))
    }

    /// Who owns it, and so decides its plan: the party it works for, or the operator when it has none.
    pub fn owner(&self) -> Party {
        self.works_for().party().unwrap_or_else(Party::operator)
    }

    /// Who has it as it's shown and picked here: the bot it's delegated to, else its assignee.
    pub fn handler(&self) -> Assignee {
        self.delegate.clone().map_or_else(|| self.assignee.clone(), Assignee::from)
    }

    /// The party it works for, which routing reads instead of the assignee: on a hosted ticket
    /// its delegate if set, else the operator (a teammate who doesn't run this app can't be
    /// waited on); on a local one its assignee.
    pub fn works_for(&self) -> Assignee {
        if let Some(delegate) = &self.delegate {
            Assignee::from(delegate.clone())
        } else if self.remote.is_some() {
            Assignee::operator()
        } else {
            self.assignee.clone()
        }
    }

    /// Who it waits on while it's blocked: the parties asked, in the order
    /// they were, until one of them answers ([`Task::answered`]).
    pub fn waiting_on(&self) -> &[Party] {
        if self.status == Status::Blocked && self.answered.is_empty() { &self.asked } else { &[] }
    }

    /// Who answered while it's blocked: it waits on its owner (its assignee,
    /// or the agent working on it) to move it on.
    pub fn answered(&self) -> &[Party] {
        if self.status == Status::Blocked { &self.answered } else { &[] }
    }

    /// The ticket's assignment, or the user's default for a ticket without one.
    pub fn agent_for_start(&self, default: AgentKind) -> AgentSpec {
        self.agent.clone().unwrap_or(AgentSpec { kind: default, model: None, effort: None })
    }

    /// Whether an agent is assigned or already works on the ticket.
    pub fn has_agent(&self) -> bool {
        self.agent.is_some() || self.threads.executing.is_some()
    }

    /// Whether its finished work waits in review on the party it works for: an agent
    /// does it on someone's behalf. Other work is done once it's completed.
    pub fn goes_to_assignee(&self) -> bool {
        self.has_agent() && self.works_for() != Assignee::Unassigned
    }
}

/// A workflow state as its host names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteState {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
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

/// What a task's agent ran with, as its sessions reported it: the agent,
/// the models it used (a cheaper one may implement what a stronger one
/// planned, and helpers may use others) and the effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ran {
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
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
    /// Someone else, known from a host (a Linear teammate): they never act
    /// here, they're only named as who did something there.
    Person {
        id: String,
    },
    /// A host itself, when it didn't say who: Linear changed the ticket.
    Host {
        host: crate::remote::Host,
    },
}

impl Actor {
    /// The party it is: the operator, a bot, or a teammate. An agent, the app and a host act for others.
    pub fn party(&self) -> Option<Party> {
        match self {
            Self::Operator => Some(Party::operator()),
            Self::Bot { id } => Some(Party::Bot { id: id.clone() }),
            Self::Person { id } => Some(Party::Person { id: id.clone() }),
            Self::Agent { .. } | Self::App | Self::Host { .. } => None,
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
    /// Its plan is being written: moving a ticket here starts a planner run,
    /// which writes the plan as the ticket's Plan and blocks it on its owner.
    Planning,
    /// Being worked on: moving an agent's task here starts its agent.
    /// Written `in_progress` before it was renamed.
    #[serde(alias = "in_progress")]
    InDevelopment,
    /// Waits on a response from someone a comment mentioned and asked
    /// ([`Task::asked`]). Their answer goes to its owner, who moves it on.
    Blocked,
    /// The finished work waits on its assignee.
    InReview,
    Done,
    Cancelled,
}

impl Status {
    pub const ALL: [Self; 8] = [
        Self::Backlog,
        Self::ToDo,
        Self::Planning,
        Self::InDevelopment,
        Self::Blocked,
        Self::InReview,
        Self::Done,
        Self::Cancelled,
    ];

    pub fn is_open(self) -> bool {
        !matches!(self, Self::Done | Self::Cancelled)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Backlog => "Backlog",
            Self::ToDo => "To do",
            Self::Planning => "Planning",
            Self::InDevelopment => "In development",
            Self::Blocked => "Blocked",
            Self::InReview => "In review",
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

/// A thread, by its repo folder and id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ThreadRef {
    #[serde(alias = "project")]
    pub repo: PathBuf,
    pub id: String,
}

/// The threads a task is worked on in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskThreads {
    /// The one thread whose state drives the task.
    #[serde(default)]
    pub executing: Option<ThreadRef>,
    /// The planner's thread, which writes its Plan while it's in Planning. It never
    /// drives the task: its turns don't move it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner: Option<ThreadRef>,
    /// Threads shown with the task for context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached: Vec<ThreadRef>,
}

/// What a review ([`crate::review::CodeReview`]) asks to look at, the
/// conversation on it (comment threads and what happened, in order) and who
/// it waits on. It stays open through the author's updates until it's
/// approved or cancelled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted: Option<crate::review::HostedReview>,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ReviewItem>,
    /// Answers to pick from, when the request is a question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// Who it waits on while it's open.
    #[serde(default, skip_serializing_if = "WaitingOn::is_reviewer")]
    pub waiting_on: WaitingOn,
    /// The comment threads on it, in the order they were started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<CommentThread>,
    /// What happened to it, oldest first: asked, updated, answered, commented on, threads resolved.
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
    /// The git connector's pin of the work its last request asked for:
    /// none for a review that came with its snapshot. Until it's pinned,
    /// the review can't be approved or merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<PinState>,
    /// The task ids it had when reviews were tasks: its own and those of
    /// the follow-ups made part of it. They still name it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<TaskId>,
    /// The answer that ended it: approved, or a choice.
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

    /// Whether what it shows waits on the git connector's pin of its last
    /// request, or that failed: it can't be approved or merged until it's pinned.
    pub fn unpinned(&self) -> bool {
        self.pin.as_ref().is_some_and(|pin| !pin.pinned)
    }

    /// Why its last request couldn't be pinned, when it couldn't.
    pub fn pin_error(&self) -> Option<&str> {
        self.pin.as_ref().filter(|pin| !pin.pinned).and_then(|pin| pin.error.as_deref())
    }

    /// Why review `id` can't be approved or merged yet, when that's because
    /// its last request isn't pinned.
    pub fn unpinned_reason(&self, id: impl fmt::Display) -> Option<String> {
        if !self.unpinned() {
            return None;
        }
        Some(match self.pin_error() {
            Some(error) => format!(
                "Review {id}'s diff couldn't be pinned ({error}): it can't be approved or merged until its author \
                 calls request_review again"
            ),
            None => format!("Review {id} is still pinning its diff: approve or merge it once it's pinned"),
        })
    }

    /// Why a merge of review `id` can't be reported yet, when its last
    /// request isn't pinned: for its author, who asks again when the pin failed.
    pub fn unpinned_merge_reason(&self, id: impl fmt::Display) -> Option<String> {
        if !self.unpinned() {
            return None;
        }
        Some(match self.pin_error() {
            Some(error) => format!(
                "Review {id} has no pinned diff: {}. Ask for the review again with request_review.",
                error.trim().trim_end_matches('.')
            ),
            None => format!("Review {id} is still pinning its diff: report the merge once it's pinned."),
        })
    }

    /// Whether it was approved (or its merge asked for) and its work isn't merged yet.
    pub fn awaits_merge(&self) -> bool {
        self.merged.is_none() && self.merges().is_some() && self.answer.as_ref().is_some_and(|a| a.verdict.merges())
    }

    /// When something last happened to it (it was asked for, updated or
    /// answered, or something was said in it or a thread), in Unix seconds; none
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

/// Where the git connector's pin of a review's last request is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinState {
    /// Which request it is, counting the review's requests that asked for a
    /// pin from 1: the connector's result for any other is stale.
    pub ask: u64,
    /// The branch the work merges into, as the request named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The head branch the request named; none follows the folder's checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Whether it's pinned: the snapshot is the request's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Why it couldn't be pinned, when it couldn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
    /// Who wrote it, as git has them; empty for a commit kept before reviews kept them.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
}

impl ReviewCommit {
    pub fn short_id(&self) -> &str {
        self.id.get(..7).unwrap_or(&self.id)
    }
}

/// A conversation on a review: on a line or a range of lines of a file, or
/// on a file. Whoever reviews and whoever asked both reply in it and resolve
/// it. What's said on the review as a whole is a [`ReviewChange::Comment`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentThread {
    /// Its number in its review, from 1: how replies name it.
    pub id: u64,
    /// The file it's on; none only for a thread on the review as a whole from
    /// before those were comments (`2026_12_09_general_comments_as_comments`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The line, numbered in the file as it was when written (or, on the
    /// old side, as it was before the work); none for a whole file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// The last line, when it's on a range of lines from `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// Whether its last line is on the old side of a diff: a removed line.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub old_side: bool,
    /// The side `line` is on, for a range that starts on the other side
    /// from where it ends (see [`LineRange`]); none for the same side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_old_side: Option<bool>,
    /// The lines it was written on, as they were then; for a range across
    /// both sides, the diff's lines with their markers (see [`LineRange::crosses_sides`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// What was said, oldest first; never empty.
    pub comments: Vec<ThreadComment>,
    /// Its identity on the review's host, once it's there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolved: bool,
    /// Its lines changed in an update since it was written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outdated: bool,
}

impl CommentThread {
    /// Thread `id`, started with `comment` on `lines` of `path` (none: the
    /// whole file) that read `code`.
    pub fn start(
        id: u64,
        path: String,
        lines: Option<LineRange>,
        code: Option<String>,
        comment: ThreadComment,
    ) -> Self {
        let (line, end_line, old_side, start_old_side) = LineRange::fields(lines);
        Self {
            remote: None,
            id,
            path: Some(path).filter(|path| !path.is_empty()),
            line,
            end_line,
            old_side,
            start_old_side,
            code,
            comments: vec![comment],
            resolved: false,
            outdated: false,
        }
    }

    /// Adds a reply (reopening a resolved thread), or resolves the thread.
    /// Returns the new state if it changed.
    pub(crate) fn reply(&mut self, said: Option<ThreadComment>, resolve: Option<bool>) -> Option<bool> {
        let replied = said.is_some();
        self.comments.extend(said);
        let resolved = resolve.or(replied.then_some(false)).filter(|resolved| *resolved != self.resolved)?;
        self.resolved = resolved;
        Some(resolved)
    }

    /// Where it is: as [`LineComment::place`], or "the review" for one on the whole.
    pub fn place(&self) -> String {
        let Some(path) = &self.path else { return "the review".into() };
        place(path, self.lines())
    }

    /// The last line it's on: `end_line`, or else `line`.
    pub fn last_line(&self) -> Option<u32> {
        self.end_line.or(self.line)
    }

    /// The lines it's on; none for a whole file or the review.
    pub fn lines(&self) -> Option<LineRange> {
        LineRange::stored(self.line, self.end_line, self.old_side, self.start_old_side)
    }

    /// Puts it on `lines`, or (none) on its whole file.
    pub fn set_lines(&mut self, lines: Option<LineRange>) {
        (self.line, self.end_line, self.old_side, self.start_old_side) = LineRange::fields(lines);
    }

    /// The diff's lines it's on, with their markers, when they cross both
    /// sides: neither version of the file has them all.
    pub fn diff_excerpt(&self) -> Option<&str> {
        self.code.as_deref().filter(|_| self.lines().is_some_and(LineRange::crosses_sides))
    }

    /// [`Self::diff_excerpt`] as a block for an agent to read, starting on a
    /// line of its own, each line after `indent`; empty without one.
    pub fn excerpt_block(&self, indent: &str) -> String {
        let Some(code) = self.diff_excerpt() else { return String::new() };
        let mut block = format!("\n{indent}```diff");
        for line in code.lines() {
            block.push('\n');
            block.push_str(indent);
            block.push_str(line);
        }
        block.push('\n');
        block.push_str(indent);
        block.push_str("```");
        block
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
    /// Its identity on its item's host, once it's there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteId>,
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

/// The three commits recorded when a review was requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewVersion {
    pub target_tip: String,
    pub merge_base: String,
    pub head: String,
}

impl ReviewVersion {
    pub fn short_head(&self) -> &str {
        self.head.get(..7).unwrap_or(&self.head)
    }
}

impl ReviewEvent {
    pub fn version(&self) -> Option<&ReviewVersion> {
        match &self.what {
            ReviewChange::Requested { version } | ReviewChange::Updated { version, .. } => version.as_ref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ReviewChange {
    /// It was asked for.
    Requested {
        version: Option<ReviewVersion>,
    },
    /// Its author changed the work and asked its reviewers again, with the
    /// files that changed since it was last asked for. As on a pull request,
    /// the commits pushed show by themselves, and what the author said goes
    /// as a [`Self::Comment`] of its own after it.
    Updated {
        version: Option<ReviewVersion>,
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
        /// The comments in this round, in order, including replies in existing threads.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        round: Option<Vec<SubmittedComment>>,
        /// The round's identity on the review's host (a pull request review), once it's there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<RemoteId>,
    },
    /// A thread on a file was started outside a reviewer's answer.
    Commented {
        thread: u64,
    },
    /// A single comment on the review's conversation. Answered with
    /// another conversation comment and never resolved.
    Comment {
        text: String,
        /// Its identity on the review's host, once it's there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<RemoteId>,
    },
    Resolved {
        thread: u64,
    },
    Reopened {
        thread: u64,
    },
    /// `party` was asked to review it too, with what they were told.
    ReviewerAdded {
        party: Party,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replies: Vec<ReviewReply>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewReply {
    pub thread: u64,
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolve: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmittedComment {
    pub thread: u64,
    pub index: usize,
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
    /// Whether its last line is on the old side of a diff: a removed line.
    #[serde(default)]
    pub old_side: bool,
    /// The side `line` is on, for a range that starts on the other side
    /// from where it ends (see [`LineRange`]); none for the same side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_old_side: Option<bool>,
    pub text: String,
    /// The lines it's on, as they were when it was written; for a range
    /// across both sides, the diff's lines with their markers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The review it was first made in, when it was carried over from one
    /// (before reviews stayed open through updates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<TaskId>,
}

impl LineComment {
    /// A comment on `lines` of `path`, or (none) on the whole file.
    pub fn on(path: String, lines: Option<LineRange>, text: String, code: Option<String>) -> Self {
        let (line, end_line, old_side, start_old_side) = LineRange::fields(lines);
        Self { path, line, end_line, old_side, start_old_side, text, code, from: None }
    }

    /// Where it is: `path:line`, `path:first-last`, `path (removed line n)`,
    /// `path (removed lines n-m)`, `path:L45–R894` across both sides, or the path.
    pub fn place(&self) -> String {
        place(&self.path, self.lines())
    }

    /// The last line it's on: `end_line`, or else `line`.
    pub fn last_line(&self) -> Option<u32> {
        self.end_line.or(self.line)
    }

    /// The lines it's on; none for a whole file.
    pub fn lines(&self) -> Option<LineRange> {
        LineRange::stored(self.line, self.end_line, self.old_side, self.start_old_side)
    }
}

/// The lines a comment is on, as GitHub's API gives them: from `start_line`
/// on its start side to `line` on its side, each side old (a removed line,
/// numbered in the file as it was) or new (any other, numbered as it is).
/// A range on one side reads from its first line to its last; one across
/// both, from where it starts to where it ends as a unified diff shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    pub start_old_side: bool,
    pub start_line: u32,
    pub old_side: bool,
    pub line: u32,
}

impl LineRange {
    /// One line.
    pub fn one(old_side: bool, line: u32) -> Self {
        Self { start_old_side: old_side, start_line: line, old_side, line }
    }

    /// From `start_line` on its side to `line` on its side; on one side,
    /// whichever of them comes first starts it.
    pub fn new(start_old_side: bool, start_line: u32, old_side: bool, line: u32) -> Self {
        let range = Self { start_old_side, start_line, old_side, line };
        if range.crosses_sides() || start_line <= line {
            range
        } else {
            Self { start_line: line, line: start_line, ..range }
        }
    }

    /// Whether it starts on one side of the diff and ends on the other.
    pub fn crosses_sides(self) -> bool {
        self.start_old_side != self.old_side
    }

    /// Whether any of its lines are on the new side: the file as it is.
    pub fn has_new_side(self) -> bool {
        !self.old_side || !self.start_old_side
    }

    /// As a comment box says it: "R4", "R67–R72", "L45–R894".
    pub fn label(self) -> String {
        let letter = |old: bool| if old { 'L' } else { 'R' };
        let (start, end) = (letter(self.start_old_side), letter(self.old_side));
        if self.start_line == self.line && !self.crosses_sides() {
            format!("{end}{}", self.line)
        } else {
            format!("{start}{}–{end}{}", self.start_line, self.line)
        }
    }

    /// The range a comment's fields store: `line` is where it starts and
    /// `end_line` where it ends, on `old_side`, and `start_old_side` the
    /// side it starts on when that's the other. Stored before ranges
    /// crossed sides, a comment has no start side: it starts on its side.
    fn stored(line: Option<u32>, end_line: Option<u32>, old_side: bool, start_old_side: Option<bool>) -> Option<Self> {
        let start_line = line?;
        let start_old_side = start_old_side.unwrap_or(old_side);
        Some(Self { start_old_side, start_line, old_side, line: end_line.unwrap_or(start_line) })
    }

    /// The fields that store `lines`, as [`Self::stored`] reads them.
    fn fields(lines: Option<Self>) -> (Option<u32>, Option<u32>, bool, Option<bool>) {
        let Some(lines) = lines else { return (None, None, false, None) };
        let crosses = lines.crosses_sides();
        let end_line = (crosses || lines.line != lines.start_line).then_some(lines.line);
        (Some(lines.start_line), end_line, lines.old_side, crosses.then_some(lines.start_old_side))
    }
}

fn place(path: &str, lines: Option<LineRange>) -> String {
    let Some(lines) = lines else { return path.to_owned() };
    let LineRange { start_line: line, line: end, old_side, .. } = lines;
    match (lines.crosses_sides(), end != line, old_side) {
        (true, _, _) => format!("{path}:{}", lines.label()),
        (false, false, false) => format!("{path}:{line}"),
        (false, true, false) => format!("{path}:{line}-{end}"),
        (false, false, true) => format!("{path} (removed line {line})"),
        (false, true, true) => format!("{path} (removed lines {line}-{end})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_show_as_keys_read_old_forms_too_and_keep_their_stored_form() {
        assert_eq!(TaskId(42).to_string(), "AH-42");
        assert_eq!(TaskId(42).key(), "t42");
        assert_eq!("AH-42".parse::<TaskId>(), Ok(TaskId(42)));
        assert_eq!(" ah-7 ".parse::<TaskId>(), Ok(TaskId(7)));
        assert_eq!("t42".parse::<TaskId>(), Ok(TaskId(42)));
        assert_eq!(" T7 ".parse::<TaskId>(), Ok(TaskId(7)));
        assert_eq!("12".parse::<TaskId>(), Ok(TaskId(12)));
        for wrong in ["tx", "AH-", "AH-+3", "CR-3", "WW-9512", "r3", "AH42"] {
            assert!(wrong.parse::<TaskId>().is_err(), "{wrong}");
        }
        assert_eq!(serde_json::to_string(&TaskId(3)).unwrap(), "\"t3\"");
        assert_eq!(serde_json::from_str::<TaskId>("\"t3\"").unwrap(), TaskId(3));
    }

    #[test]
    fn hosted_ids_have_their_own_namespace_and_stay_small() {
        let hosted = TaskId::hosted(42);
        assert!(hosted.is_hosted() && !TaskId(42).is_hosted());
        assert_eq!(hosted.number(), 42);
        assert_eq!(hosted.key(), "h42");
        assert_eq!(hosted.to_string(), "h42", "what shows of a bare id; a ticket shows its key");
        assert_eq!("h42".parse::<TaskId>(), Ok(hosted));
        assert_eq!(TaskId::named("H42"), Some(hosted));
        assert_ne!(hosted, TaskId(42));
        assert_eq!(serde_json::to_string(&hosted).unwrap(), "\"h42\"");
        assert_eq!(serde_json::from_str::<TaskId>("\"h42\"").unwrap(), hosted);
        // A number that a float reader keeps exactly.
        assert!(hosted.0 < (1 << 53));
        let review = crate::ReviewId::hosted(3);
        assert_eq!((review.key(), review.is_hosted()), ("q3".to_owned(), true));
        assert_eq!("q3".parse::<crate::ReviewId>(), Ok(review));
        assert_eq!("CR-3".parse::<crate::ReviewId>(), Ok(crate::ReviewId(3)));
    }

    #[test]
    fn a_task_shows_its_key_on_its_host_else_its_number() {
        let mut task: Task = serde_json::from_str(
            r#"{"id":"h1","title":"Fix it","created_by":{"type":"operator"},"created":1,"updated":2}"#,
        )
        .unwrap();
        task.id = TaskId(155);
        assert_eq!(task.key(), "AH-155");
        task.id = TaskId::hosted(1);
        let mut remote = Remote::new(crate::Host::Linear, "work");
        task.remote = Some(remote.clone());
        assert_eq!(task.key(), "Linear", "on its host but not keyed yet: never its stored id");
        remote.key = Some("WW-9514".into());
        task.remote = Some(remote);
        assert_eq!(task.key(), "WW-9514");
        let round: Task = serde_json::from_str(&serde_json::to_string(&task).unwrap()).unwrap();
        assert_eq!(round, task);
    }

    #[test]
    fn a_task_reads_with_only_its_required_fields() {
        let task: Task = serde_json::from_str(
            r#"{"id":"t1","title":"Fix it","created_by":{"type":"operator"},"created":1,"updated":2,"later":true}"#,
        )
        .unwrap();
        assert_eq!(task.status, Status::Backlog);
        assert_eq!(task.assignee, Assignee::Unassigned);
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
            start_old_side: None,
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
    fn a_range_can_start_on_the_old_side_and_end_on_the_new() {
        let across = LineRange::new(true, 45, false, 894);
        assert!(across.crosses_sides());
        assert_eq!(across.label(), "L45–R894");
        let code = "-let a = 1;\n-let b = 2;\n+let ab = (1, 2);";
        let comment = LineComment::on("src/a.rs".into(), Some(across), "x".into(), Some(code.into()));
        assert_eq!(comment.lines(), Some(across));
        assert_eq!(comment.place(), "src/a.rs:L45–R894");
        // Its lines go in its fields, and come back from them through JSON.
        let json = serde_json::to_value(&comment).unwrap();
        assert_eq!((json["line"].clone(), json["end_line"].clone()), (45.into(), 894.into()));
        assert_eq!((json["old_side"].clone(), json["start_old_side"].clone()), (false.into(), true.into()));
        assert_eq!(serde_json::from_value::<LineComment>(json).unwrap(), comment);
        // Across sides, a range keeps its order, and its end on the same number.
        assert_eq!(LineRange::new(false, 9, true, 3).label(), "R9–L3");
        assert_eq!(LineRange::new(true, 7, false, 7).label(), "L7–R7");
        // On one side, it reads from its first line, as before.
        assert_eq!(LineRange::new(false, 72, false, 67).label(), "R67–R72");
        assert_eq!(LineRange::one(true, 3).label(), "L3");
        let same = LineComment::on("a".into(), Some(LineRange::new(false, 72, false, 67)), "x".into(), None);
        assert_eq!((same.line, same.end_line, same.start_old_side), (Some(67), Some(72), None));
        assert_eq!(serde_json::to_value(&same).unwrap().get("start_old_side"), None);
    }

    #[test]
    fn a_thread_stored_before_ranges_crossed_sides_starts_on_its_side() {
        let old: CommentThread = serde_json::from_str(
            r#"{"id":1,"path":"a.rs","line":3,"end_line":5,"old_side":true,"code":"x\ny\nz",
                "comments":[{"by":{"type":"operator"},"at":1,"text":"Why?"}]}"#,
        )
        .unwrap();
        assert_eq!(old.lines(), Some(LineRange::new(true, 3, true, 5)));
        assert_eq!(old.place(), "a.rs (removed lines 3-5)");
        assert_eq!(old.diff_excerpt(), None);
        let mut across = old.clone();
        across.set_lines(Some(LineRange::new(true, 3, false, 4)));
        assert_eq!(across.place(), "a.rs:L3–R4");
        assert_eq!(across.diff_excerpt(), Some("x\ny\nz"));
    }

    #[test]
    fn priorities_sort_most_urgent_first() {
        let mut priorities = [Priority::Low, Priority::Urgent, Priority::Normal, Priority::High];
        priorities.sort();
        assert_eq!(priorities, [Priority::Urgent, Priority::High, Priority::Normal, Priority::Low]);
    }
}
