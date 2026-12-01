//! Who may do what to which task.
//!
//! - The operator and the app may do anything.
//! - A bot works on the tasks of its projects (and those with no project):
//!   it creates, assigns, starts and tracks them, and changes the ones it
//!   created, is assigned or reviews.
//! - An agent sees its project's tasks. It changes and completes its own
//!   task (the one its thread executes) and the tasks it created, creates
//!   subtasks of its own task (or backlog tasks when it has none), comments,
//!   and attaches its thread for context. It doesn't assign, start or
//!   answer reviews.
//! - Only a task's reviewer (or the operator) moves reviewed work to done;
//!   others complete it, which puts it in review.
//! - Agents and bots can delete and restore only tasks they created, and
//!   can't delete one that tasks they didn't create wait for or are
//!   subtasks of.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::model::{Actor, Assignee, Review, Status, Task, TaskId, TaskKind, ThreadRef};
use crate::tasks::{Op, Refused, Tasks};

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
        Role::Bot { id, projects } => admit_bot(tasks, id, projects, op),
        Role::Agent { thread } => admit_agent(tasks, thread, op),
    }
}

/// Whether `role` may delete (or restore) `id`, with its subtasks when
/// `with_subtasks`. Agents and bots touch only what they created: every task
/// removed, and every task that would lose it as a blocker or parent.
fn admit_removal(tasks: &Tasks, role: &Role, id: TaskId, with_subtasks: bool, restore: bool) -> Result<(), Refused> {
    let task = if restore { tasks.get_including_deleted(id).filter(|task| task.deleted) } else { tasks.get(id) }
        .filter(|task| role.sees(task))
        .ok_or(Refused::NotFound(id))?;
    if matches!(role, Role::Operator | Role::App) {
        return Ok(());
    }
    let actor = role.actor();
    let verb = if restore { "restore" } else { "delete" };
    if task.created_by != actor {
        return Err(Refused::NotAllowed(format!("You can only {verb} tasks you created, and you did not create {id}")));
    }
    let subtasks = match (with_subtasks, restore) {
        (false, _) => Vec::new(),
        (true, false) => tasks.descendants(id),
        (true, true) => tasks.deleted_subtasks(id),
    };
    let foreign = |other: &Task| other.created_by != actor || !role.sees(other);
    if let Some(child) =
        subtasks.iter().filter_map(|child| tasks.get_including_deleted(*child)).find(|child| foreign(child))
    {
        let named = if role.sees(child) { format!(", and you didn't create {}", child.id) } else { String::new() };
        return Err(Refused::NotAllowed(format!("You can only {verb} subtasks you created and can see{named}")));
    }
    if restore {
        return Ok(());
    }
    let removed: BTreeSet<TaskId> = subtasks.into_iter().chain([id]).collect();
    for other in tasks.all().filter(|other| !removed.contains(&other.id) && foreign(other)) {
        let relation = if let Some(parent) = other.parent.filter(|parent| removed.contains(parent)) {
            Some(("is a subtask of", parent))
        } else {
            other.blocked_by.iter().find(|by| removed.contains(by)).map(|by| ("waits for", *by))
        };
        if let Some((how, of)) = relation {
            return Err(Refused::NotAllowed(format!(
                "You can't delete {id}: {other} {how} {of} and isn't a task you created. Ask the operator to delete it",
                other = other.id
            )));
        }
    }
    Ok(())
}

/// Other tasks `op` names, which the role must be able to see too.
fn referenced(op: &Op) -> Vec<TaskId> {
    match op {
        Op::Create(new) => {
            let previous = match &new.kind {
                TaskKind::Review(request) => request.previous,
                TaskKind::Work => None,
            };
            new.parent.into_iter().chain(new.blocked_by.iter().copied()).chain(previous).collect()
        }
        Op::SetParent { parent, .. } => parent.iter().copied().collect(),
        Op::Block { by, .. } | Op::Unblock { by, .. } => vec![*by],
        _ => Vec::new(),
    }
}

/// Reviewed work is done only when its reviewer says so.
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
            "{} is reviewed by {}; complete it and it goes to review",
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
    let me = Actor::Bot { id: bot.to_owned() };
    let in_scope = |project: Option<&PathBuf>| project.is_none_or(|p| projects.contains(p));
    let theirs = |id: TaskId| {
        let task = tasks.get(id).expect("admit checked it");
        task.created_by == me
            || task.assignee == (Assignee::Bot { id: bot.to_owned() })
            || task.review == (Review::Bot { id: bot.to_owned() })
    };
    match &op {
        Op::Create(new) => {
            if !in_scope(new.project.as_ref()) {
                return Err(Refused::NotAllowed("That project isn't one of this bot's".into()));
            }
        }
        Op::Comment { .. } => {}
        Op::Answer { id, .. } => {
            if tasks.get(*id).is_some_and(|task| task.assignee != (Assignee::Bot { id: bot.to_owned() })) {
                return Err(Refused::NotAllowed(format!("{id} is for someone else to answer")));
            }
        }
        Op::Edit { id, edit } => {
            if !theirs(*id) {
                return Err(not_theirs(*id));
            }
            if let Some(project) = &edit.project
                && !in_scope(project.as_ref())
            {
                return Err(Refused::NotAllowed("That project isn't one of this bot's".into()));
            }
        }
        _ => {
            let id = op.task().expect("every other op is about a task");
            if !theirs(id) {
                return Err(not_theirs(id));
            }
        }
    }
    Ok(op)
}

