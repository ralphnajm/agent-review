//! Keeping tasks and their threads in step.
//!
//! Only a task's executing thread drives it. What happens in the thread
//! ([`ThreadEvent`]) becomes ops the app applies as [`Role::App`](crate::Role::App)
//! ([`on_thread`]); what changed in the tasks becomes [`Effect`]s on threads
//! ([`effects`]): stopping a turn, marking a thread done, delivering the
//! operator's comments, telling whoever waits on a task, starting the agents of tasks
//! moved into development.
//!
//! A task goes to review only when its agent completes it (`task_complete`)
//! or asks for a review (`request_review`). A turn ending doesn't: the agent
//! may still be at work, waiting on something it runs in the background. When
//! it stopped with nothing running, the task is marked idle and whoever runs
//! it hears ([`Effect::Stalled`]).

use std::fmt::Write as _;

use crate::files::FileStore;
use crate::history::{Cause, Change, Entry};
use crate::model::{Actor, Review, ReviewAnswer, Status, Task, TaskId, TaskKind, ThreadRef, Verdict};
use crate::tasks::{Applied, Op, Tasks};

/// Where a thread stands, as the app follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadEvent {
    /// A message went to the agent and it's working.
    Running,
    /// Correspondence from another thread leaves a task in review.
    Corresponding,
    /// The agent finished its turn; `more_waiting` when another message
    /// for it goes next, and `background` when work it started still runs
    /// (it goes on by itself when that ends): either way its work goes on.
    TurnEnded { last_reply: Option<String>, more_waiting: bool, background: bool },
    /// The turn ended with an error, or the session couldn't start.
    Failed { error: String },
    /// The turn was stopped, or the agent's process ended during it.
    Interrupted,
    /// The user marked the thread done.
    MarkedDone,
    /// The agent's usage limit stopped the turn: the thread goes on by itself
    /// when it resets, at `until` (Unix seconds) if the agent said.
    Paused { agent: String, until: Option<i64> },
}

/// What the app does to threads for the tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Stop the turn running in the thread, if one is.
    StopTurn(ThreadRef),
    /// Mark the thread done, if it isn't working.
    MarkThreadDone(ThreadRef),
    /// Send a message to the thread's agent, as soon as it can take it.
    Deliver { task: TaskId, thread: ThreadRef, text: String },
    /// Tell `to` (the agent of a thread, or a bot) about a task.
    Notify { task: TaskId, to: Actor, text: String },
    /// Tell `to`, who runs the task `thread` executes (its bot, or the
    /// operator), that its agent stopped without completing it.
    Stalled { task: TaskId, thread: ThreadRef, to: Actor, text: String },
    /// Start the task's agent on it: the task was moved into development.
    Start(TaskId),
    /// A task finished on the operator's behalf.
    Finished(TaskId),
}

/// The ops that follow from `event` in `thread`: none unless the thread
/// executes an open task.
pub fn on_thread(tasks: &Tasks, thread: &ThreadRef, event: &ThreadEvent) -> Vec<Op> {
    let Some(task) = tasks.executed_by(thread) else { return Vec::new() };
    let id = task.id;
    match event {
        ThreadEvent::Running | ThreadEvent::Corresponding
            if task.status != Status::InDevelopment
                && !(matches!(event, ThreadEvent::Corresponding) && task.status == Status::InReview) =>
        {
            vec![Op::SetStatus { id, status: Status::InDevelopment, comment: None }]
        }
        // Its agent goes on: no longer idle.
        ThreadEvent::Running | ThreadEvent::Corresponding if task.status == Status::InDevelopment && task.idle => {
            vec![Op::SetIdle { id, idle: false }]
        }
        // The agent stopped without completing its task: it stays in development, marked.
        ThreadEvent::TurnEnded { .. } if stalls(task, event) => vec![Op::SetIdle { id, idle: true }],
        ThreadEvent::MarkedDone => vec![Op::SetStatus { id, status: Status::Done, comment: None }],
        _ => Vec::new(),
    }
}

/// Whether `event` leaves `task` stalled: its agent ended its turn while
/// the task is in development and not yet marked idle, with no message
/// waiting for it and nothing running in the background.
fn stalls(task: &Task, event: &ThreadEvent) -> bool {
    matches!(event, ThreadEvent::TurnEnded { more_waiting: false, background: false, .. })
        && task.status == Status::InDevelopment
        && !task.idle
}

/// The task `event` in `thread` leaves stalled, if it does: its agent
/// stopped without completing it. See [`stalls`].
pub fn stalled<'a>(tasks: &'a Tasks, thread: &ThreadRef, event: &ThreadEvent) -> Option<&'a Task> {
    tasks.executed_by(thread).filter(|task| stalls(task, event))
}

/// The longest an agent's last reply is quoted in a notice, in characters.
const QUOTED_REPLY: usize = 600;

