//! The agents' plan usage: one entity per agent, written by the agents'
//! connectors (each turn's updates, the background reads) and read by
//! everything that shows or uses usage (the status bar, Settings, the
//! threads paused by a limit, the app's tools).

use serde::{Deserialize, Serialize};

use ar_agents::AgentKind;
use ar_agents::usage::{UsageStatus, UsageUpdate};

use crate::{Action, Entity, Reader, Refused, Tx};

/// What's known of one agent's usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentUsage {
    pub status: UsageStatus,
    /// Why reading it failed last, until a read works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Its CLI doesn't answer usage reads (too old or too new).
    #[serde(default)]
    pub unsupported: bool,
}

impl AgentUsage {
    fn new(agent: AgentKind) -> Self {
        Self { status: UsageStatus::new(agent), error: None, unsupported: false }
    }
}

impl Entity for AgentUsage {
    const KIND: &'static str = "usage";
    fn id(&self) -> String {
        key(self.status.agent)
    }
}

/// An agent's id in the data: its name as the settings write it (`claude`).
pub fn key(agent: AgentKind) -> String {
    serde_json::to_value(agent).ok().and_then(|value| value.as_str().map(str::to_owned)).unwrap_or_default()
}

/// That usage was imported from `usage.json`, so it isn't again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Imported {
    pub domain: String,
    pub at: i64,
}

impl Entity for Imported {
    const KIND: &'static str = "imported";
    fn id(&self) -> String {
        self.domain.clone()
    }
}

/// The changes to usage.
#[derive(Debug, Clone, PartialEq)]
pub enum UsageAction {
    /// What `agent` said about its usage, such as during a turn or a read.
    Record { agent: AgentKind, update: UsageUpdate },
    /// Reading `agent`'s usage failed.
    ReadFailed { agent: AgentKind, error: String },
    /// `agent`'s CLI doesn't answer usage reads.
    Unsupported { agent: AgentKind },
    /// Usage as `usage.json` kept it, once: none is replaced.
    Import(Vec<UsageStatus>),
    /// Read this agent's usage again now ([`UsageRefresh`]).
    Refresh { agent: AgentKind },
}

/// The agent's connector reads its usage again when this counter changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRefresh {
    pub agent: AgentKind,
    pub generation: u64,
}

impl Entity for UsageRefresh {
    const KIND: &'static str = "usage_refresh";
    fn id(&self) -> String {
        key(self.agent)
    }
}

impl Action for UsageAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Record { .. } => "usage.record",
            Self::ReadFailed { .. } => "usage.read_failed",
            Self::Unsupported { .. } => "usage.unsupported",
            Self::Import(_) => "usage.import",
            Self::Refresh { .. } => "usage.refresh",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let current = |tx: &Tx<'_>, agent: AgentKind| {
            tx.read().get::<AgentUsage>(&key(agent)).ok().flatten().unwrap_or_else(|| AgentUsage::new(agent))
        };
        match self {
            Self::Record { agent, update } => {
                let mut usage = current(tx, *agent);
                usage.status.apply(update.clone(), tx.now());
                usage.error = None;
                usage.unsupported = false;
                tx.put(&usage);
            }
            Self::ReadFailed { agent, error } => {
                let mut usage = current(tx, *agent);
                usage.error = Some(error.clone());
                tx.put(&usage);
            }
            Self::Unsupported { agent } => {
                let mut usage = current(tx, *agent);
                usage.unsupported = true;
                usage.error = None;
                tx.put(&usage);
            }
            Self::Import(statuses) => {
                if tx.read().get::<Imported>("usage").ok().flatten().is_some() {
                    return Ok(());
                }
                for status in statuses {
                    if tx.read().get::<AgentUsage>(&key(status.agent)).ok().flatten().is_none() {
                        tx.put(&AgentUsage { status: status.clone(), error: None, unsupported: false });
                    }
                }
                tx.put(&Imported { domain: "usage".into(), at: tx.now() });
            }
            Self::Refresh { agent } => {
                let previous =
                    tx.read().get::<UsageRefresh>(&key(*agent)).map_err(|err| Refused::Invalid(err.to_string()))?;
                let generation = previous.map_or(1, |refresh| refresh.generation.wrapping_add(1));
                tx.put(&UsageRefresh { agent: *agent, generation });
            }
        }
        Ok(())
    }
}

/// Every agent's usage, in agent order.
pub fn all(read: &Reader<'_>) -> Result<Vec<AgentUsage>, crate::Error> {
    let mut usage = read.all::<AgentUsage>()?;
    usage.sort_by_key(|usage| usage.status.agent);
    Ok(usage)
}

/// Whether usage was imported already.
pub fn imported(read: &Reader<'_>) -> Result<bool, crate::Error> {
    Ok(read.get::<Imported>("usage")?.is_some())
}

#[cfg(test)]
mod tests {
    use ar_agents::usage::UsageWindow;

    use super::*;
    use crate::{Actor, Hub};

    fn update(used: f64) -> UsageUpdate {
        UsageUpdate {
            plan: Some("team".into()),
            windows: vec![UsageWindow {
                id: "five_hour".into(),
                label: "5-hour".into(),
                used_percent: used,
                resets_at: None,
            }],
            complete: true,
            ..UsageUpdate::default()
        }
    }

    fn claude(read: &Reader<'_>) -> AgentUsage {
        read.get::<AgentUsage>("claude").unwrap().unwrap()
    }

    #[test]
    fn readings_failures_and_unsupported_clis_are_kept_per_agent() {
        let hub = Hub::in_memory().unwrap();
        let connector = Actor::Connector { name: "claude".into() };
        hub.apply(&connector, &UsageAction::ReadFailed { agent: AgentKind::Claude, error: "timed out".into() })
            .unwrap();
        assert_eq!(hub.read(|read| Ok(claude(read))).unwrap().error.as_deref(), Some("timed out"));
        hub.apply(&connector, &UsageAction::Record { agent: AgentKind::Claude, update: update(42.) }).unwrap();
        let usage = hub.read(|read| Ok(claude(read))).unwrap();
        assert_eq!((usage.error, usage.status.windows[0].used_percent), (None, 42.));
        hub.apply(&connector, &UsageAction::Unsupported { agent: AgentKind::Codex }).unwrap();
        let all = hub.read(all).unwrap();
        assert_eq!(
            all.iter().map(|usage| usage.status.agent).collect::<Vec<_>>(),
            [AgentKind::Claude, AgentKind::Codex]
        );
        assert!(all[1].unsupported);
    }

    #[test]
    fn the_import_runs_once_and_keeps_what_was_read_since() {
        let hub = Hub::in_memory().unwrap();
        let mut old = UsageStatus::new(AgentKind::Claude);
        old.plan = Some("old".into());
        let mut codex = UsageStatus::new(AgentKind::Codex);
        codex.plan = Some("pro".into());
        hub.apply(
            &Actor::Connector { name: "claude".into() },
            &UsageAction::Record { agent: AgentKind::Claude, update: update(10.) },
        )
        .unwrap();
        hub.apply(&Actor::App, &UsageAction::Import(vec![old.clone(), codex])).unwrap();
        let all = hub.read(all).unwrap();
        // The fresher reading stays; the agent it hadn't read comes in.
        assert_eq!(all[0].status.plan.as_deref(), Some("team"));
        assert_eq!(all[1].status.plan.as_deref(), Some("pro"));
        assert!(hub.read(imported).unwrap());
        // Again, it does nothing.
        let applied = hub.apply(&Actor::App, &UsageAction::Import(vec![old])).unwrap();
        assert_eq!(applied.changes.changes.len(), 0);
    }
}
