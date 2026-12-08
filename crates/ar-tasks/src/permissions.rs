//! Who may do what to which task.
//!
//! - The operator and the app may do anything.
//! - A bot sees the tasks of its projects (and those with no project), and
//!   creates, changes, assigns, starts, deletes and restores any of them.
//! - An agent sees its project's tasks, and creates, changes, assigns,
//!   completes, deletes and restores any of them. Its new tasks are subtasks
//!   of its own task (the one its thread executes) unless it names another
//!   parent, or backlog tasks when it has none. Moving a task into
//!   development starts that task's agent. It attaches only its own thread,
//!   for context or to pick up the task, and doesn't reopen tasks, move
//!   them to another project or change who reviews them. It replies in a
//!   review's threads and resolves them, but doesn't review: it records the
//!   answer the user gave in its conversation, with their words.
//! - Tasks outside a role's view don't exist for it.
//! - Only a task's reviewer (or the operator) moves reviewed work to done;
//!   others complete it, which puts it in review.

use std::path::PathBuf;

use crate::model::{Actor, Assignee, Review, Status, Task, TaskId, TaskKind, ThreadRef, Verdict};
use crate::tasks::{NewTask, Op, Refused, Tasks};

/// Who is acting on the tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// The person using the app.
    Operator,
    /// The app itself, keeping tasks in step with their threads.
    App,
    /// A bot, with the projects it may work in.
    Bot { id: String, projects: Vec<PathBuf> },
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

    /// Whether this role may see `task` at all.
    pub fn sees(&self, task: &Task) -> bool {
        match self {
            Self::Operator | Self::App => true,
            Self::Bot { projects, .. } => task.project.as_ref().is_none_or(|project| projects.contains(project)),
            Self::Agent { thread } => task.project.as_ref() == Some(&thread.project),
        }
    }
}

/// `op` as `role` may apply it (an agent's new task gets its project and
/// parent filled in), or why it may not.
pub(crate) fn admit(tasks: &Tasks, role: &Role, op: Op) -> Result<Op, Refused> {
    if let Op::Delete { id, with_subtasks } | Op::Restore { id, with_subtasks } = op {
        admit_removal(tasks, role, id, with_subtasks, matches!(op, Op::Restore { .. }))?;
        return Ok(op);
    }

    // Tasks a role can't see don't exist for it.
    if let Some(id) = op.task() {
        let task = tasks.get(id).filter(|task| role.sees(task)).ok_or(Refused::NotFound(id))?;
        reviewer_only(role, task, &op)?;
    }
    for id in referenced(&op) {
        tasks.get(id).filter(|task| role.sees(task)).ok_or(Refused::NotFound(id))?;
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
        Role::Bot { id, projects } => admit_bot(tasks, id, projects, op),
        Role::Agent { thread } => admit_agent(tasks, thread, op),
    }
}

/// Whether `role` may delete (or restore) `id`, with its subtasks when
/// `with_subtasks`: it must see every task it removes.
fn admit_removal(tasks: &Tasks, role: &Role, id: TaskId, with_subtasks: bool, restore: bool) -> Result<(), Refused> {
    if restore { tasks.get_including_deleted(id).filter(|task| task.deleted) } else { tasks.get(id) }
        .filter(|task| role.sees(task))
        .ok_or(Refused::NotFound(id))?;
    let subtasks = match (with_subtasks, restore) {
        (false, _) => Vec::new(),
        (true, false) => tasks.descendants(id),
        (true, true) => tasks.deleted_subtasks(id),
    };
    let hidden = subtasks.iter().filter_map(|child| tasks.get_including_deleted(*child)).any(|child| !role.sees(child));
    if hidden {
        let verb = if restore { "restore" } else { "delete" };
        return Err(Refused::NotAllowed(format!(
            "Some of {id}'s subtasks are in projects you can't see. Ask the operator to {verb} them"
        )));
    }
    Ok(())
}

/// Other tasks `op` names, which the role must be able to see too.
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

/// Work that goes to someone when finished is done only when they say so.
fn reviewer_only(role: &Role, task: &Task, op: &Op) -> Result<(), Refused> {
    let to_done = matches!(op, Op::SetStatus { status: Status::Done, .. });
    let actor = role.actor();
    if to_done
        && matches!(task.kind, TaskKind::Work)
        && task.review != Review::None
        && !task.review.is(&actor)
        && !matches!(actor, Actor::Operator | Actor::App)
    {
        return Err(Refused::NotAllowed(format!(
            "{} goes to {} when finished; complete it and it waits in review on them",
            task.id,
            reviewer_name(&task.review)
        )));
    }
    Ok(())
}

