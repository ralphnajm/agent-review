//! The agent a task that names none starts with ([`Task::any_agent`]): the
//! vendor with the most of its subscription's usage left.
//!
//! It's the one routing decision Agent Hub makes: each agent runs its own
//! defaults for a ticket's work (the adapters' ticket profiles), and a model
//! or effort named on the ticket is used as it is. [`pick`] chooses among
//! the agents the user has on (installed, signed in, turned on):
//!
//! - It leaves out an agent that refuses work, whose tightest plan window is
//!   at or above [`NEAR_LIMIT`] percent, or that's in cooldown after a
//!   thread was moved away from it at its limit.
//! - Of the rest it takes the one with the most headroom (100 − its tightest
//!   window's percent used). Within [`CLOSE`] points it prefers the one whose
//!   weekly window resets sooner, since unused weekly usage is lost then.
//! - With every agent left out, it waits for the one that frees up first.
//!
//! A ticket naming its agent (a pin) is never routed, and a thread keeps its
//! agent: only a ticket starting without a thread is ([`route_op`]). A
//! thread its agent's limit paused waits for the limit to reset; Agent Hub
//! never moves it by itself, but offers the agent it could go on with
//! ([`offer`]) to whoever runs it, who may move it with "Continue with".

use ar_agents::AgentKind;
use ar_agents::usage::{UsageStatus, UsageWindow};

use crate::model::{AgentSpec, Task};
use crate::tasks::Op;

/// How much of its tightest window an agent may have used and still take
/// new work, in percent.
pub const NEAR_LIMIT: f64 = 85.0;

/// Headrooms this many points apart or less count as even, and the weekly
/// window that resets sooner decides.
pub const CLOSE: f64 = 10.0;

/// How long past its reset an agent stays out once a thread was moved away
/// from it at its limit, in seconds, so the next ticket doesn't start just as it
/// comes back (and isn't refused again by a reset that's late).
pub const COOLDOWN_GRACE: i64 = 5 * 60;

/// The windows that limit all of an agent's work: Claude Code's 5-hour and
/// weekly ones, Codex's primary and secondary ones. Others limit one model
/// (such as Claude Code's weekly Opus window) and don't decide the vendor.
const PLAN_WINDOWS: [&str; 4] = ["five_hour", "seven_day", "primary", "secondary"];

/// An agent the user has on (installed, signed in, turned on), with what's
/// known of its usage.
#[derive(Debug, Clone, PartialEq)]
pub struct Vendor {
    pub agent: AgentKind,
    pub usage: Option<UsageStatus>,
    /// Out of the running until then, in Unix seconds, after a thread was
    /// moved away from it at its limit.
    pub cooldown_until: Option<i64>,
}

impl Vendor {
    /// Its plan windows as of `now`.
    fn windows(&self) -> impl Iterator<Item = &UsageWindow> {
        self.usage.iter().flat_map(|usage| &usage.windows).filter(|window| PLAN_WINDOWS.contains(&window.id.as_str()))
    }

    /// The plan window with the least left at `now`.
    fn tightest(&self, now: i64) -> Option<&UsageWindow> {
        self.windows().max_by(|a, b| a.used_at(now).total_cmp(&b.used_at(now)))
    }

    /// How much is left of its tightest plan window at `now`, in percent, if known.
    fn headroom(&self, now: i64) -> Option<f64> {
        self.tightest(now).map(|window| (100.0 - window.used_at(now)).clamp(0.0, 100.0))
    }

    /// When its weekly window resets, if it says.
    fn weekly_reset(&self, now: i64) -> Option<i64> {
        self.windows()
            .filter(|window| window.label == "Weekly")
            .filter_map(|window| window.resets_at)
            .find(|at| *at > now)
    }

    /// Why it's left out at `now`, if it is.
    pub fn out(&self, now: i64) -> Option<Out> {
        if let Some(usage) = self.usage.as_ref().filter(|usage| usage.is_limited(now)) {
            let window = self.tightest(now).filter(|window| window.used_at(now) >= 100.0);
            return Some(Out::Limited {
                window: window.map(|window| window.label.clone()),
                until: usage.limited_until(now),
            });
        }
        if let Some(window) = self.tightest(now).filter(|window| window.used_at(now) >= NEAR_LIMIT) {
            return Some(Out::Near {
                window: window.label.clone(),
                used: window.used_at(now),
                resets_at: window.resets_at.filter(|at| *at > now),
            });
        }
        self.cooldown_until.filter(|until| *until > now).map(|until| Out::Cooldown { until })
    }