fn not_theirs(id: TaskId) -> Refused {
    Refused::NotAllowed(format!("{id} isn't yours: change only the tasks you created, own or review"))
}

fn admit_agent(tasks: &Tasks, thread: &ThreadRef, op: Op) -> Result<Op, Refused> {
    let me = Actor::Agent { thread: thread.clone() };
    let own = tasks.executed_by(thread).map(|task| task.id);
    let mine = |id: TaskId| Some(id) == own || tasks.get(id).is_some_and(|task| task.created_by == me);
    match op {
        Op::Delete { .. } | Op::Restore { .. } => unreachable!("admit checked it"),
        Op::Create(mut new) => {
            match &new.project {
                Some(project) if *project != thread.project => {
                    return Err(Refused::NotAllowed("Agents create tasks in their own project".into()));
                }
                _ => new.project = Some(thread.project.clone()),
            }
            if matches!(new.assignee, Assignee::Bot { .. }) {
                return Err(Refused::NotAllowed("Agents can't assign tasks to bots".into()));
            }
            if new.start_when_unblocked {
                return Err(Refused::NotAllowed("Agents can't start tasks".into()));
            }
            // Its work is reviewed as the app decides, not as it asks.
            new.review = None;
            let is_review = matches!(new.kind, TaskKind::Review(_));
            if is_review && new.assignee != Assignee::Operator {
                return Err(Refused::NotAllowed("Reviews agents ask for go to the operator".into()));
            }
            match (new.parent, own) {
                (Some(parent), _) if !mine(parent) => {
                    return Err(Refused::NotAllowed(format!("{parent} isn't yours; make subtasks of your own task")));
                }
                (None, Some(own)) => new.parent = Some(own),
                // Without a task of its own, it files work for the operator to triage.
                (None, None) if !is_review => new.ready = false,
                _ => {}
            }
            Ok(Op::Create(new))
        }
        Op::Assign { .. } => Err(Refused::NotAllowed("Agents can't assign tasks".into())),
        Op::Start { .. } => Err(Refused::NotAllowed("Agents can't start tasks".into())),
        Op::Answer { .. } => Err(Refused::NotAllowed("Agents can't answer reviews".into())),
        Op::Comment { .. } => Ok(op),
        Op::Attach { thread: ref linked, executing, .. } => {
            if *linked != *thread || executing {
                return Err(Refused::NotAllowed("Agents attach only their own thread, for context".into()));
            }
            Ok(op)
        }
        Op::Detach { thread: ref linked, .. } => {
            if *linked != *thread {
                return Err(Refused::NotAllowed("Agents detach only their own thread".into()));
            }
            Ok(op)
        }
        Op::SetParent { id, parent } => {
            if !mine(id) || parent.is_some_and(|parent| !mine(parent)) {
                return Err(Refused::NotAllowed(format!("{id} and its parent must be yours")));
            }
            Ok(op)
        }
        Op::SetStatus { id, status, .. } => {
            let reopening = tasks.get(id).is_some_and(|task| !task.is_open()) && status.is_open();
            if !mine(id) {
                return Err(not_theirs(id));
            }
            if reopening {
                return Err(Refused::NotAllowed(format!("Only the operator reopens {id}")));
            }
            Ok(op)
        }
        Op::Edit { id, ref edit } => {
            if !mine(id) {
                return Err(not_theirs(id));
            }
            if edit.project.is_some() {
                return Err(Refused::NotAllowed("Agents can't move tasks to another project".into()));
            }
            if edit.start_when_unblocked == Some(true) {
                return Err(Refused::NotAllowed("Agents can't start tasks".into()));
            }
            if edit.review.is_some() {
                return Err(Refused::NotAllowed("Agents can't change who reviews a task".into()));
            }
            Ok(op)
        }
        Op::Block { id, .. } | Op::Unblock { id, .. } | Op::Complete { id, .. } => {
            if mine(id) {
                Ok(op)
            } else {
                Err(not_theirs(id))
            }
        }
    }
}
