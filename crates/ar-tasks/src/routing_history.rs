//! What ran on each ticket and how the work turned out, for showing only:
//! nothing reads it back to pick an agent. Task actions record each agent a
//! ticket starts or goes on with (a pick) and the ticket's disposition. A
//! running turn carries its pick's identity so the agent's usage can still
//! be recorded if it finishes after the ticket closes; the task keeps what
//! its agent reported running with ([`Task::ran`]).

use ar_agents::{AgentKind, WorkUsage};
use ar_data::{Action, Actor, Entity, Error, Hub, Reader, Refused, Tx};
use serde::{Deserialize, Serialize};

use crate::data::invalid;
use crate::history::{Change, Field};
use crate::model::Verdict;
use crate::review::ReviewNews;
use crate::{AgentSpec, Applied, CodeReview, Op, Ran, Status, Task, TaskId, Tasks, ThreadRef};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Route {
    pub agent: AgentKind,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    #[serde(flatten)]
    pub route: Route,
    pub thread: ThreadRef,
    /// Unix seconds.
    pub at: i64,
    pub usage: WorkUsage,
    pub usage_limit_pauses: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewResult {
    Approved,
    ChangesRequested,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// Unix seconds.
    pub finished_at: i64,
    pub wall_seconds: i64,
    pub succeeded: bool,
    pub needed_rework: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Work {
    pub task: TaskId,
    /// A reopened ticket can start again without replacing its earlier result.
    pub cycle: usize,
    pub picks: Vec<Pick>,
    /// Turns sent while working on the ticket, without counting steered messages.
    pub turns: usize,
    pub review_rounds: usize,
    pub review: Option<ReviewResult>,
    changes_requested: bool,
    pub agent_swapped: bool,
    pub outcome: Option<Outcome>,
}

impl Entity for Work {
    const KIND: &'static str = "routing_work";

    fn id(&self) -> String {
        format!("{}.{:08}", self.task, self.cycle)
    }
}

impl Work {
    fn new(task: TaskId, cycle: usize) -> Self {
        Self {
            task,
            cycle,
            picks: Vec::new(),
            turns: 0,
            review_rounds: 0,
            review: None,
            changes_requested: false,
            agent_swapped: false,
            outcome: None,
        }
    }

    fn pick(&mut self, thread: &ThreadRef, agent: &AgentSpec, at: i64) {
        self.agent_swapped |= self.picks.last().is_some_and(|last| last.route.agent != agent.kind);
        self.picks.push(Pick {
            route: Route { agent: agent.kind, model: agent.model.clone(), effort: agent.effort.clone() },
            thread: thread.clone(),
            at,
            usage: WorkUsage::default(),
            usage_limit_pauses: 0,
        });
    }

    /// The usage reported across its picks.
    pub fn usage(&self) -> WorkUsage {
        let mut usage = WorkUsage::default();
        for pick in &self.picks {
            usage.add(pick.usage);
        }
        usage
    }

    fn finish(&mut self, at: i64, succeeded: bool) {
        self.outcome = Some(Outcome {
            finished_at: at,
            wall_seconds: self.picks.first().map_or(0, |pick| at.saturating_sub(pick.at).max(0)),
            succeeded,
            needed_rework: self.picks.len() > 1 || self.turns > 1 || self.review_rounds > 1 || self.changes_requested,
        });
    }
}

const FOR_TASK: &str = "json_extract(body, '$.task') = ?2";
const OPEN_FOR_TASK: &str = "json_extract(body, '$.task') = ?2 AND json_extract(body, '$.outcome') IS NULL";

/// All recorded work on this ticket, in start order.
pub fn for_task(read: &Reader<'_>, task: TaskId) -> Result<Vec<Work>, Error> {
    read.filter(FOR_TASK, &[&task.to_string()])
}

fn open(tx: &Tx<'_>, task: TaskId) -> Result<Option<Work>, Refused> {
    Ok(tx.read().filter(OPEN_FOR_TASK, &[&task.to_string()]).map_err(invalid)?.pop())
}

fn open_or_new(tx: &Tx<'_>, task: TaskId) -> Result<Work, Refused> {
    if let Some(work) = open(tx, task)? {
        return Ok(work);
    }
    let count = tx.read().count_where::<Work>(FOR_TASK, &[&task.to_string()]).map_err(invalid)?;
    Ok(Work::new(task, count + 1))
}

/// Keeps the routing evidence in the same transaction as the task change.
/// A start may reuse a thread with its own agent choice.
pub(crate) fn follow_task(
    tx: &mut Tx<'_>,
    before: &Tasks,
    tasks: &Tasks,
    applied: &Applied,
    op: &Op,
    thread_agent: Option<&AgentSpec>,
) -> Result<(), Refused> {
    // A review's answer counts before the move of its ticket that follows from it.
    for (id, _, news) in &applied.reviews {
        if let Some(review) = tasks.review_records().find(|review| review.id == *id) {
            follow_review(tx, review, applied, news)?;
        }
    }
    for (id, entry) in &applied.entries {
        let Some(task) = tasks.get_including_deleted(*id) else { continue };
        match &entry.change {
            Change::Started { thread } => {
                let Some(agent) = thread_agent.or(task.agent.as_ref()) else { continue };
                let mut work = open_or_new(tx, *id)?;
                work.pick(thread, agent, entry.at);
                tx.put(&work);
            }
            Change::Continued { .. } if task.is_open() => {
                if let (Some(thread), Some(agent)) = (&task.threads.executing, thread_agent.or(task.agent.as_ref())) {
                    let mut work = open_or_new(tx, *id)?;
                    work.agent_swapped |=
                        before.get(*id).and_then(|old| old.agent.as_ref()).is_some_and(|old| old.kind != agent.kind);
                    work.pick(thread, agent, entry.at);
                    tx.put(&work);
                }
            }
            Change::Status { from, to, cause } if *to == Status::InReview || !to.is_open() => {
                if let Some(mut work) = open(tx, *id)? {
                    if *to == Status::InReview {
                        work.review_rounds += 1;
                    } else {
                        let review_cancelled = applied.reviews.iter().any(|(review, _, news)| {
                            *news == ReviewNews::Cancelled
                                && tasks.review_records().any(|r| r.id == *review && r.ticket() == Some(*id))
                        });
                        if *to == Status::Cancelled
                            && (review_cancelled || (*from == Status::InReview && work.review.is_none()))
                        {
                            work.review = Some(ReviewResult::Cancelled);
                        } else if *to == Status::Done && *from == Status::InReview && cause.is_none() {
                            work.review = Some(ReviewResult::Approved);
                        }
                        work.finish(entry.at, *to == Status::Done);
                    }
                    tx.put(&work);
                }
            }
            Change::Set { field: Field::Agent, .. } if !matches!(op, Op::Route { .. }) => {
                if let Some(old) = before.get(*id).and_then(|old| old.agent.as_ref())
                    && task.agent.as_ref().is_some_and(|agent| old.kind != agent.kind)
                    && let Some(mut work) = open(tx, *id)?
                {
                    work.agent_swapped = true;
                    tx.put(&work);
                }
            }
            Change::Deleted => {
                if let Some(mut work) = open(tx, *id)? {
                    work.finish(entry.at, false);
                    tx.put(&work);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Follows what happened to `review` (`news`) on the routing record of its ticket.
fn follow_review(tx: &mut Tx<'_>, review: &CodeReview, applied: &Applied, news: &ReviewNews) -> Result<(), Refused> {
    let Some(ticket) = review.ticket() else { return Ok(()) };
    let (round, result) = match news {
        ReviewNews::Opened | ReviewNews::Updated => (true, None),
        ReviewNews::Answered { verdict: Verdict::Approved | Verdict::Merge } => (false, Some(ReviewResult::Approved)),
        ReviewNews::Answered { verdict: Verdict::ChangesRequested } => (false, Some(ReviewResult::ChangesRequested)),
        ReviewNews::Answered { verdict: Verdict::Closed } | ReviewNews::Cancelled => {
            (false, Some(ReviewResult::Cancelled))
        }
        _ => return Ok(()),
    };
    if let Some(mut work) = open(tx, ticket)? {
        if round {
            // The ticket's move into In Review also counts this round.
            // If it was already there, only this review change records it.
            let moved = applied.entries.iter().any(|(id, entry)| {
                *id == ticket && matches!(entry.change, Change::Status { to: Status::InReview, .. })
            });
            if !moved {
                work.review_rounds += 1;
            }
        }
        if let Some(result) = result {
            work.review = Some(result);
            work.changes_requested |= result == ReviewResult::ChangesRequested;
        }
        tx.put(&work);
    }
    Ok(())
}

/// The routing pick that owns this turn, even if the task closes or moves
/// to another agent before its usage report arrives.
#[derive(Debug)]
pub struct Turn {
    work: String,
    pick: usize,
}

fn is_working(task: &Task, thread: &ThreadRef, moves_from_review: bool) -> bool {
    task.is_open()
        && (moves_from_review || task.status != Status::InReview)
        && task.threads.executing.as_ref() == Some(thread)
}

struct BeginTurn<'a> {
    task: TaskId,
    thread: &'a ThreadRef,
    agent: &'a AgentSpec,
    /// The model the session last said it runs, as the agent names it.
    reported: Option<&'a str>,
    moves_from_review: bool,
    turn: std::sync::Mutex<Option<Turn>>,
}

impl Action for BeginTurn<'_> {
    fn name(&self) -> &'static str {
        "routing.begin_turn"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let Some(task) = tx
            .read()
            .get::<Task>(&self.task.to_string())
            .map_err(invalid)?
            .filter(|task| is_working(task, self.thread, self.moves_from_review))
        else {
            return Ok(());
        };
        let mut work = open_or_new(tx, task.id)?;
        if work.picks.last().is_none_or(|pick| pick.thread != *self.thread || pick.route.agent != self.agent.kind) {
            work.pick(self.thread, self.agent, tx.now());
        }
        if let Some(pick) = work.picks.last_mut() {
            if pick.route.model.is_none() {
                pick.route.model.clone_from(&self.agent.model);
            }
            if pick.route.effort.is_none() {
                pick.route.effort.clone_from(&self.agent.effort);
            }
        }
        work.turns += 1;
        if let Some(ran) = ran(&task, self.agent.kind, self.reported.into_iter(), self.agent.effort.as_deref()) {
            tx.put(&Task { ran: Some(ran), ..task });
        }
        *self.turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(Turn { work: work.id(), pick: work.picks.len() - 1 });
        tx.put(&work);
        Ok(())
    }
}

impl Turn {
    pub fn begin(
        hub: &Hub,
        thread: &ThreadRef,
        agent: &AgentSpec,
        reported: Option<&str>,
        moves_from_review: bool,
    ) -> Result<Option<Self>, Error> {
        // Ordinary conversations need no routing action. Check the task again
        // inside the write transaction in case it moved while we looked it up.
        let task = hub.read(|read| {
            let tasks = read.filter::<Task>(
                "json_extract(body, '$.threads.executing.id') = ?2 AND json_extract(body, '$.deleted') IS NOT 1",
                &[&thread.id],
            )?;
            Ok(tasks.iter().find(|task| is_working(task, thread, moves_from_review)).map(|task| task.id))
        })?;
        let Some(task) = task else { return Ok(None) };
        let action = BeginTurn { task, thread, agent, reported, moves_from_review, turn: std::sync::Mutex::new(None) };
        hub.apply(&Actor::App, &action)?;
        Ok(action.turn.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Records the turn's `usage`, whether a usage limit `paused` it, and
    /// the `models` its agent said it used.
    pub fn finish(self, hub: &Hub, usage: WorkUsage, paused: bool, models: Vec<String>) -> Result<(), Error> {
        if usage != WorkUsage::default() || paused || !models.is_empty() {
            hub.apply(&Actor::App, &FinishTurn { turn: self, usage, paused, models })?;
        }
        Ok(())
    }
}

/// What `task` ran with once its agent `agent` reported running `models`
/// at `effort`, added to what it reported before; none when that's known.
fn ran<'a>(task: &Task, agent: AgentKind, models: impl Iterator<Item = &'a str>, effort: Option<&str>) -> Option<Ran> {
    let mut ran =
        task.ran.clone().filter(|ran| ran.agent == agent).unwrap_or(Ran { agent, models: Vec::new(), effort: None });
    for model in models {
        if !ran.models.iter().any(|known| known == model) {
            ran.models.push(model.to_owned());
        }
    }
    if let Some(effort) = effort {
        ran.effort = Some(effort.to_owned());
    }
    (task.ran.as_ref() != Some(&ran)).then_some(ran)
}

struct FinishTurn {
    turn: Turn,
    usage: WorkUsage,
    paused: bool,
    models: Vec<String>,
}

impl Action for FinishTurn {
    fn name(&self) -> &'static str {
        "routing.finish_turn"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if let Some(mut work) = tx.read().get::<Work>(&self.turn.work).map_err(invalid)?
            && let Some(pick) = work.picks.get_mut(self.turn.pick)
        {
            pick.usage.add(self.usage);
            pick.usage_limit_pauses += u64::from(self.paused);
            let agent = pick.route.agent;
            tx.put(&work);
            // Even after the task closed: the report comes at the turn's end.
            if let Some(task) = tx.read().get::<Task>(&work.task.to_string()).map_err(invalid)?
                && let Some(ran) = ran(&task, agent, self.models.iter().map(String::as_str), None)
            {
                tx.put(&Task { ran: Some(ran), ..task });
            }
        }
        Ok(())
    }
}
