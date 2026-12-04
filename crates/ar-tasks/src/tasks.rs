//! All the tasks, and every change to them as an [`Op`] that keeps the
//! status rules: moving an agent's task into development starts its agent,
//! closing a parent's last subtask finishes it, cancelling a parent cancels
//! its subtasks, completing asks for review when there's a reviewer, and
//! answering a review moves the work it reviewed, and a review always
//! belongs to a ticket (one is made for it when the work has none). What a task waits for is
//! for whoever plans the work to read: it never moves a task by itself.
//!
//! An op is checked whole before anything changes ([`crate::permissions`],
//! then its own checks), so a refused op changes nothing. What changed comes
//! back as history [`Entry`]s, per task, for the store to append.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::Serialize;
use serde_json::Value;

use ar_store::threads::{ThreadMeta, ThreadState};

use crate::history::{Cause, Change, Entry, Field};
use crate::model::{
    Actor, AgentSpec, Assignee, Priority, Review, ReviewAnswer, Status, Task, TaskFile, TaskId, TaskKind, TaskThreads,
    ThreadRef, Verdict,
};
use crate::permissions::{self, Role};

/// A new task, as its creator describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewTask {
    pub title: String,
    pub purpose: String,
    pub project: Option<PathBuf>,
    pub kind: TaskKind,
    pub assignee: Assignee,
    pub agent: Option<AgentSpec>,
    pub priority: Priority,
    pub parent: Option<TaskId>,
    pub blocked_by: Vec<TaskId>,
    /// Who reviews it; by default the party whose agent does the work.
    pub review: Option<Review>,
    /// To do rather than backlog.
    pub ready: bool,
    /// Subscribe the creating bot or thread to task notices.
    pub watch: bool,
    /// The files its purpose embeds, kept with it ([`crate::files`]); each
    /// is added by its creator as it's made.
    pub files: Vec<TaskFile>,
}

/// Changes to a task's own fields; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edit {
    pub title: Option<String>,
    pub purpose: Option<String>,
    pub project: Option<Option<PathBuf>>,
    pub priority: Option<Priority>,
    pub review: Option<Review>,
    pub outcome: Option<Option<String>>,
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
    /// Moves a task; `comment` says why (a reason is needed to block a task
    /// by hand).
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
    Comment {
        id: TaskId,
        text: String,
    },
    /// Start or stop the acting bot or thread's subscription.
    SetWatch {
        id: TaskId,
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
    /// Answers a review task.
    Answer {
        id: TaskId,
        answer: ReviewAnswer,
    },
    /// The thread working on it goes on with another agent or model
    /// (`with`, as shown), which becomes the task's; `reason` says why.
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
}

impl Op {
    /// The task the op is about; none for a new one.
    pub fn task(&self) -> Option<TaskId> {
        match self {
            Self::Create(_) => None,
            Self::Delete { id, .. }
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
            | Self::Comment { id, .. }
            | Self::SetWatch { id, .. }
            | Self::AddFiles { id, .. }
            | Self::RemoveFile { id, .. }
            | Self::Complete { id, .. }
            | Self::Answer { id, .. }
            | Self::Continue { id, .. }
            | Self::SetIdle { id, .. } => Some(*id),
        }
    }
}

/// Why an op changed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    NotFound(TaskId),
    NotAllowed(String),
    Invalid(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "There's no task {id}"),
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

