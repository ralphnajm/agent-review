//! How much of their plan's limits the agents have used, and when the limits
//! reset, in words every agent shares.
//!
//! Each adapter reads it from its CLI: as a whole when asked
//! ([`crate::Adapter::usage`]) and in pieces as a session's turns go
//! ([`crate::Event::Usage`]). The app keeps one [`UsageStatus`] per agent,
//! applying each [`UsageUpdate`] to it.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::{AgentKind, DetectedAgent, Event, Protocol, Session, StartOptions};

/// One of a plan's limits: a share of it used in a window of time, such as
/// five hours or a week, which then starts again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// Stable among the agent's windows, such as `five_hour`.
    pub id: String,
    /// What the user calls it, such as `5-hour` or `Weekly`.
    pub label: String,
    /// How much of it is used, 0 to 100 (past 100 when the agent lets usage run over).
    pub used_percent: f64,
    /// When it starts again, in Unix seconds, if the agent says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

impl UsageWindow {
    /// How much of it is used at `now`: nothing once it has reset.
    pub fn used_at(&self, now: i64) -> f64 {
        match self.resets_at {
            Some(reset) if reset <= now => 0.0,
            _ => self.used_percent,
        }
    }
}

/// The agent refuses work until a limit resets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limited {
    /// When it takes work again, in Unix seconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    /// What the agent said, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Usage paid for beyond the plan's limits: extra usage, or credits.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Credits {
    /// Whether work can go on past the plan's limits with them.
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unlimited: bool,
    /// Spent this period, and the most that may be, in `currency`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    /// What's left to spend, when the agent counts a balance instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// How much of `limit` is spent, 0 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
}

impl Credits {
    /// Whether work can go on with them now.
    pub fn available(&self) -> bool {
        self.enabled
            && (self.unlimited
                || self.used_percent.is_none_or(|used| used < 100.0) && self.balance.is_none_or(|left| left > 0.0))
    }
}

/// Banked resets for the signed-in account. A provider can report a count
/// without listing every reset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitResets {
    pub available_count: u64,
    pub resets: Vec<LimitReset>,
    /// Opaque account identity used to bind a redemption to the account that offered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// The provider offers to choose a reset when it only reports a count.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub apply_next: bool,
}

impl LimitResets {
    pub fn remaining(&self, now: i64) -> u64 {
        let expired = self.resets.iter().filter(|reset| !reset.available_at(now)).map(|reset| reset.count).sum();
        self.available_count.saturating_sub(expired)
    }

    pub fn available(&self, now: i64) -> impl Iterator<Item = &LimitReset> {
        self.resets.iter().filter(move |reset| reset.available_at(now))
    }

    pub fn can_apply(&self, id: Option<&str>, now: i64) -> bool {
        match id {
            Some(id) => self.available(now).any(|reset| reset.can_apply && reset.id.as_deref() == Some(id)),
            None => self.apply_next && self.account_id.is_some() && self.remaining(now) > 0,
        }
    }
}

/// One reset, or a grant of several resets with the same window and expiry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitReset {
    pub id: Option<String>,
    pub windows: Vec<String>,
    /// Unix seconds, when supplied.
    pub expires_at: Option<i64>,
    pub count: u64,
    /// This reset's type is supported by the adapter's redemption method.
    pub can_apply: bool,
}

impl LimitReset {
    pub fn available_at(&self, now: i64) -> bool {
        self.expires_at.is_none_or(|expires| expires > now)
    }
}

/// One confirmed redemption. Retries reuse its key and account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetRequest {
    pub account_id: Option<String>,
    pub credit_id: Option<String>,
    pub idempotency_key: String,
}

/// An agent's usage, as the app keeps it: the signed-in account's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageStatus {
    pub agent: AgentKind,
    /// The account's plan, as the agent names it, such as `team`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    /// Set while the agent refuses work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limited: Option<Limited>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<Credits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_resets: Option<LimitResets>,
    /// When the agent last said, in Unix seconds.
    pub read_at: i64,
}

impl UsageStatus {
    /// Nothing known yet about `agent`'s usage.
    pub fn new(agent: AgentKind) -> Self {
        Self { agent, plan: None, windows: Vec::new(), limited: None, credits: None, limit_resets: None, read_at: 0 }
    }

    /// The status of `agent` that `update` says, read at `now`, on its own.
    pub fn from_update(agent: AgentKind, update: UsageUpdate, now: i64) -> Self {
        let mut status = Self::new(agent);
        status.apply(update, now);
        status
    }

