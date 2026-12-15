//! All the tasks, and every change to them as an [`Op`] that keeps the
//! status rules: moving an agent's task into development starts its agent,
//! closing a parent's last subtask finishes it, cancelling a parent cancels
//! its subtasks, and completing an agent's work puts it in review, waiting on
//! its assignee. What a task waits for is for whoever plans the work to read:
//! it never moves a task by itself.
//!
//! The code reviews ([`CodeReview`]) are kept here too, beside the tasks
//! rather than among them, so a review and the ticket it drives change
//! together. A ticket has one open review at a time, as a pull request:
//! asking for it moves the ticket into review, asking again updates it,
//! requesting changes keeps it open and moves the ticket back into
//! development, approving work on a branch has it merged, and its merge
//! finishes the ticket. A review asked for in a thread that works on no
//! ticket is on that thread. Whom it waits on comes from where the work
//! came from ([`Run::first_reviewer`]), and anyone but its author can add
//! reviewers ([`Op::AddReviewer`]).
//!
//! An op is checked whole before anything changes ([`crate::permissions`],
//! then its own checks), so a refused op changes nothing. What changed comes
//! back as history [`Entry`]s, per task, for the store to append, and as
//! [`ReviewNews`] for the reviews.

use ar_agents::AgentKind;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::Serialize;
use serde_json::Value;

use ar_store::threads::{Participant, ThreadMeta, ThreadState};

use crate::history::{Cause, Change, Entry, Field, PlanEvent};
use crate::model::{
    Actor, AgentSpec, Assignee, CommentThread, LineRange, MergeCommit, Party, PinState, Priority, ReviewAnswer,
    ReviewChange, ReviewEvent, ReviewRequest, ReviewSnapshot, Status, SubmittedComment, Task, TaskFile, TaskId,
    TaskThreads, ThreadComment, ThreadRef, Verdict, WaitingOn,
};
use crate::permissions::{self, Role};
use crate::plan::Plan;
use crate::projects::ProjectId;
use crate::remote::{Host, Remote};
use crate::review::{CodeReview, NewReview, ReviewId, ReviewNews, ReviewOn, ReviewRef, ReviewStatus, Reviewer};
use crate::review_threads::{self, Texts};

/// A new task, as its creator describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewTask {
    pub title: String,
    pub purpose: String,
    pub repo: Option<PathBuf>,
    /// The project it's part of; it must be one in the lists ([`crate::projects`]).
    pub project: Option<ProjectId>,
    pub assignee: Assignee,
    pub agent: Option<AgentSpec>,
    /// Who plans it, instead of the planner Settings names.
    pub planner: Option<AgentSpec>,
    /// Runs its agent's strongest model, unless it names a model.
    pub strongest: bool,
    pub priority: Priority,
    pub parent: Option<TaskId>,
    pub blocked_by: Vec<TaskId>,
    /// Who watches it besides those who do by default (the operator, for
    /// work they make or are assigned).
    pub watchers: Vec<Party>,
    /// To do rather than backlog.
    pub ready: bool,
    /// Subscribe the creating bot or thread to task notices.
    pub watch: bool,
    /// The files its purpose embeds, kept with it ([`crate::files`]); each
    /// is added by its creator as it's made.
    pub files: Vec<TaskFile>,
    /// Its Plan's first version (Markdown), if it comes with one ([`crate::plan`]).
    pub plan: Option<String>,
    /// The host it's created on, instead of here.
    pub host: Option<Box<NewHost>>,
}

/// Where a new ticket is created when it isn't local: the host and its team as the caller
/// names them. The data layer resolves the connection and team and picks the host's id
/// ([`crate::data`]); a ticket made without them is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewHost {
    pub host: Option<Host>,
    /// A team's id, key or name; its id once resolved.
    pub team: String,
    pub connection: String,
    /// The id the ticket has on the host, chosen here so work on it queues behind its creation.
    pub id: String,
}

/// Changes to a task's own fields; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edit {
    pub title: Option<String>,
    pub purpose: Option<String>,
    pub repo: Option<Option<PathBuf>>,
    /// `Some(None)` takes it out of its project.
    pub project: Option<Option<ProjectId>>,
    pub priority: Option<Priority>,
    pub outcome: Option<Option<String>>,
    /// Whether it runs its agent's strongest model.
    pub strongest: Option<bool>,
    /// Who plans it; `Some(None)` goes back to the planner Settings names.
    pub planner: Option<Option<AgentSpec>>,
}

/// How an assignment changes the agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AgentChange {
    #[default]
    Keep,
    /// `None` removes the agent.
    Set(Option<AgentSpec>),
}

/// A change to the tasks. Ops live only while they're applied, so a large
/// [`Op::Create`] costs nothing worth boxing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Create(NewTask),
    Delete {
        id: TaskId,
        with_subtasks: bool,
    },
    /// Restores a task and optionally its subtasks from the same deletion.
    Restore {
        id: TaskId,
        with_subtasks: bool,
    },
    Edit {
        id: TaskId,
        edit: Edit,
    },
    /// Moves a task with an optional comment explaining why.
    SetStatus {
        id: TaskId,
        status: Status,
        comment: Option<String>,
    },
    Assign {
        id: TaskId,
        /// Omitted fields keep their current values.
        assignee: Option<Assignee>,
        agent: AgentChange,
    },
    SetParent {
        id: TaskId,
        parent: Option<TaskId>,
    },
    /// `id` waits for `by`.
    Block {
        id: TaskId,
        by: TaskId,
    },
    Unblock {
        id: TaskId,
        by: TaskId,
    },
    /// Links `thread`, as the one executing the task or for context.
    Attach {
        id: TaskId,
        thread: ThreadRef,
        executing: bool,
    },
    /// Starts work in the caller's existing thread, using its agent.
    PickUp {
        id: TaskId,
        thread: ThreadRef,
        /// The live agent's reported model if the thread has no explicit choice.
        reported_model: Option<String>,
    },
    Detach {
        id: TaskId,
        thread: ThreadRef,
    },
    /// Work on it began in `thread`, which now executes it.
    Start {
        id: TaskId,
        thread: ThreadRef,
    },
    /// The planner run for a ticket in Planning began in `thread`, which now plans it.
    StartPlanning {
        id: TaskId,
        thread: ThreadRef,
    },
    Comment {
        id: TaskId,
        text: String,
    },
    /// A comment a bot or agent posts to the ticket's host as the operator, at
    /// their request. It is a plain [`Op::Comment`] for the operator and for
    /// tickets with no host.
    CommentForOperator {
        id: TaskId,
        text: String,
    },
    /// Start or stop the acting bot or thread's subscription.
    SetWatch {
        id: TaskId,
        watch: bool,
    },
    /// Adds `party` to the task's watchers, or (`watch` false) takes them off.
    SetWatcher {
        id: TaskId,
        party: Party,
        watch: bool,
    },
    /// Keeps `files` with the task, already copied to its folder
    /// ([`crate::files::FileStore`]), as added by whoever applies it, now;
    /// with `comment`, a comment that embeds them, which is then what the
    /// history shows of them.
    AddFiles {
        id: TaskId,
        files: Vec<TaskFile>,
        comment: Option<String>,
    },
    /// Takes the file `file` (its id) off the task.
    RemoveFile {
        id: TaskId,
        file: String,
    },
    /// The work is finished: done, or in review when someone else reviews it.
    Complete {
        id: TaskId,
        outcome: String,
    },
    /// Asks for a review of a ticket's work, or of a thread's when it works
    /// on no ticket (`review`, with what it shows pinned in its snapshot):
    /// opens the review, or updates the one already open (or approved and
    /// not merged yet), which then waits on its reviewer again. `texts` has
    /// the files with threads on their lines as they are now, to tell which
    /// threads are outdated.
    RequestReview {
        review: NewReview,
        texts: Texts,
    },
    /// Asks `party` to review `id` too, telling them `note`: it then waits
    /// on them as well, and they hear of it. Its author can't.
    AddReviewer {
        id: ReviewId,
        party: Party,
        note: Option<String>,
    },
    /// Pins what review `id` shows, when it has no snapshot yet: a review
    /// from before they were pinned (the app, once it found what it showed).
    PinReview {
        id: ReviewId,
        snapshot: ReviewSnapshot,
    },
    /// The git connector pinned what review `id` shows, as its last request
    /// asked (`NewReview::pin`): its snapshot is `snapshot` from now on, and
    /// the threads whose lines changed are outdated (`texts` has the files
    /// with threads on their lines as they are at its head). Threads after
    /// `threads` (the last when it was asked) were started on the work as
    /// it's pinned now, and stay as they are. `version` is what the request
    /// compared, for its timeline event. `ask` is the request it answers
    /// ([`crate::model::PinState::ask`]): a result for an earlier one is stale
    /// and changes nothing.
    ReviewPinned {
        id: ReviewId,
        ask: u64,
        snapshot: ReviewSnapshot,
        version: crate::model::ReviewVersion,
        texts: Texts,
        threads: u64,
    },
    /// The git connector couldn't pin what request `ask` of review `id`
    /// asked for, for `error`: it stays unpinned until its author asks again.
    ReviewPinFailed {
        id: ReviewId,
        ask: u64,
        error: String,
    },
    /// The agent of `thread` takes over review `id` from the thread that
    /// asked for it, which is gone: it hears its answer (the app, as a new
    /// thread merges its work).
    ReviewRequester {
        id: ReviewId,
        thread: ThreadRef,
    },
    /// The work of review `id` was merged into its base branch as the one
    /// commit `commit`: the review is over and its ticket done.
    ReviewMerged {
        id: ReviewId,
        commit: String,
        subject: String,
    },
    /// The app verified that a ticket's work was squash-merged without a review.
    WorkMerged {
        id: TaskId,
        outcome: String,
    },
    /// Sends the reviewer's comments on a review, with a verdict or
    /// without: approving ends it, requesting changes keeps it open.
    Answer {
        id: ReviewId,
        answer: ReviewAnswer,
    },
    /// Says `text` in thread `thread` of review `id`, starts a thread with
    /// it on `path` (and its `lines`), or, naming neither, posts it on the
    /// review's conversation: a comment, said at once to everyone it
    /// concerns, which is no thread and so neither replied to nor resolved.
    /// `resolve: true` resolves the thread. A reply to a resolved thread
    /// opens it again, whoever sends it.
    ReviewComment {
        id: ReviewId,
        thread: Option<u64>,
        text: Option<String>,
        resolve: Option<bool>,
        path: Option<String>,
        lines: Option<LineRange>,
        code: Option<String>,
    },
    /// `op`, a [`Self::ReviewComment`] or [`Self::Answer`], that a bot or agent posts to the
    /// review's host as the operator, at their request. It is `op` itself for the operator and
    /// for a review with no host.
    ForOperator(Box<Op>),
    /// The thread working on it goes on with another agent or model
    /// (`with`, as shown), which becomes the task's; `reason` says why.
    /// Someone asked for it: Agent Hub never moves a thread by itself.
    Continue {
        id: TaskId,
        agent: AgentSpec,
        with: String,
        reason: Option<String>,
    },
    /// Marks whether the task's agent stopped without completing it (the
    /// app, following its thread).
    SetIdle {
        id: TaskId,
        idle: bool,
    },
    /// Writes `text` as the next version of the task's Plan
    /// ([`crate::plan`]): approved as written when the operator or its
    /// assignee writes it, else proposed. The ticket's planner writing it
    /// blocks the ticket on its owner.
    WritePlan {
        id: TaskId,
        text: String,
        /// What changed, kept with the version.
        note: Option<String>,
    },
    /// Approves version `version` of the task's Plan (the one proposed when
    /// `None`), or sends it back with `note`: the operator or its assignee
    /// may. On a ticket whose plan is being made, approving moves it to To
    /// do and sending back to Planning.
    DecidePlan {
        id: TaskId,
        version: Option<u32>,
        approve: bool,
        note: Option<String>,
    },
}

