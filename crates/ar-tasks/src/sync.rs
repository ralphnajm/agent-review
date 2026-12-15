//! Keeping tasks and their threads in step.
//!
//! Only a task's executing thread drives it. What happens in the thread
//! ([`ThreadEvent`]) becomes ops the app applies as [`Role::App`](crate::Role::App)
//! ([`on_thread`]); what changed in the tasks becomes [`Effect`]s on threads
//! ([`effects`]): stopping a turn, marking a thread done, delivering the
//! comments of the operator and of the bot a task is for, telling a task's
//! watchers (people and bots) and the threads watching it what changed,
//! starting the agents of tasks moved into development.
//!
//! A task goes to review only when its agent completes it (`task_complete`)
//! or asks for a review (`request_review`). A turn ending doesn't: the agent
//! may still be at work, waiting on something it runs in the background. When
//! it stopped with nothing running, the task is marked idle and whoever runs
//! it hears ([`Effect::Stalled`]).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use crate::files::FileStore;
use crate::history::{Cause, Change, Entry, Field, PlanEvent};
use crate::model::{Actor, Assignee, Priority, ReviewChange, ReviewRequest, Status, Task, TaskId, ThreadRef};
use crate::plan::PlanVersion;
use crate::review::{ReviewId, ReviewNews};
use crate::tasks::{Applied, Op, Tasks};

/// Where a thread stands, as the app follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadEvent {
    /// A message went to the agent and it's working.
    Running,
    /// Correspondence from another thread, or the operator's comment on a
    /// task in review, leaves a task in review while its agent answers.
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
    /// when it resets. `since` identifies the pause that stopped the turn.
    Paused { since: i64 },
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
    /// Send the operator's comment on a task in review to the agent of the
    /// thread executing it, as [`Effect::Deliver`] does. The agent answers in
    /// the task's comments, and the task stays in review while it does: the
    /// turn the comment starts counts as [`ThreadEvent::Corresponding`].
    AnswerComment { task: TaskId, thread: ThreadRef, text: String },
    /// Tell `to` (the agent of a thread, or a bot) about a task.
    Notify { task: TaskId, to: Actor, text: String },
    /// A bot's pending status update, with its path through the batch.
    BotStatus { task: TaskId, id: String, from: Status, to: Status },
    /// A bot's pending comment notice.
    BotComment { task: TaskId, id: String, text: String },
    /// Tell a watcher about a usage pause, if it still holds when delivered.
    NotifyPause { task: TaskId, thread: ThreadRef, to: Actor, since: i64 },
    /// Tell the operator, who watches the task, what changed on it.
    NotifyOperator { task: TaskId, notice: Notice },
    /// Tell `to`, who runs the task `thread` executes (its bot, or the
    /// operator), that its agent stopped without completing it.
    Stalled { task: TaskId, thread: ThreadRef, to: Actor, text: String },
    /// Start the task's agent on it: the task was moved into development.
    Start(TaskId),
    /// Start the task's planner on it, or wake the one it has: the task was
    /// moved into Planning.
    Plan(TaskId),
    /// Send a message about a review to the agent of the thread that asked
    /// for it, as soon as it can take it.
    ReviewDeliver { review: ReviewId, thread: ThreadRef, text: String },
    /// The same, for what the operator wrote in the review themselves: the
    /// author's chat doesn't show it.
    ReviewDeliverQuiet { review: ReviewId, thread: ThreadRef, text: String },
    /// A submitted round starts a turn of its own.
    ReviewRound { review: ReviewId, thread: ThreadRef, text: String },
    /// A tool comment joins other reviewer feedback before waking the author.
    ReviewBatch { review: ReviewId, thread: ThreadRef, text: String },
    /// Tell `to` (one of the review's reviewers: the operator, or a bot; or
    /// the agent of a thread) about a review. For the operator, `text` is
    /// the notification's line.
    ReviewNotify { review: ReviewId, to: Actor, text: String },
}

/// What a watcher hears about a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// It moved to this status.
    Status(Status),
    /// Someone else commented on it.
    Comment,
    /// This party, whom it was blocked waiting on, answered: it waits on its owner.
    Answered(crate::model::Party),
    /// A version of its Plan waits on their approval.
    Plan,
}

/// The ops that follow from `event` in `thread`: none unless the thread
/// executes an open task.
pub fn on_thread(tasks: &Tasks, thread: &ThreadRef, event: &ThreadEvent) -> Vec<Op> {
    let Some(task) = tasks.executed_by(thread) else { return Vec::new() };
    let id = task.id;
    match event {
        ThreadEvent::Running | ThreadEvent::Corresponding if moves_with_agent(task.status, event) => {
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

/// Whether its agent at work (`event`) moves a task in `status` into
/// development: not one already there, nor a blocked one (it waits on
/// someone else, whatever its agent does meanwhile), nor one being planned
/// (its worker isn't at work), nor one in review while its agent answers a
/// comment on it.
fn moves_with_agent(status: Status, event: &ThreadEvent) -> bool {
    match status {
        Status::InDevelopment | Status::Blocked | Status::Planning => false,
        Status::InReview => !matches!(event, ThreadEvent::Corresponding),
        _ => true,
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
        let to = task.works_for().actor().unwrap_or(Actor::Operator);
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
        ThreadEvent::Paused { since } => {
            return watchers(tasks, task, &Actor::App)
                .into_iter()
                .filter(|to| *to != Actor::Operator)
                .map(|to| Effect::NotifyPause { task: task.id, thread: thread.clone(), to, since: *since })
                .collect();
        }
        _ => return Vec::new(),
    };
    // The operator sees it in the thread, and in what waits on them.
    watchers(tasks, task, &Actor::App)
        .into_iter()
        .filter(|to| *to != Actor::Operator)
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
                        && matches!(to, Status::Backlog | Status::ToDo | Status::Planning | Status::Cancelled)
                    {
                        effects.push(Effect::StopTurn(thread.clone()));
                    }
                    // Moved out of Blocked by someone else, its agent goes on.
                    if *from == Status::Blocked && *to == Status::InDevelopment {
                        let text = format!(
                            "{} ({}) is no longer blocked: {} moved it back to in development. Go on with it.",
                            task.id,
                            task.title,
                            actor_name(&entry.actor)
                        );
                        effects.push(Effect::Deliver { task: task.id, thread: thread.clone(), text });
                    }
                    if !to.is_open() {
                        effects.push(Effect::MarkThreadDone(thread));
                    }
                }
                // Those it now waits on heard it from the comment that asks them.
                let asked: Vec<Actor> = match cause {
                    Some(Cause::WaitingOn { parties }) => {
                        parties.iter().filter_map(crate::model::Party::actor).collect()
                    }
                    _ => Vec::new(),
                };
                for recipient in recipients().into_iter().filter(|to| !asked.contains(to)) {
                    if let Actor::Bot { id } = recipient {
                        effects.push(Effect::BotStatus { task: task.id, id, from: *from, to: *to });
                    } else if let Some(text) = status_notice(task, *to) {
                        tell(&mut effects, task.id, [recipient], &text, &Notice::Status(*to));
                    }
                }
            }
            // Comments are between people and agents: the operator's reach the agents on
            // the task and waiting on it, the bot's a ticket is for reach its worker, and
            // anyone's its watchers; agents talk to each other through their threads. A
            // ticket in review is answered in its comments: its agent hears how to go on.
            Change::Comment { text, .. } => {
                // Those it mentions hear it as asking them, and the operator as waiting on them.
                let mentioned: Vec<Actor> = crate::mentions::parties(text)
                    .iter()
                    .filter_map(crate::model::Party::actor)
                    .filter(|to| *to != entry.actor)
                    .collect();
                let said = crate::mentions::plain(text);
                let text = format!("Comment on {} from {}: {said}", task.id, actor_name(&entry.actor));
                if answered(applied, *id, &entry.actor) {
                    effects.extend(answer(task, &entry.actor, &said, by_executor));
                    let told = [Some(owner(task)), Some(Actor::Operator)];
                    let watching =
                        party_watchers(task, &entry.actor).into_iter().filter(|to| !told.contains(&Some(to.clone())));
                    tell(&mut effects, task.id, watching, &text, &Notice::Comment);
                    continue;
                }
                let from_operator = entry.actor == Actor::Operator;
                // The bot a ticket is for runs its worker, as the operator runs theirs.
                let from_owner =
                    from_operator || matches!(entry.actor, Actor::Bot { .. }) && task.works_for().is(&entry.actor);
                // While its plan is being made, its planner hears them, not a worker.
                let heard_by = if task.in_plan_flow() { task.threads.planner.clone() } else { executing };
                if let Some(thread) = heard_by.filter(|_| from_owner) {
                    effects.push(if task.status == Status::InReview {
                        let text = format!("{text}\n\n{}", in_review_hint(task.id));
                        Effect::AnswerComment { task: task.id, thread, text }
                    } else {
                        Effect::Deliver { task: task.id, thread, text: text.clone() }
                    });
                }
                for to in &mentioned {
                    if let Actor::Bot { id } = to {
                        let text = asked_notice(task, id, &entry.actor, &said);
                        effects.push(Effect::BotComment { task: task.id, id: id.clone(), text });
                    }
                }
                let recipients = if from_operator { recipients() } else { party_watchers(task, &entry.actor) };
                let recipients = recipients.into_iter().filter(|to| !mentioned.contains(to));
                tell(&mut effects, task.id, recipients, &text, &Notice::Comment);
            }
            Change::Plan { version, event } => effects.extend(plan_effects(tasks, task, *version, event, &entry.actor)),
            _ => {}
        }
    }
    effects.extend(review_effects(tasks, applied));
    // Its plan is made or the ticket moved on: the planner is done.
    for id in &applied.planning_ended {
        if let Some(thread) = tasks.get(*id).and_then(|task| task.threads.planner.clone()) {
            effects.push(Effect::StopTurn(thread.clone()));
            effects.push(Effect::MarkThreadDone(thread));
        }
    }
    effects.extend(applied.start.iter().map(|id| Effect::Start(*id)));
    effects.extend(applied.plan.iter().map(|id| Effect::Plan(*id)));
    dedup(effects)
}