    /// Takes in what `update` says, read at `now`: every window when it's
    /// complete, else the windows it names; whether the agent is limited
    /// when it says.
    pub fn apply(&mut self, update: UsageUpdate, now: i64) {
        self.read_at = now;
        if update.plan.is_some() {
            self.plan = update.plan;
        }
        if update.complete {
            self.windows = update.windows;
        } else {
            for window in update.windows {
                match self.windows.iter_mut().find(|known| known.id == window.id) {
                    Some(known) => *known = window,
                    None => self.windows.push(window),
                }
            }
        }
        if update.credits.is_some() {
            self.credits = update.credits;
        }
        if update.complete || update.limit_resets.is_some() {
            self.limit_resets = update.limit_resets;
        }
        match update.limited {
            Some(true) => {
                let until = update.limited_until.or_else(|| self.full_until(now));
                let reason = update.reason.or_else(|| self.limited.take().and_then(|limited| limited.reason));
                self.limited = Some(Limited { until, reason });
            }
            Some(false) => self.limited = None,
            None => {}
        }
    }

    /// When the windows used up at `now` have all reset, if they say.
    fn full_until(&self, now: i64) -> Option<i64> {
        self.windows.iter().filter(|window| window.used_at(now) >= 100.0).filter_map(|window| window.resets_at).max()
    }

    /// Whether the agent refuses work at `now`: it said so, and the time it
    /// gave, if any, hasn't come.
    pub fn is_limited(&self, now: i64) -> bool {
        self.limited.as_ref().is_some_and(|limited| limited.until.is_none_or(|until| until > now))
    }

    /// When the agent takes work again, if it's limited at `now` and says.
    pub fn limited_until(&self, now: i64) -> Option<i64> {
        self.limited.as_ref().filter(|_| self.is_limited(now)).and_then(|limited| limited.until)
    }

    /// The window with the least left at `now`, which limits the agent first.
    pub fn tightest(&self, now: i64) -> Option<&UsageWindow> {
        self.windows.iter().max_by(|a, b| a.used_at(now).total_cmp(&b.used_at(now)))
    }

    /// How much of its tightest window the agent has used at `now`: 100 while it's limited.
    pub fn used_percent(&self, now: i64) -> Option<f64> {
        if self.is_limited(now) {
            return Some(100.0);
        }
        self.tightest(now).map(|window| window.used_at(now))
    }

    /// The next time one of its windows resets after `now`.
    pub fn next_reset(&self, now: i64) -> Option<i64> {
        let until = self.limited.as_ref().and_then(|limited| limited.until);
        self.windows.iter().filter_map(|window| window.resets_at).chain(until).filter(|at| *at > now).min()
    }
}

/// What an agent said about its usage, whole or in part.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageUpdate {
    pub plan: Option<String>,
    /// Every window, when `complete`; else only those it changes.
    pub windows: Vec<UsageWindow>,
    pub complete: bool,
    /// Whether the agent refuses work, when it says.
    pub limited: Option<bool>,
    /// When it takes work again, if it says; else the windows used up tell.
    pub limited_until: Option<i64>,
    /// What it said about the limit.
    pub reason: Option<String>,
    pub credits: Option<Credits>,
    pub limit_resets: Option<LimitResets>,
}

// Events compare whole; the percentages are never NaN.
impl Eq for UsageUpdate {}

impl UsageUpdate {
    /// Whether it says the agent refuses work.
    pub fn is_limited(&self) -> bool {
        self.limited == Some(true)
    }
}

/// What users call a window of `minutes`: `5-hour`, `Weekly`.
pub fn window_label(minutes: u64) -> String {
    match minutes {
        10_080 => "Weekly".to_owned(),
        1_440 => "Daily".to_owned(),
        43_200 | 44_640 => "Monthly".to_owned(),
        minutes if minutes % 1_440 == 0 => format!("{}-day", minutes / 1_440),
        minutes if minutes % 60 == 0 => format!("{}-hour", minutes / 60),
        minutes => format!("{minutes}-minute"),
    }
}

/// Starts `agent` with `protocol`, which asks only for its usage, and waits
/// up to `timeout` for the answer ([`Event::Usage`]). Call it off the UI thread.
pub fn read_usage(
    agent: &DetectedAgent,
    protocol: Box<dyn Protocol>,
    cwd: &Path,
    timeout: Duration,
) -> Result<Option<UsageUpdate>> {
    usage_session(agent, protocol, cwd, timeout, |event| match event {
        Event::Usage(update) => Some(update),
        _ => None,
    })
}