impl Op {
    /// The op itself, without what says it goes to the host as the operator.
    pub fn unwrapped(&self) -> &Self {
        match self {
            Self::ForOperator(op) => op.unwrapped(),
            op => op,
        }
    }

    /// The task the op is about; none for a new one, or one on a review.
    pub fn task(&self) -> Option<TaskId> {
        match self {
            Self::ForOperator(op) => op.task(),
            Self::Create(_)
            | Self::RequestReview { .. }
            | Self::ReviewComment { .. }
            | Self::AddReviewer { .. }
            | Self::PinReview { .. }
            | Self::ReviewPinned { .. }
            | Self::ReviewPinFailed { .. }
            | Self::ReviewRequester { .. }
            | Self::ReviewMerged { .. }
            | Self::Answer { .. } => None,
            Self::WorkMerged { id, .. }
            | Self::Delete { id, .. }
            | Self::Restore { id, .. }
            | Self::Edit { id, .. }
            | Self::SetStatus { id, .. }
            | Self::Assign { id, .. }
            | Self::SetParent { id, .. }
            | Self::Block { id, .. }
            | Self::Unblock { id, .. }
            | Self::Attach { id, .. }
            | Self::PickUp { id, .. }
            | Self::Detach { id, .. }
            | Self::Start { id, .. }
            | Self::StartPlanning { id, .. }
            | Self::Comment { id, .. }
            | Self::CommentForOperator { id, .. }
            | Self::SetWatch { id, .. }
            | Self::SetWatcher { id, .. }
            | Self::AddFiles { id, .. }
            | Self::RemoveFile { id, .. }
            | Self::Complete { id, .. }
            | Self::Continue { id, .. }
            | Self::SetIdle { id, .. }
            | Self::WritePlan { id, .. }
            | Self::DecidePlan { id, .. } => Some(*id),
        }
    }

    /// The review the op is about, if it's about one already there.
    pub fn review(&self) -> Option<ReviewId> {
        match self {
            Self::ForOperator(op) => op.review(),
            Self::ReviewComment { id, .. }
            | Self::AddReviewer { id, .. }
            | Self::PinReview { id, .. }
            | Self::ReviewPinned { id, .. }
            | Self::ReviewPinFailed { id, .. }
            | Self::ReviewRequester { id, .. }
            | Self::ReviewMerged { id, .. }
            | Self::Answer { id, .. } => Some(*id),
            _ => None,
        }
    }
}

struct ReviewAnchor {
    path: Option<String>,
    lines: Option<LineRange>,
    code: Option<String>,
}

fn reply_state(thread: u64, resolved: bool, at: i64, by: Actor) -> ReviewEvent {
    let what = if resolved { ReviewChange::Resolved { thread } } else { ReviewChange::Reopened { thread } };
    ReviewEvent { at, by, what }
}

/// Why an op changed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    NotFound(TaskId),
    NoReview(ReviewRef),
    NotAllowed(String),
    Invalid(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "There's no task {id}"),
            Self::NoReview(id) => write!(f, "There's no review {id}"),
            Self::NotAllowed(why) | Self::Invalid(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Refused {}

/// What an op changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// The task it made, for [`Op::Create`].
    pub created: Option<TaskId>,
    /// The history it added, in order, by task.
    pub entries: Vec<(TaskId, Entry)>,
    /// Agents' tasks moved into development, whose agents should start on them.
    pub start: Vec<TaskId>,
    /// Tasks moved into Planning, whose planners should start on them.
    pub plan: Vec<TaskId>,
    /// Tasks whose plan is no longer being made (approved, or moved elsewhere):
    /// their planner is done.
    pub planning_ended: Vec<TaskId>,
    /// The review it opened or updated, for a review request.
    pub review: Option<ReviewId>,
    /// Whether that review is new rather than updated.
    pub review_opened: bool,
    /// What happened to reviews, in order: by whom, and what.
    pub reviews: Vec<(ReviewId, Actor, ReviewNews)>,
    /// Blocked tasks a comment answered, by whom: their owners hear it.
    pub answered: Vec<(TaskId, Party)>,
}

impl Applied {
    /// The tasks that changed, each once, in the order they first changed.
    pub fn changed(&self) -> Vec<TaskId> {
        let mut ids = Vec::new();
        for (id, _) in &self.entries {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        ids
    }
}

/// Every task, by id, every code review, and the tasks' Plans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tasks {
    tasks: BTreeMap<TaskId, Task>,
    /// The number the next task gets.
    next: u64,
    reviews: BTreeMap<ReviewId, CodeReview>,
    /// The number the next review gets.
    next_review: u64,
    plans: BTreeMap<TaskId, Plan>,
    /// The projects in the lists (not archived), which a ticket may be put in.
    projects: BTreeSet<ProjectId>,
}

impl Default for Tasks {
    /// No tasks; the first is t1.
    fn default() -> Self {
        Self::new([], 1)
    }
}

impl Tasks {
    /// `tasks`, with new ones numbered from `next` (or past the highest there).
    pub fn new(tasks: impl IntoIterator<Item = Task>, next: u64) -> Self {
        let tasks: BTreeMap<TaskId, Task> = tasks.into_iter().map(|task| (task.id, task)).collect();
        let past_highest = tasks.keys().rfind(|id| !id.is_hosted()).map_or(1, |id| id.0 + 1);
        Self {
            tasks,
            next: next.max(past_highest),
            reviews: BTreeMap::new(),
            next_review: 1,
            plans: BTreeMap::new(),
            projects: BTreeSet::new(),
        }
    }

    /// These tasks with their `plans`.
    #[must_use]
    pub fn with_plans(mut self, plans: impl IntoIterator<Item = Plan>) -> Self {
        self.plans = plans.into_iter().map(|plan| (plan.task, plan)).collect();
        self
    }

    /// These tasks with the `projects` a ticket may be put in: those not archived.
    #[must_use]
    pub fn with_projects(mut self, projects: impl IntoIterator<Item = ProjectId>) -> Self {
        self.projects = projects.into_iter().collect();
        self
    }

    /// Refuses a project a ticket can't be put in: none in the lists has the id, unless `kept` says
    /// the ticket is in it already.
    fn check_project(&self, id: ProjectId, kept: Option<ProjectId>) -> Result<(), Refused> {
        if self.projects.contains(&id) || kept == Some(id) {
            Ok(())
        } else {
            Err(Refused::Invalid(format!("There's no project {id}")))
        }
    }

    /// The Plan of task `id`, if it has one.
    pub fn plan(&self, id: TaskId) -> Option<&Plan> {
        self.plans.get(&id).filter(|plan| !plan.versions.is_empty())
    }

    /// Task `id`'s plan is kept in `document`, linked to it as its Implementation plan.
    pub(crate) fn set_plan_document(&mut self, id: TaskId, document: crate::documents::DocId) {
        if let Some(plan) = self.plans.get_mut(&id) {
            plan.document = Some(document);
        }
        if let Some(task) = self.tasks.get_mut(&id)
            && !task.documents.iter().any(|link| link.key == document)
        {
            let label = Some(crate::plan::LINK_LABEL.to_owned());
            task.documents.push(crate::documents::DocLink { key: document, label });
        }
    }

    /// Every Plan kept, those of deleted tasks too.
    pub fn plan_records(&self) -> impl Iterator<Item = &Plan> {
        self.plans.values()
    }

    /// These tasks with `reviews`, new ones numbered from `next` (or past the highest there).
    #[must_use]
    pub fn with_reviews(mut self, reviews: impl IntoIterator<Item = CodeReview>, next: u64) -> Self {
        self.reviews = reviews.into_iter().map(|review| (review.id, review)).collect();
        let past_highest = self.reviews.keys().rfind(|id| !id.is_hosted()).map_or(1, |id| id.0 + 1);
        self.next_review = next.max(past_highest);
        self
    }

    /// What shows of ticket `id`: its key on its host if it's hosted, else `AH-N`. A ticket not kept
    /// shows as its id.
    pub fn key_of(&self, id: TaskId) -> String {
        self.get_including_deleted(id).map_or_else(|| id.to_string(), Task::key)
    }

    /// What shows of review `id`: its key on its host if it's a pull request, else `CR-N`.
    pub fn review_key_of(&self, id: ReviewId) -> String {
        self.review(id).map_or_else(|| id.to_string(), CodeReview::key)
    }

    pub fn get(&self, id: TaskId) -> Option<&Task> {
        self.get_including_deleted(id).filter(|task| !task.deleted)
    }

    /// A stored record, for recovery and persistence.
    pub fn get_including_deleted(&self, id: TaskId) -> Option<&Task> {
        self.tasks.get(&id)
    }

    /// Every visible task, oldest first.
    pub fn all(&self) -> impl Iterator<Item = &Task> {
        self.records().filter(|task| !task.deleted)
    }

    pub(crate) fn records(&self) -> impl Iterator<Item = &Task> {
        self.tasks.values()
    }

    /// Whether a ticket links to this thread, including tickets that can be restored.
    pub fn links_thread(&self, thread: &ThreadRef) -> bool {
        self.records().any(|task| task.has_thread(thread))
    }

    /// The stored records, to rewrite in a migration.
    pub(crate) fn records_mut(&mut self) -> &mut BTreeMap<TaskId, Task> {
        &mut self.tasks
    }

    /// Deleted tasks, most recently deleted first (those deleted together in
    /// id order). Ordinary queries omit them.
    pub fn deleted(&self) -> Vec<&Task> {
        let mut tasks: Vec<_> = self.records().filter(|task| task.deleted).collect();
        tasks.sort_by_key(|task| (std::cmp::Reverse((task.deletion_batch, task.updated)), task.id));
        tasks
    }

    pub fn len(&self) -> usize {
        self.all().count()
    }

    pub fn is_empty(&self) -> bool {
        self.all().next().is_none()
    }

    /// The number the next task gets.
    pub fn next_number(&self) -> u64 {
        self.next
    }

    /// The tasks whose parent is `id`.
    pub fn children(&self, id: TaskId) -> impl Iterator<Item = &Task> {
        let visible = self.get(id).is_some();
        self.all().filter(move |task| visible && task.parent == Some(id))
    }

    /// The visible subtasks under `id`, at every depth.
    pub fn descendants(&self, id: TaskId) -> Vec<TaskId> {
        self.descendants_where(id, |task| !task.deleted)
    }

    /// Descendants removed in the same delete operation as `id`.
    pub fn deleted_subtasks(&self, id: TaskId) -> Vec<TaskId> {
        let Some(batch) =
            self.get_including_deleted(id).filter(|task| task.deleted).and_then(|task| task.deletion_batch)
        else {
            return Vec::new();
        };
        self.descendants_where(id, |task| task.deleted && task.deletion_batch == Some(batch))
    }

    fn descendants_where(&self, id: TaskId, matches: impl Fn(&Task) -> bool) -> Vec<TaskId> {
        let mut seen = BTreeSet::from([id]);
        let mut stack = vec![id];
        let mut descendants = Vec::new();
        while let Some(parent) = stack.pop() {
            for child in self.records().filter(|task| task.parent == Some(parent) && matches(task)) {
                if !seen.insert(child.id) {
                    continue;
                }
                descendants.push(child.id);
                stack.push(child.id);
            }
        }
        descendants
    }

    /// The open tasks `id` waits for.
    pub fn open_blockers(&self, id: TaskId) -> Vec<TaskId> {
        let Some(task) = self.get(id) else { return Vec::new() };
        task.blocked_by.iter().copied().filter(|by| self.get(*by).is_some_and(Task::is_open)).collect()
    }