/// What follows from `event` on version `version` of `task`'s Plan, by
/// `actor`. A proposal reaches its owner (and for its planner's, says the
/// ticket is blocked on them). A decision reaches the thread that wrote the
/// version when it was sent back, or when it's its worker's: the planner is
/// done once it's approved. A plan approved by someone else reaches the worker on it.
fn plan_effects(tasks: &Tasks, task: &Task, version: u32, event: &PlanEvent, actor: &Actor) -> Vec<Effect> {
    let Some(written) = tasks.plan(task.id).and_then(|plan| plan.version(version)) else { return Vec::new() };
    let executing = task.threads.executing.clone().filter(|_| task.is_open());
    let mut effects = Vec::new();
    let by_planner =
        matches!(&written.author, Actor::Agent { thread } if task.threads.planner.as_ref() == Some(thread));
    match event {
        PlanEvent::Proposed => {
            let to = owner(task);
            if to != *actor {
                let by = capitalised(&actor_name(actor));
                let text = if by_planner {
                    format!(
                        "The plan for {} ({}) is ready: version {version}. The ticket is blocked on you. Read it \
                         with task_plan, then approve it with task_plan (decision approve: the ticket moves to To do) \
                         or send it back with what to change (decision reject, note: its planner writes the next \
                         version).",
                        task.id, task.title
                    )
                } else {
                    format!(
                        "{by} proposed version {version} of the plan of {} ({}). Read it with task_plan, then \
                         approve it with task_plan (decision approve) or send it back with what to change (decision \
                         reject, note).",
                        task.id, task.title
                    )
                };
                tell(&mut effects, task.id, [to], &text, &Notice::Plan);
            }
        }
        PlanEvent::Approved | PlanEvent::Rejected { .. } => {
            let approve = matches!(event, PlanEvent::Approved);
            let note = match event {
                PlanEvent::Rejected { note } => note.clone(),
                _ => None,
            };
            let author = match &written.author {
                Actor::Agent { thread } if task.is_open() => Some(thread.clone()),
                _ => None,
            };
            let worker = author.filter(|thread| executing.as_ref() == Some(thread));
            let planner = author_planner(task, by_planner);
            let by = actor_name(actor);
            if let Some(thread) = planner {
                // Approved, it's done: the planner's run ends. Sent back, it writes the next version.
                if !approve {
                    let said = note.map_or_default(|note| format!(": {note}"));
                    let text = format!(
                        "Version {version} of your plan for {} was sent back by {by}{said}\n\nWrite the next \
                         version with task_plan (plan), then end your turn.",
                        task.id
                    );
                    effects.push(Effect::Deliver { task: task.id, thread, text });
                }
            } else if let Some(thread) = worker {
                let text = if approve {
                    format!("Version {version} of your plan for {} was approved by {by}: go on with it.", task.id)
                } else {
                    let said = note.map_or_default(|note| format!(": {note}"));
                    format!(
                        "Version {version} of your plan for {} was sent back by {by}{said}\n\nPropose a new version \
                         with task_plan, and end your turn until it's approved.",
                        task.id
                    )
                };
                effects.push(Effect::Deliver { task: task.id, thread, text });
            } else if approve {
                effects.extend(plan_changed(task, written, executing, actor));
            }
        }
        PlanEvent::Written => effects.extend(plan_changed(task, written, executing, actor)),
    }
    effects
}

/// The planner thread of `task`, when `by_planner` says it wrote the version and the task is open.
fn author_planner(task: &Task, by_planner: bool) -> Option<ThreadRef> {
    task.threads.planner.clone().filter(|_| by_planner && task.is_open())
}

/// The worker on `task` hears that `actor` (not itself) approved `written`,
/// the plan to work to from now on.
fn plan_changed(task: &Task, written: &PlanVersion, executing: Option<ThreadRef>, actor: &Actor) -> Vec<Effect> {
    let Some(thread) = executing.filter(|thread| *actor != Actor::Agent { thread: thread.clone() }) else {
        return Vec::new();
    };
    if task.status != Status::InDevelopment {
        return Vec::new();
    }
    let text = format!(
        "{} approved a new plan for {} (version {}): work to it from now on.\n\n## Approved plan\n\n{}",
        capitalised(&actor_name(actor)),
        task.id,
        written.n,
        written.text.trim()
    );
    vec![Effect::Deliver { task: task.id, thread, text }]
}

/// What follows on threads from what happened to reviews in `applied`: its
/// requester hears the reviewer's answer and what they say in its threads,
/// and that it was cancelled; its reviewers hear what an agent says in them
/// and that it was updated, and a bot that it waits on them, with what
/// whoever added them said. A comment on its conversation reaches everyone
/// it concerns ([`commented`]). Resolving a thread wakes nobody.
pub(crate) fn review_effects(tasks: &Tasks, applied: &Applied) -> Vec<Effect> {
    let mut effects = Vec::new();
    for (id, actor, news) in &applied.reviews {
        let Some(review) = tasks.review_records().find(|review| review.id == *id) else { continue };
        let requester = tasks.requester(*id);
        // An agent hears what it did itself as its tool's reply.
        let working = review.ticket().and_then(|id| tasks.get(id)).and_then(|task| task.threads.executing.as_ref());
        let from_author = *actor != Actor::Operator && review.is_author(actor, working);
        let to_requester = requester.filter(|_| !from_author);
        // Each of its reviewers but whoever did it.
        let reviewers: Vec<Actor> = review.reviewer_actors().into_iter().filter(|to| to != actor).collect();
        let bots = || reviewers.iter().filter(|to| matches!(to, Actor::Bot { .. }));
        let request = &review.request;
        match news {
            ReviewNews::Answered { .. } => {
                if let Some(thread) = to_requester {
                    effects.push(Effect::ReviewRound {
                        review: *id,
                        thread,
                        text: answer_message(*id, request, review.repo.as_deref()),
                    });
                }
            }
            ReviewNews::Said { thread: number, new } => {
                let said = request.thread(*number);
                let Some((thread, said)) = said.and_then(|thread| Some((thread, thread.comments.last()?))) else {
                    continue;
                };
                let name = format!("thread {number} of review {id} ({})", thread.place());
                // A thread starting on both sides of the diff comes with its lines.
                let lines = if *new { thread.excerpt_block("") } else { String::new() };
                if from_author {
                    let text = format!("{} replied in {name}: {}{lines}", capitalised(&actor_name(actor)), said.text);
                    for to in &reviewers {
                        let text = if *to == Actor::Operator { "The agent replied".to_owned() } else { text.clone() };
                        effects.push(Effect::ReviewNotify { review: *id, to: to.clone(), text });
                    }
                } else if let Some(thread) = to_requester {
                    let text = format!(
                        "{} said in {name}: {}{lines}\n\nReply there, or resolve it, with review_comment.",
                        capitalised(&actor_name(actor)),
                        said.text
                    );
                    effects.push(if *actor == Actor::Operator {
                        Effect::ReviewDeliver { review: *id, thread, text }
                    } else {
                        Effect::ReviewBatch { review: *id, thread, text }
                    });
                }
            }
            ReviewNews::Commented => {
                let Some(ReviewChange::Comment { text, .. }) = request.timeline.last().map(|event| &event.what) else {
                    continue;
                };
                effects.extend(commented(tasks, review, actor, to_requester, text));
            }
            // A bot asked to review hears of it; the operator sees it waiting on them.
            ReviewNews::Opened => {
                let text = format!("Review {id} ({}) is ready for you. Use review_get to read it.", review.title);
                for to in bots() {
                    effects.push(Effect::ReviewNotify { review: *id, to: to.clone(), text: text.clone() });
                }
            }
            ReviewNews::ReviewerAdded { party, note } => {
                let Some(to) = party.actor().filter(|to| matches!(to, Actor::Bot { .. }) && to != actor) else {
                    continue;
                };
                let said = note.as_ref().map_or_default(|note| format!(": {note}"));
                let text = format!(
                    "{} asked you to review {id} ({}) too{said}\n\nUse review_get to read it.",
                    capitalised(&actor_name(actor)),
                    review.title
                );
                effects.push(Effect::ReviewNotify { review: *id, to, text });
            }
            // The operator hears of it as the review waiting on them again.
            ReviewNews::Updated => {
                // What its author said of it is the comment right after it.
                let summary = match &request.timeline.last().map(|event| &event.what) {
                    Some(ReviewChange::Comment { text, .. }) => Some(text.clone()),
                    _ => None,
                };
                let said = summary.map_or_default(|summary| format!(": {summary}"));
                let text = format!("Review {id} ({}) was updated{said}", review.title);
                for to in bots() {
                    effects.push(Effect::ReviewNotify { review: *id, to: to.clone(), text: text.clone() });
                }
            }
            // A requester needs to know that the answer they asked for won't come.
            ReviewNews::Cancelled => {
                if let Some(thread) = to_requester {
                    let text = format!("Review {id} ({}) was cancelled", review.title);
                    effects.push(Effect::ReviewNotify { review: *id, to: Actor::Agent { thread }, text });
                }
            }
            _ => {}
        }
    }
    effects
}

/// Who hears of `text`, which `actor` said on `review`'s conversation, as
/// on a pull request: its author (the thread that asked, `requester`, as a
/// message as its answers come), its reviewers, and its ticket's assignee,
/// watchers and the threads watching it; never `actor`. The operator gets a
/// notification.
fn commented(
    tasks: &Tasks,
    review: &crate::review::CodeReview,
    actor: &Actor,
    requester: Option<ThreadRef>,
    text: &str,
) -> Vec<Effect> {
    let id = review.id;
    let said = format!("{} commented on review {id} ({}): {text}", capitalised(&actor_name(actor)), review.title);
    let mut effects = Vec::new();
    let author = requester.map(|thread| Actor::Agent { thread });
    if let Some(Actor::Agent { thread }) = &author {
        let text = format!("{said}\n\nAnswer with review_comment, naming no thread, if it needs an answer.");
        effects.push(if *actor == Actor::Operator {
            Effect::ReviewDeliverQuiet { review: id, thread: thread.clone(), text }
        } else {
            Effect::ReviewBatch { review: id, thread: thread.clone(), text }
        });
    }
    let ticket = review.ticket().and_then(|ticket| tasks.get(ticket));
    let assignee = ticket.and_then(|ticket| ticket.works_for().actor());
    let watching = ticket.map_or_default(|ticket| watchers(tasks, ticket, actor));
    let mut told: Vec<Actor> = author.into_iter().collect();
    for to in review.reviewer_actors().into_iter().chain(assignee).chain(watching) {
        if to == *actor || told.contains(&to) {
            continue;
        }
        told.push(to.clone());
        let text = if to == Actor::Operator { "New comment".to_owned() } else { said.clone() };
        effects.push(Effect::ReviewNotify { review: id, to, text });
    }
    effects
}

/// Whether `actor`'s comment on `id` in `applied` answered it while it was
/// blocked waiting on them.
fn answered(applied: &Applied, id: TaskId, actor: &Actor) -> bool {
    applied.answered.iter().any(|(task, party)| *task == id && party.is(actor))
}

/// Whose `task` is: its assignee, or the operator when it has none. Its
/// status is theirs (or the agent's working on it for them) to change.
fn owner(task: &Task) -> Actor {
    task.works_for().actor().unwrap_or(Actor::Operator)
}

/// Who hears the answer `said` by `actor` to `task`, which stays blocked
/// for its owner to move on: the thread working on it (unless it's the one
/// that answered), which goes on with it, and its owner, but the one who
/// answered.
fn answer(task: &Task, actor: &Actor, said: &str, by_executor: bool) -> Vec<Effect> {
    let who = capitalised(&actor_name(actor));
    let name = format!("{} ({})", task.id, task.title);
    let back = task.unblocks_to.unwrap_or(Status::ToDo).label().to_lowercase();
    let mut effects = Vec::new();
    // Its plan waits on them: its planner writes the next version, and the ticket blocks on them again.
    let planning = task.unblocks_to == Some(Status::Planning);
    let worker =
        if planning { task.threads.planner.clone() } else { task.threads.executing.clone() }.filter(|_| !by_executor);
    if let Some(thread) = worker.clone() {
        let text = if planning {
            format!(
                "{who} answered on {name}, whose plan waits on them: {said}\n\nWrite the next version of the plan \
                 with task_plan (plan), then end your turn: {} blocks on them again.",
                task.id
            )
        } else {
            format!(
                "{who} answered on {name}, which is blocked waiting on them: {said}\n\n{} stays blocked until you \
                 move it: when you can go on, move it back to {back} with task_update and go on with it; if you need \
                 more, ask again in a comment that mentions them.",
                task.id
            )
        };
        effects.push(Effect::Deliver { task: task.id, thread, text });
    }
    let to = owner(task);
    if to == *actor {
        return effects;
    }
    if to == Actor::Operator {
        if let Some(party) = actor.party() {
            effects.push(Effect::NotifyOperator { task: task.id, notice: Notice::Answered(party) });
        }
    } else {
        let next = if planning {
            "Its planner heard it and writes the next version of the plan."
        } else if worker.is_some() {
            "Its agent heard it too, and moves it on when it goes on."
        } else {
            "It stays blocked until it's moved: move it back with task_update when it can go on."
        };
        let text = format!("{who} answered on {name}, which is blocked waiting on them: {said}\n\n{next}");
        effects.push(Effect::Notify { task: task.id, to, text });
    }
    effects
}