/// Runs a short usage session until its caller's response arrives.
pub fn usage_session<T>(
    agent: &DetectedAgent,
    protocol: Box<dyn Protocol>,
    cwd: &Path,
    timeout: Duration,
    response: impl Fn(Event) -> Option<T>,
) -> Result<Option<T>> {
    let session = Session::start(agent, protocol, cwd, &StartOptions::default())?;
    let events = session.events();
    let deadline = Instant::now() + timeout;
    loop {
        match events.try_recv() {
            Ok(Event::Exited { error: Some(error) }) => bail!("{error}"),
            Ok(Event::Exited { error: None }) | Err(async_channel::TryRecvError::Closed) => return Ok(None),
            Ok(event) => {
                if let Some(answer) = response(event) {
                    return Ok(Some(answer));
                }
            }
            Err(async_channel::TryRecvError::Empty) => {
                if Instant::now() > deadline {
                    bail!("{} didn't say its usage in time", agent.kind.name());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: &str, used: f64, resets_at: i64) -> UsageWindow {
        UsageWindow { id: id.into(), label: id.into(), used_percent: used, resets_at: Some(resets_at) }
    }

    #[test]
    fn a_partial_update_changes_only_its_windows() {
        let mut status = UsageStatus::from_update(
            AgentKind::Claude,
            UsageUpdate {
                windows: vec![window("five_hour", 30.0, 1000), window("seven_day", 40.0, 9000)],
                complete: true,
                limited: Some(false),
                ..UsageUpdate::default()
            },
            10,
        );
        status.apply(UsageUpdate { windows: vec![window("five_hour", 55.0, 1000)], ..UsageUpdate::default() }, 20);
        assert_eq!(status.windows.len(), 2);
        assert_eq!(status.tightest(20).unwrap().id, "five_hour");
        assert_eq!(status.used_percent(20), Some(55.0));
        assert_eq!(status.read_at, 20);
        // Once the 5-hour window resets, the weekly one is the tightest.
        assert_eq!(status.tightest(1000).unwrap().id, "seven_day");
        assert_eq!(status.next_reset(20), Some(1000));
        // A complete update replaces them all.
        status.apply(
            UsageUpdate { windows: vec![window("seven_day", 41.0, 9000)], complete: true, ..UsageUpdate::default() },
            30,
        );
        assert_eq!(status.windows.len(), 1);
    }

    #[test]
    fn a_limit_lasts_until_its_time_or_the_full_windows_reset() {
        let mut status = UsageStatus::new(AgentKind::Codex);
        status.apply(
            UsageUpdate {
                windows: vec![window("primary", 100.0, 500), window("secondary", 26.0, 9000)],
                complete: true,
                ..UsageUpdate::default()
            },
            10,
        );
        // The agent says it's limited without saying until when: the full window tells.
        status.apply(
            UsageUpdate { limited: Some(true), reason: Some("Out of credits".into()), ..Default::default() },
            20,
        );
        assert!(status.is_limited(20));
        assert_eq!(status.limited_until(20), Some(500));
        assert_eq!(status.used_percent(20), Some(100.0));
        assert!(!status.is_limited(500));
        // A time it gives wins; saying it isn't limited clears it.
        status.apply(UsageUpdate { limited: Some(true), limited_until: Some(700), ..Default::default() }, 30);
        assert_eq!(status.limited_until(30), Some(700));
        assert_eq!(status.limited.as_ref().unwrap().reason.as_deref(), Some("Out of credits"));
        status.apply(UsageUpdate { windows: vec![window("primary", 3.0, 18_000)], ..Default::default() }, 40);
        assert!(status.is_limited(40), "an update that doesn't say keeps the limit");
        status.apply(UsageUpdate { limited: Some(false), ..Default::default() }, 50);
        assert!(!status.is_limited(50));
    }

    #[test]
    fn credits_let_work_go_on_until_spent() {
        let credits = Credits { enabled: true, used_percent: Some(54.85), ..Credits::default() };
        assert!(credits.available());
        assert!(!Credits { used_percent: Some(100.0), ..credits.clone() }.available());
        assert!(!Credits { enabled: true, balance: Some(0.0), ..Credits::default() }.available());
        assert!(
            Credits { enabled: true, unlimited: true, used_percent: Some(100.0), ..Credits::default() }.available()
        );
        assert!(!Credits::default().available());
    }

    #[test]
    fn names_windows_by_their_length() {
        assert_eq!(window_label(300), "5-hour");
        assert_eq!(window_label(10_080), "Weekly");
        assert_eq!(window_label(2_880), "2-day");
        assert_eq!(window_label(90), "90-minute");
    }
}