/// Every task, by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tasks {
    tasks: BTreeMap<TaskId, Task>,
    /// The number the next task gets.
    next: u64,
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
        let past_highest = tasks.keys().next_back().map_or(1, |id| id.0 + 1);
        Self { tasks, next: next.max(past_highest) }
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

    /// The tasks `id` waits for that aren't done yet.
    pub fn open_blockers(&self, id: TaskId) -> Vec<TaskId> {
        let Some(task) = self.get(id) else { return Vec::new() };
        task.blocked_by
            .iter()
            .copied()
            .filter(|by| self.get_including_deleted(*by).is_none_or(|by| !by.deleted && by.status != Status::Done))
            .collect()
    }

    /// The open task `thread` executes, if any: a thread works on one at a time.
    pub fn executed_by(&self, thread: &ThreadRef) -> Option<&Task> {
        self.all().find(|task| task.is_open() && task.threads.executing.as_ref() == Some(thread))
    }

    /// Threads that execute tasks, including completed tasks and tasks in the trash.
    pub fn executing_threads(&self) -> impl Iterator<Item = &ThreadRef> {
        self.records().filter_map(|task| task.threads.executing.as_ref())
    }

    /// The review that follows up on review `id`, if one does.
    pub fn follow_up_of(&self, id: TaskId) -> Option<&Task> {
        self.get(id)?;
        self.all().find(|task| matches!(&task.kind, TaskKind::Review(r) if r.previous == Some(id)))
    }

    /// The reviews asked for on ticket `id`, oldest first.
    pub fn reviews_of(&self, id: TaskId) -> Vec<&Task> {
        self.children(id).filter(|task| task.is_review()).collect()
    }

    /// The review of ticket `id` that waits for its answer, the latest if
    /// there are several.
    pub fn open_review_of(&self, id: TaskId) -> Option<&Task> {
        self.children(id).filter(|task| task.is_review() && task.is_open()).last()
    }

    /// Which round review `id` is: 1, or one more than the review it follows up on.
    pub fn review_round(&self, id: TaskId) -> usize {
        let mut round = 1;
        let mut at = self.get_including_deleted(id);
        while let Some(TaskKind::Review(request)) = at.map(|task| &task.kind)
            && let Some(previous) = request.previous
            && round < 1000
        {
            round += 1;
            at = self.get_including_deleted(previous);
        }
        round
    }

    /// The thread whose agent asked for review `id`, which gets the answer:
    /// the thread attached to it, or else the one working on the task it reviews.
    pub fn requester(&self, id: TaskId) -> Option<ThreadRef> {
        let task = self.get(id)?;
        if let Actor::Agent { thread } = &task.created_by {
            return Some(thread.clone());
        }
        task.threads.attached.first().cloned().or_else(|| {
            task.parent.and_then(|parent| self.get(parent)).and_then(|parent| parent.threads.executing.clone())
        })
    }

    /// What unassigns the open tasks assigned to the bot `bot`, as when it's
    /// deleted; each leaves an entry in its task's history.
    pub fn unassigning_bot(&self, bot: &str) -> Vec<Op> {
        let assignee = Assignee::Bot { id: bot.to_owned() };
        self.all()
            .filter(|task| task.is_open() && task.assignee == assignee)
            .map(|task| Op::Assign {
                id: task.id,
                assignee: Some(if task.agent.is_some() { Assignee::Operator } else { Assignee::Unassigned }),
                agent: AgentChange::Keep,
            })
            .collect()
    }

    /// The tasks `thread` is attached to for context.
    pub fn attached_to<'a>(&'a self, thread: &'a ThreadRef) -> impl Iterator<Item = &'a Task> {
        self.all().filter(move |task| task.threads.attached.contains(thread))
    }

    /// Gives each review kept from before reviews belonged to tickets one:
    /// work the operator owns, named after the review, as old as it, in
    /// review while the review is open and closed as it is otherwise, with the
    /// thread that asked for it attached. What it changed, at `now`.
    pub fn ticket_reviews(&mut self, now: i64) -> Applied {
        let orphans: Vec<Task> = self.all().filter(|task| task.is_review() && task.parent.is_none()).cloned().collect();
        let mut applied = Applied::default();
        for review in orphans {
            let new = NewTask {
                title: review.title.clone(),
                project: review.project.clone(),
                assignee: Assignee::Operator,
                priority: review.priority,
                ready: true,
                ..NewTask::default()
            };
            let Ok(made) = self.apply(&Role::App, Op::Create(new), now) else { continue };
            let Some(ticket) = made.created else { continue };
            let mut ops = vec![Op::SetParent { id: review.id, parent: Some(ticket) }];
            let status = match review.status {
                status if status.is_open() => Status::InReview,
                status => status,
            };
            ops.push(Op::SetStatus { id: ticket, status, comment: None });
            if let Some(thread) = self.requester(review.id) {
                ops.push(Op::Attach { id: ticket, thread, executing: false });
            }
            let mut entries = made.entries;
            for op in ops {
                match self.apply(&Role::App, op, now) {
                    Ok(done) => entries.extend(done.entries),
                    Err(err) => tracing::warn!("Couldn't put review {} on ticket {ticket}: {err}", review.id),
                }
            }
            // Dated as the review, so it shows where the review did.
            if let Some(task) = self.tasks.get_mut(&ticket) {
                (task.created, task.updated) = (review.created, review.updated);
            }
            if let Some(task) = self.tasks.get_mut(&review.id) {
                task.updated = review.updated;
            }
            for (id, entry) in &mut entries {
                if *id == ticket {
                    entry.at = review.created;
                }
            }
            applied.entries.extend(entries);
        }
        applied
    }

    /// Applies `op` for `role` at `now` (Unix seconds), or changes nothing
    /// and says why.
    pub fn apply(&mut self, role: &Role, op: Op, now: i64) -> Result<Applied, Refused> {
        self.apply_with_threads(role, op, now, |_| Ok(None))
    }

    pub(crate) fn apply_with_threads(
        &mut self,
        role: &Role,
        op: Op,
        now: i64,
        thread_meta: impl Fn(&ThreadRef) -> Result<Option<ThreadMeta>, Refused>,
    ) -> Result<Applied, Refused> {
        let op = permissions::admit(self, role, op)?;
        let mut run = Run { tasks: self, actor: role.actor(), now, applied: Applied::default() };
        run.op(op, thread_meta)?;
        Ok(run.applied)
    }
}

