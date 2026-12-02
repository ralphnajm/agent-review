//! The agents as the sync engine's connectors (`ar_data::sync`): each agent's
//! CLI is a service the app pulls from on the engine's worker threads. For
//! now the pull reads the agent's plan usage.

use std::cell::Cell;
use std::time::Duration;

use ar_agents::usage::UsageStatus;
use ar_agents::{Adapter, DetectedAgent};
use ar_data::sync::{Connector, ConnectorStatus, Context, Schedule, SyncError, Trigger};
use ar_data::usage::{self as stored, AgentUsage, UsageAction};
use ar_data::{Action, Effect};

use crate::agents;
use crate::clock::now;

/// How often an agent's usage is read again while the app is open.
const REFRESH: Duration = Duration::from_mins(5);
/// How often an agent with no plan data (or no answer) is read on schedule.
const QUIET: Duration = Duration::from_hours(1);
/// How long after a window resets its agent is asked again, so the agent has reset it too.
const AFTER_RESET: i64 = 15;

/// One agent's CLI, pulled from by the sync engine.
pub struct AgentConnector {
    agent: DetectedAgent,
    adapter: &'static dyn Adapter,
    name: String,
    /// When its usage was last read (Unix seconds), and whether that read
    /// had no plan data, so it's read again only hourly.
    last_read: Cell<Option<(i64, bool)>>,
}

impl AgentConnector {
    /// The connectors of `agents`, those the app can drive.
    pub fn all(agents: Vec<DetectedAgent>) -> Vec<Box<dyn Connector>> {
        agents
            .into_iter()
            .filter_map(|agent| {
                let adapter = agents::adapter(agent.kind)?;
                let name = stored::key(agent.kind);
                Some(Box::new(Self { agent, adapter, name, last_read: Cell::new(None) }) as Box<dyn Connector>)
            })
            .collect()
    }
}

impl Connector for AgentConnector {
    fn name(&self) -> &str {
        &self.name
    }

    fn schedule(&self) -> Schedule {
        Schedule { interval: Some(REFRESH), triggers: vec![Trigger::Action(stored::REFRESH)], ..Schedule::default() }
    }

    /// The CLI is local: it's always there to ask.
    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, _ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        let agent = self.agent.kind;
        let read = self.adapter.usage(&self.agent);
        let quiet = matches!(&read, Ok(None)) || matches!(&read, Ok(Some(update)) if update.windows.is_empty());
        self.last_read.set(Some((now(), quiet)));
        let action = match read {
            Ok(Some(update)) => UsageAction::Record { agent, update },
            // The CLI didn't answer the read: it doesn't support it.
            Ok(None) => UsageAction::Unsupported { agent },
            Err(err) => {
                tracing::warn!("Couldn't read {}'s usage: {err:#}", agent.name());
                UsageAction::ReadFailed { agent, error: format!("{err:#}") }
            }
        };
        Ok(vec![Box::new(action)])
    }

    /// At once on start, then every few minutes (hourly without plan data),
    /// or just after one of its windows resets if that's sooner.
    fn next_pull(&self, ctx: &Context<'_>) -> Option<Duration> {
        let Some((read_at, quiet)) = self.last_read.get() else { return Some(Duration::ZERO) };
        let usage = ctx.read(|read| read.get::<AgentUsage>(&self.name)).ok().flatten();
        let due = usage_due(read_at, quiet, usage.as_ref().map(|usage| &usage.status));
        Some(Duration::from_secs(u64::try_from(due - now()).unwrap_or(0)))
    }

    fn push(&self, _effect: &Effect, _ctx: &Context<'_>) -> Result<ar_data::sync::Outcome, SyncError> {
        Ok(ar_data::sync::Outcome::Rejected { message: "Agents take no pushed changes yet".into() })
    }
}

/// When usage read at `read_at` is due again (Unix seconds): every few
/// minutes, hourly if `quiet`, or just after a window of `status` (or its
/// limit) resets since, if that's sooner.
fn usage_due(read_at: i64, quiet: bool, status: Option<&UsageStatus>) -> i64 {
    let every = if quiet { QUIET } else { REFRESH };
    let scheduled = read_at.saturating_add(i64::try_from(every.as_secs()).unwrap_or(i64::MAX));
    let reset = status.and_then(|status| {
        let until = status.limited.as_ref().and_then(|limited| limited.until);
        status.windows.iter().filter_map(|window| window.resets_at).chain(until).filter(|at| *at > read_at).min()
    });
    reset.map_or(scheduled, |reset| scheduled.min(reset + AFTER_RESET))
}

#[cfg(test)]
mod tests {
    use ar_agents::AgentKind;
    use ar_agents::usage::UsageWindow;

    use super::*;

    #[test]
    fn usage_is_read_every_few_minutes_hourly_when_quiet_and_just_after_a_reset() {
        let read_at = 1_000_000;
        assert_eq!(usage_due(read_at, false, None), read_at + 300);
        assert_eq!(usage_due(read_at, true, None), read_at + 3600);
        let mut status = UsageStatus::new(AgentKind::Claude);
        status.windows.push(UsageWindow {
            id: "five_hour".into(),
            label: "5-hour".into(),
            used_percent: 100.,
            resets_at: Some(read_at + 60),
        });
        assert_eq!(usage_due(read_at, false, Some(&status)), read_at + 75);
        // A reset before the read is behind it.
        status.windows[0].resets_at = Some(read_at - 60);
        assert_eq!(usage_due(read_at, false, Some(&status)), read_at + 300);
    }
}
