//! Who may do what to which task.
//!
//! Every role sees and changes tasks in every project, including moving,
//! finishing and reopening them. Completing an agent's work for someone else
//! puts the ticket in review, where it waits on its assignee.
//!
//! An agent's new tasks default to its project and its own task as parent.
//! A plain chat files work in the backlog. A new review defaults to the
//! operator, and any bot can answer it. A conversation agent records answers
//! the user gave it, with their words, and links only its own thread.
//!
//! Agent Hub handles routing, idle state, merge verification and review pins.
//! The operator and the app can purge trash, and bots and threads can watch
//! tasks.

use crate::model::{Actor, TaskId, TaskKind, ThreadRef, Verdict};
use crate::tasks::{NewTask, Op, Refused, Tasks};

/// Who is acting on the tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// The person using the app.
    Operator,
    /// The app itself, keeping tasks in step with their threads.
    App,
    /// A bot. It belongs to no project and works in any.
    Bot { id: String },
    /// The agent working in `thread`.
    Agent { thread: ThreadRef },
}

impl Role {
    pub fn actor(&self) -> Actor {
        match self {
            Self::Operator => Actor::Operator,
            Self::App => Actor::App,
            Self::Bot { id, .. } => Actor::Bot { id: id.clone() },
            Self::Agent { thread } => Actor::Agent { thread: thread.clone() },
        }
    }
}

/// `op` as `role` may apply it (an agent's new task gets its project and
/// parent filled in), or why it may not.
pub(crate) fn admit(tasks: &Tasks, role: &Role, op: Op) -> Result<Op, Refused> {
    if let Op::Delete { id, .. } | Op::Restore { id, .. } = op {
        let restore = matches!(op, Op::Restore { .. });
        if restore { tasks.get_including_deleted(id).filter(|task| task.deleted) } else { tasks.get(id) }
            .ok_or(Refused::NotFound(id))?;
        return Ok(op);
    }

    if let Some(id) = op.task() {
        tasks.get(id).ok_or(Refused::NotFound(id))?;
    }
    for id in referenced(&op) {
        tasks.get(id).ok_or(Refused::NotFound(id))?;
    }
    match role {
        Role::Operator | Role::App => Ok(op),
        _ if matches!(op, Op::SetIdle { .. }) => {
            Err(Refused::NotAllowed("Only Agent Hub marks a task's agent idle, following its thread".into()))
        }
        _ if matches!(op, Op::WorkMerged { .. }) => {
            Err(Refused::NotAllowed("Only Agent Hub verifies a ticket's merge".into()))
        }
        _ if matches!(op, Op::Route { .. }) => Err(Refused::NotAllowed(
            "Agent Hub picks a task's agent from its kind as it starts; give the agent with task_assign instead".into(),
        )),
        Role::Bot { .. } if matches!(op, Op::PinReview { .. }) => Err(only_the_app()),
        Role::Bot { .. } => Ok(op),
        Role::Agent { thread } => admit_agent(tasks, thread, op),
    }
}

/// Other tasks `op` names, which must exist.
fn referenced(op: &Op) -> Vec<TaskId> {
    match op {
        Op::Create(new) | Op::RequestReview { review: new, .. } => {
            new.parent.into_iter().chain(new.blocked_by.iter().copied()).collect()
        }
        Op::SetParent { parent, .. } => parent.iter().copied().collect(),
        Op::Block { by, .. } | Op::Unblock { by, .. } => vec![*by],
        _ => Vec::new(),
    }
}

fn only_the_app() -> Refused {
    Refused::NotAllowed("Only Agent Hub pins what a review shows".into())
}

/// Fill in the project and parent an agent left out.
fn agents_task(tasks: &Tasks, thread: &ThreadRef, mut new: NewTask) -> NewTask {
    new.project.get_or_insert_with(|| thread.project.clone());
    if new.parent.is_none() {
        match tasks.executed_by(thread) {
            Some(own) => new.parent = Some(own.id),
            // Without a task of its own, it files work for the operator to triage.
            None if !matches!(new.kind, TaskKind::Review(_)) => new.ready = false,
            None => {}
        }
    }
    new
}

fn admit_agent(tasks: &Tasks, thread: &ThreadRef, op: Op) -> Result<Op, Refused> {
    match op {
        Op::Delete { .. } | Op::Restore { .. } | Op::SetIdle { .. } | Op::WorkMerged { .. } | Op::Route { .. } => {
            unreachable!("admit checked it")
        }
        Op::Create(new) => Ok(Op::Create(agents_task(tasks, thread, new))),
        Op::RequestReview { review, texts } => {
            Ok(Op::RequestReview { review: agents_task(tasks, thread, review), texts })
        }
        Op::PinReview { .. } => Err(only_the_app()),
        Op::Start { .. } => {
            Err(Refused::NotAllowed("Agents start a task by moving it into development, with task_update".into()))
        }
        // An agent doesn't review: it records what the user answered in its conversation.
        Op::Answer { ref answer, .. } => {
            if matches!(answer.verdict, Verdict::Merge | Verdict::Commented) {
                return Err(Refused::NotAllowed(
                    "Agents record an approval, a request for changes or a closing; comments go in review_comment"
                        .into(),
                ));
            }
            if answer.comment.as_deref().is_none_or(|note| note.trim().is_empty()) {
                return Err(Refused::NotAllowed(
                    "Agents don't answer reviews: record the user's answer only when they gave it in this \
                     conversation, with their words in the note"
                        .into(),
                ));
            }
            Ok(op)
        }
        Op::Attach { thread: ref linked, executing, .. } => {
            if *linked != *thread {
                return Err(Refused::NotAllowed("Agents attach only their own thread".into()));
            }
            if executing {
                return Err(Refused::NotAllowed("Leave out the thread to pick up a task in this conversation".into()));
            }
            Ok(op)
        }
        Op::PickUp { thread: ref linked, .. } => {
            if *linked != *thread {
                return Err(Refused::NotAllowed("Agents pick up tasks only in their own thread".into()));
            }
            Ok(op)
        }
        Op::Detach { thread: ref linked, .. } => {
            if *linked != *thread {
                return Err(Refused::NotAllowed("Agents detach only their own thread".into()));
            }
            Ok(op)
        }
        Op::SetStatus { .. }
        | Op::Edit { .. }
        | Op::Assign { .. }
        | Op::ReviewComment { .. }
        | Op::ReviewMerged { .. }
        | Op::Continue { .. }
        | Op::Comment { .. }
        | Op::SetWatch { .. }
        | Op::SetWatcher { .. }
        | Op::AddFiles { .. }
        | Op::RemoveFile { .. }
        | Op::SetParent { .. }
        | Op::Block { .. }
        | Op::Unblock { .. }
        | Op::Complete { .. } => Ok(op),
    }
}