/// What the app tells about `event` in `thread`: a failure goes to whoever
/// waits on the thread's task, an agent stopping without completing it to
/// whoever runs it.
pub fn thread_notices(
    tasks: &Tasks,
    thread: &ThreadRef,
    event: &ThreadEvent,
    already_replied_to: impl FnOnce(&Actor) -> bool,
) -> Vec<Effect> {
    let Some(task) = tasks.executed_by(thread) else { return Vec::new() };
    if let ThreadEvent::TurnEnded { last_reply, .. } = event {
        if !stalls(task, event) {
            return Vec::new();
        }
        let to = task.assignee.actor().unwrap_or(Actor::Operator);
        if already_replied_to(&to) {
            return Vec::new();
        }
        let mut text = format!("The agent on {} ({}) stopped without completing it", task.id, task.title);
        if let Some(reply) = last_reply.as_deref().map(str::trim).filter(|reply| !reply.is_empty()) {
            let quoted: String = reply.chars().take(QUOTED_REPLY).collect();
            let more = if quoted.len() < reply.len() { "…" } else { "" };
            let _ = write!(text, ": {quoted}{more}");
        }
        return vec![Effect::Stalled { task: task.id, thread: thread.clone(), to, text }];
    }
    let text = match event {
        ThreadEvent::Failed { error } => format!("{} ({}) failed: {error}", task.id, task.title),
        ThreadEvent::Interrupted => format!("{} ({}) was interrupted", task.id, task.title),
        ThreadEvent::Paused { agent, until } => {
            let when = until
                .and_then(|until| jiff::Timestamp::from_second(until).ok())
                .map_or_else(|| "when it resets".to_owned(), |until| format!("at {until}"));
            format!(
                "{} ({}) is paused: {agent}'s usage limit is reached. It goes on by itself {when}; to go on sooner, \
                 continue it with an agent that has room: thread_continue_with, giving thread \"{}\" and the agent \
                 (usage_status shows which has room). It carries on in the same thread and folder, and the task's \
                 agent follows.",
                task.id, task.title, thread.id
            )
        }
        _ => return Vec::new(),
    };
    watchers(tasks, task, &Actor::App)
        .into_iter()
        .map(|to| Effect::Notify { task: task.id, to, text: text.clone() })
        .collect()
}

/// What follows on threads from `applied`, given the tasks after it.
pub fn effects(tasks: &Tasks, applied: &Applied) -> Vec<Effect> {
    let mut effects = Vec::new();
    for (id, entry) in &applied.entries {
        let Some(task) = tasks.get(*id) else { continue };
        let executing = task.threads.executing.clone();
        let by_executor =
            executing.as_ref().is_some_and(|thread| entry.actor == Actor::Agent { thread: thread.clone() });
        let recipients = || watchers(tasks, task, &entry.actor);
        match &entry.change {
            Change::Status { from, to, cause } => {
                if let Some(thread) = executing.clone().filter(|_| !by_executor) {
                    if *from == Status::InDevelopment
                        && matches!(to, Status::Backlog | Status::ToDo | Status::Blocked | Status::Cancelled)
                    {
                        effects.push(Effect::StopTurn(thread.clone()));
                    }
                    if !to.is_open() {
                        effects.push(Effect::MarkThreadDone(thread));
                    }
                }
                if by_executor
                    && task.assignee == crate::Assignee::Operator
                    && (*to == Status::Done
                        || (*to == Status::InReview
                            && matches!(cause, Some(Cause::Completed))
                            && matches!(task.review, Review::Bot { .. })))
                {
                    effects.push(Effect::Finished(task.id));
                }
                if let Some(text) = status_notice(task, *to) {
                    let mut recipients = recipients();
                    // A requester needs to know that the answer they asked for won't come.
                    if *to == Status::Cancelled
                        && task.is_review()
                        && let Some(thread) = tasks.requester(task.id)
                    {
                        let requester = Actor::Agent { thread };
                        if requester != entry.actor && !recipients.contains(&requester) {
                            recipients.push(requester);
                        }
                    }
                    if *to == Status::InReview
                        && let Review::Bot { id } = &task.review
                    {
                        let reviewer = Actor::Bot { id: id.clone() };
                        if reviewer != entry.actor && !recipients.contains(&reviewer) {
                            recipients.push(reviewer);
                        }
                    }
                    for to in recipients {
                        effects.push(Effect::Notify { task: task.id, to, text: text.clone() });
                    }
                }
            }
            Change::Answered { .. } => {
                if let (TaskKind::Review(request), Some(thread)) = (&task.kind, tasks.requester(task.id))
                    && let Some(answer) = &request.answer
                {
                    effects.push(Effect::Deliver { task: task.id, thread, text: answer_message(task.id, answer) });
                }
            }
            // Comments are between people and agents: the operator's reach the agents on
            // the task and waiting on it; agents talk to each other through their threads.
            Change::Comment { text } if entry.actor == Actor::Operator => {
                let text = format!("Comment on {} from {}: {text}", task.id, actor_name(&entry.actor));
                if let Some(thread) = executing {
                    effects.push(Effect::Deliver { task: task.id, thread, text: text.clone() });
                }
                for to in recipients() {
                    effects.push(Effect::Notify { task: task.id, to, text: text.clone() });
                }
            }
            _ => {}
        }
    }
    effects.extend(applied.start.iter().map(|id| Effect::Start(*id)));
    dedup(effects)
}

/// What to tell about `task` reaching `status`, if anything. A review's
/// requester hears its answer instead, or that it was cancelled.
fn status_notice(task: &Task, status: Status) -> Option<String> {
    let name = format!("{} ({})", task.id, task.title);
    if matches!(task.kind, TaskKind::Review(_)) {
        return (status == Status::Cancelled).then(|| format!("Review {name} was cancelled"));
    }
    let outcome = task.outcome.as_deref().map_or_default(|outcome| format!(": {outcome}"));
    match status {
        Status::Done => Some(format!("{name} is done{outcome}")),
        Status::InReview => Some(format!("{name} is in review{outcome}")),
        Status::Blocked => {
            Some(format!("{name} is blocked{}", task.blocked_reason.as_deref().map_or_default(|r| format!(": {r}"))))
        }
        Status::Cancelled => Some(format!("{name} was cancelled")),
        _ => None,
    }
}