/// Who reviews work by default. Plain work needs no separate review.
fn default_review(assignee: &Assignee, agent: Option<&AgentSpec>) -> Review {
    match (assignee, agent) {
        (Assignee::Operator, Some(_)) => Review::Operator,
        (Assignee::Bot { id }, Some(_)) => Review::Bot { id: id.clone() },
        _ => Review::None,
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
        thread_meta: impl Fn(&ThreadRef) -> Result<Option<ThreadMeta>, Refused>,
    ) -> Result<(), Refused> {
        match op {
            Op::Create(new) => self.create(new),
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
            Op::Start { id, thread } => self.start(id, thread),
            Op::Comment { id, text } => {
                self.task(id)?;
                let text = non_empty(&text, "The comment is empty")?;
                self.record(id, Change::Comment { text });
                Ok(())
            }
            Op::SetWatch { id, watch } => self.set_watch(id, watch),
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
                if self.task(id)?.kind != TaskKind::Work {
                    return Err(Refused::Invalid(format!("{id} is a review")));
                }
                self.task_mut(id).agent = Some(agent);
                let reason = reason.map(|reason| reason.trim().to_owned()).filter(|reason| !reason.is_empty());
                self.record(id, Change::Continued { with, reason });
                Ok(())
            }
            // A mark the board shows, not a change worth a history entry.
            Op::SetIdle { id, idle } => {
                self.task_mut_checked(id)?.idle = idle;
                Ok(())
            }
        }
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
        // Hidden tasks keep their links, for their own restore.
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
            && let Some(party) = self.tasks.executed_by(thread).map(|task| &task.assignee)
            && *party != Assignee::Unassigned
        {
            return party.clone();
        }
        Assignee::from_actor(&self.actor)
    }

    fn party_for_agent(&self, party: Assignee) -> Assignee {
        if party == Assignee::Unassigned || (matches!(self.actor, Actor::Bot { .. }) && party != Assignee::Operator) {
            self.caller_party()
        } else {
            party
        }
    }

    fn assign(&mut self, id: TaskId, assignee: Option<Assignee>, agent: AgentChange) -> Result<(), Refused> {
        let task = self.task(id)?;
        let mut party = assignee.unwrap_or_else(|| task.assignee.clone());
        let setting_agent = matches!(agent, AgentChange::Set(Some(_)));
        let mut agent = match agent {
            AgentChange::Keep => task.agent.clone(),
            AgentChange::Set(agent) => agent,
        };
        if setting_agent {
            if matches!(self.actor, Actor::Bot { .. }) && task.assignee == Assignee::Operator {
                party = Assignee::Operator;
            }
            party = self.party_for_agent(party);
        } else if party == Assignee::Unassigned {
            agent = None;
        }
        if agent.is_some() && task.kind != TaskKind::Work {
            return Err(Refused::Invalid(format!("{id} is a review")));
        }
        self.set_assignment(id, &party, agent.as_ref());
        Ok(())
    }

    fn set_assignment(&mut self, id: TaskId, party: &Assignee, agent: Option<&AgentSpec>) {
        let task = self.task_mut(id);
        let from_party = std::mem::replace(&mut task.assignee, party.clone());
        let from_agent = std::mem::replace(&mut task.agent, agent.cloned());
        let review = task.review_follows_assignee.then(|| default_review(party, agent));
        let from_review = review.as_ref().map(|review| std::mem::replace(&mut task.review, review.clone()));
        self.set_if_changed(id, Field::Assignee, &from_party, party);
        self.set_if_changed(id, Field::Agent, &from_agent.as_ref(), &agent);
        if let (Some(from), Some(to)) = (from_review, review) {
            self.set_if_changed(id, Field::Review, &from, &to);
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
            Some(text) => self.record(id, Change::Comment { text }),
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
        let watchers = if new.watch { vec![self.watcher()?] } else { Vec::new() };
        if let Some(parent) = new.parent {
            self.task(parent)?;
        }
        for by in &new.blocked_by {
            self.task(*by)?;
        }
        let previous = self.follow_up(&mut new)?;
        // Every review belongs to a ticket: the one the review it follows up
        // on belongs to, or else a new one for the work it reviews.
        if matches!(new.kind, TaskKind::Review(_)) && new.parent.is_none() {
            let earlier = previous.and_then(|previous| self.tasks.get(previous)).and_then(|review| review.parent);
            new.parent = Some(match earlier.filter(|ticket| self.tasks.get(*ticket).is_some()) {
                Some(ticket) => ticket,
                None => self.ticket_for(&new),
            });
        }
        let id = TaskId(self.tasks.next);
        if new.agent.is_some() {
            if new.kind != TaskKind::Work {
                return Err(Refused::Invalid("Review tasks don't run an agent".into()));
            }
            new.assignee = self.party_for_agent(new.assignee);
        }
        self.tasks.next += 1;
        let review_follows_assignee = new.review.is_none();
        let review = new.review.unwrap_or_else(|| default_review(&new.assignee, new.agent.as_ref()));
        let mut blocked_by = new.blocked_by;
        blocked_by.dedup();
        let task = Task {
            id,
            title,
            purpose: new.purpose,
            project: new.project,
            kind: new.kind,
            assignee: new.assignee,
            agent: new.agent,
            status: if new.ready { Status::ToDo } else { Status::Backlog },
            priority: new.priority,
            created_by: self.actor.clone(),
            watchers,
            parent: new.parent,
            blocked_by,
            threads: TaskThreads::default(),
            review,
            review_follows_assignee,
            files: self.files_added(Vec::new(), new.files),
            outcome: None,
            blocked_reason: None,
            idle: false,
            created: self.now,
            updated: self.now,
            deleted: false,
            deletion_batch: None,
        };
        self.tasks.tasks.insert(id, task);
        self.applied.created = Some(id);
        self.record(id, Change::Created);
        if new.watch {
            self.record(id, Change::Watching { watch: true });
        }
        if !matches!(self.tasks.tasks[&id].kind, TaskKind::Review(_)) {
            return Ok(());
        }
        // An unanswered review it follows up on is replaced by it.
        if let Some(previous) = previous.filter(|previous| self.tasks.get(*previous).is_some_and(Task::is_open)) {
            self.move_to(previous, Status::Cancelled, Some(Cause::FollowedUp { by: id }));
        }
        // The work it reviews waits for the answer.
        if let Some(parent) = new.parent
            && self.tasks.get(parent).is_some_and(|task| task.status == Status::InDevelopment)
        {
            self.move_to(parent, Status::InReview, Some(Cause::ReviewRequested { review: id }));
        }
        Ok(())
    }

    /// Makes the ticket for review `new`, which is on none: work the operator
    /// owns, named after the review, in development in the asking agent's
    /// thread (when that thread works on nothing else).
    fn ticket_for(&mut self, new: &NewTask) -> TaskId {
        let id = TaskId(self.tasks.next);
        self.tasks.next += 1;
        let ticket = Task {
            id,
            title: new.title.trim().to_owned(),
            purpose: String::new(),
            project: new.project.clone(),
            kind: TaskKind::Work,
            assignee: Assignee::Operator,
            agent: None,
            status: Status::ToDo,
            priority: new.priority,
            created_by: self.actor.clone(),
            watchers: Vec::new(),
            parent: None,
            blocked_by: Vec::new(),
            threads: TaskThreads::default(),
            review: Review::None,
            review_follows_assignee: false,
            files: Vec::new(),
            outcome: None,
            blocked_reason: None,
            idle: false,
            created: self.now,
            updated: self.now,
            deleted: false,
            deletion_batch: None,
        };
        self.tasks.tasks.insert(id, ticket);
        self.record(id, Change::Created);
        if let Actor::Agent { thread } = self.actor.clone()
            && self.tasks.executed_by(&thread).is_none()
        {
            self.link(id, thread, true);
        }
        self.move_to(id, Status::InDevelopment, None);
        id
    }

    /// Checks the review `new` follows up on, if any, and carries over its
    /// open comments: those it was answered with when it asked for changes,
    /// or those it carried itself when it wasn't answered. Returns it.
    fn follow_up(&self, new: &mut NewTask) -> Result<Option<TaskId>, Refused> {
        let TaskKind::Review(request) = &mut new.kind else { return Ok(None) };
        let Some(previous) = request.previous else { return Ok(None) };
        let task = self.task(previous)?;
        let TaskKind::Review(before) = &task.kind else {
            return Err(Refused::Invalid(format!("{previous} isn't a review")));
        };
        let open = match &before.answer {
            Some(ReviewAnswer { verdict: Verdict::ChangesRequested, line_comments, .. }) => line_comments.clone(),
            Some(_) => Vec::new(),
            None => before.carried.clone(),
        };
        request.carried = open
            .into_iter()
            .map(|mut comment| {
                comment.from.get_or_insert(previous);
                comment
            })
            .collect();
        Ok(Some(previous))
    }

    fn watcher(&self) -> Result<Actor, Refused> {
        match &self.actor {
            Actor::Bot { .. } | Actor::Agent { .. } => Ok(self.actor.clone()),
            _ => Err(Refused::NotAllowed("Only a bot or thread can watch a task".into())),
        }
    }

    fn set_watch(&mut self, id: TaskId, watch: bool) -> Result<(), Refused> {
        let watcher = self.watcher()?;
        let watchers = &mut self.task_mut_checked(id)?.watchers;
        if watch == watchers.contains(&watcher) {
            return Ok(());
        }
        if watch {
            watchers.push(watcher);
        } else {
            watchers.retain(|actor| *actor != watcher);
        }
        self.record(id, Change::Watching { watch });
        Ok(())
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
        if let Some(project) = edit.project {
            let from = std::mem::replace(&mut self.task_mut(id).project, project.clone());
            self.set_if_changed(id, Field::Project, &from, &project);
        }
        if let Some(priority) = edit.priority {
            let from = std::mem::replace(&mut self.task_mut(id).priority, priority);
            self.set_if_changed(id, Field::Priority, &from, &priority);
        }
        if let Some(review) = edit.review {
            let task = self.task_mut(id);
            task.review_follows_assignee = false;
            let from = std::mem::replace(&mut task.review, review.clone());
            self.set_if_changed(id, Field::Review, &from, &review);
        }
        if let Some(outcome) = edit.outcome {
            let outcome = outcome.map(|o| o.trim().to_owned()).filter(|o| !o.is_empty());
            let from = std::mem::replace(&mut self.task_mut(id).outcome, outcome.clone());
            self.set_if_changed(id, Field::Outcome, &from, &outcome);
        }
        Ok(())
    }

    fn set_status(&mut self, id: TaskId, status: Status, comment: Option<String>) -> Result<(), Refused> {
        let task = self.task(id)?;
        let comment = comment.map(|c| c.trim().to_owned()).filter(|c| !c.is_empty());
        let open_blockers = self.tasks.open_blockers(id);
        if status == Status::Blocked && open_blockers.is_empty() && comment.is_none() {
            return Err(Refused::Invalid(format!("Say why {id} is blocked")));
        }
        let starts = status == Status::InDevelopment && task.status != Status::InDevelopment && self.starts_agent(task);
        if status == Status::InDevelopment
            && task.status != Status::InDevelopment
            && task.kind == TaskKind::Work
            && task.agent.is_none()
            && !(self.actor == Actor::App && task.threads.executing.is_some())
        {
            return Err(Refused::Invalid(format!("Assign {id} to an agent first")));
        }
        if status == Status::Blocked {
            let reason = comment.clone().or_else(|| Some(format!("Waits for {}", list(&open_blockers))));
            let from = std::mem::replace(&mut self.task_mut(id).blocked_reason, reason.clone());
            self.set_if_changed(id, Field::BlockedReason, &from, &reason);
        } else if let Some(text) = comment {
            self.record(id, Change::Comment { text });
        }
        if starts && self.tasks.tasks[&id].assignee == Assignee::Unassigned {
            self.assign(id, Some(self.caller_party()), AgentChange::Keep)?;
        }
        self.move_to(id, status, None);
        if starts {
            self.applied.start.push(id);
        }
        Ok(())
    }

    /// Whether moving `task` into development should start its agent: it's
    /// work for an agent, moved by someone other than the agent already on
    /// it or the app following that agent's thread.
    fn starts_agent(&self, task: &Task) -> bool {
        let by_executor =
            task.threads.executing.as_ref().is_some_and(|thread| self.actor == Actor::Agent { thread: thread.clone() });
        task.kind == TaskKind::Work && task.agent.is_some() && self.actor != Actor::App && !by_executor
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
        if matches!(task.kind, TaskKind::Review(_)) {
            return Err(Refused::Invalid(format!("{id} is a review; answer it instead")));
        }
        Ok(task)
    }

    fn start(&mut self, id: TaskId, thread: ThreadRef) -> Result<(), Refused> {
        let task = self.work_to_start(id)?;
        if task.agent.is_none() {
            return Err(Refused::Invalid(format!("Assign {id} to an agent first")));
        }
        self.check_free(id, &thread)?;
        if task.assignee == Assignee::Unassigned {
            self.assign(id, Some(self.caller_party()), AgentChange::Keep)?;
        }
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
            Assignee::Unassigned => Assignee::Operator,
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
        if matches!(task.kind, TaskKind::Review(_)) {
            return Err(Refused::Invalid(format!("{id} is a review; answer it instead")));
        }
        let reviewed_elsewhere = task.review != Review::None && !task.review.is(&self.actor) && !self.is_operator();
        let outcome = Some(outcome.trim().to_owned()).filter(|o| !o.is_empty());
        if outcome.is_some() {
            let from = std::mem::replace(&mut self.task_mut(id).outcome, outcome.clone());
            self.set_if_changed(id, Field::Outcome, &from, &outcome);
        }
        let to = if reviewed_elsewhere { Status::InReview } else { Status::Done };
        self.move_to(id, to, Some(Cause::Completed));
        Ok(())
    }

    fn answer(&mut self, id: TaskId, answer: ReviewAnswer) -> Result<(), Refused> {
        let task = self.task(id)?;
        let TaskKind::Review(request) = &task.kind else {
            return Err(Refused::Invalid(format!("{id} isn't a review")));
        };
        if !task.is_open() {
            return Err(Refused::Invalid(format!("{id} is already {}", task.status.label().to_lowercase())));
        }
        if let Verdict::Chose(choice) = &answer.verdict
            && !request.choices.contains(choice)
        {
            return Err(Refused::Invalid(format!("{choice} isn't one of {id}'s choices")));
        }
        let (completes_parent, parent) = (request.completes_parent, task.parent);
        let verdict = answer.verdict.clone();
        if let TaskKind::Review(request) = &mut self.task_mut(id).kind {
            request.answer = Some(answer);
        }
        self.record(id, Change::Answered { verdict: verdict.clone() });
        self.move_to(id, Status::Done, None);
        // The review of finished work decides where that work goes.
        let Some(parent) = parent.filter(|_| completes_parent) else { return Ok(()) };
        let Some(status) = self.tasks.get(parent).map(|task| task.status) else { return Ok(()) };
        let cause = Some(Cause::Reviewed { review: id });
        match verdict {
            Verdict::Approved if status == Status::InReview => self.move_to(parent, Status::Done, cause),
            Verdict::ChangesRequested if status.is_open() => self.move_to(parent, Status::InDevelopment, cause),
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
        let task = self.task_mut(id);
        task.status = to;
        // Moved on, it no longer waits on its agent going on.
        task.idle = false;
        if from == Status::Blocked {
            let reason = self.task_mut(id).blocked_reason.take();
            if reason.is_some() {
                self.set(id, Field::BlockedReason, &reason, &None::<String>);
            }
        }
        self.record(id, Change::Status { from, to, cause });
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
        }
        self.finish_parent_of(id);
    }

    /// Finishes `id`'s parent when it's only a container for its subtasks
    /// (no thread works on it) and they're all closed, at least one done.
    fn finish_parent_of(&mut self, id: TaskId) {
        let Some(parent) = self.tasks.get(id).and_then(|task| task.parent) else { return };
        let Some(task) = self.tasks.get(parent) else { return };
        if !task.is_open() || task.threads.executing.is_some() || !matches!(task.kind, TaskKind::Work) {
            return;
        }
        let children: Vec<Status> = self.tasks.children(parent).map(|c| c.status).collect();
        if children.iter().any(|s| s.is_open()) || !children.contains(&Status::Done) {
            return;
        }
        let to = if task.review == Review::None { Status::Done } else { Status::InReview };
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

fn non_empty(text: &str, error: &str) -> Result<String, Refused> {
    let text = text.trim().to_owned();
    if text.is_empty() { Err(Refused::Invalid(error.to_owned())) } else { Ok(text) }
}

fn list(ids: &[TaskId]) -> String {
    ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}
