//! Who may do what to which task.
//!
//! Every role sees and changes tasks and reviews in every repo, including
//! moving, finishing and reopening tasks. Completing an agent's work for
//! someone else puts the ticket in review, where it waits on its assignee.
//!
//! An agent's new tasks default to its repo and its own task as parent.
//! A plain chat files work in the backlog. An agent's review is of its own
//! ticket's work, or of its thread's when it has none, and defaults to its
//! repo. Whom a review waits on isn't the asker's to pick: it's whom the
//! work is for (`Run::first_reviewer` in [`crate::tasks`]), and anyone but its
//! author can add reviewers. Any bot can answer any review.
//! A conversation agent records answers the user gave it, with their words,
//! and links only its own thread.
//!
//! Agent Hub handles routing, idle state, merge verification and review pins.
//! The operator and the app can purge trash, and bots and threads can watch
//! tasks.

use crate::model::{Actor, TaskId, ThreadRef, Verdict};
use crate::review::{NewReview, ReviewRef};
use crate::tasks::{NewTask, Op, Refused, Tasks};

/// Who is acting on the tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// The person using the app.
    Operator,
    /// The app itself, keeping tasks in step with their threads.
    App,
    /// A bot. It belongs to no repo and works in any.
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

    /// The role `actor` acts in.
    pub fn of(actor: &Actor) -> Self {
        match actor {
            Actor::Operator => Self::Operator,
            // Nothing acts as a teammate or a host here: what they did came in with a pull.
            Actor::App | Actor::Person { .. } | Actor::Host { .. } => Self::App,
            Actor::Bot { id } => Self::Bot { id: id.clone() },
            Actor::Agent { thread } => Self::Agent { thread: thread.clone() },
        }
    }
}

/// `op` as `role` may apply it (an agent's new task gets its repo and
/// parent filled in), or why it may not.
pub(crate) fn admit(tasks: &Tasks, role: &Role, op: Op) -> Result<Op, Refused> {
    admit_hosted(tasks, &op)?;
    if let Op::Delete { id, .. } | Op::Restore { id, .. } = op {
        let restore = matches!(op, Op::Restore { .. });
        if restore { tasks.get_including_deleted(id).filter(|task| task.deleted) } else { tasks.get(id) }
            .ok_or(Refused::NotFound(id))?;
        return Ok(op);
    }

    if let Some(id) = op.task() {
        tasks.get(id).ok_or(Refused::NotFound(id))?;
    }
    if let Some(id) = op.review() {
        tasks.review(id).ok_or(Refused::NoReview(ReviewRef::Id(id)))?;
    }
    for id in referenced(&op) {
        tasks.get(id).ok_or(Refused::NotFound(id))?;
    }
    if let Op::DecidePlan { id, by, .. } = &op {
        admit_plan_decision(tasks, role, *id, by.as_ref())?;
    }
    match role {
        Role::Operator | Role::App => Ok(op),
        _ if matches!(op, Op::SetIdle { .. }) => {
            Err(Refused::NotAllowed("Only Agent Hub marks a task's agent idle, following its thread".into()))
        }
        _ if matches!(op, Op::WorkMerged { .. }) => {
            Err(Refused::NotAllowed("Only Agent Hub verifies a ticket's merge".into()))
        }
        Role::Bot { .. }
            if matches!(
                op,
                Op::PinReview { .. }
                    | Op::ReviewPinned { .. }
                    | Op::ReviewPinFailed { .. }
                    | Op::ReviewRequester { .. }
            ) =>
        {
            Err(only_the_app())
        }
        Role::Bot { .. } => Ok(op),
        Role::Agent { thread } => admit_agent(tasks, thread, op),
    }
}