    /// The open task `thread` executes, if any: a thread works on one at a time.
    pub fn executed_by(&self, thread: &ThreadRef) -> Option<&Task> {
        self.all().find(|task| task.is_open() && task.threads.executing.as_ref() == Some(thread))
    }

    /// The open task `thread` plans, if any: its planner thread.
    pub fn planned_by(&self, thread: &ThreadRef) -> Option<&Task> {
        self.all().find(|task| task.is_open() && task.threads.planner.as_ref() == Some(thread))
    }

    /// The bot `thread` works for: its ticket's assignee, when it's a bot's
    /// ticket the thread executes. Such an agent doesn't ask for review; it
    /// completes, and the bot opens the review.
    pub fn works_for_bot(&self, thread: &ThreadRef) -> Option<String> {
        match self.executed_by(thread)?.works_for() {
            Assignee::Bot { id } => Some(id),
            _ => None,
        }
    }

    /// Threads that execute tasks, including completed tasks and tasks in the trash.
    pub fn executing_threads(&self) -> impl Iterator<Item = &ThreadRef> {
        self.records().filter_map(|task| task.threads.executing.as_ref())
    }

    /// Every review there is to see, oldest first. Hosted reviews remain visible
    /// while a linked ticket is in the trash.
    pub fn reviews(&self) -> impl Iterator<Item = &CodeReview> {
        self.reviews.values().filter(|review| self.review_visible(review))
    }

    /// Every review kept, those of deleted tickets too.
    pub fn review_records(&self) -> impl Iterator<Item = &CodeReview> {
        self.reviews.values()
    }

    /// The reviews kept, to rewrite in a migration or purge.
    pub(crate) fn review_records_mut(&mut self) -> &mut BTreeMap<ReviewId, CodeReview> {
        &mut self.reviews
    }

    /// Review `id`, if there's one to see.
    pub fn review(&self, id: ReviewId) -> Option<&CodeReview> {
        self.reviews.get(&id).filter(|review| self.review_visible(review))
    }

    fn review_visible(&self, review: &CodeReview) -> bool {
        review.remote.is_some() || review.ticket().is_none_or(|ticket| self.get(ticket).is_some())
    }

    /// The review `name` names: by its id, or by the task id it had when
    /// reviews were tasks.
    pub fn review_named(&self, name: ReviewRef) -> Option<&CodeReview> {
        match name {
            ReviewRef::Id(id) => self.review(id),
            ReviewRef::Task(_) => self.reviews().find(|review| review.is_named(name)),
        }
    }

    /// The number the next review gets.
    pub fn next_review_number(&self) -> u64 {
        self.next_review
    }

    /// The reviews of ticket `id`, oldest first (one, unless it had some
    /// before a ticket's review stayed open through updates).
    pub fn reviews_of(&self, id: TaskId) -> Vec<&CodeReview> {
        self.reviews().filter(|review| review.ticket() == Some(id)).collect()
    }

    /// The open review of ticket `id`: a ticket has one at a time.
    pub fn open_review_of(&self, id: TaskId) -> Option<&CodeReview> {
        self.reviews_of(id).into_iter().rfind(|review| review.is_open())
    }

    /// The review of ticket `id` to show: the open one, or else the last it had.
    pub fn review_of(&self, id: TaskId) -> Option<&CodeReview> {
        self.open_review_of(id).or_else(|| self.reviews_of(id).pop())
    }

    /// Why ticket `id`'s work can't be recorded as merged by its squash
    /// commit, when it can't: it's cancelled, or it has a review, whose merge
    /// is reported there (a review not pinned yet says why it can't be either).
    pub fn work_merge_refusal(&self, id: TaskId) -> Option<String> {
        let task = self.get(id)?;
        let review = self.review_of(id);
        if let Some(reason) = review.and_then(|review| review.request.unpinned_merge_reason(review.id)) {
            return Some(reason);
        }
        (task.status == Status::Cancelled || review.is_some()).then(|| {
            format!(
                "{id} can't be recorded as merged by commit: report a review's merge with review_answer, or \
                 complete {id} with an outcome saying where the work landed"
            )
        })
    }

    /// The reviews ticket `id` had before [`Self::review_of`], newest first.
    pub fn earlier_reviews_of(&self, id: TaskId) -> Vec<&CodeReview> {
        let shown = self.review_of(id).map(|review| review.id);
        let mut reviews = self.reviews_of(id);
        reviews.retain(|review| Some(review.id) != shown);
        reviews.reverse();
        reviews
    }

    /// The reviews on `on` (a ticket or a thread), oldest first.
    fn reviews_on<'a>(&'a self, on: &'a ReviewOn) -> impl Iterator<Item = &'a CodeReview> {
        self.reviews().filter(move |review| review.on == *on)
    }

    /// Which review a request updates, including an approval awaiting a merge.
    pub fn review_for_request<'a>(&'a self, on: &'a ReviewOn) -> Option<&'a CodeReview> {
        let mut reviews: Vec<_> = self.reviews_on(on).collect();
        let open = reviews.iter().rfind(|review| review.is_open()).copied();
        let ticket_open = match on {
            ReviewOn::Ticket { ticket } => self.get(*ticket).is_none_or(Task::is_open),
            ReviewOn::Thread { .. } => true,
            ReviewOn::Unlinked => false,
        };
        open.or_else(|| reviews.pop().filter(|last| ticket_open && last.request.awaits_merge()))
    }

    /// The thread whose agent asked for review `id`, which gets the answer:
    /// the one that asked, or else the one working on the ticket it reviews.
    pub fn requester(&self, id: ReviewId) -> Option<ThreadRef> {
        let review = self.reviews.get(&id)?;
        review.requester.clone().or_else(|| match &review.on {
            ReviewOn::Thread { thread } => Some(thread.clone()),
            ReviewOn::Unlinked => None,
            ReviewOn::Ticket { ticket } => self.get(*ticket).and_then(|ticket| ticket.threads.executing.clone()),
        })
    }

    /// The review `thread`'s agent asked for, to show with the thread: its
    /// open one, or else the last it had.
    pub fn review_asked_by(&self, thread: &ThreadRef) -> Option<&CodeReview> {
        let asked: Vec<&CodeReview> =
            self.reviews().filter(|review| self.requester(review.id).as_ref() == Some(thread)).collect();
        asked.iter().rfind(|review| review.is_open()).or_else(|| asked.last()).copied()
    }

    /// What unassigns the open tasks assigned to the bot `bot`, as when it's
    /// deleted; each leaves an entry in its task's history.
    pub fn unassigning_bot(&self, bot: &str) -> Vec<Op> {
        let assignee = Assignee::Bot { id: bot.to_owned() };
        self.all()
            .filter(|task| task.is_open() && task.works_for() == assignee)
            .map(|task| Op::Assign {
                id: task.id,
                assignee: Some(if task.has_agent() || task.remote.is_some() {
                    Assignee::operator()
                } else {
                    Assignee::Unassigned
                }),
                agent: AgentChange::Keep,
            })
            .collect()
    }

    /// The tasks `thread` is attached to for context.
    pub fn attached_to<'a>(&'a self, thread: &'a ThreadRef) -> impl Iterator<Item = &'a Task> {
        self.all().filter(move |task| task.threads.attached.contains(thread))
    }

    /// Applies `op` for `role` at `now` (Unix seconds), or changes nothing
    /// and says why.
    pub fn apply(&mut self, role: &Role, op: Op, now: i64) -> Result<Applied, Refused> {
        self.apply_with_threads(role, op, now, AgentKind::Claude, |_| Ok(None))
    }

    pub(crate) fn apply_with_threads(
        &mut self,
        role: &Role,
        op: Op,
        now: i64,
        default_agent: AgentKind,
        thread_meta: impl Fn(&ThreadRef) -> Result<Option<ThreadMeta>, Refused>,
    ) -> Result<Applied, Refused> {
        let op = permissions::admit(self, role, op)?;
        let mut run = Run { tasks: self, actor: role.actor(), now, applied: Applied::default() };
        run.op(op, default_agent, thread_meta)?;
        Ok(run.applied)
    }
}

/// One op being applied.
struct Run<'a> {
    tasks: &'a mut Tasks,
    actor: Actor,
    now: i64,
    applied: Applied,
}