/// Who hears about a task: its subscribers, the responsible bot and the
/// agent coordinating the work through its parent.
fn watchers(tasks: &Tasks, task: &Task, actor: &Actor) -> Vec<Actor> {
    let mut watchers = task.watchers.clone();
    if let Some(thread) = task.parent.and_then(|parent| tasks.get(parent)).and_then(|p| p.threads.executing.clone()) {
        let parent = Actor::Agent { thread };
        if !watchers.contains(&parent) {
            watchers.push(parent);
        }
    }
    if let Some(bot @ Actor::Bot { .. }) = task.assignee.actor()
        && !watchers.contains(&bot)
    {
        watchers.push(bot);
    }
    // The executing agent knows what happened in its own thread.
    let executor = task.threads.executing.clone().map(|thread| Actor::Agent { thread });
    watchers.retain(|watcher| watcher != actor && Some(watcher) != executor.as_ref());
    watchers
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::Operator => "the operator".into(),
        Actor::Bot { id } => format!("the bot {id}"),
        Actor::Agent { thread } => format!("the agent of thread {}", thread.id),
        Actor::App => "Agent Hub".into(),
    }
}

fn dedup(effects: Vec<Effect>) -> Vec<Effect> {
    let mut kept: Vec<Effect> = Vec::new();
    for effect in effects {
        if !kept.contains(&effect) {
            kept.push(effect);
        }
    }
    kept
}

/// The message a task starts its thread with: what to do, the files kept
/// with it (by their paths in `files`), what it's part of, what was done
/// before it, and how to finish it.
pub fn task_message(tasks: &Tasks, id: TaskId, files: &FileStore) -> Option<String> {
    let task = tasks.get(id)?;
    let mut text = format!("Task {}: {}", task.id, task.title);
    if !task.purpose.trim().is_empty() {
        let _ = write!(text, "\n\n{}", crate::files::absolute(task.purpose.trim(), &files.task_dir(id)));
    }
    if !task.files.is_empty() {
        text.push_str("\n\nFiles attached to it:");
        for file in &task.files {
            let size = crate::files::size_label(file.size);
            let _ = write!(text, "\n- {} ({}, {size}): {}", file.name, file.media_type, files.path(id, file).display());
        }
    }
    if let Some(parent) = task.parent.and_then(|parent| tasks.get(parent)) {
        let _ = write!(text, "\n\nIt's part of {}: {}.", parent.id, parent.title);
    }
    let before: Vec<&Task> = task.blocked_by.iter().filter_map(|by| tasks.get(*by)).collect();
    if !before.is_empty() {
        text.push_str("\n\nDone before it:");
        for task in before {
            let outcome = task.outcome.as_deref().map_or_default(|outcome| format!(": {outcome}"));
            let _ = write!(text, "\n- {} {}{outcome}", task.id, task.title);
        }
    }
    text.push_str("\n\nWhen it's finished, call task_complete with a short summary of the outcome.");
    Some(text)
}

/// The answer to review `id`, as its requester reads it: the verdict, the
/// general comment, then each comment with its file and line.
pub fn answer_message(id: TaskId, answer: &ReviewAnswer) -> String {
    let verdict = match &answer.verdict {
        Verdict::Approved => "approved".to_owned(),
        Verdict::ChangesRequested => "changes requested".to_owned(),
        Verdict::Chose(choice) => format!("chose {choice}"),
    };
    let mut text = format!("Review {id}: {verdict}");
    if let Some(comment) = answer.comment.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        let _ = write!(text, "\n\n{comment}");
    }
    if !answer.line_comments.is_empty() {
        text.push('\n');
        for comment in &answer.line_comments {
            let body = comment.text.trim().replace('\n', "\n  ");
            let _ = write!(text, "\n- {}: {body}", comment.place());
        }
    }
    text
}