/// A hosted ticket's synced fields are its host's until changes to it are sent there, so ops
/// that change them are refused; local-only ones (its agent, its model, its repo, its
/// threads, whether its agent is idle, who hears of it) go on.
// until AH-243 (ticket 5): remove with the tooltips that say the same (`hosted_read_only` in the UI).
fn admit_hosted(tasks: &Tasks, op: &Op) -> Result<(), Refused> {
    let hosted = |id: TaskId| tasks.get_including_deleted(id).filter(|task| task.remote.is_some());
    let local_only = match op {
        Op::Attach { .. }
        | Op::Detach { .. }
        | Op::SetWatch { .. }
        | Op::SetIdle { .. }
        | Op::Assign { assignee: None, .. } => true,
        Op::Edit { edit, .. } => {
            edit.title.is_none()
                && edit.purpose.is_none()
                && edit.project.is_none()
                && edit.priority.is_none()
                && edit.outcome.is_none()
        }
        _ => false,
    };
    let task = match op {
        Op::Create(new) => new.parent.and_then(hosted),
        other => other.task().and_then(hosted).filter(|_| !local_only),
    };
    match task {
        Some(task) => Err(Refused::NotAllowed(format!(
            "{} is a {} ticket: it's read-only here until changes to it are sent to {}. Change it in {}.",
            task.key(),
            task.remote.as_ref().map_or("hosted", |remote| remote.host.label()),
            task.remote.as_ref().map_or("its host", |remote| remote.host.label()),
            task.remote.as_ref().map_or("its host", |remote| remote.host.label()),
        ))),
        None => Ok(()),
    }
}

/// Whether `role` may approve a version of task `id`'s Plan or send it back:
/// the operator and its assignee may; the app records the decision of
/// whoever answered the request it came as (`by`), which only it gives.
fn admit_plan_decision(tasks: &Tasks, role: &Role, id: TaskId, by: Option<&Actor>) -> Result<(), Refused> {
    if by.is_some() {
        return if *role == Role::App {
            Ok(())
        } else {
            Err(Refused::NotAllowed("Only Agent Hub records a decision for someone else".into()))
        };
    }
    let actor = role.actor();
    let assignee = tasks.get(id).map(|task| &task.assignee);
    if matches!(role, Role::Operator | Role::App) || assignee.is_some_and(|assignee| assignee.is(&actor)) {
        return Ok(());
    }
    let whose = match assignee.and_then(crate::model::Assignee::party) {
        Some(party) if party.is_operator() => "the operator's".to_owned(),
        Some(crate::model::Party::Bot { id }) => format!("its assignee's, bot {id}"),
        _ => "the operator's".to_owned(),
    };
    Err(Refused::NotAllowed(format!("Approving {id}'s plan is {whose}: propose a new version instead")))
}

/// Other tasks `op` names, which must exist.
fn referenced(op: &Op) -> Vec<TaskId> {
    match op {
        Op::Create(new) => new.parent.into_iter().chain(new.blocked_by.iter().copied()).collect(),
        Op::RequestReview { review, .. } => review.ticket.into_iter().collect(),
        Op::SetParent { parent, .. } => parent.iter().copied().collect(),
        Op::Block { by, .. } | Op::Unblock { by, .. } => vec![*by],
        _ => Vec::new(),
    }
}

fn only_the_app() -> Refused {
    Refused::NotAllowed("Only Agent Hub pins what a review shows".into())
}

/// Fill in the repo and parent an agent left out.
fn agents_task(tasks: &Tasks, thread: &ThreadRef, mut new: NewTask) -> NewTask {
    new.repo.get_or_insert_with(|| thread.repo.clone());
    if new.parent.is_none() {
        match tasks.executed_by(thread) {
            Some(own) => new.parent = Some(own.id),
            // Without a task of its own, it files work for the operator to triage.
            None => new.ready = false,
        }
    }
    new
}

/// An agent's review: asked by its own thread, in its repo unless it names another.
fn agents_review(thread: &ThreadRef, mut new: NewReview) -> NewReview {
    new.repo.get_or_insert_with(|| thread.repo.clone());
    new.thread = Some(thread.clone());
    new
}

fn admit_agent(tasks: &Tasks, thread: &ThreadRef, op: Op) -> Result<Op, Refused> {
    match op {
        Op::Delete { .. } | Op::Restore { .. } | Op::SetIdle { .. } | Op::WorkMerged { .. } => {
            unreachable!("admit checked it")
        }
        Op::Create(new) => Ok(Op::Create(agents_task(tasks, thread, new))),
        Op::RequestReview { review, texts } => Ok(Op::RequestReview { review: agents_review(thread, review), texts }),
        Op::PinReview { .. } | Op::ReviewPinned { .. } | Op::ReviewPinFailed { .. } | Op::ReviewRequester { .. } => {
            Err(only_the_app())
        }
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
        | Op::AddReviewer { .. }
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
        | Op::Complete { .. }
        | Op::WritePlan { .. }
        | Op::DecidePlan { .. } => Ok(op),
    }
}