    /// When it takes new work again at the earliest, if known: its limit,
    /// the windows past [`NEAR_LIMIT`] and its cooldown all over.
    fn frees_at(&self, now: i64) -> Option<i64> {
        let mut at = self.cooldown_until.filter(|until| *until > now).unwrap_or(now);
        if let Some(usage) = self.usage.as_ref().filter(|usage| usage.is_limited(now)) {
            at = at.max(usage.limited_until(now)?);
        }
        for window in self.windows().filter(|window| window.used_at(now) >= NEAR_LIMIT) {
            at = at.max(window.resets_at?);
        }
        Some(at)
    }
}

/// Why an agent is left out.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// It refuses work, until then if it says; `window` is the one used up, if known.
    Limited { window: Option<String>, until: Option<i64> },
    /// Its tightest window is at or past [`NEAR_LIMIT`].
    Near { window: String, used: f64, resets_at: Option<i64> },
    /// A thread was moved away from it at its limit.
    Cooldown { until: i64 },
}

/// The agent picked, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    pub agent: AgentKind,
    pub why: Why,
}

impl Pick {
    /// Whether the agent picked can't take work yet: every agent is left out.
    pub fn waits(&self) -> bool {
        matches!(self.why, Why::Waiting { .. })
    }

    /// When the agent picked takes work, while it [`Self::waits`], if known.
    pub fn waits_until(&self) -> Option<i64> {
        match self.why {
            Why::Waiting { until, .. } => until,
            _ => None,
        }
    }
}

/// Why an agent was picked, for showing.
#[derive(Debug, Clone, PartialEq)]
pub enum Why {
    /// It's the only agent on.
    Only,
    /// The other agent is left out.
    OtherOut { other: AgentKind, out: Out },
    /// It has the most left: `left` percent of its tightest window, against
    /// `other`'s `other_left` when known.
    MoreLeft { left: f64, other: AgentKind, other_left: Option<f64> },
    /// It and `other` have about as much left, and its weekly window resets sooner.
    WeeklySooner { other: AgentKind, resets_at: i64 },
    /// No agent says its usage yet.
    Unknown,
    /// Every agent is left out; this one frees up first, at `until` if known.
    Waiting { out: Out, until: Option<i64> },
}

impl Why {
    /// It in a few words, as a sentence without its full stop, the times
    /// written by `clock` (`14:30`), such as "Claude Code at 91% of its
    /// 5-hour limit".
    pub fn text(&self, agent: AgentKind, clock: impl Fn(i64) -> String) -> String {
        match self {
            Self::Only => "The only agent on".to_owned(),
            Self::OtherOut { other, out } => out.text(*other, clock),
            Self::MoreLeft { left, other, other_left: Some(other_left) } => {
                format!("{left:.0}% left, {} {other_left:.0}%", other.name())
            }
            Self::MoreLeft { left, other, other_left: None } => {
                format!("{left:.0}% left, {}'s usage unknown", other.name())
            }
            Self::WeeklySooner { other, resets_at } => {
                format!("Weekly limit resets sooner ({}) than {}'s", clock(*resets_at), other.name())
            }
            Self::Unknown => "No usage known yet".to_owned(),
            Self::Waiting { until: Some(until), .. } => {
                format!("Waiting for {}'s limit at {}", agent.name(), clock(*until))
            }
            Self::Waiting { out, until: None } => {
                format!("Waiting for {}'s limit: {}", agent.name(), out.text(agent, clock))
            }
        }
    }
}

impl Out {
    /// Why `agent` is left out, in a few words, the times written by `clock`,
    /// such as "Claude Code hit its 5-hour limit (resets 14:30)".
    pub fn text(&self, agent: AgentKind, clock: impl Fn(i64) -> String) -> String {
        let name = agent.name();
        match self {
            Self::Limited { window: Some(window), until: Some(until) } => {
                format!("{name} hit its {window} limit (resets {})", clock(*until))
            }
            Self::Limited { window: Some(window), until: None } => format!("{name} hit its {window} limit"),
            Self::Limited { window: None, until: Some(until) } => {
                format!("{name} hit its usage limit (resets {})", clock(*until))
            }
            Self::Limited { window: None, until: None } => format!("{name} hit its usage limit"),
            Self::Near { window, used, .. } => format!("{name} at {used:.0}% of its {window} limit"),
            Self::Cooldown { until } => format!("{name} back from its limit at {}", clock(*until)),
        }
    }
}