impl Run<'_> {
    fn op(
        &mut self,
        op: Op,
        default_agent: AgentKind,
        thread_meta: impl Fn(&ThreadRef) -> Result<Option<ThreadMeta>, Refused>,
    ) -> Result<(), Refused> {
        match op {
            Op::ForOperator(inner) => match *inner {
                inner @ (Op::ReviewComment { .. } | Op::Answer { .. }) => self.op(inner, default_agent, thread_meta),
                _ => Err(Refused::Invalid("Only review comments and answers can be posted for the operator".into())),
            },
            Op::Create(new) => self.create(new),
            Op::RequestReview { review, texts } => self.request_review(review, &texts, &thread_meta),
            Op::AddReviewer { id, party, note } => self.add_reviewer(id, party, note),
            Op::PinReview { id, snapshot } => {
                // What was pinned when it was asked for stays.
                self.review_mut(id)?.request.snapshot.get_or_insert(snapshot);
                Ok(())
            }
            Op::ReviewPinned { id, ask, snapshot, version, texts, threads } => {
                self.review_pinned(id, ask, snapshot, version, &texts, threads)
            }
            Op::ReviewPinFailed { id, ask, error } => {
                if let Some(pin) = self.review_mut(id)?.request.pin.as_mut().filter(|pin| pin.ask == ask && !pin.pinned)
                {
                    pin.error = Some(error);
                }
                Ok(())
            }
            Op::ReviewRequester { id, thread } => {
                let review = self.review_mut(id)?;
                review.requester = Some(thread);
                Ok(())
            }
            Op::ReviewMerged { id, commit, subject } => self.review_merged(id, &commit, &subject),
            Op::WorkMerged { id, outcome } => self.work_merged(id, &outcome),
            Op::ReviewComment { id, thread, text, resolve, path, lines, code } => {
                self.review_comment(id, thread, text, resolve, ReviewAnchor { path, lines, code })
            }
            Op::Delete { id, with_subtasks } => {
                self.delete(id, with_subtasks);
                Ok(())
            }
            Op::Restore { id, with_subtasks } => self.restore(id, with_subtasks),
            Op::Edit { id, edit } => self.edit(id, edit),
            Op::SetStatus { id, status, comment } => self.set_status(id, status, comment),
            Op::Assign { id, assignee, agent } => self.assign(id, assignee, agent),
            Op::SetParent { id, parent } => self.set_parent(id, parent),
            Op::Block { id, by } => self.block(id, by),
            Op::Unblock { id, by } => self.unblock(id, by),
            Op::Attach { id, thread, executing } => {
                self.task(id)?;
                if executing {
                    self.check_free(id, &thread)?;
                }
                self.link(id, thread, executing);
                Ok(())
            }
            Op::PickUp { id, thread, reported_model } => self.pick_up(id, thread, reported_model, thread_meta),
            Op::Detach { id, thread } => {
                let task = self.task_mut_checked(id)?;
                let was_executing = task.threads.executing.as_ref() == Some(&thread);
                if !was_executing && !task.threads.attached.contains(&thread) {
                    return Err(Refused::Invalid(format!("That thread isn't linked to {id}")));
                }
                if was_executing {
                    task.threads.executing = None;
                }
                task.threads.attached.retain(|t| *t != thread);
                self.record(id, Change::Unlinked { thread });
                Ok(())
            }
            Op::Start { id, thread } => self.start(id, thread, default_agent),
            Op::Comment { id, text } => {
                self.task(id)?;
                let text = non_empty(&text, "The comment is empty")?;
                self.comment(id, text);
                Ok(())
            }
            Op::CommentForOperator { id, text } => {
                self.task(id)?;
                let text = non_empty(&text, "The comment is empty")?;
                self.comment_as(id, text, !matches!(self.actor, Actor::Operator));
                Ok(())
            }
            Op::SetWatch { id, watch } => self.set_watch(id, watch),
            Op::SetWatcher { id, party, watch } => {
                self.task(id)?;
                self.set_watcher(id, party, watch);
                Ok(())
            }
            Op::AddFiles { id, files, comment } => self.add_files(id, files, comment),
            Op::RemoveFile { id, file } => {
                let task = self.task_mut_checked(id)?;
                let at = task.files.iter().position(|kept| kept.id == file);
                let removed = at
                    .map(|at| task.files.remove(at))
                    .ok_or_else(|| Refused::Invalid(format!("{id} has no file {file}: task_get lists its files")))?;
                self.record(id, Change::FileRemoved { file: removed.id, name: removed.name });
                Ok(())
            }
            Op::Complete { id, outcome } => self.complete(id, &outcome),
            Op::Answer { id, answer } => self.answer(id, answer),
            Op::Continue { id, agent, with, reason } => {
                self.task(id)?;
                let reason = reason.map(|reason| reason.trim().to_owned()).filter(|reason| !reason.is_empty());
                let task = self.task_mut(id);
                task.agent = Some(agent);
                self.record(id, Change::Continued { with, reason });
                Ok(())
            }
            // A mark the board shows, not a change worth a history entry.
            Op::SetIdle { id, idle } => {
                self.task_mut_checked(id)?.idle = idle;
                Ok(())
            }
            Op::WritePlan { id, text, note } => {
                self.task(id)?;
                self.write_plan(id, &text, note)
            }
            Op::DecidePlan { id, version, approve, note } => self.decide_plan(id, version, approve, note),
            Op::StartPlanning { id, thread } => {
                self.work_to_start(id)?;
                self.begin_planning(id, thread);
                Ok(())
            }
        }
    }

    /// Writes `text` as the next version of `id`'s Plan, by the actor: approved
    /// when it's the operator or the task's assignee. While its plan is being
    /// made, the owner's version moves it on to To do, and the planner's
    /// blocks it on the owner.
    fn write_plan(&mut self, id: TaskId, text: &str, note: Option<String>) -> Result<(), Refused> {
        let text = non_empty(text, "The plan is empty")?;
        let task = &self.tasks.tasks[&id];
        let approved = self.actor == Actor::Operator || task.works_for().is(&self.actor);
        let in_flow = task.in_plan_flow();
        let by_planner =
            matches!(&self.actor, Actor::Agent { thread } if task.threads.planner.as_ref() == Some(thread));
        let plan = self.tasks.plans.entry(id).or_insert_with(|| Plan::new(id));
        let note = note.map(|note| note.trim().to_owned()).filter(|note| !note.is_empty());
        let version = plan.write(text, self.actor.clone(), approved, note, self.now);
        let event = if approved { PlanEvent::Written } else { PlanEvent::Proposed };
        self.record(id, Change::Plan { version, event });
        if in_flow && approved {
            self.move_to(id, Status::ToDo, None);
        } else if in_flow && by_planner {
            self.await_owner(id);
        }
        Ok(())
    }

    /// Blocks `id`, whose planner just wrote a version, on its owner, who
    /// approves it or sends it back (and comments, which reach the planner).
    /// Written again after a comment, it waits on them anew.
    fn await_owner(&mut self, id: TaskId) {
        let owner = self.task_mut(id).owner();
        let task = self.task_mut(id);
        task.answered.clear();
        if !task.asked.contains(&owner) {
            task.asked.push(owner.clone());
        }
        if task.status != Status::Blocked {
            task.unblocks_to = Some(Status::Planning);
            self.move_to(id, Status::Blocked, Some(Cause::WaitingOn { parties: vec![owner] }));
        }
    }

    /// Approves version `version` of `id`'s Plan (the one proposed when
    /// `None`), or sends it back with `note`, as the actor. While its plan is
    /// being made, approving moves the ticket to To do (it doesn't start), and
    /// sending back to Planning, where its planner writes the next version.
    fn decide_plan(
        &mut self,
        id: TaskId,
        version: Option<u32>,
        approve: bool,
        note: Option<String>,
    ) -> Result<(), Refused> {
        let in_flow = self.task(id)?.in_plan_flow();
        let plan = self.tasks.plans.get_mut(&id).filter(|plan| !plan.versions.is_empty());
        let plan = plan.ok_or_else(|| Refused::Invalid(format!("{id} has no plan")))?;
        let n = match version {
            Some(n) => n,
            None => plan.proposed().map(|version| version.n).ok_or_else(|| {
                Refused::Invalid(format!("No version of {id}'s plan waits on approval: give its version"))
            })?,
        };
        let note = note.map(|note| note.trim().to_owned()).filter(|note| !note.is_empty());
        let by = self.actor.clone();
        plan.decide(n, approve, by.clone(), note.clone(), self.now).map_err(Refused::Invalid)?;
        let event = if approve { PlanEvent::Approved } else { PlanEvent::Rejected { note } };
        self.task_mut(id).updated = self.now;
        self.applied.entries.push((id, Entry { at: self.now, actor: by, change: Change::Plan { version: n, event } }));
        if in_flow {
            self.move_to(id, if approve { Status::ToDo } else { Status::Planning }, None);
        }
        Ok(())
    }

    /// Hides `id` (and its subtasks) with its links kept, so a restore brings
    /// it back whole. Tasks that waited for it no longer do; their status stays.
    fn delete(&mut self, id: TaskId, with_subtasks: bool) {
        let mut deleted = BTreeSet::from([id]);
        if with_subtasks {
            deleted.extend(self.tasks.descendants(id));
        }
        let batch = self.tasks.records().filter_map(|task| task.deletion_batch).max().unwrap_or_default() + 1;
        for id in &deleted {
            let task = self.task_mut(*id);
            task.deleted = true;
            task.deletion_batch = Some(batch);
            self.record(*id, Change::Deleted);
        }
        // Hidden tasks keep their links for restore. Reviews still belong to
        // their ticket, including while that ticket is in Recently deleted.
        let affected: Vec<_> = self
            .tasks
            .all()
            .filter(|task| {
                task.parent.is_some_and(|parent| deleted.contains(&parent))
                    || task.blocked_by.iter().any(|by| deleted.contains(by))
            })
            .map(|task| task.id)
            .collect();
        for affected in affected {
            let task = self.task_mut(affected);
            if task.parent.is_some_and(|parent| deleted.contains(&parent)) {
                let from = task.parent.take();
                self.set(affected, Field::Parent, &from, &None::<TaskId>);
            }
            let from = self.task_mut(affected).blocked_by.clone();
            if !from.iter().any(|by| deleted.contains(by)) {
                continue;
            }
            let to: Vec<_> = from.iter().copied().filter(|by| !deleted.contains(by)).collect();
            self.task_mut(affected).blocked_by.clone_from(&to);
            self.set(affected, Field::BlockedBy, &from, &to);
        }
    }

    fn restore(&mut self, id: TaskId, with_subtasks: bool) -> Result<(), Refused> {
        let mut restored = vec![id];
        if with_subtasks {
            restored.extend(self.tasks.deleted_subtasks(id));
        }
        for id in &restored {
            let task = &self.tasks.tasks[id];
            if task.status.is_open()
                && let Some(thread) = &task.threads.executing
            {
                self.check_free(*id, thread)?;
            }
        }
        for id in &restored {
            let task = self.task_mut(*id);
            task.deleted = false;
            task.deletion_batch = None;
        }
        for id in restored {
            self.restore_task(id);
        }
        Ok(())
    }

    fn restore_task(&mut self, id: TaskId) {
        let parent = self.tasks.tasks[&id].parent;
        if parent.is_some_and(|parent| self.tasks.get(parent).is_none()) {
            self.task_mut(id).parent = None;
            self.set(id, Field::Parent, &parent, &None::<TaskId>);
        }
        self.record(id, Change::Restored);
    }

    /// The party the caller is working for. A worker acts on its task's behalf.
    fn caller_party(&self) -> Assignee {
        if let Actor::Agent { thread } = &self.actor
            && let Some(party) = self.tasks.executed_by(thread).map(Task::works_for)
            && party != Assignee::Unassigned
        {
            return party;
        }
        Assignee::from_actor(&self.actor)
    }

    /// Who an agent works for: `party`, unless it's nobody, or (for a bot
    /// giving the agent) another bot: then the caller's party.
    fn party_for_agent(&self, party: Assignee) -> Assignee {
        if party == Assignee::Unassigned
            || (matches!(self.actor, Actor::Bot { .. }) && !matches!(party, Assignee::Person { .. }))
        {
            self.caller_party()
        } else {
            party
        }
    }

    fn assign(&mut self, id: TaskId, assignee: Option<Assignee>, agent: AgentChange) -> Result<(), Refused> {
        let task = self.task(id)?;
        // On a host the operator is the assignee it shows, and a bot is who it's handed to here.
        let (mut party, delegate) = match assignee {
            Some(given) if task.remote.is_some() => hosted_party(given),
            Some(given) => (given, task.delegate.clone()),
            None => (task.assignee.clone(), task.delegate.clone()),
        };
        let setting_agent = matches!(agent, AgentChange::Set(Some(_)));
        let mut agent = match agent {
            AgentChange::Keep => task.agent.clone(),
            AgentChange::Set(agent) => agent,
        };
        if setting_agent && task.remote.is_none() {
            if matches!(self.actor, Actor::Bot { .. }) && matches!(task.assignee, Assignee::Person { .. }) {
                party = task.assignee.clone();
            }
            party = self.party_for_agent(party);
        } else if task.remote.is_none() && party == Assignee::Unassigned {
            agent = None;
        }
        self.set_assignment(id, &party, agent.as_ref());
        let from = std::mem::replace(&mut self.task_mut(id).delegate, delegate.clone());
        self.set_if_changed(id, Field::Delegate, &from, &delegate);
        Ok(())
    }

    fn set_assignment(&mut self, id: TaskId, party: &Assignee, agent: Option<&AgentSpec>) {
        let task = self.task_mut(id);
        let from_party = std::mem::replace(&mut task.assignee, party.clone());
        let from_agent = std::mem::replace(&mut task.agent, agent.cloned());
        // The operator watches the work they're given.
        if party.is_operator() && from_party != *party {
            Self::add_watcher(task, Party::operator());
        }
        self.set_if_changed(id, Field::Assignee, &from_party, party);
        self.set_if_changed(id, Field::Agent, &from_agent.as_ref(), &agent);
    }

    /// Adds `party` to `task`'s watchers, unless they're there.
    fn add_watcher(task: &mut Task, party: Party) {
        if !task.watchers.contains(&party) {
            task.watchers.push(party);
        }
    }

    /// `kept` with `added` after it, each added by the actor now; a file
    /// already kept (by its id) stays as it was.
    fn files_added(&self, mut kept: Vec<TaskFile>, added: Vec<TaskFile>) -> Vec<TaskFile> {
        for mut file in added {
            if kept.iter().all(|kept| kept.id != file.id) {
                file.added_by = self.actor.clone();
                file.added = self.now;
                kept.push(file);
            }
        }
        kept
    }

    fn add_files(&mut self, id: TaskId, files: Vec<TaskFile>, comment: Option<String>) -> Result<(), Refused> {
        let task = self.task(id)?;
        if files.is_empty() {
            return Err(Refused::Invalid("There's no file to add".into()));
        }
        if let Some(bad) = files.iter().find(|file| crate::files::split_link(&file.link()).is_none()) {
            return Err(Refused::Invalid(format!("{} isn't a file's id", bad.id)));
        }
        let comment = comment.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty());
        let new: Vec<TaskFile> =
            files.iter().filter(|file| task.files.iter().all(|kept| kept.id != file.id)).cloned().collect();
        let kept = std::mem::take(&mut self.task_mut(id).files);
        self.task_mut(id).files = self.files_added(kept, files);
        // A comment shows the files it embeds; files added on their own show as such.
        match comment {
            Some(text) => self.comment(id, text),
            None => {
                for file in new {
                    self.record(id, Change::FileAdded { file: file.id, name: file.name });
                }
            }
        }
        Ok(())
    }

    fn create(&mut self, mut new: NewTask) -> Result<(), Refused> {
        let title = non_empty(&new.title, "A task needs a title")?;
        let watching = if new.watch { Some(self.watcher()?) } else { None };
        if let Some(parent) = new.parent {
            self.task(parent)?;
        }
        for by in &new.blocked_by {
            self.task(*by)?;
        }
        if let Some(project) = new.project {
            self.tasks.check_project(project, None)?;
        }
        let id = TaskId(self.tasks.next);
        if new.agent.is_some() {
            new.assignee = self.party_for_agent(new.assignee);
        }
        let remote = match &new.host {
            Some(target) if target.host.is_some() && !target.connection.is_empty() && !target.id.is_empty() => {
                let NewHost { host: Some(host), team, connection, id } = &**target else { unreachable!() };
                Some(Remote { id: Some(id.clone()), scope: Some(team.clone()), ..Remote::new(*host, connection) })
            }
            Some(_) => return Err(Refused::Invalid("A ticket on a host is made through the app's data".into())),
            None => None,
        };
        let mut delegate = None;
        if remote.is_some() {
            (new.assignee, delegate) = hosted_party(new.assignee);
        }
        self.tasks.next += 1;
        let watchers = self.new_watchers(&new, watching.as_ref());
        let mut blocked_by = new.blocked_by;
        blocked_by.dedup();
        let task = Task {
            id,
            title,
            purpose: new.purpose,
            repo: new.repo,
            project: new.project,
            assignee: new.assignee,
            delegate,
            agent: new.agent,
            planner: new.planner,
            strongest: new.strongest,
            ran: None,
            status: if new.ready { Status::ToDo } else { Status::Backlog },
            priority: new.priority,
            created_by: self.actor.clone(),
            watchers,
            watching_threads: match watching {
                Some(Watcher::Thread(thread)) => vec![thread],
                _ => Vec::new(),
            },
            parent: new.parent,
            blocked_by,
            asked: Vec::new(),
            unblocks_to: None,
            answered: Vec::new(),
            threads: TaskThreads::default(),
            remote,
            aliases: Vec::new(),
            remote_state: None,
            files: self.files_added(Vec::new(), new.files),
            outcome: None,
            idle: false,
            created: self.now,
            updated: self.now,
            deleted: false,
            documents: Vec::new(),
            deletion_batch: None,
        };
        self.tasks.tasks.insert(id, task);
        self.applied.created = Some(id);
        self.record(id, Change::Created);
        if new.watch {
            self.record(id, Change::Watching { watch: true, party: None });
        }
        if let Some(plan) = new.plan.filter(|plan| !plan.trim().is_empty()) {
            self.write_plan(id, &plan, None)?;
        }
        Ok(())
    }

    /// The ticket review `id` is of waits for its reviewer.
    fn awaits_review(&mut self, id: ReviewId) {
        if let Some(ticket) = self.tasks.reviews[&id].ticket()
            && self.tasks.get(ticket).is_some_and(|task| task.status == Status::InDevelopment)
        {
            self.move_to(ticket, Status::InReview, Some(Cause::ReviewRequested { review: id }));
        }
    }

    /// Opens the review `new` asks for, or updates the one of its ticket
    /// (or thread): the open one, or the one approved whose work isn't
    /// merged yet. A review is on the ticket it names, or else the one the
    /// asking thread works on, or else on that thread.
    fn request_review(
        &mut self,
        mut new: NewReview,
        texts: &Texts,
        thread_meta: &impl Fn(&ThreadRef) -> Result<Option<ThreadMeta>, Refused>,
    ) -> Result<(), Refused> {
        let title = non_empty(&new.title, "A review needs a title")?;
        if let Actor::Agent { thread } = &self.actor
            && let Some(bot) = self.tasks.works_for_bot(thread)
        {
            return Err(Refused::NotAllowed(format!(
                "You work for {bot}: finish with task_complete; {bot} opens the review."
            )));
        }
        let thread = new.thread.clone().or_else(|| match &self.actor {
            Actor::Agent { thread } => Some(thread.clone()),
            _ => None,
        });
        let ticket = match new.ticket {
            Some(ticket) => Some(self.task(ticket)?.id),
            None => thread.as_ref().and_then(|thread| self.tasks.executed_by(thread)).map(|task| task.id),
        };
        let on = match (ticket, &thread) {
            (Some(ticket), _) => ReviewOn::Ticket { ticket },
            (None, Some(thread)) => ReviewOn::Thread { thread: thread.clone() },
            (None, None) => {
                return Err(Refused::Invalid("Name the ticket whose work to review".into()));
            }
        };
        // What the git connector pins for it, once it's recorded.
        let pin = new.pin.take();
        if let Some(current) = self.tasks.review_for_request(&on) {
            if current.remote.is_some() {
                return Err(Refused::NotAllowed(format!("{} is a read-only hosted review", current.key())));
            }
            let id = current.id;
            let request = std::mem::take(&mut new.request);
            // A request naming its head branch says where: the review's git is read there from now on.
            if pin.as_ref().is_some_and(|pin| pin.branch.is_some())
                && let Some(repo) = new.repo.take()
            {
                self.tasks.reviews.get_mut(&id).expect("the review was found").repo = Some(repo);
            }
            self.update_review(id, request, new.version, pin.as_ref(), thread, texts);
            return Ok(());
        }
        let reviewer = self.first_reviewer(ticket, thread.as_ref(), thread_meta)?;
        let what = ReviewChange::Requested { version: new.version };
        let asked = ReviewEvent { at: self.now, by: self.actor.clone(), what };
        let request = ReviewRequest {
            summary: std::mem::take(&mut new.request.summary),
            items: std::mem::take(&mut new.request.items),
            choices: std::mem::take(&mut new.request.choices),
            snapshot: new.request.snapshot.take(),
            timeline: vec![asked],
            pin: pin.map(|pin| PinState { ask: 1, target: pin.target, branch: pin.branch, ..PinState::default() }),
            ..ReviewRequest::default()
        };
        let id = ReviewId(self.tasks.next_review);
        self.tasks.next_review += 1;
        let repo = new.repo.or_else(|| ticket.and_then(|ticket| self.tasks.get(ticket)?.repo.clone()));
        let review = CodeReview {
            remote: None,
            id,
            title,
            repo,
            on,
            reviewers: vec![Reviewer::first(reviewer)],
            requester: thread,
            created_by: self.actor.clone(),
            status: ReviewStatus::Open,
            request,
            created: self.now,
            updated: self.now,
        };
        self.tasks.reviews.insert(id, review);
        self.applied.review = Some(id);
        self.applied.review_opened = true;
        self.tell(id, ReviewNews::Opened);
        self.awaits_review(id);
        Ok(())
    }

    /// Whom a new review of `ticket`'s work (or, with none, `thread`'s)
    /// waits on: the party the work is for, never one its author picks. A
    /// ticket's work is for its assignee, so a bot's worker's review waits on
    /// the bot; a thread's without one, for whoever started the thread (the
    /// operator for their chats, a bot for its threads). Work its author is
    /// for itself (a bot asking about its own ticket) goes to the operator.
    fn first_reviewer(
        &self,
        ticket: Option<TaskId>,
        thread: Option<&ThreadRef>,
        thread_meta: &impl Fn(&ThreadRef) -> Result<Option<ThreadMeta>, Refused>,
    ) -> Result<Party, Refused> {
        let assignee = ticket.and_then(|ticket| self.tasks.get(ticket)?.works_for().party());
        let starter = match (assignee.is_none(), thread) {
            (true, Some(thread)) => thread_meta(thread)?.and_then(|meta| {
                meta.participants.starter().map(|starter| match starter {
                    Participant::Operator => Party::operator(),
                    Participant::Bot(id) => Party::Bot { id: id.clone() },
                })
            }),
            _ => None,
        };
        Ok(assignee.or(starter).filter(|party| !party.is(&self.actor)).unwrap_or_else(Party::operator))
    }

    /// Asks `party` to review `id` too: its author can't, and the review
    /// must still be open. It then waits on them as well, and they hear of it.
    fn add_reviewer(&mut self, id: ReviewId, party: Party, note: Option<String>) -> Result<(), Refused> {
        let review = self.review_ref(id)?;
        let working = review.ticket().and_then(|ticket| self.tasks.get(ticket)?.threads.executing.as_ref());
        if !matches!(self.actor, Actor::Operator | Actor::App) && review.is_author(&self.actor, working) {
            return Err(Refused::NotAllowed(format!(
                "Review {id} is yours: it waits on whom your work is for, and they add reviewers"
            )));
        }
        if !review.is_open() {
            return Err(Refused::Invalid(format!("Review {id} is {}", review.state().label().to_lowercase())));
        }
        if review.has_reviewer(&party) {
            return Err(Refused::Invalid(format!("They already review {id}")));
        }
        let note = note.map(|note| note.trim().to_owned()).filter(|note| !note.is_empty());
        let (at, by) = (self.now, self.actor.clone());
        let review = self.review_mut(id)?;
        review.reviewers.push(Reviewer { party: party.clone(), added_by: Some(by.clone()), note: note.clone() });
        let what = ReviewChange::ReviewerAdded { party: party.clone(), note: note.clone() };
        review.request.timeline.push(ReviewEvent { at, by, what });
        self.tell(id, ReviewNews::ReviewerAdded { party, note });
        Ok(())
    }

    /// Review `id`'s work changed and `asker` asks again, and so hears the answers from now on: it shows
    /// the work as it is now, the threads whose lines changed are outdated,
    /// and it waits on its reviewer (an approval not merged yet is void).
    /// With `pin`, the git connector pins the work for it as that asks:
    /// until then it's unpinned.
    fn update_review(
        &mut self,
        id: ReviewId,
        update: ReviewRequest,
        version: Option<crate::model::ReviewVersion>,
        pin: Option<&crate::review_git::PinAsk>,
        asker: Option<ThreadRef>,
        texts: &Texts,
    ) {
        let (at, by) = (self.now, self.actor.clone());
        let review = self.tasks.reviews.get_mut(&id).expect("the review was found");
        review.status = ReviewStatus::Open;
        // Whoever asks again hears the answers from now on.
        if asker.is_some() {
            review.requester = asker;
        }
        let request = &mut review.request;
        request.answer = None;
        if let Some(pin) = pin {
            let ask = request.pin.as_ref().map_or(0, |pin| pin.ask) + 1;
            request.pin =
                Some(PinState { ask, target: pin.target.clone(), branch: pin.branch.clone(), ..PinState::default() });
        }
        let mut changed = Vec::new();
        if let Some(snapshot) = update.snapshot {
            changed = review_threads::changed_paths(request.changed_files(), &snapshot.files);
            for thread in &mut request.threads {
                review_threads::follow(thread, &snapshot.files, texts, &changed);
            }
            request.snapshot = Some(snapshot);
        }
        if !update.items.is_empty() {
            request.items = update.items;
        }
        request.waiting_on = WaitingOn::Reviewer;
        request.timeline.push(ReviewEvent { at, by: by.clone(), what: ReviewChange::Updated { changed, version } });
        // What the author says of the update is a comment of its own, when they say something.
        let summary = update.summary.trim();
        if !summary.is_empty() {
            request.timeline.push(ReviewEvent {
                at,
                by,
                what: ReviewChange::Comment { remote: None, text: summary.to_owned() },
            });
        }
        self.tell(id, ReviewNews::Updated);
        self.applied.review = Some(id);
        self.awaits_review(id);
    }

    /// What review `id` shows was pinned, after its request: the threads
    /// follow the work to it, and the update it was asked with says which
    /// files changed since what it showed before. A review merged by then
    /// keeps what it showed, and one asked for again since `ask` waits for
    /// the pin of its newer request: this one is stale.
    fn review_pinned(
        &mut self,
        id: ReviewId,
        ask: u64,
        snapshot: ReviewSnapshot,
        version: crate::model::ReviewVersion,
        texts: &Texts,
        threads: u64,
    ) -> Result<(), Refused> {
        let review = self.review_mut(id)?;
        let request = &mut review.request;
        let Some(pin) = request.pin.as_mut().filter(|pin| pin.ask == ask && !pin.pinned) else { return Ok(()) };
        *pin = PinState { pinned: true, error: None, ..pin.clone() };
        if request.merged.is_some() {
            return Ok(());
        }
        let changed = request.snapshot.as_ref().map(|before| {
            let changed = review_threads::changed_paths(&before.files, &snapshot.files);
            // Threads started since the request were written on the work as it's pinned now.
            for thread in request.threads.iter_mut().filter(|thread| thread.id <= threads) {
                review_threads::follow(thread, &snapshot.files, texts, &changed);
            }
            changed
        });
        // The request this pin answers: what it compared, and for an update, what changed.
        let asked = request
            .timeline
            .iter_mut()
            .rev()
            .find(|event| matches!(event.what, ReviewChange::Requested { .. } | ReviewChange::Updated { .. }));
        match asked.map(|event| &mut event.what) {
            Some(ReviewChange::Requested { version: asked }) => {
                asked.get_or_insert(version);
            }
            Some(ReviewChange::Updated { changed: said, version: asked }) => {
                asked.get_or_insert(version);
                if said.is_empty() {
                    *said = changed.unwrap_or_default();
                }
            }
            _ => {}
        }
        request.snapshot = Some(snapshot);
        Ok(())
    }

    /// The work of review `id` is in its base branch as one commit: the
    /// review is over (ended as a merge without review, if it was open) and
    /// its ticket done.
    fn review_merged(&mut self, id: ReviewId, commit: &str, subject: &str) -> Result<(), Refused> {
        let (at, by) = (self.now, self.actor.clone());
        let review = self.review_ref(id)?;
        if let Some(merged) = &review.request.merged {
            return Err(Refused::Invalid(format!("Review {id} is already merged as {}", merged.short_id())));
        }
        if !review.is_open() && !review.request.answer.as_ref().is_some_and(|answer| answer.verdict.merges()) {
            return Err(Refused::Invalid(format!("Review {id} is {}", review.state().label().to_lowercase())));
        }
        if let Some(reason) = review.request.unpinned_reason(id) {
            return Err(Refused::Invalid(reason));
        }
        let commit = non_empty(commit, "Say which commit it was merged as")?;
        let (open, ticket) = (review.is_open(), review.ticket());
        let review = self.review_mut(id)?;
        review.status = ReviewStatus::Closed;
        let request = &mut review.request;
        if open {
            let verdict = Verdict::Merge;
            request.answer = Some(ReviewAnswer {
                verdict: verdict.clone(),
                comment: None,
                line_comments: Vec::new(),
                replies: Vec::new(),
            });
            // Found on the base branch by the app, nobody asked for it here.
            if by != Actor::App {
                let what =
                    ReviewChange::Submitted { remote: None, verdict, comment: None, threads: Vec::new(), round: None };
                request.timeline.push(ReviewEvent { at, by: by.clone(), what });
            }
        }
        request.merged = Some(MergeCommit { commit: commit.clone(), subject: subject.trim().to_owned(), at });
        let what = ReviewChange::Merged { commit: commit.clone(), subject: subject.trim().to_owned() };
        request.timeline.push(ReviewEvent { at, by, what });
        self.tell(id, ReviewNews::Merged { commit });
        if let Some(ticket) = ticket.filter(|ticket| self.tasks.get(*ticket).is_some_and(Task::is_open)) {
            self.finish_merged_ticket(ticket, Cause::Reviewed { review: id }, None);
        }
        Ok(())
    }

    fn work_merged(&mut self, id: TaskId, outcome: &str) -> Result<(), Refused> {
        self.task(id)?;
        if let Some(reason) = self.tasks.work_merge_refusal(id) {
            return Err(Refused::Invalid(reason));
        }
        let outcome = non_empty(outcome, "Say where the work was merged")?;
        self.finish_merged_ticket(id, Cause::Completed, Some(outcome));
        Ok(())
    }

    fn finish_merged_ticket(&mut self, id: TaskId, cause: Cause, outcome: Option<String>) {
        if let Some(text) = outcome.filter(|text| self.tasks.tasks[&id].outcome.as_ref() != Some(text)) {
            let outcome = Some(text.clone());
            let from = std::mem::replace(&mut self.task_mut(id).outcome, outcome.clone());
            self.set(id, Field::Outcome, &from, &outcome);
            self.record(id, Change::Comment { remote: None, text, for_operator: false });
        }
        self.move_to(id, Status::Done, Some(cause));
    }

    /// Review `id`, if there's one to see.
    fn review_ref(&self, id: ReviewId) -> Result<&CodeReview, Refused> {
        self.tasks.review(id).ok_or(Refused::NoReview(ReviewRef::Id(id)))
    }

    /// Review `id`, to change.
    fn review_mut(&mut self, id: ReviewId) -> Result<&mut CodeReview, Refused> {
        self.review_ref(id)?;
        Ok(self.tasks.reviews.get_mut(&id).expect("the review was found"))
    }

    /// The open review `id`, to change.
    fn open_review(&mut self, id: ReviewId) -> Result<&mut ReviewRequest, Refused> {
        let state = self.review_ref(id)?.state();
        if !state.is_open() {
            return Err(Refused::Invalid(format!("Review {id} is {}", state.label().to_lowercase())));
        }
        Ok(&mut self.review_mut(id)?.request)
    }

    fn review_comment(
        &mut self,
        id: ReviewId,
        thread: Option<u64>,
        text: Option<String>,
        resolve: Option<bool>,
        ReviewAnchor { path, lines, code }: ReviewAnchor,
    ) -> Result<(), Refused> {
        let (at, by) = (self.now, self.actor.clone());
        let text = text.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty());
        let path = path.map(|path| path.trim().to_owned()).filter(|path| !path.is_empty());
        if thread.is_none() && path.is_none() {
            return self.comment_on_review(id, text);
        }
        let request = self.open_review(id)?;
        let Some(number) = thread else {
            let text = text.ok_or_else(|| Refused::Invalid("Say which thread, or what to say in a new one".into()))?;
            let number = request.next_thread();
            // Naming no thread, it names a file: on neither, it went on the conversation.
            let path = path.unwrap_or_default();
            let said = ThreadComment { remote: None, by: by.clone(), at, text };
            request.threads.push(CommentThread::start(number, path, lines, code, said));
            request.timeline.push(ReviewEvent { at, by, what: ReviewChange::Commented { thread: number } });
            self.tell(id, ReviewNews::Said { thread: number, new: true });
            return Ok(());
        };
        // Only a reply opens a thread again: resolving is the one thing done without one.
        let resolve = resolve.filter(|resolve| *resolve);
        if text.is_none() && resolve.is_none() {
            return Err(Refused::Invalid("Say something in the thread, or resolve it".into()));
        }
        let Some(thread) = request.threads.iter_mut().find(|thread| thread.id == number) else {
            return Err(Refused::Invalid(format!("Review {id} has no thread {number}: review_get lists its threads")));
        };
        let replied = text.is_some();
        let resolved = thread.reply(text.map(|text| ThreadComment { remote: None, by: by.clone(), at, text }), resolve);
        if let Some(resolved) = resolved {
            request.timeline.push(reply_state(number, resolved, at, by));
        }
        if replied {
            self.tell(id, ReviewNews::Said { thread: number, new: false });
        }
        if let Some(resolved) = resolved {
            self.tell(id, ReviewNews::Resolved { thread: number, resolved });
        }
        Ok(())
    }

    /// Posts `text` on review `id`'s conversation, as on a pull request's:
    /// at once, on an open review or one that's over (not a cancelled one).
    fn comment_on_review(&mut self, id: ReviewId, text: Option<String>) -> Result<(), Refused> {
        let (at, by) = (self.now, self.actor.clone());
        let text = text.ok_or_else(|| Refused::Invalid("Say what to comment, or which thread to reply in".into()))?;
        let review = self.review_mut(id)?;
        if review.status == ReviewStatus::Cancelled {
            return Err(Refused::Invalid(format!("Review {id} is cancelled")));
        }
        review.request.timeline.push(ReviewEvent { at, by, what: ReviewChange::Comment { remote: None, text } });
        self.tell(id, ReviewNews::Commented);
        Ok(())
    }

    /// Notes what happened to review `id`, now.
    fn tell(&mut self, id: ReviewId, news: ReviewNews) {
        if let Some(review) = self.tasks.reviews.get_mut(&id) {
            review.updated = self.now;
        }
        self.applied.reviews.push((id, self.actor.clone(), news));
    }

    /// Cancels review `id`, as its ticket was.
    fn cancel_review(&mut self, id: ReviewId) {
        let (at, by) = (self.now, self.actor.clone());
        let Some(review) = self.tasks.reviews.get_mut(&id) else { return };
        review.status = ReviewStatus::Cancelled;
        review.request.timeline.push(ReviewEvent { at, by, what: ReviewChange::Cancelled });
        self.tell(id, ReviewNews::Cancelled);
    }

    /// Who `watch` subscribes: the acting bot, among the watchers, or the
    /// acting task thread, among the threads watching.
    fn watcher(&self) -> Result<Watcher, Refused> {
        match &self.actor {
            Actor::Bot { id } => Ok(Watcher::Party(Party::Bot { id: id.clone() })),
            Actor::Agent { thread } => Ok(Watcher::Thread(thread.clone())),
            _ => Err(Refused::NotAllowed("Only a bot or thread can watch a task".into())),
        }
    }

    /// A new work task's watchers: those it names, the operator when they
    /// make it or are given it, and the bot that asked to watch it.
    fn new_watchers(&self, new: &NewTask, watching: Option<&Watcher>) -> Vec<Party> {
        let mut watchers: Vec<Party> = Vec::new();
        let mut add = |party: Party| {
            if !watchers.contains(&party) {
                watchers.push(party);
            }
        };
        if self.actor == Actor::Operator || new.assignee.is_operator() {
            add(Party::operator());
        }
        if let Some(Watcher::Party(party)) = watching {
            add(party.clone());
        }
        new.watchers.iter().cloned().for_each(add);
        watchers
    }

    fn set_watch(&mut self, id: TaskId, watch: bool) -> Result<(), Refused> {
        let watcher = self.watcher()?;
        let task = self.task_mut_checked(id)?;
        let watching = match &watcher {
            Watcher::Party(party) => task.watchers.contains(party),
            Watcher::Thread(thread) => task.watching_threads.contains(thread),
        };
        if watch == watching {
            return Ok(());
        }
        match (watcher, watch) {
            (Watcher::Party(party), true) => task.watchers.push(party),
            (Watcher::Party(party), false) => task.watchers.retain(|watcher| *watcher != party),
            (Watcher::Thread(thread), true) => task.watching_threads.push(thread),
            (Watcher::Thread(thread), false) => task.watching_threads.retain(|watcher| *watcher != thread),
        }
        self.record(id, Change::Watching { watch, party: None });
        Ok(())
    }

    /// Adds `party` to `id`'s watchers, or takes them off; recorded as
    /// [`Self::set_watch`] is when it's the actor themselves.
    fn set_watcher(&mut self, id: TaskId, party: Party, watch: bool) {
        let task = self.task_mut(id);
        if watch == task.watchers.contains(&party) {
            return;
        }
        if watch {
            task.watchers.push(party.clone());
        } else {
            task.watchers.retain(|watcher| *watcher != party);
        }
        let party = (!party.is(&self.actor)).then_some(party);
        self.record(id, Change::Watching { watch, party });
    }

    fn edit(&mut self, id: TaskId, edit: Edit) -> Result<(), Refused> {
        self.task(id)?;
        if let Some(title) = edit.title {
            let title = non_empty(&title, "A task needs a title")?;
            let from = std::mem::replace(&mut self.task_mut(id).title, title.clone());
            self.set_if_changed(id, Field::Title, &from, &title);
        }
        if let Some(purpose) = edit.purpose {
            let from = std::mem::replace(&mut self.task_mut(id).purpose, purpose.clone());
            self.set_if_changed(id, Field::Purpose, &from, &purpose);
        }
        if let Some(repo) = edit.repo {
            let from = std::mem::replace(&mut self.task_mut(id).repo, repo.clone());
            self.set_if_changed(id, Field::Repo, &from, &repo);
        }
        if let Some(project) = edit.project {
            if let Some(project) = project {
                self.tasks.check_project(project, self.tasks.tasks[&id].project)?;
            }
            let from = std::mem::replace(&mut self.task_mut(id).project, project);
            self.set_if_changed(id, Field::Project, &from, &project);
        }
        if let Some(priority) = edit.priority {
            let from = std::mem::replace(&mut self.task_mut(id).priority, priority);
            self.set_if_changed(id, Field::Priority, &from, &priority);
        }
        if let Some(outcome) = edit.outcome {
            let outcome = outcome.map(|o| o.trim().to_owned()).filter(|o| !o.is_empty());
            let from = std::mem::replace(&mut self.task_mut(id).outcome, outcome.clone());
            self.set_if_changed(id, Field::Outcome, &from, &outcome);
        }
        if let Some(strongest) = edit.strongest {
            let from = std::mem::replace(&mut self.task_mut(id).strongest, strongest);
            self.set_if_changed(id, Field::Strongest, &from, &strongest);
        }
        if let Some(planner) = edit.planner {
            let from = std::mem::replace(&mut self.task_mut(id).planner, planner.clone());
            self.set_if_changed(id, Field::Planner, &from, &planner);
        }
        Ok(())
    }

    fn set_status(&mut self, id: TaskId, status: Status, comment: Option<String>) -> Result<(), Refused> {
        let task = self.task(id)?;
        let comment = comment.map(|c| c.trim().to_owned()).filter(|c| !c.is_empty());
        if status == Status::Blocked {
            return self.block_on(id, comment);
        }
        if status == Status::Planning && task.repo.is_none() {
            return Err(Refused::Invalid(format!("{id} has no repo: its planner reads the code there")));
        }
        // Moved into Planning, its planner starts; not when its plan is being made already.
        let plans = status == Status::Planning && !task.in_plan_flow() && self.actor != Actor::App;
        // Back from waiting on someone, the thread already on it goes on: no new start.
        let resumes = task.status == Status::Blocked && task.threads.executing.is_some();
        let starts = status == Status::InDevelopment
            && task.status != Status::InDevelopment
            && !resumes
            && self.starts_agent(task);
        if let Some(text) = comment {
            self.comment(id, text);
        }
        if starts && self.tasks.tasks[&id].assignee == Assignee::Unassigned {
            self.assign(id, Some(self.caller_party()), AgentChange::Keep)?;
        }
        let was_blocked = self.tasks.tasks[&id].status == Status::Blocked;
        self.move_to(id, status, None);
        if was_blocked && self.tasks.tasks[&id].status != Status::Blocked {
            // Answered and moved on in one update: its owner hears only the move.
            self.applied.answered.retain(|(task, _)| *task != id);
        }
        if starts {
            self.applied.start.push(id);
        }
        if plans {
            self.applied.plan.push(id);
        }
        Ok(())
    }

    /// Blocks `id` on whoever `comment` mentions: it asks them, and the first
    /// of them to comment answers it ([`Task::answered`]); its owner moves it
    /// back to the status it has now. Blocked again, it waits on them anew.
    fn block_on(&mut self, id: TaskId, comment: Option<String>) -> Result<(), Refused> {
        let task = self.task(id)?;
        if !task.is_open() {
            return Err(Refused::Invalid(format!("{id} is {}: reopen it first", task.status.label().to_lowercase())));
        }
        let own = self.actor.party();
        let parties: Vec<Party> = comment
            .as_deref()
            .map_or_else(Vec::new, crate::mentions::parties)
            .into_iter()
            .filter(|party| Some(party) != own.as_ref())
            .collect();
        let Some(text) = comment.filter(|_| !parties.is_empty()) else {
            return Err(Refused::Invalid(format!(
                "Say whom {id} waits on: block it with a comment that mentions them, such as @you for the operator \
                 or @hubie for a bot, and asks what it needs"
            )));
        };
        let back_to = if task.status == Status::Blocked { task.unblocks_to } else { Some(task.status) };
        self.comment(id, text);
        if self.tasks.tasks[&id].status == Status::Blocked {
            // Asked again: it waits on them rather than on its owner.
            self.task_mut(id).answered.clear();
            return Ok(());
        }
        let task = self.task_mut(id);
        task.unblocks_to = back_to;
        for party in &parties {
            if !task.asked.contains(party) {
                task.asked.push(party.clone());
            }
        }
        self.move_to(id, Status::Blocked, Some(Cause::WaitingOn { parties }));
        Ok(())
    }

    /// Records `text` as a comment on `id`: the parties it mentions (but
    /// whoever wrote it) are asked, and its writer no longer is. When it's
    /// blocked waiting on them, that's their answer: it stays blocked, and
    /// its owner hears it and moves it on ([`Applied::answered`]); a comment
    /// that isn't an answer but asks someone makes it wait on them again.
    fn comment(&mut self, id: TaskId, text: String) {
        self.comment_as(id, text, false);
    }

    fn comment_as(&mut self, id: TaskId, text: String, for_operator: bool) {
        let own = self.actor.party();
        let mentioned = crate::mentions::parties(&text);
        let asks: Vec<Party> = mentioned.iter().filter(|party| Some(*party) != own.as_ref()).cloned().collect();
        self.record(id, Change::Comment { remote: None, text, for_operator });
        let task = self.task_mut(id);
        let responded = own.filter(|party| task.asked.contains(party));
        task.asked.retain(|party| Some(party) != responded.as_ref());
        for party in mentioned {
            if Some(&party) != responded.as_ref() && Some(&party) != self.actor.party().as_ref() {
                let task = self.task_mut(id);
                if !task.asked.contains(&party) {
                    task.asked.push(party);
                }
            }
        }
        let task = self.task_mut(id);
        // Asking someone again while it's blocked: it waits on them anew.
        if responded.is_none() && task.status == Status::Blocked && !asks.is_empty() {
            task.answered.clear();
        }
        if let Some(party) = responded.filter(|_| task.status == Status::Blocked) {
            if !task.answered.contains(&party) {
                task.answered.push(party.clone());
            }
            self.applied.answered.push((id, party));
        }
    }

    /// Whether moving `task` into development should start its agent: it's
    /// work for an agent, moved by someone other than the agent already on
    /// it or the app following that agent's thread.
    fn starts_agent(&self, task: &Task) -> bool {
        let by_executor =
            task.threads.executing.as_ref().is_some_and(|thread| self.actor == Actor::Agent { thread: thread.clone() });
        task.remote.is_none() && self.actor != Actor::App && !by_executor
    }

    fn set_parent(&mut self, id: TaskId, parent: Option<TaskId>) -> Result<(), Refused> {
        let from = self.task(id)?.parent;
        if let Some(parent) = parent {
            self.task(parent)?;
            // The new parent can't be the task or one of its own subtasks.
            let mut up = Some(parent);
            while let Some(ancestor) = up {
                if ancestor == id {
                    return Err(Refused::Invalid(format!("{parent} is part of {id}")));
                }
                up = self.tasks.get(ancestor).and_then(|task| task.parent);
            }
        }
        if from != parent {
            self.task_mut(id).parent = parent;
            self.set(id, Field::Parent, &from, &parent);
        }
        Ok(())
    }

    fn block(&mut self, id: TaskId, by: TaskId) -> Result<(), Refused> {
        let from = self.task(id)?.blocked_by.clone();
        self.task(by)?;
        if from.contains(&by) {
            return Ok(());
        }
        if self.waits_for(by, id) {
            return Err(Refused::Invalid(format!("{by} already waits for {id}")));
        }
        self.task_mut(id).blocked_by.push(by);
        let to = self.task_mut(id).blocked_by.clone();
        self.set(id, Field::BlockedBy, &from, &to);
        Ok(())
    }

    fn unblock(&mut self, id: TaskId, by: TaskId) -> Result<(), Refused> {
        let from = self.task(id)?.blocked_by.clone();
        if !from.contains(&by) {
            return Ok(());
        }
        self.task_mut(id).blocked_by.retain(|b| *b != by);
        let to = self.task_mut(id).blocked_by.clone();
        self.set(id, Field::BlockedBy, &from, &to);
        Ok(())
    }

    fn work_to_start(&self, id: TaskId) -> Result<&Task, Refused> {
        let task = self.task(id)?;
        if !task.is_open() {
            return Err(Refused::Invalid(format!("{id} is {}; reopen it first", task.status.label().to_lowercase())));
        }
        Ok(task)
    }

    fn start(&mut self, id: TaskId, thread: ThreadRef, default_agent: AgentKind) -> Result<(), Refused> {
        let task = self.work_to_start(id)?;
        let party = if task.assignee == Assignee::Unassigned { self.caller_party() } else { task.assignee.clone() };
        let agent = task.agent_for_start(default_agent);
        self.check_free(id, &thread)?;
        self.set_assignment(id, &party, Some(&agent));
        self.begin_work(id, thread);
        Ok(())
    }

    fn pick_up(
        &mut self,
        id: TaskId,
        thread: ThreadRef,
        reported_model: Option<String>,
        thread_meta: impl Fn(&ThreadRef) -> Result<Option<ThreadMeta>, Refused>,
    ) -> Result<(), Refused> {
        let task = self.work_to_start(id)?;
        self.check_free(id, &thread)?;
        if let Some(other) = task.threads.executing.as_ref().filter(|other| **other != thread)
            && thread_meta(other)?.is_some_and(|meta| meta.state == ThreadState::Running)
        {
            return Err(Refused::Invalid(format!("Another thread is still working on {id}")));
        }
        let meta = thread_meta(&thread)?.ok_or_else(|| Refused::Invalid("This conversation isn't saved".into()))?;
        let party = match &task.assignee {
            Assignee::Unassigned => Assignee::operator(),
            party => party.clone(),
        };
        let already_working =
            task.threads.executing.as_ref() == Some(&thread) && task.status == Status::InDevelopment && !task.idle;
        let agent = AgentSpec { kind: meta.agent, model: meta.model.or(reported_model), effort: meta.effort };
        self.set_assignment(id, &party, Some(&agent));
        if !already_working {
            self.begin_work(id, thread);
        }
        Ok(())
    }

    /// `thread` plans `id` from now on: its Plan's versions come from it.
    fn begin_planning(&mut self, id: TaskId, thread: ThreadRef) {
        if self.task_mut(id).threads.planner.as_ref() == Some(&thread) {
            return;
        }
        let task = self.task_mut(id);
        task.threads.attached.retain(|t| *t != thread);
        task.threads.planner = Some(thread.clone());
        self.record(id, Change::Linked { thread, executing: false });
    }

    fn begin_work(&mut self, id: TaskId, thread: ThreadRef) {
        self.link(id, thread.clone(), true);
        self.task_mut(id).idle = false;
        self.record(id, Change::Started { thread });
        self.move_to(id, Status::InDevelopment, None);
    }

    fn complete(&mut self, id: TaskId, outcome: &str) -> Result<(), Refused> {
        let task = self.task(id)?;
        if !task.is_open() {
            return Err(Refused::Invalid(format!("{id} is already {}", task.status.label().to_lowercase())));
        }
        // An agent's work waits on whoever it was done for, unless they complete it
        // themselves. That's where it goes, not who may finish it: anyone may move it to done.
        let reviewed_elsewhere = task.goes_to_assignee() && !task.works_for().is(&self.actor) && !self.is_operator();
        let outcome = Some(outcome.trim().to_owned()).filter(|o| !o.is_empty());
        if outcome.is_some() {
            let from = std::mem::replace(&mut self.task_mut(id).outcome, outcome.clone());
            self.set_if_changed(id, Field::Outcome, &from, &outcome);
        }
        let to = if reviewed_elsewhere { Status::InReview } else { Status::Done };
        self.move_to(id, to, Some(Cause::Completed));
        Ok(())
    }

    fn answer(&mut self, id: ReviewId, answer: ReviewAnswer) -> Result<(), Refused> {
        let (at, by) = (self.now, self.actor.clone());
        let ticket = self.review_ref(id)?.ticket();
        // A pull request stays open until it's merged or closed on GitHub, which its own buttons ask for.
        let github = self.review_ref(id)?.on_github();
        if github && matches!(answer.verdict, Verdict::Merge | Verdict::Closed | Verdict::Chose(_)) {
            return Err(Refused::Invalid(format!(
                "{id} is a pull request on GitHub: it's merged or closed there, by the operator"
            )));
        }
        let request = self.open_review(id)?;
        if let Verdict::Chose(choice) = &answer.verdict
            && !request.choices.contains(choice)
        {
            return Err(Refused::Invalid(format!("{choice} isn't one of {id}'s choices")));
        }
        let ReviewAnswer { verdict, comment, line_comments, replies } = answer;
        let comment = comment.map(|comment| comment.trim().to_owned()).filter(|comment| !comment.is_empty());
        if verdict == Verdict::Commented && comment.is_none() && line_comments.is_empty() && replies.is_empty() {
            return Err(Refused::Invalid("There's no comment to send".into()));
        }
        // Until what it shows is pinned, there's no telling whether it has a branch to merge.
        if verdict.merges()
            && let Some(reason) = request.unpinned_reason(id)
        {
            return Err(Refused::Invalid(reason));
        }
        if verdict == Verdict::Merge && request.merges().is_none() {
            return Err(Refused::Invalid(format!("Review {id} has no branch of its own to merge")));
        }
        for reply in &replies {
            if request.thread(reply.thread).is_none() {
                return Err(Refused::Invalid(format!("Review {id} has no thread {}", reply.thread)));
            }
        }
        if line_comments.iter().any(|comment| comment.text.trim().is_empty())
            || replies.iter().any(|reply| reply.text.trim().is_empty())
        {
            return Err(Refused::Invalid("A review comment is empty".into()));
        }
        let mut started = Vec::new();
        let mut round = Vec::new();
        for comment in line_comments {
            let number = request.next_thread();
            let lines = comment.lines();
            let said = ThreadComment { remote: None, by: by.clone(), at, text: comment.text };
            request.threads.push(CommentThread::start(number, comment.path, lines, comment.code, said));
            started.push(number);
            round.push(SubmittedComment { thread: number, index: 0 });
        }
        let mut thread_events = Vec::new();
        for reply in replies {
            let thread = request.threads.iter_mut().find(|thread| thread.id == reply.thread).expect("checked above");
            round.push(SubmittedComment { thread: reply.thread, index: thread.comments.len() });
            let said = ThreadComment { remote: None, by: by.clone(), at, text: reply.text };
            if let Some(resolved) = thread.reply(Some(said), reply.resolve.then_some(true)) {
                thread_events.push(reply_state(reply.thread, resolved, at, by.clone()));
            }
        }
        // Work on a branch of its own is done once it's merged, not when it's approved.
        let awaits_merge = github || (verdict.merges() && request.merges().is_some());
        let what = ReviewChange::Submitted {
            remote: None,
            verdict: verdict.clone(),
            comment: comment.clone(),
            threads: started,
            round: Some(round),
        };
        request.timeline.push(ReviewEvent { at, by, what });
        request.timeline.extend(thread_events);
        match &verdict {
            Verdict::ChangesRequested => request.waiting_on = WaitingOn::Author,
            Verdict::Approved if github => {}
            Verdict::Approved | Verdict::Chose(_) | Verdict::Merge | Verdict::Closed => {
                request.answer = Some(ReviewAnswer {
                    verdict: verdict.clone(),
                    comment,
                    line_comments: Vec::new(),
                    replies: Vec::new(),
                });
            }
            Verdict::Commented => {}
        }
        if verdict.ends() && !github {
            self.review_mut(id)?.status = ReviewStatus::Closed;
        }
        self.tell(id, ReviewNews::Answered { verdict: verdict.clone() });
        // The review decides where the ticket's work goes.
        let Some(ticket) = ticket else { return Ok(()) };
        let Some(status) = self.tasks.get(ticket).map(|task| task.status) else { return Ok(()) };
        let cause = Some(Cause::Reviewed { review: id });
        match verdict {
            Verdict::Approved if status == Status::InReview && !awaits_merge => {
                self.move_to(ticket, Status::Done, cause);
            }
            Verdict::ChangesRequested if status == Status::InReview => {
                self.move_to(ticket, Status::InDevelopment, cause);
            }
            _ => {}
        }
        Ok(())
    }

    /// Refuses `thread` as `id`'s executing thread when it executes another open task.
    fn check_free(&self, id: TaskId, thread: &ThreadRef) -> Result<(), Refused> {
        match self.tasks.executed_by(thread) {
            Some(other) if other.id != id => {
                Err(Refused::Invalid(format!("That thread already works on {}; finish it first", other.id)))
            }
            _ => Ok(()),
        }
    }

    fn link(&mut self, id: TaskId, thread: ThreadRef, executing: bool) {
        let task = self.task_mut(id);
        if executing {
            if task.threads.executing.as_ref() == Some(&thread) {
                return;
            }
            task.threads.attached.retain(|t| *t != thread);
            if let Some(previous) = task.threads.executing.replace(thread.clone()) {
                task.threads.attached.push(previous);
            }
        } else {
            if task.has_thread(&thread) {
                return;
            }
            task.threads.attached.push(thread.clone());
        }
        self.record(id, Change::Linked { thread, executing });
    }

    /// Moves `id` to `to`, and on to what follows from it.
    fn move_to(&mut self, id: TaskId, to: Status, cause: Option<Cause>) {
        let from = self.task_mut(id).status;
        if from == to {
            return;
        }
        let was_planning = self.task_mut(id).in_plan_flow();
        let task = self.task_mut(id);
        task.status = to;
        // Moved on, it no longer waits on its agent going on.
        task.idle = false;
        // Out of Blocked, or closed, it waits on nobody.
        if from == Status::Blocked || !to.is_open() {
            task.asked.clear();
            task.answered.clear();
            task.unblocks_to = None;
        }
        self.record(id, Change::Status { from, to, cause });
        if was_planning && !self.task_mut(id).in_plan_flow() {
            self.applied.planning_ended.push(id);
        }
        if !to.is_open() {
            self.closed(id, to);
        }
    }

    /// What follows from `id` being done or cancelled.
    fn closed(&mut self, id: TaskId, to: Status) {
        if to == Status::Cancelled {
            let open: Vec<TaskId> = self.tasks.children(id).filter(|c| c.is_open()).map(|c| c.id).collect();
            for child in open {
                self.move_to(child, Status::Cancelled, Some(Cause::ParentCancelled { parent: id }));
            }
            // Its review won't be answered.
            if let Some(review) = self.tasks.open_review_of(id).filter(|r| r.remote.is_none()).map(|review| review.id) {
                self.cancel_review(review);
            }
        }
        self.finish_parent_of(id);
    }

    /// Finishes `id`'s parent when it's only a container for its subtasks
    /// (no thread works on it) and they're all closed, at least one done.
    fn finish_parent_of(&mut self, id: TaskId) {
        let Some(parent) = self.tasks.get(id).and_then(|task| task.parent) else { return };
        let Some(task) = self.tasks.get(parent) else { return };
        if !task.is_open() || task.threads.executing.is_some() {
            return;
        }
        let children: Vec<Status> = self.tasks.children(parent).map(|c| c.status).collect();
        if children.iter().any(|s| s.is_open()) || !children.contains(&Status::Done) {
            return;
        }
        let to = if task.goes_to_assignee() { Status::InReview } else { Status::Done };
        if task.status != to {
            self.move_to(parent, to, Some(Cause::SubtasksClosed));
        }
    }

    /// Whether `from` waits for `to`, directly or through other tasks.
    fn waits_for(&self, from: TaskId, to: TaskId) -> bool {
        let mut stack = vec![from];
        let mut seen = Vec::new();
        while let Some(id) = stack.pop() {
            if id == to {
                return true;
            }
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
            if let Some(task) = self.tasks.get(id) {
                stack.extend(task.blocked_by.iter().copied());
            }
        }
        false
    }

    fn is_operator(&self) -> bool {
        matches!(self.actor, Actor::Operator | Actor::App)
    }

    fn task(&self, id: TaskId) -> Result<&Task, Refused> {
        self.tasks.get(id).ok_or(Refused::NotFound(id))
    }

    fn task_mut_checked(&mut self, id: TaskId) -> Result<&mut Task, Refused> {
        self.tasks.tasks.get_mut(&id).ok_or(Refused::NotFound(id))
    }

    /// A task known to be there.
    fn task_mut(&mut self, id: TaskId) -> &mut Task {
        self.tasks.tasks.get_mut(&id).expect("the task was checked")
    }

    fn record(&mut self, id: TaskId, change: Change) {
        self.task_mut(id).updated = self.now;
        self.applied.entries.push((id, Entry { at: self.now, actor: self.actor.clone(), change }));
    }

    fn set<T: Serialize>(&mut self, id: TaskId, field: Field, from: &T, to: &T) {
        let json = |value: &T| serde_json::to_value(value).unwrap_or(Value::Null);
        self.record(id, Change::Set { field, from: json(from), to: json(to) });
    }

    fn set_if_changed<T: Serialize + PartialEq>(&mut self, id: TaskId, field: Field, from: &T, to: &T) {
        if from != to {
            self.set(id, field, from, to);
        }
    }
}

/// A party as a hosted ticket keeps it: a bot is its delegate and the host's assignee is the
/// operator; anyone else is the assignee, with no delegate.
fn hosted_party(party: Assignee) -> (Assignee, Option<Party>) {
    match party {
        Assignee::Bot { id } => (Assignee::operator(), Some(Party::Bot { id })),
        other => (other, None),
    }
}

fn non_empty(text: &str, error: &str) -> Result<String, Refused> {
    let text = text.trim().to_owned();
    if text.is_empty() { Err(Refused::Invalid(error.to_owned())) } else { Ok(text) }
}

/// Who a bot's or thread's own subscription is: a bot watches as a party, a
/// task thread among the threads watching.
enum Watcher {
    Party(Party),
    Thread(ThreadRef),
}