/// The entries of `applied` about `id`.
pub fn entries_of(applied: &Applied, id: TaskId) -> impl Iterator<Item = &Entry> {
    applied.entries.iter().filter(move |(task, _)| *task == id).map(|(_, entry)| entry)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ar_agents::AgentKind;

    use super::*;
    use crate::model::{AgentSpec, Assignee, LineComment, ReviewRequest};
    use crate::permissions::Role;
    use crate::tasks::{AgentChange, NewTask};

    fn thread(id: &str) -> ThreadRef {
        ThreadRef { project: PathBuf::from("/p"), id: id.into() }
    }

    fn new(title: &str) -> NewTask {
        let agent = Some(AgentSpec { kind: AgentKind::Claude, model: None, effort: None });
        NewTask { title: title.into(), project: Some("/p".into()), agent, ready: true, ..NewTask::default() }
    }

    /// Applies what `event` in `thread` leads to, as the app does.
    fn follow(tasks: &mut Tasks, thread: &ThreadRef, event: &ThreadEvent) -> Vec<Effect> {
        let mut effects = thread_notices(tasks, thread, event, |_| false);
        for op in on_thread(tasks, thread, event) {
            let applied = tasks.apply(&Role::App, op, 50).unwrap();
            effects.extend(effects_of(tasks, &applied));
        }
        effects
    }

    fn effects_of(tasks: &Tasks, applied: &Applied) -> Vec<Effect> {
        effects(tasks, applied)
    }

    #[test]
    fn a_chat_that_files_a_task_is_not_subscribed() {
        let mut tasks = Tasks::default();
        let chat = Role::Agent { thread: thread("chat") };
        let task = tasks.apply(&chat, Op::Create(new("A bug")), 1).unwrap().created.unwrap();
        let cancelled = tasks
            .apply(&Role::Operator, Op::SetStatus { id: task, status: Status::Cancelled, comment: None }, 2)
            .unwrap();
        assert_eq!(effects(&tasks, &cancelled), []);
        let comment = tasks.apply(&Role::Operator, Op::Comment { id: task, text: "Duplicate".into() }, 3).unwrap();
        assert_eq!(effects(&tasks, &comment), []);
    }

    #[test]
    fn a_bot_can_watch_on_creation_and_stop_and_start_again() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "planner".into(), projects: vec!["/p".into()] };
        let task = NewTask { watch: true, agent: None, ..new("A bug") };
        let task = tasks.apply(&bot, Op::Create(task), 1).unwrap().created.unwrap();
        let blocked = Op::SetStatus { id: task, status: Status::Blocked, comment: Some("Needs access".into()) };
        let applied = tasks.apply(&Role::Operator, blocked, 2).unwrap();
        assert_eq!(
            effects(&tasks, &applied),
            [Effect::Notify { task, to: bot.actor(), text: "t1 (A bug) is blocked: Needs access".into() }]
        );
        tasks.apply(&bot, Op::SetWatch { id: task, watch: false }, 3).unwrap();
        let comment = Op::Comment { id: task, text: "Access granted".into() };
        let applied = tasks.apply(&Role::Operator, comment.clone(), 4).unwrap();
        assert_eq!(effects(&tasks, &applied), []);
        tasks.apply(&bot, Op::SetWatch { id: task, watch: true }, 5).unwrap();
        let repeated = tasks.apply(&bot, Op::SetWatch { id: task, watch: true }, 6).unwrap();
        assert_eq!(repeated.entries, []);
        let applied = tasks.apply(&Role::Operator, comment, 7).unwrap();
        assert_eq!(
            effects(&tasks, &applied),
            [Effect::Notify { task, to: bot.actor(), text: "Comment on t1 from the operator: Access granted".into() }]
        );
    }

    #[test]
    fn task_roles_hear_without_a_subscription() {
        let mut tasks = Tasks::default();
        let lead = Role::Agent { thread: thread("lead") };
        let operator = Role::Operator;
        let parent = started(&mut tasks, &operator, new("Parent"), "lead");
        let assignee = Assignee::Bot { id: "planner".into() };
        let review = Some(Review::Bot { id: "reviewer".into() });
        let child = NewTask { assignee, review, parent: Some(parent), ..new("Child") };
        let child = started(&mut tasks, &operator, child, "worker");
        let comment = tasks.apply(&operator, Op::Comment { id: child, text: "Check access".into() }, 3).unwrap();
        let text = "Comment on t2 from the operator: Check access".to_owned();
        assert_eq!(
            effects(&tasks, &comment),
            [
                Effect::Deliver { task: child, thread: thread("worker"), text: text.clone() },
                Effect::Notify { task: child, to: lead.actor(), text: text.clone() },
                Effect::Notify { task: child, to: Actor::Bot { id: "planner".into() }, text },
            ]
        );
        let worker = Role::Agent { thread: thread("worker") };
        let complete = Op::Complete { id: child, outcome: "Checked".into() };
        let completed = tasks.apply(&worker, complete, 4).unwrap();
        let text = "t2 (Child) is in review: Checked".to_owned();
        assert_eq!(
            effects(&tasks, &completed),
            [
                Effect::Notify { task: child, to: lead.actor(), text: text.clone() },
                Effect::Notify { task: child, to: Actor::Bot { id: "planner".into() }, text: text.clone() },
                Effect::Notify { task: child, to: Actor::Bot { id: "reviewer".into() }, text },
            ]
        );
    }

    fn started(tasks: &mut Tasks, role: &Role, task: NewTask, in_thread: &str) -> TaskId {
        let id = tasks.apply(role, Op::Create(task), 1).unwrap().created.unwrap();
        tasks.apply(role, Op::Start { id, thread: thread(in_thread) }, 2).unwrap();
        id
    }

    fn ended(reply: &str, more_waiting: bool, background: bool) -> ThreadEvent {
        ThreadEvent::TurnEnded { last_reply: Some(reply.into()), more_waiting, background }
    }

    #[test]
    fn a_turn_ending_without_completing_leaves_the_task_in_development_and_marks_it_idle() {
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        let effects = follow(&mut tasks, &thread("a"), &ended("I'll wait for `make check`", false, false));
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.idle, task.outcome.as_deref()), (Status::InDevelopment, true, None));
        // The operator runs it, and hears once.
        assert_eq!(
            effects,
            [Effect::Stalled {
                task: id,
                thread: thread("a"),
                to: Actor::Operator,
                text: "The agent on t1 (Fix) stopped without completing it: I'll wait for `make check`".into()
            }]
        );
        assert_eq!(follow(&mut tasks, &thread("a"), &ended("Still here", false, false)), []);
        // Its agent going on takes the mark off.
        follow(&mut tasks, &thread("a"), &ThreadEvent::Running);
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.idle), (Status::InDevelopment, false));
    }

    #[test]
    fn the_assigned_bot_hears_when_its_agent_stops() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "hubie".into(), projects: vec!["/p".into()] };
        let id = started(&mut tasks, &bot, new("Index"), "a");
        let effects = follow(
            &mut tasks,
            &thread("a"),
            &ThreadEvent::TurnEnded { last_reply: None, more_waiting: false, background: false },
        );
        assert_eq!(
            effects,
            [Effect::Stalled {
                task: id,
                thread: thread("a"),
                to: Actor::Bot { id: "hubie".into() },
                text: "The agent on t1 (Index) stopped without completing it".into()
            }]
        );
        assert!(tasks.get(id).unwrap().idle);
    }

    #[test]
    fn only_a_reply_to_the_current_assignee_suppresses_its_stop_notice() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "hubie".into(), projects: vec!["/p".into()] };
        let worker = thread("worker");
        let id = started(&mut tasks, &bot, new("Index"), &worker.id);
        let turn = ended("Index checked. The task was already reviewed.", false, false);
        let former = Actor::Bot { id: "hubie".into() };
        let assignee = Assignee::Bot { id: "manager".into() };
        tasks.apply(&Role::Operator, Op::Assign { id, assignee: Some(assignee), agent: AgentChange::Keep }, 3).unwrap();
        let bot = Actor::Bot { id: "manager".into() };

        assert_eq!(thread_notices(&tasks, &worker, &turn, |to| *to == bot), []);
        assert!(matches!(
            thread_notices(&tasks, &worker, &turn, |to| *to == former).as_slice(),
            [Effect::Stalled { to, .. }] if *to == bot
        ));
        assert_eq!(on_thread(&tasks, &worker, &turn), [Op::SetIdle { id, idle: true }]);

        let role = Role::Agent { thread: worker.clone() };
        tasks.apply(&role, Op::Complete { id, outcome: "Checked".into() }, 3).unwrap();
        assert_eq!(tasks.get(id).unwrap().status, Status::InReview);
        assert_eq!(on_thread(&tasks, &worker, &ThreadEvent::Corresponding), []);
        assert_eq!(thread_notices(&tasks, &worker, &turn, |_| false), []);
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Done, comment: None }, 4).unwrap();
        assert_eq!(thread_notices(&tasks, &worker, &turn, |_| false), []);
    }

    #[test]
    fn a_turn_ending_with_work_going_on_is_quiet() {
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        // Work running in the background wakes the agent by itself; a message waiting goes next.
        for event in [ended("Waiting for `make check`", false, true), ended("On it", true, false)] {
            assert_eq!(follow(&mut tasks, &thread("a"), &event), []);
            let task = tasks.get(id).unwrap();
            assert_eq!((task.status, task.idle, task.outcome.as_deref()), (Status::InDevelopment, false, None));
        }
    }

    #[test]
    fn completing_or_asking_for_review_moves_the_task_to_review() {
        let mut tasks = Tasks::default();
        let agent = Role::Agent { thread: thread("a") };
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        follow(&mut tasks, &thread("a"), &ended("Halfway", false, false));
        tasks.apply(&agent, Op::Complete { id, outcome: "Fixed the redirect".into() }, 3).unwrap();
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.idle), (Status::InReview, false));
        assert_eq!(task.outcome.as_deref(), Some("Fixed the redirect"));
        // Its turn ending afterwards changes nothing, and tells no one.
        assert_eq!(follow(&mut tasks, &thread("a"), &ended("Done", false, false)), []);
        assert_eq!(tasks.get(id).unwrap().outcome.as_deref(), Some("Fixed the redirect"));

        let other = started(&mut tasks, &Role::Operator, new("Login"), "b");
        let agent = Role::Agent { thread: thread("b") };
        tasks.apply(&agent, Op::Create(review("Login fix", None)), 4).unwrap();
        assert_eq!(tasks.get(other).unwrap().status, Status::InReview);
        assert_eq!(follow(&mut tasks, &thread("b"), &ended("Asked for review", false, false)), []);
        assert!(!tasks.get(other).unwrap().idle);
    }

    #[test]
    fn only_the_app_marks_a_task_idle() {
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        let mark = Op::SetIdle { id, idle: true };
        assert!(tasks.apply(&Role::Agent { thread: thread("a") }, mark.clone(), 3).is_err());
        let bot = Role::Bot { id: "hubie".into(), projects: vec!["/p".into()] };
        assert!(tasks.apply(&bot, mark.clone(), 3).is_err());
        tasks.apply(&Role::App, mark, 3).unwrap();
        assert!(tasks.get(id).unwrap().idle);
        // Moving it on clears it.
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::ToDo, comment: None }, 4).unwrap();
        assert!(!tasks.get(id).unwrap().idle);
    }

    #[test]
    fn a_task_completed_during_the_turn_stays_as_completed() {
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &Role::Operator, NewTask { review: Some(Review::None), ..new("Fix") }, "a");
        tasks.apply(&Role::Agent { thread: thread("a") }, Op::Complete { id, outcome: "Done".into() }, 3).unwrap();
        follow(
            &mut tasks,
            &thread("a"),
            &ThreadEvent::TurnEnded { last_reply: None, more_waiting: false, background: false },
        );
        assert_eq!(tasks.get(id).unwrap().status, Status::Done);
        assert_eq!(tasks.get(id).unwrap().outcome.as_deref(), Some("Done"));
    }

    #[test]
    fn marking_the_thread_done_finishes_its_task_and_tells_its_bot() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "planner".into(), projects: vec!["/p".into()] };
        let id = started(&mut tasks, &bot, new("Index"), "a");
        let effects = follow(&mut tasks, &thread("a"), &ThreadEvent::MarkedDone);
        assert_eq!(tasks.get(id).unwrap().status, Status::Done);
        assert!(effects.contains(&Effect::Notify {
            task: id,
            to: Actor::Bot { id: "planner".into() },
            text: "t1 (Index) is done".into()
        }));
        // Done, it no longer drives anything.
        assert_eq!(follow(&mut tasks, &thread("a"), &ThreadEvent::Running), []);
    }

    #[test]
    fn status_and_failure_notices_follow_the_assignee() {
        let creator = Role::Bot { id: "planner".into(), projects: vec!["/p".into()] };
        let worker = thread("worker");
        let agent = Role::Agent { thread: worker.clone() };
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &creator, new("Index"), &worker.id);
        for bot in ["manager", "planner"] {
            let party = Assignee::Bot { id: bot.into() };
            tasks
                .apply(&Role::Operator, Op::Assign { id, assignee: Some(party), agent: AgentChange::Keep }, 2)
                .unwrap();
            let notice = |text| Effect::Notify {
                task: id,
                to: Actor::Bot { id: bot.into() },
                text: format!("t1 (Index) {text}"),
            };
            for (status, comment, text) in [
                (Status::InReview, None, "is in review"),
                (Status::Done, None, "is done"),
                (Status::Blocked, Some("Needs access".into()), "is blocked: Needs access"),
            ] {
                let mut changed = tasks.clone();
                let role = if status == Status::Done { &Role::Operator } else { &agent };
                let applied = changed.apply(role, Op::SetStatus { id, status, comment }, 3).unwrap();
                assert_eq!(
                    effects(&changed, &applied)
                        .into_iter()
                        .filter(|effect| matches!(effect, Effect::Notify { .. }))
                        .collect::<Vec<_>>(),
                    [notice(text)]
                );
            }
            let event = ThreadEvent::Failed { error: "Overloaded".into() };
            assert_eq!(thread_notices(&tasks, &worker, &event, |_| false), [notice("failed: Overloaded")]);
        }
    }

    #[test]
    fn failures_are_told_to_whoever_waits_on_the_task() {
        let mut tasks = Tasks::default();
        let parent = started(&mut tasks, &Role::Operator, new("Refactor"), "a");
        let child = NewTask { parent: Some(parent), ..new("Split") };
        let child = tasks.apply(&Role::Agent { thread: thread("a") }, Op::Create(child), 3).unwrap().created.unwrap();
        tasks.apply(&Role::Operator, Op::Start { id: child, thread: thread("b") }, 4).unwrap();
        let paused = ThreadEvent::Paused { agent: "Codex".into(), until: Some(1_796_144_400) };
        let effects = follow(&mut tasks, &thread("b"), &paused);
        assert!(matches!(&effects[..], [Effect::Notify { text, .. }]
            if text.starts_with("t2 (Split) is paused: Codex's usage limit is reached. It goes on by itself at 2026-12-01T17:00:00Z")
                // Whoever waits on it can move the work to an agent with room by itself.
                && text.contains("thread_continue_with, giving thread \"b\" and the agent")
                && text.contains("usage_status")));
        let event = ThreadEvent::Failed { error: "Overloaded".into() };
        let text = "t2 (Split) failed: Overloaded".to_owned();
        assert_eq!(
            thread_notices(&tasks, &thread("b"), &event, |_| false),
            [Effect::Notify { task: child, to: Actor::Agent { thread: thread("a") }, text }]
        );
    }

    #[test]
    fn moving_a_task_from_the_board_stops_or_finishes_its_thread() {
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        let applied =
            tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::ToDo, comment: None }, 3).unwrap();
        assert_eq!(effects_of(&tasks, &applied), [Effect::StopTurn(thread("a"))]);
        let applied =
            tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Done, comment: None }, 4).unwrap();
        assert_eq!(effects_of(&tasks, &applied), [Effect::MarkThreadDone(thread("a"))]);
    }

    #[test]
    fn the_agents_own_changes_dont_come_back_to_it() {
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &Role::Operator, NewTask { review: Some(Review::None), ..new("Fix") }, "a");
        let agent = Role::Agent { thread: thread("a") };
        let applied = tasks.apply(&agent, Op::Comment { id, text: "Halfway".into() }, 3).unwrap();
        assert_eq!(effects_of(&tasks, &applied), []);
        let blocked = Op::SetStatus { id, status: Status::Blocked, comment: Some("No key".into()) };
        assert_eq!(effects_of(&tasks, &tasks.clone().apply(&agent, blocked, 3).unwrap()), []);
        let applied = tasks.apply(&agent, Op::Complete { id, outcome: "Fixed".into() }, 4).unwrap();
        assert_eq!(effects_of(&tasks, &applied), [Effect::Finished(id)]);
    }

    #[test]
    fn the_operators_comments_reach_the_agents_on_the_task_and_agents_comments_reach_no_agent() {
        let mut tasks = Tasks::default();
        let lead = Role::Agent { thread: thread("lead") };
        let id = tasks.apply(&lead, Op::Create(NewTask { watch: true, ..new("Fix") }), 1).unwrap().created.unwrap();
        tasks.apply(&Role::App, Op::Start { id, thread: thread("a") }, 2).unwrap();
        let applied = tasks.apply(&Role::Operator, Op::Comment { id, text: "Use the new API".into() }, 3).unwrap();
        let text = "Comment on t1 from the operator: Use the new API".to_owned();
        assert_eq!(
            effects_of(&tasks, &applied),
            [
                Effect::Deliver { task: id, thread: thread("a"), text: text.clone() },
                Effect::Notify { task: id, to: Actor::Agent { thread: thread("lead") }, text }
            ]
        );
        // The watcher, the agent on it, a bot: none hears another agent's comment.
        for role in [lead, Role::Agent { thread: thread("a") }, Role::Bot { id: "planner".into(), projects: vec![] }] {
            let applied = tasks.apply(&role, Op::Comment { id, text: "For the operator".into() }, 4);
            if let Ok(applied) = applied {
                assert_eq!(effects_of(&tasks, &applied), []);
            }
        }
    }

    #[test]
    fn finishing_a_task_starts_nothing_that_waited_for_it() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "planner".into(), projects: vec!["/p".into()] };
        let first = started(&mut tasks, &bot, NewTask { review: Some(Review::None), ..new("Schema") }, "a");
        let next = NewTask { blocked_by: vec![first], ..new("Migration") };
        let next = tasks.apply(&bot, Op::Create(next), 3).unwrap().created.unwrap();
        let applied =
            tasks.apply(&Role::Agent { thread: thread("a") }, Op::Complete { id: first, outcome: "Ok".into() }, 4);
        let effects = effects_of(&tasks, &applied.unwrap());
        assert!(!effects.iter().any(|effect| matches!(effect, Effect::Start(_))));
        assert_eq!(tasks.get(next).unwrap().status, Status::ToDo);
        // The bot hears, and moves the next one on itself.
        assert!(effects.contains(&Effect::Notify {
            task: first,
            to: Actor::Bot { id: "planner".into() },
            text: "t1 (Schema) is done: Ok".into()
        }));
        let develop = Op::SetStatus { id: next, status: Status::InDevelopment, comment: None };
        assert_eq!(effects_of(&tasks, &tasks.clone().apply(&bot, develop, 5).unwrap()), [Effect::Start(next)]);
    }

    #[test]
    fn moving_a_task_into_development_starts_its_agent_unless_it_is_already_on_it() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Fix")), 1).unwrap().created.unwrap();
        let develop = Op::SetStatus { id, status: Status::InDevelopment, comment: None };
        let applied = tasks.apply(&Role::Operator, develop.clone(), 2).unwrap();
        assert_eq!(applied.start, [id]);
        assert_eq!(effects_of(&tasks, &applied), [Effect::Start(id)]);
        // Its thread running keeps it there without starting it again.
        tasks.apply(&Role::App, Op::Start { id, thread: thread("a") }, 3).unwrap();
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::InReview, comment: None }, 4).unwrap();
        let follow_ops = on_thread(&tasks, &thread("a"), &ThreadEvent::Running);
        for op in follow_ops {
            assert_eq!(tasks.apply(&Role::App, op, 5).unwrap().start, []);
        }
        assert_eq!(tasks.get(id).unwrap().status, Status::InDevelopment);
        // Nor does its own agent moving it back.
        let agent = Role::Agent { thread: thread("a") };
        tasks.apply(&agent, Op::SetStatus { id, status: Status::Blocked, comment: Some("Key".into()) }, 6).unwrap();
        assert_eq!(tasks.apply(&agent, develop, 7).unwrap().start, []);
        // A task needs an agent to start, whether it has a party or not.
        let mine = NewTask { agent: None, ..new("Decide") };
        let mine = tasks.apply(&Role::Operator, Op::Create(mine), 8).unwrap().created.unwrap();
        let develop = |id| Op::SetStatus { id, status: Status::InDevelopment, comment: None };
        assert!(tasks.apply(&Role::Operator, develop(mine), 9).is_err());
        tasks
            .apply(
                &Role::Operator,
                Op::Assign { id: mine, assignee: Some(Assignee::Operator), agent: AgentChange::Set(None) },
                9,
            )
            .unwrap();
        assert!(tasks.apply(&Role::Operator, develop(mine), 10).is_err());
    }

    #[test]
    fn the_task_message_says_what_to_do_and_what_came_before() {
        let mut tasks = Tasks::default();
        let plan = tasks.apply(&Role::Operator, Op::Create(new("Ship search")), 1).unwrap().created.unwrap();
        let schema = tasks.apply(&Role::Operator, Op::Create(new("Schema")), 1).unwrap().created.unwrap();
        tasks.apply(&Role::Operator, Op::Complete { id: schema, outcome: "Added the index".into() }, 2).unwrap();
        let task = NewTask {
            purpose: "Wire the query to the box.".into(),
            parent: Some(plan),
            blocked_by: vec![schema],
            ..new("Search UI")
        };
        let id = tasks.apply(&Role::Operator, Op::Create(task), 3).unwrap().created.unwrap();
        let files = FileStore::new("/data/tasks");
        let text = task_message(&tasks, id, &files).unwrap();
        assert!(text.starts_with("Task t3: Search UI\n\nWire the query to the box.\n\nIt's part of t1: Ship search."));
        assert!(text.contains("- t2 Schema: Added the index"));
        assert!(text.ends_with("call task_complete with a short summary of the outcome."));
    }

    #[test]
    fn the_task_message_gives_its_files_by_their_paths() {
        let mut tasks = Tasks::default();
        let shot = crate::TaskFile {
            id: "1f".into(),
            name: "shot.png".into(),
            size: 2048,
            media_type: "image/png".into(),
            added_by: Actor::App,
            added: 0,
        };
        let task = NewTask {
            purpose: "It breaks here:\n![shot.png](<files/1f/shot.png>)".into(),
            files: vec![shot.clone()],
            ..new("Fix the layout")
        };
        let id = tasks.apply(&Role::Operator, Op::Create(task), 3).unwrap().created.unwrap();
        let files = FileStore::new("/data/tasks");
        let path = files.path(id, &shot).display().to_string();
        let text = task_message(&tasks, id, &files).unwrap();
        assert!(text.contains(&format!("It breaks here:\n![shot.png](<{path}>)")), "{text}");
        assert!(text.contains(&format!("Files attached to it:\n- shot.png (image/png, 2.0 KB): {path}")), "{text}");
        // Kept as added by the task's creator, when it was made.
        assert_eq!(tasks.get(id).unwrap().files[0].added_by, Actor::Operator);
        assert_eq!(tasks.get(id).unwrap().files[0].added, 3);
    }

    fn review(title: &str, previous: Option<TaskId>) -> NewTask {
        let request = ReviewRequest { summary: "See the diff".into(), previous, ..ReviewRequest::default() };
        NewTask {
            title: title.into(),
            kind: TaskKind::Review(request),
            assignee: Assignee::Operator,
            ready: true,
            ..NewTask::default()
        }
    }

    fn comment(path: &str, line: Option<u32>, text: &str) -> LineComment {
        LineComment { path: path.into(), line, end_line: None, old_side: false, text: text.into(), from: None }
    }

    #[test]
    fn a_review_waits_on_the_operator_and_its_answer_goes_to_the_agent() {
        let mut tasks = Tasks::default();
        let work = started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let applied = tasks.apply(&agent, Op::Create(review("Login fix", None)), 3).unwrap();
        let id = applied.created.unwrap();
        // The agent hears nothing of its own request; its task waits for the answer.
        assert_eq!(effects_of(&tasks, &applied), []);
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.parent), (Status::ToDo, Some(work)));
        assert_eq!(tasks.get(work).unwrap().status, Status::InReview);
        assert_eq!(tasks.requester(id), Some(thread("a")));
        // What waits on the operator is the work, its review requested; the review is reached through it.
        let waiting: Vec<TaskId> = tasks.waiting_on_operator(|_| false).iter().map(|t| t.id).collect();
        assert_eq!(waiting, [work]);
        // Its turn ending doesn't move its task on.
        follow(
            &mut tasks,
            &thread("a"),
            &ThreadEvent::TurnEnded { last_reply: None, more_waiting: false, background: false },
        );
        assert_eq!(tasks.get(work).unwrap().status, Status::InReview);

        let answer = ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: Some("Close, but not yet.".into()),
            line_comments: vec![
                comment("src/login.rs", Some(42), "Check for None"),
                comment("README.md", None, "Say how"),
            ],
        };
        let applied = tasks.apply(&Role::Operator, Op::Answer { id, answer }, 4).unwrap();
        assert_eq!(
            effects_of(&tasks, &applied),
            [Effect::Deliver {
                task: id,
                thread: thread("a"),
                text: "Review t2: changes requested\n\nClose, but not yet.\n\n- src/login.rs:42: Check for None\n- README.md: Say how".into()
            }]
        );
        assert_eq!(tasks.get(id).unwrap().status, Status::Done);
        // The answer runs the agent again, which takes its task back.
        follow(&mut tasks, &thread("a"), &ThreadEvent::Running);
        assert_eq!(tasks.get(work).unwrap().status, Status::InDevelopment);
        let approved = ReviewAnswer { verdict: Verdict::Approved, comment: None, line_comments: vec![] };
        assert_eq!(answer_message(id, &approved), "Review t2: approved");
    }

    #[test]
    fn a_follow_up_carries_over_the_open_comments_and_replaces_an_unanswered_review() {
        let mut tasks = Tasks::default();
        started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let first = tasks.apply(&agent, Op::Create(review("Login fix", None)), 3).unwrap().created.unwrap();
        let answer = ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: None,
            line_comments: vec![comment("src/login.rs", Some(42), "Check for None")],
        };
        tasks.apply(&Role::Operator, Op::Answer { id: first, answer }, 4).unwrap();

        let second = tasks.apply(&agent, Op::Create(review("Login fix, again", Some(first))), 5).unwrap();
        let second = second.created.unwrap();
        let TaskKind::Review(request) = &tasks.get(second).unwrap().kind else { panic!("a review") };
        assert_eq!(request.carried.len(), 1);
        assert_eq!(request.carried[0].from, Some(first));
        assert_eq!(tasks.follow_up_of(first).map(|t| t.id), Some(second));

        // A follow-up of one still open replaces it, carrying what it carried.
        let third = tasks.apply(&agent, Op::Create(review("Login fix, third", Some(second))), 6).unwrap();
        let third = third.created.unwrap();
        assert_eq!(tasks.get(second).unwrap().status, Status::Cancelled);
        let TaskKind::Review(request) = &tasks.get(third).unwrap().kind else { panic!("a review") };
        assert_eq!(request.carried[0].from, Some(first));
        // Only a review can be followed up on.
        let work = tasks.executed_by(&thread("a")).unwrap().id;
        assert!(tasks.apply(&agent, Op::Create(review("x", Some(work))), 7).is_err());
    }

    #[test]
    fn the_requester_hears_when_its_review_is_cancelled() {
        let mut tasks = Tasks::default();
        started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let id = tasks.apply(&agent, Op::Create(review("Login fix", None)), 3).unwrap().created.unwrap();
        let cancel = Op::SetStatus { id, status: Status::Cancelled, comment: None };
        let applied = tasks.apply(&Role::Operator, cancel, 4).unwrap();
        assert_eq!(
            effects_of(&tasks, &applied),
            [Effect::Notify {
                task: id,
                to: Actor::Agent { thread: thread("a") },
                text: "Review t2 (Login fix) was cancelled".into()
            }]
        );
    }
}