/// What the bot `bot` hears of `actor`'s comment `said` on `task`, which
/// mentions it: it's asked to respond, and when the task is blocked waiting
/// on it, that its owner hears its answer.
fn asked_notice(task: &Task, bot: &str, actor: &Actor, said: &str) -> String {
    let who = capitalised(&actor_name(actor));
    let name = format!("{} ({})", task.id, task.title);
    if task.waiting_on().iter().any(|party| matches!(party, crate::model::Party::Bot { id } if id == bot)) {
        format!(
            "{name} is blocked waiting on you. {who} asked: {said}\n\nAnswer with task_comment on {}: its owner \
             hears your answer and moves it on, or move it back yourself with task_update if your answer settles it.",
            task.id
        )
    } else {
        format!(
            "{who} mentioned you on {name}: {said}\n\nRespond with task_comment on {} if it asks you something.",
            task.id
        )
    }
}

/// How the agent of a ticket in review goes on after the operator's comment.
fn in_review_hint(id: TaskId) -> String {
    format!(
        "{id} is in review: answer in its comments with task_comment. If they ask for more, do it and call \
         task_complete again; otherwise it stays in review until someone moves it on."
    )
}

/// What to tell about `task` reaching `status`, if anything.
fn status_notice(task: &Task, status: Status) -> Option<String> {
    let name = format!("{} ({})", task.id, task.title);
    let outcome = task.outcome.as_deref().map_or_default(|outcome| format!(": {outcome}"));
    match status {
        Status::Done => Some(format!("{name} is done{outcome}")),
        Status::InReview => Some(format!("{name} is in review{outcome}")),
        Status::Cancelled => Some(format!("{name} was cancelled")),
        Status::Blocked => {
            Some(format!("{name} is blocked, waiting on {}", crate::mentions::plain_list(task.waiting_on())))
        }
        _ => None,
    }
}

/// Tells each of `recipients` about `task`: the operator what `notice` says,
/// the others `text`.
fn tell(
    effects: &mut Vec<Effect>,
    task: TaskId,
    recipients: impl IntoIterator<Item = Actor>,
    text: &str,
    notice: &Notice,
) {
    for to in recipients {
        effects.push(match to {
            Actor::Operator => Effect::NotifyOperator { task, notice: notice.clone() },
            Actor::Bot { id } if *notice == Notice::Comment => Effect::BotComment { task, id, text: text.to_owned() },
            to => Effect::Notify { task, to, text: text.to_owned() },
        });
    }
}

/// Who hears about a task: its watchers who are here (the operator and
/// bots), the threads watching it, the responsible bot and the agent
/// coordinating the work through its parent; but not `actor`, who did it.
fn watchers(tasks: &Tasks, task: &Task, actor: &Actor) -> Vec<Actor> {
    let mut watchers = party_watchers(task, actor);
    let threads = task.watching_threads.iter().cloned();
    let parent = task.parent.and_then(|parent| tasks.get(parent)).and_then(|p| p.threads.executing.clone());
    let executor = task.threads.executing.as_ref();
    for thread in threads.chain(parent) {
        let agent = Actor::Agent { thread };
        if agent != *actor && !watchers.contains(&agent) && Some(&agent) != executor.map(agent_of).as_ref() {
            watchers.push(agent);
        }
    }
    watchers
}

/// The people and bots who hear about a task: its watchers who are here,
/// and the bot it's for; but not `actor`.
fn party_watchers(task: &Task, actor: &Actor) -> Vec<Actor> {
    let mut watchers: Vec<Actor> = Vec::new();
    let bot = task.works_for().actor().filter(|assignee| matches!(assignee, Actor::Bot { .. }));
    for watcher in task.watchers.iter().filter_map(crate::model::Party::actor).chain(bot) {
        if watcher != *actor && !watchers.contains(&watcher) {
            watchers.push(watcher);
        }
    }
    watchers
}

fn agent_of(thread: &ThreadRef) -> Actor {
    Actor::Agent { thread: thread.clone() }
}

/// The open tickets assigned to a bot, by the bot's id.
pub fn bot_assignments(tasks: &Tasks) -> BTreeMap<TaskId, String> {
    tasks
        .all()
        .filter(|task| task.is_open() && !task.deleted)
        .filter_map(|task| match task.works_for() {
            Assignee::Bot { id } => Some((task.id, id)),
            _ => None,
        })
        .collect()
}

/// Who made `history`'s ticket the assignee's: whoever created it or last
/// changed its assignee. A ticket restored since wasn't assigned by that.
pub fn assigner(history: &[Entry]) -> Option<&Actor> {
    history
        .iter()
        .rev()
        .find(|entry| {
            matches!(entry.change, Change::Created | Change::Restored)
                || matches!(entry.change, Change::Set { field: Field::Assignee | Field::Delegate, .. })
        })
        .filter(|entry| !matches!(entry.change, Change::Restored))
        .map(|entry| &entry.actor)
}

/// The tickets `now` assigns to a bot that `before` didn't, with the bot's id
/// and who assigned it: not a bot to itself, which needs no telling.
pub fn new_bot_assignments(
    before: &BTreeMap<TaskId, String>,
    now: &BTreeMap<TaskId, String>,
    history_of: impl Fn(TaskId) -> Vec<Entry>,
) -> Vec<(TaskId, String, Actor)> {
    now.iter()
        .filter(|(id, bot)| before.get(id) != Some(bot))
        .filter_map(|(id, bot)| {
            let history = history_of(*id);
            let by = assigner(&history)?.clone();
            (by != Actor::Bot { id: bot.clone() }).then(|| (*id, bot.clone(), by))
        })
        .collect()
}