/// The agent a task that names none goes to at `now`, among `vendors` (the
/// agents on), and why; none when no agent is on. See the module's rules.
pub fn pick(vendors: &[Vendor], now: i64) -> Option<Pick> {
    // Claude Code first, so it wins what's even.
    let mut vendors: Vec<&Vendor> = vendors.iter().collect();
    vendors.sort_by_key(|vendor| vendor.agent != AgentKind::Claude);
    let (open, out): (Vec<&Vendor>, Vec<&Vendor>) = vendors.iter().partition(|vendor| vendor.out(now).is_none());
    if open.is_empty() {
        // The one that frees up first; one that doesn't say when, last.
        let first = out.iter().min_by_key(|vendor| vendor.frees_at(now).unwrap_or(i64::MAX))?;
        let why = Why::Waiting { out: first.out(now)?, until: first.frees_at(now).filter(|at| *at > now) };
        return Some(Pick { agent: first.agent, why });
    }
    // The most left; one whose usage isn't known after those that say.
    let best = *open
        .iter()
        .max_by(|a, b| {
            a.headroom(now).unwrap_or(-1.0).total_cmp(&b.headroom(now).unwrap_or(-1.0)).then(b.agent.cmp(&a.agent))
        })
        .expect("an agent is open");
    let left = best.headroom(now);
    // About as much left, and its weekly usage lost sooner.
    let sooner = left.and_then(|left| {
        let best_reset = best.weekly_reset(now);
        open.iter()
            .filter(|other| other.agent != best.agent)
            .filter(|other| other.headroom(now).is_some_and(|their| left - their <= CLOSE))
            .filter_map(|other| Some((*other, other.weekly_reset(now)?)))
            .filter(|(_, reset)| best_reset.is_none_or(|best| *reset < best))
            .min_by_key(|(_, reset)| *reset)
    });
    if let Some((vendor, resets_at)) = sooner {
        return Some(Pick { agent: vendor.agent, why: Why::WeeklySooner { other: best.agent, resets_at } });
    }
    let why = if let Some(other) = out.first() {
        Why::OtherOut { other: other.agent, out: other.out(now).expect("it's out") }
    } else if let Some(other) = open.iter().find(|other| other.agent != best.agent) {
        match left {
            Some(left) => Why::MoreLeft { left, other: other.agent, other_left: other.headroom(now) },
            None => Why::Unknown,
        }
    } else {
        Why::Only
    };
    Some(Pick { agent: best.agent, why })
}

/// The agent a thread of `from` could go on with as `from`'s limit paused
/// it at `now`, and why `from` is out: another of `vendors` that takes new
/// work by [`pick`]'s rules. None when `from` isn't out or no other agent
/// has room. Only offered: the thread moves when a person or bot asks
/// ("Continue with", `thread_continue_with`), never by itself.
pub fn offer(from: AgentKind, vendors: &[Vendor], now: i64) -> Option<(AgentKind, Out)> {
    let left = vendors.iter().find(|vendor| vendor.agent == from)?.out(now)?;
    let others: Vec<Vendor> = vendors.iter().filter(|vendor| vendor.agent != from).cloned().collect();
    let to = pick(&others, now).filter(|pick| !pick.waits())?;
    Some((to.agent, left))
}

/// When `out` is over, for a cooldown: its reset, if known, and
/// [`COOLDOWN_GRACE`] after.
pub fn cooldown_until(out: &Out) -> Option<i64> {
    match out {
        Out::Limited { until, .. } => until.map(|until| until + COOLDOWN_GRACE),
        Out::Near { resets_at, .. } => resets_at.map(|at| at + COOLDOWN_GRACE),
        Out::Cooldown { until } => Some(*until),
    }
}

/// The op giving `task` the agent it starts with, applied by the app as it
/// starts it, from `pick` (with its reason in words, `why`): for a task that
/// names no agent and has no thread yet. None when it names its agent (a pin
/// wins), when a thread works on it already (a thread keeps its agent), or
/// when no agent is on.
pub fn route_op(task: &Task, pick: Option<&Pick>, why: impl FnOnce(&Pick) -> String) -> Option<Op> {
    if !task.any_agent || task.threads.executing.is_some() {
        return None;
    }
    let pick = pick?;
    let agent = AgentSpec { kind: pick.agent, model: None, effort: None };
    Some(Op::Route { id: task.id, agent, why: Some(why(pick)) })
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod tests;