fn reviewer_name(review: &Review) -> String {
    match review {
        Review::None => "nobody".into(),
        Review::Operator => "the operator".into(),
        Review::Bot { id } => format!("the bot {id}"),
    }
}

fn admit_bot(tasks: &Tasks, bot: &str, projects: &[PathBuf], op: Op) -> Result<Op, Refused> {
    let in_scope = |project: Option<&PathBuf>| project.is_none_or(|p| projects.contains(p));
    match &op {
        Op::Create(new) if !in_scope(new.project.as_ref()) => {
            return Err(Refused::NotAllowed("That project isn't one of this bot's".into()));
        }
        Op::Edit { edit, .. } if edit.project.as_ref().is_some_and(|project| !in_scope(project.as_ref())) => {
            return Err(Refused::NotAllowed("That project isn't one of this bot's".into()));
        }
        Op::RequestReview { review, .. } if !in_scope(review.project.as_ref()) => {
            return Err(Refused::NotAllowed("That project isn't one of this bot's".into()));
        }
        Op::Answer { id, .. } if tasks.get(*id).is_some_and(|task| !reviews(tasks, bot, task)) => {
            return Err(Refused::NotAllowed(format!("{id} is for someone else to answer")));
        }
        Op::PinReview { .. } => return Err(only_the_app()),
        _ => {}
    }
    Ok(op)
}

/// Whether the bot `bot` reviews `review`: it's the review's, or its ticket's reviewer.
fn reviews(tasks: &Tasks, bot: &str, review: &Task) -> bool {
    let ticket = review.parent.and_then(|parent| tasks.get(parent));
    review.assignee == (Assignee::Bot { id: bot.to_owned() })
        || ticket.is_some_and(|ticket| ticket.review == Review::Bot { id: bot.to_owned() })
}

fn only_the_app() -> Refused {
    Refused::NotAllowed("Only Agent Hub pins what a review shows".into())
}

/// An agent's new task, in its own project and under its own task.
fn admit_agents_task(tasks: &Tasks, thread: &ThreadRef, mut new: NewTask) -> Result<NewTask, Refused> {
    match &new.project {
        Some(project) if *project != thread.project => {
            return Err(Refused::NotAllowed("Agents create tasks in their own project".into()));
        }
        _ => new.project = Some(thread.project.clone()),
    }
    // Its work is reviewed as the app decides, not as it asks.
    new.review = None;
    let is_review = matches!(new.kind, TaskKind::Review(_));
    if is_review && new.assignee != Assignee::Operator {
        return Err(Refused::NotAllowed("Reviews agents ask for go to the operator".into()));
    }
    if new.parent.is_none() {
        match tasks.executed_by(thread) {
            Some(own) => new.parent = Some(own.id),
            // Without a task of its own, it files work for the operator to triage.
            None if !is_review => new.ready = false,
            None => {}
        }
    }
    Ok(new)
}

fn admit_agent(tasks: &Tasks, thread: &ThreadRef, op: Op) -> Result<Op, Refused> {
    match op {
        Op::Delete { .. } | Op::Restore { .. } | Op::SetIdle { .. } | Op::WorkMerged { .. } | Op::Route { .. } => {
            unreachable!("admit checked it")
        }
        Op::Create(new) => Ok(Op::Create(admit_agents_task(tasks, thread, new)?)),
        Op::RequestReview { review, texts } => {
            Ok(Op::RequestReview { review: admit_agents_task(tasks, thread, review)?, texts })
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
        Op::SetStatus { id, status, .. } => {
            if tasks.get(id).is_some_and(|task| !task.is_open()) && status.is_open() {
                return Err(Refused::NotAllowed(format!("Only the operator reopens {id}")));
            }
            Ok(op)
        }
        Op::Edit { ref edit, .. } => {
            if edit.project.is_some() {
                return Err(Refused::NotAllowed("Agents can't move tasks to another project".into()));
            }
            if edit.review.is_some() {
                return Err(Refused::NotAllowed("Agents can't change who reviews a task".into()));
            }
            Ok(op)
        }
        Op::Assign { .. }
        | Op::ReviewComment { .. }
        | Op::ReviewMerged { .. }
        | Op::Continue { .. }
        | Op::Comment { .. }
        | Op::SetWatch { .. }
        | Op::AddFiles { .. }
        | Op::RemoveFile { .. }
        | Op::SetParent { .. }
        | Op::Block { .. }
        | Op::Unblock { .. }
        | Op::Complete { .. } => Ok(op),
    }
}