/// What a bot hears of a ticket assigned to it by `by` (named as people know them).
pub fn assigned_notice(task: &Task, by: &str) -> String {
    let priority = match task.priority {
        Priority::Urgent => "urgent",
        Priority::High => "high",
        Priority::Normal => "normal",
        Priority::Low => "low",
    };
    format!(
        "{} assigned {} ({}) to you. Status: {}, priority: {priority}.",
        capitalised(by),
        task.id,
        task.title,
        task.status.label()
    )
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::Operator => "the operator".into(),
        Actor::Bot { id } => format!("the bot {id}"),
        Actor::Agent { thread } => format!("the agent of thread {}", thread.id),
        Actor::App => "Agent Hub".into(),
        Actor::Person { id } => id.clone(),
        Actor::Host { host } => host.label().into(),
    }
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_default(|first| first.to_uppercase().chain(chars).collect())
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
/// with it (by their paths in `files`), its approved plan, the comments in
/// its `history` (oldest first), what it's part of, what was done before it,
/// and how to finish it.
pub fn task_message(tasks: &Tasks, id: TaskId, files: &FileStore, history: &[Entry]) -> Option<String> {
    let task = tasks.get(id)?;
    let mut text = intro(task, files, "Task");
    if let Some(brief) = tasks.plan(id).and_then(crate::plan::brief) {
        let _ = write!(text, "\n\n{brief}");
    }
    if let Some(comments) = comments_brief(id, history, &files.task_dir(id)) {
        let _ = write!(text, "\n\n{comments}");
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

/// The start of what an agent is told of `task`: its title, what to do and the files kept with it.
fn intro(task: &Task, files: &FileStore, lead: &str) -> String {
    let id = task.id;
    let mut text = format!("{lead} {}: {}", task.id, task.title);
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
    text
}

/// The message a ticket's planner starts with: the ticket as its worker would get it, the
/// plan so far if there is one, and what the planner is to do. It reads the code and writes
/// the plan as the ticket's Plan; it doesn't build anything.
pub fn planner_message(tasks: &Tasks, id: TaskId, files: &FileStore, history: &[Entry]) -> Option<String> {
    let task = tasks.get(id)?;
    let mut text = intro(task, files, "Plan for");
    if let Some(version) = tasks.plan(id).and_then(|plan| plan.current().cloned()) {
        let _ = write!(text, "\n\n## The plan so far (version {})\n\n{}", version.n, version.text.trim());
    }
    if let Some(comments) = comments_brief(id, history, &files.task_dir(id)) {
        let _ = write!(text, "\n\n{comments}");
    }
    if let Some(parent) = task.parent.and_then(|parent| tasks.get(parent)) {
        let _ = write!(text, "\n\nIt's part of {}: {}.", parent.id, parent.title);
    }
    let _ = write!(
        text,
        "\n\nMake the plan for this ticket. You are its planner, not its worker. Read the code here to see what it takes: change \
         nothing, commit nothing and run no build; this folder is a worktree to read in. Then write the plan as \
         the ticket's Plan with task_plan (plan): Markdown, in steps, saying what to change and where, how to check \
         it, and what's left open. End your turn once it's written. Its owner reads it and approves it or sends it \
         back; what they say comes back to you here as a message, and you answer it with the next version of the \
         plan (task_plan again) and end your turn."
    );
    Some(text)
}

/// How many bytes of comments a task's first message gives at most.
const COMMENTS_BUDGET: usize = 4_000;

/// The comments in `history`, whoever wrote them (not the automatic entries:
/// status changes, watchers and the like), oldest first with their authors
/// and dates, under "## Comments": the newest that fit [`COMMENTS_BUDGET`],
/// saying how many older ones were left out. Their files link by their paths
/// from `dir`, the task's folder.
fn comments_brief(id: TaskId, history: &[Entry], dir: &Path) -> Option<String> {
    let comments: Vec<String> = history
        .iter()
        .filter_map(|entry| match &entry.change {
            Change::Comment { text, .. } if !text.trim().is_empty() => {
                let said = crate::files::absolute(crate::mentions::plain(text).trim(), dir);
                Some(format!("{}, {}:\n{said}", capitalised(&actor_name(&entry.actor)), comment_date(entry.at)))
            }
            _ => None,
        })
        .collect();
    let newest = comments.last()?;
    // The newest always goes, cut to the budget when it's longer on its own.
    let mut shown = vec![cut(newest, COMMENTS_BUDGET)];
    let mut used = shown[0].len();
    for comment in comments.iter().rev().skip(1) {
        used += comment.len() + 2;
        if used > COMMENTS_BUDGET {
            break;
        }
        shown.push(comment.clone());
    }
    shown.reverse();
    let mut text = "## Comments".to_owned();
    let left_out = comments.len() - shown.len();
    if left_out > 0 {
        let older = if left_out == 1 { "1 older comment".to_owned() } else { format!("{left_out} older comments") };
        let _ = write!(text, "\n\n({older} left out: read them with task_get {id}.)");
    }
    for comment in shown {
        let _ = write!(text, "\n\n{comment}");
    }
    Some(text)
}

/// `text`, cut to at most `budget` bytes on a character boundary, saying
/// where to read the rest when it was cut.
fn cut(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    let mut end = budget;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… (cut short: task_get has the rest)", &text[..end])
}

/// When a comment was written, in the local time zone.
fn comment_date(at: i64) -> String {
    jiff::Timestamp::from_second(at).map_or_else(
        |_| at.to_string(),
        |at| at.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string(),
    )
}

/// The reviewer's last answer to review `id`, as its requester reads it:
/// the verdict, what was said on the whole, then each thread it started with
/// its number, file and line, and what to do next.
pub fn answer_message(id: ReviewId, request: &ReviewRequest, repo: Option<&Path>) -> String {
    let answer = request.timeline.iter().rev().find_map(|event| match &event.what {
        ReviewChange::Submitted { verdict, comment, threads, round, .. } => Some((verdict, comment, threads, round)),
        _ => None,
    });
    let Some((verdict, comment, threads, round)) = answer else { return format!("Review {id} has no answer yet") };
    let mut text = format!("Review {id}: {}", verdict.label());
    if let Some(comment) = comment.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        let _ = write!(text, "\n\n{comment}");
    }
    if let Some(round) = round {
        if !round.is_empty() {
            text.push('\n');
        }
        for comment in round {
            let Some(thread) = request.thread(comment.thread) else { continue };
            let Some(said) = thread.comments.get(comment.index) else { continue };
            let body = said.text.trim().replace('\n', "\n  ");
            let lines = if comment.index == 0 { thread.excerpt_block("  ") } else { String::new() };
            let _ = write!(text, "\n- {} (thread {}): {body}{lines}", thread.place(), thread.id);
        }
    } else {
        let started: Vec<_> = threads.iter().filter_map(|thread| request.thread(*thread)).collect();
        let body = |thread: &crate::model::CommentThread| {
            thread.comments.first().map_or_default(|comment| comment.text.trim().replace('\n', "\n  "))
        };
        for thread in started.iter().filter(|thread| thread.path.is_none()) {
            let _ = write!(text, "\n\n{} (thread {})", body(thread), thread.id);
        }
        if started.iter().any(|thread| thread.path.is_some()) {
            text.push('\n');
        }
        for thread in started.iter().filter(|thread| thread.path.is_some()) {
            let lines = thread.excerpt_block("  ");
            let _ = write!(text, "\n- {} (thread {}): {}{lines}", thread.place(), thread.id, body(thread));
        }
    }
    // A bot that asked has its own agent do the work, and learns from what it's told.
    let by_bot = request
        .timeline
        .iter()
        .rev()
        .find(|event| matches!(event.what, ReviewChange::Requested { .. } | ReviewChange::Updated { .. }))
        .is_some_and(|event| matches!(event.by, Actor::Bot { .. }));
    if by_bot {
        let _ = write!(text, "\n\n{BOT_LEARNS}");
    }
    if verdict.merges()
        && request.merged.is_none()
        && let Some((branch, base)) = request.merges()
    {
        // A review of a named branch merges in its repo, not wherever the agent is.
        let merge_repo = repo.filter(|_| request.pin.as_ref().is_some_and(|pin| pin.branch.is_some()));
        let hand_over = if by_bot { "Have your agent do this (thread_send):\n" } else { "" };
        let _ = write!(text, "\n\n{hand_over}{}", merge_instructions(id, branch, base, merge_repo));
    } else if !verdict.ends() && by_bot {
        let _ = write!(
            text,
            "\n\nPass it on with thread_send to its thread; when it completes again, call request_review with the \
             ticket to ask again."
        );
    } else if !verdict.ends() {
        let _ = write!(
            text,
            "\n\nWhen you make a change as asked, resolve its thread with review_comment (review \"{id}\", the thread number, resolve: true, no text). \
             Reply in one or two sentences only to explain why you took a different approach, disagree, ask a question, or say how you read an ambiguous comment. \
             Commit the changes and call request_review again with one update of a few lines, without repeating each thread."
        );
    }
    text
}

/// What a bot is told along with the answer to a review it asked for.
const BOT_LEARNS: &str = "Note in your memory anything this shows about how they want work done, then hand what \
                          needs doing to your worker.";

/// How the agent merges the approved work of review `id`: `branch` into `base`, as one commit.
pub fn merge_instructions(id: ReviewId, branch: &str, base: &str, repo: Option<&Path>) -> String {
    let in_repo = repo.map_or_else(String::new, |repo| format!("In {}: ", repo.display()));
    format!(
        "{in_repo}Squash-merge {branch} into {base} as one commit. Before running `git merge --squash {branch}` and `git commit`, \
         fast-forward {base} from its upstream if it has one. Stop if {base} \
         has diverged or its checkout is dirty. If the branch needs a rebase or the squash doesn't apply cleanly, \
         rebase onto {base} and call request_review again. Once merged, call review_answer with \
         review \"{id}\", verdict \"merged\" and the commit's id."
    )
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
    use crate::model::{
        AgentSpec, Assignee, LineComment, LineRange, Party, ReviewAnswer, ReviewRequest, ReviewSnapshot, Verdict,
    };
    use crate::permissions::Role;
    use crate::review::{NewReview, ReviewId};
    use crate::tasks::{AgentChange, NewTask};

    fn thread(id: &str) -> ThreadRef {
        ThreadRef { repo: PathBuf::from("/p"), id: id.into() }
    }

    fn new(title: &str) -> NewTask {
        let agent = Some(AgentSpec { kind: AgentKind::Claude, model: None, effort: None });
        NewTask { title: title.into(), repo: Some("/p".into()), agent, ready: true, ..NewTask::default() }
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

    fn log_of(log: &mut Vec<Entry>, applied: &Applied) {
        log.extend(applied.entries.iter().map(|(_, entry)| entry.clone()));
    }

    fn for_bot(id: &str) -> NewTask {
        NewTask { assignee: Assignee::Bot { id: id.into() }, agent: None, ..new("Work") }
    }

    fn assign(id: TaskId, bot: &str) -> Op {
        Op::Assign { id, assignee: Some(Assignee::Bot { id: bot.into() }), agent: AgentChange::Keep }
    }

    #[test]
    fn a_bot_is_told_of_a_ticket_made_for_it_by_another_but_not_by_itself() {
        let mut tasks = Tasks::default();
        let before = bot_assignments(&tasks);
        let (mut theirs, mut own) = (Vec::new(), Vec::new());
        let genie = Role::Bot { id: "genie".into() };
        let made = tasks.apply(&genie, Op::Create(for_bot("hubie")), 1).unwrap();
        log_of(&mut theirs, &made);
        let mine = tasks.apply(&genie, Op::Create(for_bot("genie")), 2).unwrap();
        log_of(&mut own, &mine);
        let (theirs_id, own_id) = (made.created.unwrap(), mine.created.unwrap());
        let now = bot_assignments(&tasks);
        let told = new_bot_assignments(&before, &now, |id| if id == own_id { own.clone() } else { theirs.clone() });
        assert_eq!(told, [(theirs_id, "hubie".to_owned(), Actor::Bot { id: "genie".into() })]);
        // Nothing changed since: nothing is new.
        let unchanged = new_bot_assignments(&now, &bot_assignments(&tasks), |_| theirs.clone());
        assert_eq!(unchanged.len(), 0);
    }

    #[test]
    fn a_bot_is_told_of_a_ticket_reassigned_to_it_by_someone_else_but_not_by_itself() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Work")), 1).unwrap().created.unwrap();
        let mut log = Vec::new();
        let before = bot_assignments(&tasks);
        let by_operator = tasks.apply(&Role::Operator, assign(id, "hubie"), 2).unwrap();
        log_of(&mut log, &by_operator);
        let after = bot_assignments(&tasks);
        let told = new_bot_assignments(&before, &after, |_| log.clone());
        assert_eq!(told, [(id, "hubie".to_owned(), Actor::Operator)]);
        // Genie takes it for itself.
        let genie = Role::Bot { id: "genie".into() };
        let by_itself = tasks.apply(&genie, assign(id, "genie"), 3).unwrap();
        log_of(&mut log, &by_itself);
        let taken = bot_assignments(&tasks);
        assert_eq!(new_bot_assignments(&after, &taken, |_| log.clone()), []);
        // Genie hands it back to Hubie: news to Hubie.
        let handed = tasks.apply(&genie, assign(id, "hubie"), 4).unwrap();
        log_of(&mut log, &handed);
        let told = new_bot_assignments(&taken, &bot_assignments(&tasks), |_| log.clone());
        assert_eq!(told, [(id, "hubie".to_owned(), Actor::Bot { id: "genie".into() })]);
    }

    #[test]
    fn a_ticket_done_or_restored_isnt_an_assignment() {
        let mut tasks = Tasks::default();
        let made = tasks.apply(&Role::Operator, Op::Create(for_bot("hubie")), 1).unwrap();
        let id = made.created.unwrap();
        assert_eq!(bot_assignments(&tasks).len(), 1);
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Cancelled, comment: None }, 2).unwrap();
        assert!(bot_assignments(&tasks).is_empty());
        let mut log = Vec::new();
        log_of(&mut log, &made);
        log.push(Entry { at: 3, actor: Actor::Operator, change: Change::Restored });
        assert_eq!(assigner(&log), None);
    }

    #[test]
    fn the_assigned_notice_names_who_assigned_it_the_ticket_its_status_and_priority() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Fix it")), 1).unwrap().created.unwrap();
        let text = assigned_notice(tasks.get(id).unwrap(), "Genie");
        assert!(text.starts_with(&format!("Genie assigned {id} (Fix it) to you. Status: ")), "{text}");
        assert!(text.ends_with(", priority: normal."), "{text}");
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
        let bot = Role::Bot { id: "planner".into() };
        let task = NewTask { watch: true, agent: None, ..new("A bug") };
        let task = tasks.apply(&bot, Op::Create(task), 1).unwrap().created.unwrap();
        let comment = Op::Comment { id: task, text: "Needs access".into() };
        let applied = tasks.apply(&Role::Operator, comment, 2).unwrap();
        assert_eq!(
            effects(&tasks, &applied),
            [Effect::BotComment {
                task,
                id: "planner".into(),
                text: "Comment on AH-1 from the operator: Needs access".into()
            }]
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
            [Effect::BotComment {
                task,
                id: "planner".into(),
                text: "Comment on AH-1 from the operator: Access granted".into()
            }]
        );
    }

    #[test]
    fn task_roles_hear_without_a_subscription() {
        let mut tasks = Tasks::default();
        let lead = Role::Agent { thread: thread("lead") };
        let operator = Role::Operator;
        let parent = started(&mut tasks, &operator, new("Parent"), "lead");
        let assignee = Assignee::Bot { id: "planner".into() };
        let watchers = vec![Party::Bot { id: "reviewer".into() }];
        let child = NewTask { assignee, watchers, parent: Some(parent), ..new("Child") };
        let child = started(&mut tasks, &operator, child, "worker");
        let comment = tasks.apply(&operator, Op::Comment { id: child, text: "Check access".into() }, 3).unwrap();
        let text = "Comment on AH-2 from the operator: Check access".to_owned();
        assert_eq!(
            effects(&tasks, &comment),
            [
                Effect::Deliver { task: child, thread: thread("worker"), text: text.clone() },
                Effect::BotComment { task: child, id: "reviewer".into(), text: text.clone() },
                Effect::BotComment { task: child, id: "planner".into(), text: text.clone() },
                Effect::Notify { task: child, to: lead.actor(), text },
            ]
        );
        let worker = Role::Agent { thread: thread("worker") };
        let complete = Op::Complete { id: child, outcome: "Checked".into() };
        let completed = tasks.apply(&worker, complete, 4).unwrap();
        let text = "AH-2 (Child) is in review: Checked".to_owned();
        assert_eq!(
            effects(&tasks, &completed),
            [
                Effect::NotifyOperator { task: child, notice: Notice::Status(Status::InReview) },
                Effect::BotStatus {
                    task: child,
                    id: "reviewer".into(),
                    from: Status::InDevelopment,
                    to: Status::InReview
                },
                Effect::BotStatus {
                    task: child,
                    id: "planner".into(),
                    from: Status::InDevelopment,
                    to: Status::InReview
                },
                Effect::Notify { task: child, to: lead.actor(), text },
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
                text: "The agent on AH-1 (Fix) stopped without completing it: I'll wait for `make check`".into()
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
        let bot = Role::Bot { id: "hubie".into() };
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
                text: "The agent on AH-1 (Index) stopped without completing it".into()
            }]
        );
        assert!(tasks.get(id).unwrap().idle);
    }

    #[test]
    fn only_a_reply_to_the_current_assignee_suppresses_its_stop_notice() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "hubie".into() };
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
        tasks.apply(&agent, review("Login fix"), 4).unwrap();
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
        let bot = Role::Bot { id: "hubie".into() };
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
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        tasks.apply(&Role::Agent { thread: thread("a") }, Op::Complete { id, outcome: "Done".into() }, 3).unwrap();
        follow(
            &mut tasks,
            &thread("a"),
            &ThreadEvent::TurnEnded { last_reply: None, more_waiting: false, background: false },
        );
        assert_eq!(tasks.get(id).unwrap().status, Status::InReview);
        assert_eq!(tasks.get(id).unwrap().outcome.as_deref(), Some("Done"));
    }

    #[test]
    fn marking_the_thread_done_finishes_its_task_and_tells_its_bot() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "planner".into() };
        let id = started(&mut tasks, &bot, new("Index"), "a");
        let effects = follow(&mut tasks, &thread("a"), &ThreadEvent::MarkedDone);
        assert_eq!(tasks.get(id).unwrap().status, Status::Done);
        assert!(effects.contains(&Effect::BotStatus {
            task: id,
            id: "planner".into(),
            from: Status::InDevelopment,
            to: Status::Done
        }));
        // Done, it no longer drives anything.
        assert_eq!(follow(&mut tasks, &thread("a"), &ThreadEvent::Running), []);
    }

    #[test]
    fn status_and_failure_notices_follow_the_assignee() {
        let creator = Role::Bot { id: "planner".into() };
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
                text: format!("AH-1 (Index) {text}"),
            };
            for status in [Status::InReview, Status::Done] {
                let mut changed = tasks.clone();
                let role = if status == Status::Done { &Role::Operator } else { &agent };
                let applied = changed.apply(role, Op::SetStatus { id, status, comment: None }, 3).unwrap();
                assert_eq!(
                    effects(&changed, &applied)
                        .into_iter()
                        .filter(|effect| matches!(effect, Effect::BotStatus { .. }))
                        .collect::<Vec<_>>(),
                    [Effect::BotStatus { task: id, id: bot.into(), from: Status::InDevelopment, to: status }]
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
        let paused = ThreadEvent::Paused { since: 1_796_144_400 };
        assert_eq!(
            follow(&mut tasks, &thread("b"), &paused),
            [Effect::NotifyPause {
                task: child,
                thread: thread("b"),
                to: Actor::Agent { thread: thread("a") },
                since: 1_796_144_400,
            }]
        );
        let event = ThreadEvent::Failed { error: "Overloaded".into() };
        let text = "AH-2 (Split) failed: Overloaded".to_owned();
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
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        let agent = Role::Agent { thread: thread("a") };
        // Only the operator, who made it and so watches it, hears.
        let told = |notice| [Effect::NotifyOperator { task: id, notice }];
        let applied = tasks.apply(&agent, Op::Comment { id, text: "Halfway".into() }, 3).unwrap();
        assert_eq!(effects_of(&tasks, &applied), told(Notice::Comment));
        let applied = tasks.apply(&agent, Op::Complete { id, outcome: "Fixed".into() }, 4).unwrap();
        assert_eq!(effects_of(&tasks, &applied), told(Notice::Status(Status::InReview)));
    }

    #[test]
    fn the_operators_comments_reach_the_agents_on_the_task_and_agents_comments_reach_no_agent() {
        let mut tasks = Tasks::default();
        let lead = Role::Agent { thread: thread("lead") };
        let id = tasks.apply(&lead, Op::Create(NewTask { watch: true, ..new("Fix") }), 1).unwrap().created.unwrap();
        tasks.apply(&Role::App, Op::Start { id, thread: thread("a") }, 2).unwrap();
        let applied = tasks.apply(&Role::Operator, Op::Comment { id, text: "Use the new API".into() }, 3).unwrap();
        let text = "Comment on AH-1 from the operator: Use the new API".to_owned();
        assert_eq!(
            effects_of(&tasks, &applied),
            [
                Effect::Deliver { task: id, thread: thread("a"), text: text.clone() },
                Effect::Notify { task: id, to: Actor::Agent { thread: thread("lead") }, text }
            ]
        );
        // The thread watching, the agent on it, a bot: none hears another agent's
        // comment. The operator, who watches the work they're given, does.
        for role in [lead, Role::Agent { thread: thread("a") }, Role::Bot { id: "planner".into() }] {
            let applied = tasks.apply(&role, Op::Comment { id, text: "For the operator".into() }, 4);
            if let Ok(applied) = applied {
                assert_eq!(
                    effects_of(&tasks, &applied),
                    [Effect::NotifyOperator { task: id, notice: Notice::Comment }]
                );
            }
        }
    }

    #[test]
    fn watchers_hear_status_changes_and_others_comments() {
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        let hubie = Party::Bot { id: "hubie".into() };
        tasks.apply(&Role::Operator, Op::SetWatcher { id, party: hubie, watch: true }, 3).unwrap();
        let to_hubie = |text: &str| Effect::BotComment { task: id, id: "hubie".into(), text: text.into() };
        // The agent's comment reaches both watchers: the operator and the bot.
        let agent = Role::Agent { thread: thread("a") };
        let applied = tasks.apply(&agent, Op::Comment { id, text: "Halfway".into() }, 4).unwrap();
        let effects = effects_of(&tasks, &applied);
        assert!(effects.contains(&Effect::NotifyOperator { task: id, notice: Notice::Comment }));
        assert!(effects.contains(&to_hubie("Comment on AH-1 from the agent of thread a: Halfway")), "{effects:?}");
        // The bot's own comment doesn't come back to it, and reaches the operator.
        let bot = Role::Bot { id: "hubie".into() };
        let applied = tasks.apply(&bot, Op::Comment { id, text: "Noted".into() }, 5).unwrap();
        assert_eq!(effects_of(&tasks, &applied), [Effect::NotifyOperator { task: id, notice: Notice::Comment }]);
        // A status change reaches both.
        let applied = tasks.apply(&agent, Op::Complete { id, outcome: "Fixed".into() }, 6).unwrap();
        let effects = effects_of(&tasks, &applied);
        assert!(effects.contains(&Effect::NotifyOperator { task: id, notice: Notice::Status(Status::InReview) }));
        assert!(
            effects.contains(&Effect::BotStatus {
                task: id,
                id: "hubie".into(),
                from: Status::InDevelopment,
                to: Status::InReview
            }),
            "{effects:?}"
        );
    }

    #[test]
    fn the_operators_comment_on_a_ticket_in_review_reaches_its_agent_which_answers_there() {
        let mut tasks = Tasks::default();
        let id = started(&mut tasks, &Role::Operator, new("Fix"), "a");
        let agent = Role::Agent { thread: thread("a") };
        tasks.apply(&agent, Op::Complete { id, outcome: "Fixed".into() }, 3).unwrap();
        assert_eq!(tasks.get(id).unwrap().status, Status::InReview);
        let applied = tasks.apply(&Role::Operator, Op::Comment { id, text: "Why this way?".into() }, 4).unwrap();
        let text = "Comment on AH-1 from the operator: Why this way?\n\nAH-1 is in review: answer in its comments with \
                    task_comment. If they ask for more, do it and call task_complete again; otherwise it stays in \
                    review until someone moves it on.";
        let answer = Effect::AnswerComment { task: id, thread: thread("a"), text: text.into() };
        assert_eq!(effects_of(&tasks, &applied), [answer]);
        // Its agent answering leaves it in review, waiting on the operator, and doesn't stall it.
        assert_eq!(follow(&mut tasks, &thread("a"), &ThreadEvent::Corresponding), []);
        assert_eq!(follow(&mut tasks, &thread("a"), &ended("Answered in the comments", false, false)), []);
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.idle), (Status::InReview, false));
        assert!(tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == id));
        // More work completes it again: still in review, with the new outcome.
        tasks.apply(&agent, Op::Complete { id, outcome: "Fixed, the other way".into() }, 5).unwrap();
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.outcome.as_deref()), (Status::InReview, Some("Fixed, the other way")));
    }

    #[test]
    fn finishing_a_task_starts_nothing_that_waited_for_it() {
        let mut tasks = Tasks::default();
        let bot = Role::Bot { id: "planner".into() };
        let first = started(&mut tasks, &bot, new("Schema"), "a");
        let next = NewTask { blocked_by: vec![first], ..new("Migration") };
        let next = tasks.apply(&bot, Op::Create(next), 3).unwrap().created.unwrap();
        let applied =
            tasks.apply(&Role::Agent { thread: thread("a") }, Op::Complete { id: first, outcome: "Ok".into() }, 4);
        let effects = effects_of(&tasks, &applied.unwrap());
        assert!(!effects.iter().any(|effect| matches!(effect, Effect::Start(_))));
        assert_eq!(tasks.get(next).unwrap().status, Status::ToDo);
        // Its work waits on the bot, which hears, and moves the next one on itself.
        assert_eq!(tasks.get(first).unwrap().status, Status::InReview);
        assert!(effects.contains(&Effect::BotStatus {
            task: first,
            id: "planner".into(),
            from: Status::InDevelopment,
            to: Status::InReview
        }));
        let develop = Op::SetStatus { id: next, status: Status::InDevelopment, comment: None };
        assert_eq!(effects_of(&tasks, &tasks.clone().apply(&bot, develop, 5).unwrap()), [Effect::Start(next)]);
    }

    #[test]
    fn moving_a_task_into_development_starts_its_agent_unless_it_is_already_on_it() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Fix")), 1).unwrap().created.unwrap();
        let blocker = tasks.apply(&Role::Operator, Op::Create(new("Dependency")), 1).unwrap().created.unwrap();
        tasks.apply(&Role::Operator, Op::Block { id, by: blocker }, 1).unwrap();
        assert_eq!(tasks.open_blockers(id), [blocker]);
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
        tasks.apply(&agent, Op::SetStatus { id, status: Status::ToDo, comment: None }, 6).unwrap();
        assert_eq!(tasks.apply(&agent, develop, 7).unwrap().start, []);
        // A ticket without an agent still starts, whether it has a party or not.
        for assignee in [Assignee::Unassigned, Assignee::operator()] {
            let mine = NewTask { agent: None, assignee, ..new("Decide") };
            let mine = tasks.apply(&Role::Operator, Op::Create(mine), 8).unwrap().created.unwrap();
            let develop = Op::SetStatus { id: mine, status: Status::InDevelopment, comment: None };
            let applied = tasks.apply(&Role::Operator, develop, 9).unwrap();
            assert_eq!(effects_of(&tasks, &applied), [Effect::Start(mine)]);
        }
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
        let text = task_message(&tasks, id, &files, &[]).unwrap();
        assert!(
            text.starts_with("Task AH-3: Search UI\n\nWire the query to the box.\n\nIt's part of AH-1: Ship search.")
        );
        assert!(text.contains("- AH-2 Schema: Added the index"));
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
        let text = task_message(&tasks, id, &files, &[]).unwrap();
        assert!(text.contains(&format!("It breaks here:\n![shot.png](<{path}>)")), "{text}");
        assert!(text.contains(&format!("Files attached to it:\n- shot.png (image/png, 2.0 KB): {path}")), "{text}");
        // Kept as added by the task's creator, when it was made.
        assert_eq!(tasks.get(id).unwrap().files[0].added_by, Actor::Operator);
        assert_eq!(tasks.get(id).unwrap().files[0].added, 3);
    }

    #[test]
    fn the_task_message_gives_its_comments_after_its_plan_without_the_automatic_entries() {
        let mut tasks = Tasks::default();
        let with_plan = NewTask { purpose: "Make it fast.".into(), plan: Some("1. Profile".into()), ..new("Speed") };
        let mut history: Vec<Entry> = Vec::new();
        let mut apply = |tasks: &mut Tasks, role: &Role, op: Op, at: i64| {
            let applied = tasks.apply(role, op, at).unwrap();
            history.extend(applied.entries.iter().map(|(_, entry)| entry.clone()));
            applied
        };
        let id = apply(&mut tasks, &Role::Operator, Op::Create(with_plan), 1).created.unwrap();
        apply(&mut tasks, &Role::Operator, Op::Comment { id, text: "Do AH-9 too".into() }, 2);
        apply(&mut tasks, &Role::Operator, Op::SetStatus { id, status: Status::ToDo, comment: None }, 3);
        let bot = Role::Bot { id: "hubie".into() };
        apply(&mut tasks, &bot, Op::Comment { id, text: "Measure first".into() }, 4);
        let text = task_message(&tasks, id, &FileStore::new("/data/tasks"), &history).unwrap();
        let (plan, comments) = text.split_once("## Comments").expect(&text);
        assert!(plan.contains("Make it fast.") && plan.contains("## Approved plan\n\n1. Profile"), "{text}");
        let operator = comments.find("\n\nThe operator, ").expect(&text);
        let hubie = comments.find("\n\nThe bot hubie, ").expect(&text);
        assert!(operator < hubie, "oldest first: {text}");
        assert!(comments.contains(":\nDo AH-9 too\n\n") && comments.contains(":\nMeasure first\n\n"), "{text}");
        assert!(!comments.contains("To do") && !comments.contains("left out"), "{text}");
        assert!(text.ends_with("call task_complete with a short summary of the outcome."));
    }

    #[test]
    fn the_task_message_gives_the_newest_comments_that_fit_and_counts_the_rest() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Long")), 1).unwrap().created.unwrap();
        let comment = |at: i64, text: String| Entry {
            at,
            actor: Actor::Operator,
            change: Change::Comment { remote: None, text, for_operator: false },
        };
        let history: Vec<Entry> = (0..10).map(|n| comment(n, format!("Note {n}: {}", "x".repeat(900)))).collect();
        let text = task_message(&tasks, id, &FileStore::new("/data/tasks"), &history).unwrap();
        assert!(text.contains("(6 older comments left out: read them with task_get AH-1.)"), "{text}");
        assert!(!text.contains("Note 5:") && text.contains("Note 6:") && text.contains("Note 9:"), "{text}");
        // One too long on its own is cut, and says so.
        let history = [comment(1, "é".repeat(5_000))];
        let text = task_message(&tasks, id, &FileStore::new("/data/tasks"), &history).unwrap();
        assert!(text.contains("… (cut short: task_get has the rest)"), "{text}");
        assert!(!text.contains("left out"), "{text}");
    }

    #[test]
    fn the_comments_of_the_bot_a_ticket_is_for_reach_its_worker() {
        let mut tasks = Tasks::default();
        let planner = Role::Bot { id: "planner".into() };
        let task = NewTask { assignee: Assignee::Bot { id: "planner".into() }, ..new("Ship") };
        let id = tasks.apply(&planner, Op::Create(task), 1).unwrap().created.unwrap();
        tasks.apply(&planner, Op::Start { id, thread: thread("w") }, 2).unwrap();
        let applied = tasks.apply(&planner, Op::Comment { id, text: "Use the new API".into() }, 3).unwrap();
        let text = "Comment on AH-1 from the bot planner: Use the new API".to_owned();
        assert!(
            effects_of(&tasks, &applied).contains(&Effect::Deliver { task: id, thread: thread("w"), text }),
            "{:?}",
            effects_of(&tasks, &applied)
        );
        // Another bot's doesn't.
        let hubie = Role::Bot { id: "hubie".into() };
        let applied = tasks.apply(&hubie, Op::Comment { id, text: "Hello".into() }, 4).unwrap();
        let effects = effects_of(&tasks, &applied);
        assert!(!effects.iter().any(|effect| matches!(effect, Effect::Deliver { .. })), "{effects:?}");
    }

    fn review(title: &str) -> Op {
        let request = ReviewRequest { summary: "See the diff".into(), ..ReviewRequest::default() };
        let review = NewReview { title: title.into(), request, ..NewReview::default() };
        Op::RequestReview { review, texts: crate::review_threads::Texts::default() }
    }

    /// A review of work on the branch `fix`, left from `main`.
    fn review_of_branch(title: &str) -> Op {
        let snapshot = ReviewSnapshot {
            base: "b0".into(),
            head: "h1".into(),
            branch: Some("fix".into()),
            base_branch: Some("main".into()),
            ..ReviewSnapshot::default()
        };
        let mut op = review(title);
        let Op::RequestReview { review, .. } = &mut op else { unreachable!() };
        review.request.snapshot = Some(snapshot);
        op
    }

    fn comment(path: &str, line: Option<u32>, text: &str) -> LineComment {
        let (path, text) = (path.into(), text.into());
        LineComment { path, line, end_line: None, old_side: false, start_old_side: None, text, code: None, from: None }
    }

    fn approval() -> ReviewAnswer {
        ReviewAnswer { verdict: Verdict::Approved, comment: None, line_comments: vec![], replies: Vec::new() }
    }

    #[test]
    fn a_review_waits_on_the_operator_and_its_answer_goes_to_the_agent() {
        let mut tasks = Tasks::default();
        let work = started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let applied = tasks.apply(&agent, review("Login fix"), 3).unwrap();
        let id = applied.review.unwrap();
        assert_eq!(id, ReviewId(1));
        // The agent hears nothing of its own request; its task waits for the
        // answer, which the operator, watching it, hears.
        assert_eq!(
            effects_of(&tasks, &applied),
            [Effect::NotifyOperator { task: work, notice: Notice::Status(Status::InReview) }]
        );
        assert_eq!(tasks.review(id).unwrap().ticket(), Some(work));
        assert_eq!(tasks.get(work).unwrap().status, Status::InReview);
        assert_eq!(tasks.requester(id), Some(thread("a")));
        // What waits on the operator is the work, its review requested; the review is reached through it.
        let waiting = |tasks: &Tasks| tasks.waiting_on_operator(|_| false).iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(waiting(&tasks), [work]);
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
                // On removed lines and the one added for them, it comes with them.
                LineComment::on(
                    "src/user.rs".into(),
                    Some(LineRange::new(true, 45, false, 894)),
                    "Why one?".into(),
                    Some("-let a = 1;\n-let b = 2;\n+let ab = (1, 2);".into()),
                ),
            ],
            replies: Vec::new(),
        };
        let applied = tasks.apply(&Role::Operator, Op::Answer { id, answer }, 4).unwrap();
        let text = "Review CR-1: changes requested\n\nClose, but not yet.\n\n\
                    - src/login.rs:42 (thread 1): Check for None\n- README.md (thread 2): Say how\n\
                    - src/user.rs:L45–R894 (thread 3): Why one?\n  ```diff\n  -let a = 1;\n  -let b = 2;\n  \
                    +let ab = (1, 2);\n  ```\n\n\
                    When you make a change as asked, resolve its thread with review_comment (review \"CR-1\", the thread number, resolve: true, no text). \
                    Reply in one or two sentences only to explain why you took a different approach, disagree, ask a question, or say how you read an ambiguous comment. \
                    Commit the changes and call request_review again with one update of a few lines, without repeating each thread.";
        assert!(
            effects_of(&tasks, &applied).contains(&Effect::ReviewRound {
                review: id,
                thread: thread("a"),
                text: text.into()
            }),
            "{:?}",
            effects_of(&tasks, &applied)
        );
        // The review stays open, waiting on its author, and its ticket is back
        // in development: nothing waits on the operator.
        assert!(tasks.review(id).unwrap().is_open());
        assert_eq!(tasks.get(work).unwrap().status, Status::InDevelopment);
        assert_eq!(waiting(&tasks), []);
        follow(&mut tasks, &thread("a"), &ThreadEvent::Running);
        assert_eq!(tasks.get(work).unwrap().status, Status::InDevelopment);
        tasks.apply(&agent, review("Login fix"), 5).unwrap();
        let applied = tasks.apply(&Role::Operator, Op::Answer { id, answer: approval() }, 6).unwrap();
        assert!(effects_of(&tasks, &applied).contains(&Effect::ReviewRound {
            review: id,
            thread: thread("a"),
            text: "Review CR-1: approved".into()
        }));
    }

    #[test]
    fn asking_again_updates_the_review_and_replies_reach_the_other_side() {
        let mut tasks = Tasks::default();
        let work = started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let id = tasks.apply(&agent, review("Login fix"), 3).unwrap().review.unwrap();
        let answer = ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: None,
            line_comments: vec![comment("src/login.rs", Some(42), "Check for None")],
            replies: Vec::new(),
        };
        tasks.apply(&Role::Operator, Op::Answer { id, answer }, 4).unwrap();

        // The agent's reply is told to the reviewer; resolving wakes nobody.
        let reply = |text: &str, resolve| Op::ReviewComment {
            id,
            thread: Some(1),
            text: Some(text.into()),
            resolve,
            path: None,
            lines: None,
            code: None,
        };
        let applied = tasks.apply(&agent, reply("It can't be None here", None), 5).unwrap();
        assert_eq!(
            effects_of(&tasks, &applied),
            [Effect::ReviewNotify { review: id, to: Actor::Operator, text: "The agent replied".into() }]
        );
        // The operator's goes to the agent.
        let applied = tasks.apply(&Role::Operator, reply("It can, after logout", None), 6).unwrap();
        assert_eq!(
            effects_of(&tasks, &applied),
            [Effect::ReviewDeliver {
                review: id,
                thread: thread("a"),
                text: "The operator said in thread 1 of review CR-1 (src/login.rs:42): It can, after logout\n\n\
                       Reply there, or resolve it, with review_comment."
                    .into()
            }]
        );
        let resolve = Op::ReviewComment {
            id,
            thread: Some(1),
            text: None,
            resolve: Some(true),
            path: None,
            lines: None,
            code: None,
        };
        assert_eq!(effects_of(&tasks, &tasks.clone().apply(&agent, resolve, 7).unwrap()), []);

        // Asking again is the same review; the operator finds it waiting on them again.
        let mut again = review("Login fix, again");
        let Op::RequestReview { review: new, .. } = &mut again else { unreachable!() };
        new.request.summary = "Checked for None".into();
        let applied = tasks.apply(&agent, again, 8).unwrap();
        assert_eq!((applied.review, applied.review_opened), (Some(id), false));
        assert!(!effects_of(&tasks, &applied).iter().any(|effect| matches!(effect, Effect::ReviewNotify { .. })));
        assert_eq!(tasks.waiting_on_operator(|_| false).iter().map(|t| t.id).collect::<Vec<_>>(), [work]);
    }

    #[test]
    fn a_comment_on_a_reviews_conversation_reaches_everyone_it_concerns_but_its_writer() {
        let mut tasks = Tasks::default();
        // The operator's ticket, watched by a bot too; its agent asks for the review.
        let work = started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let hubie = Party::Bot { id: "hubie".into() };
        tasks.apply(&Role::Operator, Op::SetWatcher { id: work, party: hubie, watch: true }, 2).unwrap();
        let agent = Role::Agent { thread: thread("a") };
        let id = tasks.apply(&agent, review("Login fix"), 3).unwrap().review.unwrap();
        let comment = |text: &str| Op::ReviewComment {
            id,
            thread: None,
            text: Some(text.into()),
            resolve: None,
            path: None,
            lines: None,
            code: None,
        };
        let to_hubie =
            |text: &str| Effect::ReviewNotify { review: id, to: Actor::Bot { id: "hubie".into() }, text: text.into() };

        // The operator's reaches the thread that asked, as a message as answers do, and the watching bot.
        let applied = tasks.apply(&Role::Operator, comment("Why a new table?"), 4).unwrap();
        assert_eq!(
            effects_of(&tasks, &applied),
            [
                Effect::ReviewDeliverQuiet {
                    review: id,
                    thread: thread("a"),
                    text: "The operator commented on review CR-1 (Login fix): Why a new table?\n\n\
                           Answer with review_comment, naming no thread, if it needs an answer."
                        .into()
                },
                to_hubie("The operator commented on review CR-1 (Login fix): Why a new table?"),
            ]
        );
        // The agent's reaches the operator, its reviewer, as a notification, and the bot; not itself.
        let applied = tasks.apply(&agent, comment("The old one is shared"), 5).unwrap();
        assert_eq!(
            effects_of(&tasks, &applied),
            [
                Effect::ReviewNotify { review: id, to: Actor::Operator, text: "New comment".into() },
                to_hubie("The agent of thread a commented on review CR-1 (Login fix): The old one is shared"),
            ]
        );
        // A bot's reaches the author and the operator, not the bot.
        let bot = Role::Bot { id: "hubie".into() };
        let applied = tasks.apply(&bot, comment("Agreed"), 6).unwrap();
        let effects = effects_of(&tasks, &applied);
        assert!(
            matches!(&effects[..], [
                Effect::ReviewBatch { thread: to, .. },
                Effect::ReviewNotify { to: Actor::Operator, .. },
            ] if *to == thread("a")),
            "{effects:?}"
        );
    }

    #[test]
    fn a_bot_reviewer_hears_that_the_review_is_ready_and_was_updated() {
        let mut tasks = Tasks::default();
        // The reviewer bot's ticket, whose work another bot asks about: it waits on the reviewer.
        let for_bot = NewTask { assignee: Assignee::Bot { id: "reviewer".into() }, ..new("Fix login") };
        let work = started(&mut tasks, &Role::Operator, for_bot, "a");
        let agent = Role::Bot { id: "planner".into() };
        let for_ticket = |title| {
            let mut op = review(title);
            let Op::RequestReview { review, .. } = &mut op else { unreachable!() };
            review.ticket = Some(work);
            op
        };
        let applied = tasks.apply(&agent, for_ticket("Login fix"), 3).unwrap();
        let id = applied.review.unwrap();
        assert!(effects_of(&tasks, &applied).contains(&Effect::ReviewNotify {
            review: id,
            to: Actor::Bot { id: "reviewer".into() },
            text: "Review CR-1 (Login fix) is ready for you. Use review_get to read it.".into()
        }));
        let bot = Role::Bot { id: "reviewer".into() };
        let changes =
            ReviewAnswer { verdict: Verdict::ChangesRequested, comment: Some("Test it".into()), ..approval() };
        tasks.apply(&bot, Op::Answer { id, answer: changes }, 4).unwrap();
        let mut again = for_ticket("Login fix");
        let Op::RequestReview { review: new, .. } = &mut again else { unreachable!() };
        new.request.summary = "Tested".into();
        let applied = tasks.apply(&agent, again, 5).unwrap();
        assert!(effects_of(&tasks, &applied).contains(&Effect::ReviewNotify {
            review: id,
            to: Actor::Bot { id: "reviewer".into() },
            text: "Review CR-1 (Login fix) was updated: Tested".into()
        }));
        // A bot asked to review it too hears so, with what it was told.
        let add = Op::AddReviewer { id, party: Party::Bot { id: "second".into() }, note: Some("Check the SQL".into()) };
        let applied = tasks.apply(&Role::Operator, add, 6).unwrap();
        assert_eq!(
            effects_of(&tasks, &applied),
            [Effect::ReviewNotify {
                review: id,
                to: Actor::Bot { id: "second".into() },
                text: "The operator asked you to review CR-1 (Login fix) too: Check the SQL\n\nUse review_get to \
                       read it."
                    .into()
            }]
        );
    }

    /// Whether any of `effects` reaches `thread`.
    fn reaches(effects: &[Effect], thread: &ThreadRef) -> bool {
        effects.iter().any(|effect| match effect {
            Effect::ReviewDeliver { thread: to, .. }
            | Effect::ReviewDeliverQuiet { thread: to, .. }
            | Effect::ReviewRound { thread: to, .. }
            | Effect::ReviewBatch { thread: to, .. }
            | Effect::ReviewNotify { to: Actor::Agent { thread: to }, .. } => to == thread,
            _ => false,
        })
    }

    #[test]
    fn a_bots_worker_completes_and_the_bot_hears_the_operators_answers_as_the_requester() {
        let mut tasks = Tasks::default();
        let for_bot = NewTask { assignee: Assignee::Bot { id: "hubie".into() }, ..new("Fix login") };
        let work = started(&mut tasks, &Role::Operator, for_bot, "worker");
        let worker = Role::Agent { thread: thread("worker") };
        // The worker has no request_review: it completes, and the bot opens the review.
        let refused = tasks.apply(&worker, review("Login fix"), 3);
        let Err(crate::Refused::NotAllowed(said)) = refused else { panic!("{refused:?}") };
        assert_eq!(said, "You work for hubie: finish with task_complete; hubie opens the review.");
        tasks.apply(&worker, Op::Complete { id: work, outcome: "On the branch fix".into() }, 4).unwrap();
        assert_eq!(tasks.get(work).unwrap().status, Status::InReview);

        let bot = Role::Bot { id: "hubie".into() };
        let as_bot = |mut op: Op| {
            let Op::RequestReview { review, .. } = &mut op else { unreachable!() };
            review.ticket = Some(work);
            review.thread = Some(thread("hubie"));
            op
        };
        let id = tasks.apply(&bot, as_bot(review_of_branch("Login fix")), 5).unwrap().review.unwrap();
        // It waits on the operator, and the bot is who asked: it hears the answers.
        assert!(tasks.review(id).unwrap().awaits_operator());
        assert_eq!(tasks.requester(id), Some(thread("hubie")));

        // A line comment, a reply and a comment on the conversation reach the bot, not the worker.
        let comment = |thread: Option<u64>, text: &str, path: Option<&str>| Op::ReviewComment {
            id,
            thread,
            text: Some(text.into()),
            resolve: None,
            path: path.map(Into::into),
            lines: path.map(|_| LineRange::new(false, 3, false, 3)),
            code: None,
        };
        let operator = &Role::Operator;
        let applied = tasks.apply(operator, comment(None, "Name it better", Some("a.rs")), 6).unwrap();
        let effects = effects_of(&tasks, &applied);
        assert!(reaches(&effects, &thread("hubie")) && !reaches(&effects, &thread("worker")), "{effects:?}");
        let applied = tasks.apply(operator, comment(Some(1), "Still unclear", None), 7).unwrap();
        let effects = effects_of(&tasks, &applied);
        assert!(reaches(&effects, &thread("hubie")) && !reaches(&effects, &thread("worker")), "{effects:?}");
        let applied = tasks.apply(operator, comment(None, "Overall fine", None), 8).unwrap();
        let effects = effects_of(&tasks, &applied);
        assert!(reaches(&effects, &thread("hubie")) && !reaches(&effects, &thread("worker")), "{effects:?}");

        // Requesting changes goes to the bot with what to do with it; the ticket goes back to development.
        let answer = ReviewAnswer { verdict: Verdict::ChangesRequested, comment: Some("Nearly".into()), ..approval() };
        let applied = tasks.apply(operator, Op::Answer { id, answer }, 9).unwrap();
        let effects = effects_of(&tasks, &applied);
        assert!(reaches(&effects, &thread("hubie")) && !reaches(&effects, &thread("worker")), "{effects:?}");
        let text = effects.iter().find_map(|effect| match effect {
            Effect::ReviewRound { text, .. } => Some(text.clone()),
            _ => None,
        });
        let text = text.unwrap();
        assert!(text.contains("Review CR-1: changes requested") && text.contains("Nearly"), "{text}");
        assert!(text.contains("Note in your memory anything this shows about how they want work done"), "{text}");
        assert!(text.contains("thread_send") && !text.contains("resolve its thread"), "{text}");
        assert_eq!(tasks.get(work).unwrap().status, Status::InDevelopment);

        // The worker completes again, and whoever asks again hears the answers: the same review.
        tasks.apply(&worker, Op::Complete { id: work, outcome: "Renamed".into() }, 10).unwrap();
        let again = tasks.apply(&Role::Bot { id: "hubie".into() }, as_bot(review("Login fix")), 11).unwrap();
        assert_eq!(again.review, Some(id));
        assert!(!again.review_opened);
        assert!(tasks.review(id).unwrap().awaits_operator());
    }

    #[test]
    fn an_update_by_another_thread_makes_it_the_requester() {
        let mut tasks = Tasks::default();
        let work = started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let id = tasks.apply(&agent, review("Login fix"), 3).unwrap().review.unwrap();
        assert_eq!(tasks.requester(id), Some(thread("a")));
        let mut again = review("Login fix");
        let Op::RequestReview { review: new, .. } = &mut again else { unreachable!() };
        new.ticket = Some(work);
        new.thread = Some(thread("b"));
        tasks.apply(&Role::Bot { id: "hubie".into() }, again, 4).unwrap();
        assert_eq!(tasks.requester(id), Some(thread("b")));
    }

    #[test]
    fn merge_instructions_name_the_repo_of_a_review_of_a_named_branch() {
        let id = ReviewId(1);
        let plain = merge_instructions(id, "polish", "main", None);
        assert!(plain.starts_with("Squash-merge polish into main as one commit"), "{plain}");
        let named = merge_instructions(id, "polish", "main", Some(Path::new("/work/wg")));
        assert!(named.starts_with("In /work/wg: Squash-merge polish into main as one commit"), "{named}");
    }

    #[test]
    fn approving_work_on_a_branch_asks_its_agent_to_squash_merge_it() {
        let mut tasks = Tasks::default();
        let work = started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let id = tasks.apply(&agent, review_of_branch("Login fix"), 3).unwrap().review.unwrap();
        let applied = tasks.apply(&Role::Operator, Op::Answer { id, answer: approval() }, 4).unwrap();
        let [Effect::ReviewRound { thread: to, text, .. }] = &effects_of(&tasks, &applied)[..] else {
            panic!("the agent is told: {:?}", effects_of(&tasks, &applied))
        };
        assert_eq!(*to, thread("a"));
        assert!(text.starts_with("Review CR-1: approved\n\nSquash-merge fix into main as one commit"), "{text}");
        assert!(text.contains("verdict \"merged\""), "{text}");
        // Approved, the work isn't done before it's merged.
        assert_eq!(tasks.get(work).unwrap().status, Status::InReview);
        let merged = Op::ReviewMerged { id, commit: "abc1234def".into(), subject: "Fix the login".into() };
        let applied = tasks.apply(&agent, merged, 5).unwrap();
        assert_eq!(tasks.get(work).unwrap().status, Status::Done);
        // The operator, who made it, hears.
        assert_eq!(
            effects_of(&tasks, &applied),
            [Effect::NotifyOperator { task: work, notice: Notice::Status(Status::Done) }]
        );
    }

    #[test]
    fn an_agent_that_records_the_answer_isnt_told_it_again() {
        let mut tasks = Tasks::default();
        started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let id = tasks.apply(&agent, review("Login fix"), 3).unwrap().review.unwrap();
        let answer = ReviewAnswer { comment: Some("\"Ok, ship it\"".into()), ..approval() };
        let applied = tasks.apply(&agent, Op::Answer { id, answer: answer.clone() }, 4).unwrap();
        assert!(!effects_of(&tasks, &applied).iter().any(|effect| matches!(effect, Effect::ReviewRound { .. })));
        // Another thread recording it tells the one that asked.
        let mut tasks = Tasks::default();
        started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let id = tasks.apply(&agent, review("Login fix"), 3).unwrap().review.unwrap();
        let other = Role::Agent { thread: thread("chat") };
        let applied = tasks.apply(&other, Op::Answer { id, answer }, 4).unwrap();
        assert!(
            effects_of(&tasks, &applied)
                .iter()
                .any(|effect| matches!(effect, Effect::ReviewRound { thread: to, .. } if *to == thread("a")))
        );
    }

    #[test]
    fn the_requester_hears_when_its_review_is_cancelled() {
        let mut tasks = Tasks::default();
        let work = started(&mut tasks, &Role::Operator, new("Fix login"), "a");
        let agent = Role::Agent { thread: thread("a") };
        let id = tasks.apply(&agent, review("Login fix"), 3).unwrap().review.unwrap();
        let cancel = Op::SetStatus { id: work, status: Status::Cancelled, comment: None };
        let applied = tasks.apply(&Role::Operator, cancel, 4).unwrap();
        assert!(effects_of(&tasks, &applied).contains(&Effect::ReviewNotify {
            review: id,
            to: Actor::Agent { thread: thread("a") },
            text: "Review CR-1 (Login fix) was cancelled".into()
        }));
    }

    #[test]
    fn blocking_on_a_bot_asks_it_and_its_answer_goes_to_the_worker_and_the_owner() {
        let mut tasks = Tasks::default();
        let planner = Role::Bot { id: "planner".into() };
        let task = NewTask { assignee: Assignee::Bot { id: "planner".into() }, ..new("Ship") };
        let id = tasks.apply(&planner, Op::Create(task), 1).unwrap().created.unwrap();
        let worker = thread("w");
        tasks.apply(&planner, Op::Start { id, thread: worker.clone() }, 2).unwrap();
        let hubie = Party::Bot { id: "hubie".into() };
        let ask = format!("{} which key?", crate::mentions::link(&hubie, "Hubie"));
        let agent = Role::Agent { thread: worker.clone() };
        let applied =
            tasks.apply(&agent, Op::SetStatus { id, status: Status::Blocked, comment: Some(ask) }, 3).unwrap();
        let effects = effects_of(&tasks, &applied);
        let asked = effects.iter().find_map(|effect| match effect {
            Effect::BotComment { id: bot, text, .. } if bot == "hubie" => Some(text.clone()),
            _ => None,
        });
        let asked = asked.expect("Hubie is asked");
        assert!(
            asked.starts_with("AH-1 (Ship) is blocked waiting on you. The agent of thread w asked: @hubie which key?"),
            "{asked}"
        );
        assert!(asked.contains("its owner hears your answer and moves it on, or move it back yourself"), "{asked}");
        // The assignee hears of the move; Hubie only through the question.
        let moved: Vec<&str> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::BotStatus { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert!(!moved.contains(&"hubie"), "{effects:?}");
        // Its agent going on meanwhile leaves it blocked, and its turn ending doesn't stall it.
        assert_eq!(follow(&mut tasks, &worker, &ThreadEvent::Running), []);
        let ended = ThreadEvent::TurnEnded { last_reply: None, more_waiting: false, background: false };
        assert_eq!(follow(&mut tasks, &worker, &ended), []);
        assert_eq!(tasks.get(id).unwrap().status, Status::Blocked);

        let answer = Op::Comment { id, text: "The staging key".into() };
        let applied = tasks.apply(&Role::Bot { id: "hubie".into() }, answer, 4).unwrap();
        // It stays blocked, answered, for its owner to move on.
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.answered(), task.waiting_on()), (Status::Blocked, &[hubie][..], &[][..]));
        assert_eq!(task.unblocks_to, Some(Status::InDevelopment));
        let effects = effects_of(&tasks, &applied);
        assert!(!effects.iter().any(|effect| matches!(effect, Effect::BotStatus { .. })), "{effects:?}");
        assert!(
            effects.contains(&Effect::Deliver {
                task: id,
                thread: worker.clone(),
                text: "The bot hubie answered on AH-1 (Ship), which is blocked waiting on them: The staging key\n\n\
                   AH-1 stays blocked until you move it: when you can go on, move it back to in development with \
                   task_update and go on with it; if you need more, ask again in a comment that mentions them."
                    .into(),
            }),
            "{effects:?}"
        );
        assert!(
            effects.iter().any(|effect| matches!(effect,
            Effect::Notify { to: Actor::Bot { id }, text, .. }
                if id == "planner" && text.contains("The staging key") && text.contains("Its agent heard it too"))),
            "{effects:?}"
        );
        assert!(
            !effects.iter().any(|effect| matches!(effect, Effect::BotComment { id, .. } if id == "planner")),
            "{effects:?}"
        );
    }

    #[test]
    fn an_answer_that_moves_the_ticket_on_is_not_told_as_staying_blocked() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Pick a name")), 1).unwrap().created.unwrap();
        let hubie = Party::Bot { id: "hubie".into() };
        let ask = format!("{} which name?", crate::mentions::link(&hubie, "Hubie"));
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Blocked, comment: Some(ask) }, 2).unwrap();
        let answer = Op::SetStatus { id, status: Status::ToDo, comment: Some("Lumen".into()) };
        let applied = tasks.apply(&Role::Bot { id: "hubie".into() }, answer, 3).unwrap();
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.answered.len()), (Status::ToDo, 0));
        let effects = effects_of(&tasks, &applied);
        assert!(
            !effects.iter().any(|effect| matches!(effect, Effect::NotifyOperator { notice: Notice::Answered(_), .. })),
            "{effects:?}"
        );
        let said = format!("{effects:?}");
        assert!(!said.contains("stays blocked"), "{said}");
    }

    #[test]
    fn a_comment_asking_again_on_an_answered_ticket_waits_on_them_anew() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Pick a name")), 1).unwrap().created.unwrap();
        let hubie = Party::Bot { id: "hubie".into() };
        let ask = format!("{} which name?", crate::mentions::link(&hubie, "Hubie"));
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Blocked, comment: Some(ask) }, 2).unwrap();
        tasks.apply(&Role::Bot { id: "hubie".into() }, Op::Comment { id, text: "Lumen".into() }, 3).unwrap();
        assert_eq!(tasks.get(id).unwrap().answered(), &[hubie.clone()][..]);
        // A plain comment that mentions no one leaves it answered.
        tasks.apply(&Role::Operator, Op::Comment { id, text: "Thanks".into() }, 4).unwrap();
        assert_eq!(tasks.get(id).unwrap().answered(), &[hubie.clone()][..]);
        let again = format!("{} and a short one?", crate::mentions::link(&hubie, "Hubie"));
        tasks.apply(&Role::Operator, Op::Comment { id, text: again }, 5).unwrap();
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.answered(), task.waiting_on()), (Status::Blocked, &[][..], &[hubie.clone()][..]));
        // Their answer to it still counts as one, though it mentions the operator.
        let operator = Party::Person { id: crate::model::OPERATOR.into() };
        let reply = format!("{} Lum", crate::mentions::link(&operator, "You"));
        tasks.apply(&Role::Bot { id: "hubie".into() }, Op::Comment { id, text: reply }, 6).unwrap();
        assert_eq!(tasks.get(id).unwrap().answered(), &[hubie][..]);
    }

    #[test]
    fn an_answer_on_the_operators_ticket_waits_on_them_to_move_it_on() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Pick a name")), 1).unwrap().created.unwrap();
        let hubie = Party::Bot { id: "hubie".into() };
        let ask = format!("{} which name?", crate::mentions::link(&hubie, "Hubie"));
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Blocked, comment: Some(ask) }, 2).unwrap();
        let waiting = |tasks: &Tasks| tasks.waiting_on_operator(|_| false).iter().any(|task| task.id == id);
        assert!(!waiting(&tasks));
        let answer = Op::Comment { id, text: "Lumen".into() };
        let applied = tasks.apply(&Role::Bot { id: "hubie".into() }, answer, 3).unwrap();
        assert_eq!(tasks.get(id).unwrap().status, Status::Blocked);
        assert_eq!(
            effects_of(&tasks, &applied),
            [Effect::NotifyOperator { task: id, notice: Notice::Answered(hubie.clone()) }]
        );
        // Theirs, with nobody at work on it: it waits on them now.
        assert!(waiting(&tasks));
        // A further question waits on whom it asks again.
        let again = format!("{} and a short one?", crate::mentions::link(&hubie, "Hubie"));
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Blocked, comment: Some(again) }, 4).unwrap();
        let task = tasks.get(id).unwrap();
        assert_eq!((task.answered(), task.waiting_on()), (&[][..], &[hubie.clone()][..]));
        assert!(!waiting(&tasks));
        tasks.apply(&Role::Bot { id: "hubie".into() }, Op::Comment { id, text: "Lum".into() }, 5).unwrap();
        // The owner moves it on.
        let to_do = Op::SetStatus { id, status: Status::ToDo, comment: None };
        tasks.apply(&Role::Operator, to_do, 6).unwrap();
        let task = tasks.get(id).unwrap();
        assert_eq!((task.status, task.answered.len(), task.asked.len(), task.unblocks_to), (Status::ToDo, 0, 0, None));
    }

    #[test]
    fn a_mention_of_the_operator_waits_on_them_rather_than_a_comment_notice() {
        let mut tasks = Tasks::default();
        let id = tasks.apply(&Role::Operator, Op::Create(new("Index")), 1).unwrap().created.unwrap();
        assert!(tasks.get(id).unwrap().watchers.contains(&Party::operator()));
        let planner = Role::Bot { id: "planner".into() };
        let text = format!("{} still wanted?", crate::mentions::link(&Party::operator(), "You"));
        let applied = tasks.apply(&planner, Op::Comment { id, text }, 2).unwrap();
        assert_eq!(effects_of(&tasks, &applied), []);
        let applied = tasks.apply(&planner, Op::Comment { id, text: "Unrelated".into() }, 3).unwrap();
        assert_eq!(effects_of(&tasks, &applied), [Effect::NotifyOperator { task: id, notice: Notice::Comment }]);
    }
}
