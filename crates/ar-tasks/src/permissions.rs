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
    if let Op::ForOperator(inner) = op {
        return Ok(Op::ForOperator(Box::new(admit(tasks, role, *inner)?)));
    }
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
        let review = tasks.review(id).ok_or(Refused::NoReview(ReviewRef::Id(id)))?;
        // A pull request on GitHub is commented on and answered here; the rest of it is read-only.
        let answered_here = review.on_github() && matches!(op, Op::ReviewComment { .. } | Op::Answer { .. });
        if review.remote.is_some() && !answered_here {
            return Err(Refused::NotAllowed(format!("{} is a read-only hosted review", review.key())));
        }
    }
    for id in referenced(&op) {
        tasks.get(id).ok_or(Refused::NotFound(id))?;
    }
    if let Op::DecidePlan { id, .. } = &op {
        admit_plan_decision(tasks, role, *id)?;
    }
    if matches!(op, Op::StartPlanning { .. }) && *role != Role::App && *role != Role::Operator {
        return Err(Refused::NotAllowed("Only Agent Hub starts a ticket's planner".into()));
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

/// What a ticket on a host can't have done to it here yet: relations and subscribers aren't sent
/// to Linear, and a ticket made here that isn't there can't sit under a hosted parent. Pull
/// requests are changed on GitHub.
fn admit_hosted(tasks: &Tasks, op: &Op) -> Result<(), Refused> {
    let hosted = |id: TaskId| tasks.get_including_deleted(id).filter(|task| task.remote.is_some());
    let refused = |task: &crate::model::Task, what: &str| {
        Err(Refused::NotAllowed(format!(
            "{what} {} isn't sent to its host yet: make this change in Linear",
            task.key()
        )))
    };
    match op {
        Op::Create(new) if new.host.is_none() => match new.parent.and_then(hosted) {
            Some(parent) => Err(Refused::NotAllowed(format!(
                "A local ticket can't be a subtask of {}: create it in Linear too, with host and team",
                parent.key()
            ))),
            None => Ok(()),
        },
        Op::Block { id, .. } | Op::Unblock { id, .. } => match hosted(*id) {
            Some(task) => refused(task, "Blocking"),
            None => Ok(()),
        },
        Op::SetWatcher { id, party: crate::model::Party::Person { .. }, .. } => match hosted(*id) {
            Some(task) => refused(task, "Watching by a person on"),
            None => Ok(()),
        },
        other => {
            let task = other.task().and_then(hosted).filter(|task| {
                task.remote.as_ref().is_some_and(|remote| remote.host != crate::Host::Linear)
                    && !matches!(other, Op::Attach { .. } | Op::Detach { .. } | Op::SetIdle { .. })
            });
            match task {
                Some(task) => {
                    Err(Refused::NotAllowed(format!("This change to {} must be made on its host", task.key())))
                }
                None => Ok(()),
            }
        }
    }
}

/// Whether `role` may approve a version of task `id`'s Plan or send it back:
/// the operator and its assignee may.
fn admit_plan_decision(tasks: &Tasks, role: &Role, id: TaskId) -> Result<(), Refused> {
    let actor = role.actor();
    let assignee = tasks.get(id).map(crate::model::Task::works_for);
    if matches!(role, Role::Operator | Role::App) || assignee.as_ref().is_some_and(|assignee| assignee.is(&actor)) {
        return Ok(());
    }
    let whose = match assignee.as_ref().and_then(crate::model::Assignee::party) {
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
            // A local ticket can't sit under a hosted one: it files work for the operator to triage.
            Some(own) if own.remote.is_some() && new.host.is_none() => new.ready = false,
            Some(own) => new.parent = Some(own.id),
            // Without a task of its own, it files work for the operator to triage.
            None => new.ready = false,
        }
    }
    new
}

/// An agent's review: asked by its own thread, in the repo it names, else its ticket's (the one
/// it names or works on), else its own.
fn agents_review(tasks: &Tasks, thread: &ThreadRef, mut new: NewReview) -> NewReview {
    if new.repo.is_none() {
        let ticket = new.ticket.or_else(|| tasks.executed_by(thread).map(|task| task.id));
        new.repo = ticket.and_then(|ticket| tasks.get(ticket)?.repo.clone());
    }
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
        Op::RequestReview { review, texts } => {
            Ok(Op::RequestReview { review: agents_review(tasks, thread, review), texts })
        }
        Op::PinReview { .. } | Op::ReviewPinned { .. } | Op::ReviewPinFailed { .. } | Op::ReviewRequester { .. } => {
            Err(only_the_app())
        }
        Op::Start { .. } => {
            Err(Refused::NotAllowed("Agents start a task by moving it into development, with task_update".into()))
        }
        Op::StartPlanning { .. } => unreachable!("admit checked it"),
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
        | Op::CommentForOperator { .. }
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
        Op::ForOperator(_) => unreachable!("admit unwraps it"),
    }
}
