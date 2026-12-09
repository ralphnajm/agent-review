//! The agents' plan usage: one entity per agent, written by the agents'
//! connectors (each turn's updates, the background reads) and read by
//! everything that shows or uses usage (the status bar, Settings, the
//! threads paused by a limit, the app's tools).

use serde::{Deserialize, Serialize};

use ar_agents::AgentKind;
use ar_agents::usage::{ResetRequest, UsageStatus, UsageUpdate};

use crate::{Action, Actor, Entity, Reader, Refused, Tx};

/// Outbox effect for a reset the operator confirmed.
pub const APPLY_RESET: &str = "apply_limit_reset";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetAttempt {
    pub idempotency_key: String,
    /// None while the connector is working.
    pub result: Option<Result<(), String>>,
    pub at: i64,
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_attempt: Option<ResetAttempt>,
    /// New tickets don't start on it until then, in Unix seconds: a thread
    /// moved away from it at its limit (`ar_tasks::routing`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<i64>,
}

impl AgentUsage {
    pub fn new(agent: AgentKind) -> Self {
        Self {
            status: UsageStatus::new(agent),
            error: None,
            unsupported: false,
            reset_attempt: None,
            cooldown_until: None,
        }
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
    Record {
        agent: AgentKind,
        update: UsageUpdate,
    },
    /// Reading `agent`'s usage failed.
    ReadFailed {
        agent: AgentKind,
        error: String,
    },
    /// `agent`'s CLI doesn't answer usage reads.
    Unsupported {
        agent: AgentKind,
    },
    /// Usage as `usage.json` kept it, once: none is replaced.
    Import(Vec<UsageStatus>),
    /// Read this agent's usage again now ([`UsageRefresh`]).
    Refresh {
        agent: AgentKind,
    },
    ApplyReset {
        agent: AgentKind,
        request: ResetRequest,
        expected_count: u64,
    },
    ResetFinished {
        agent: AgentKind,
        idempotency_key: String,
        result: Result<(), String>,
    },
    /// New tickets don't start on `agent` until `until` (Unix seconds): the
    /// app moved a thread away from it at its limit. A later time wins.
    Cooldown {
        agent: AgentKind,
        until: i64,
    },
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
            Self::ApplyReset { .. } => "usage.apply_reset",
            Self::ResetFinished { .. } => "usage.reset_finished",
            Self::Cooldown { .. } => "usage.cooldown",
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
                usage.status.limit_resets = None;
                tx.put(&usage);
            }
            Self::Import(statuses) => {
                if tx.read().get::<Imported>("usage").ok().flatten().is_some() {
                    return Ok(());
                }
                for status in statuses {
                    if tx.read().get::<AgentUsage>(&key(status.agent)).ok().flatten().is_none() {
                        tx.put(&AgentUsage { status: status.clone(), ..AgentUsage::new(status.agent) });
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
            Self::ApplyReset { agent, request, expected_count } => {
                if *tx.actor() != Actor::Operator || *agent != AgentKind::Codex {
                    return Err(Refused::NotAllowed("Only the user can apply a Codex reset.".into()));
                }
                let mut usage = current(tx, *agent);
                if usage.reset_attempt.as_ref().is_some_and(|attempt| attempt.result.is_none()) {
                    return Err(Refused::Invalid("A limit reset is already in progress.".into()));
                }
                let available = usage.error.is_none()
                    && !usage.unsupported
                    && usage.status.limit_resets.as_ref().is_some_and(|resets| {
                        resets.account_id == request.account_id
                            && *expected_count > 0
                            && resets.remaining(tx.now()) == *expected_count
                            && resets.can_apply(request.credit_id.as_deref(), tx.now())
                    });
                if !available {
                    return Err(Refused::Invalid("Limit resets changed. Review usage and try again.".into()));
                }
                let payload = serde_json::to_value(request).map_err(|err| Refused::Invalid(err.to_string()))?;
                usage.reset_attempt =
                    Some(ResetAttempt { idempotency_key: request.idempotency_key.clone(), result: None, at: tx.now() });
                tx.put(&usage);
                tx.effect(&key(*agent), APPLY_RESET, payload);
            }
            Self::ResetFinished { agent, idempotency_key, result } => {
                if !matches!(tx.actor(), Actor::Connector { name } if *name == key(*agent)) {
                    return Err(Refused::NotAllowed("Only the agent's connector can finish a reset.".into()));
                }
                let mut usage = current(tx, *agent);
                if let Some(attempt) = &mut usage.reset_attempt
                    && attempt.idempotency_key == *idempotency_key
                    && attempt.result.is_none()
                {
                    attempt.result = Some(result.clone());
                    attempt.at = tx.now();
                    tx.put(&usage);
                }
            }
            Self::Cooldown { agent, until } => {
                if *tx.actor() != Actor::App {
                    return Err(Refused::NotAllowed("Only Agent Hub puts an agent in cooldown.".into()));
                }
                let mut usage = current(tx, *agent);
                if usage.cooldown_until.is_none_or(|known| known < *until) {
                    usage.cooldown_until = Some(*until);
                    tx.put(&usage);
                }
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

    #[test]
    fn a_cooldown_is_the_apps_and_the_later_one_stays() {
        let hub = Hub::in_memory().unwrap();
        let cooldown = |until| UsageAction::Cooldown { agent: AgentKind::Claude, until };
        assert!(hub.apply(&Actor::Operator, &cooldown(500)).is_err());
        hub.apply(&Actor::App, &cooldown(500)).unwrap();
        hub.apply(&Actor::App, &cooldown(300)).unwrap();
        assert_eq!(hub.read(|read| Ok(claude(read))).unwrap().cooldown_until, Some(500));
        // What the agent says later leaves it.
        let connector = Actor::Connector { name: "claude".into() };
        hub.apply(&connector, &UsageAction::Record { agent: AgentKind::Claude, update: update(3.) }).unwrap();
        assert_eq!(hub.read(|read| Ok(claude(read))).unwrap().cooldown_until, Some(500));
        hub.apply(&Actor::App, &cooldown(900)).unwrap();
        assert_eq!(hub.read(|read| Ok(claude(read))).unwrap().cooldown_until, Some(900));
    }

    fn codex_resets() -> UsageUpdate {
        UsageUpdate {
            limit_resets: Some(ar_agents::usage::LimitResets {
                available_count: 2,
                resets: ["one", "two"]
                    .map(|id| ar_agents::usage::LimitReset {
                        id: Some(id.into()),
                        windows: vec!["Full reset (Weekly + 5 hr)".into()],
                        expires_at: None,
                        count: 1,
                        can_apply: true,
                    })
                    .into(),
                account_id: Some("account".into()),
                apply_next: false,
            }),
            ..update(100.)
        }
    }

    fn apply(credit: &str, expected_count: u64, key: &str) -> UsageAction {
        UsageAction::ApplyReset {
            agent: AgentKind::Codex,
            request: ResetRequest {
                account_id: Some("account".into()),
                credit_id: Some(credit.into()),
                idempotency_key: key.into(),
            },
            expected_count,
        }
    }

    fn codex(read: &Reader<'_>) -> AgentUsage {
        read.get::<AgentUsage>("codex").unwrap().unwrap()
    }

    #[test]
    fn a_confirmed_reset_goes_out_once_and_its_outcome_is_kept() {
        let hub = Hub::in_memory().unwrap();
        let connector = Actor::Connector { name: "codex".into() };
        hub.apply(&connector, &UsageAction::Record { agent: AgentKind::Codex, update: codex_resets() }).unwrap();
        // Only the user spends a reset, and only one the agent still lists, as many as the dialog said.
        assert!(hub.apply(&Actor::App, &apply("one", 2, "a")).is_err());
        assert!(hub.apply(&Actor::Operator, &apply("gone", 2, "a")).is_err());
        assert!(hub.apply(&Actor::Operator, &apply("one", 3, "a")).is_err());
        assert_eq!(hub.pending_effects("codex").unwrap().len(), 0);
        hub.apply(&Actor::Operator, &apply("one", 2, "a")).unwrap();
        let effects = hub.pending_effects("codex").unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].kind, APPLY_RESET);
        assert_eq!(effects[0].payload["credit_id"], "one");
        // A second click while it's applying is refused.
        assert!(hub.apply(&Actor::Operator, &apply("two", 2, "b")).is_err());
        let attempt = hub.read(|read| Ok(codex(read))).unwrap().reset_attempt.unwrap();
        assert_eq!((attempt.idempotency_key.as_str(), attempt.result), ("a", None));
        // Only the connector finishes it, and only the attempt it took.
        let finished = |key: &str| UsageAction::ResetFinished {
            agent: AgentKind::Codex,
            idempotency_key: key.into(),
            result: Err("No Codex usage window is eligible for a reset.".into()),
        };
        assert!(hub.apply(&Actor::Operator, &finished("a")).is_err());
        hub.apply(&connector, &finished("b")).unwrap();
        assert_eq!(hub.read(|read| Ok(codex(read))).unwrap().reset_attempt.unwrap().result, None);
        hub.apply(&connector, &finished("a")).unwrap();
        let attempt = hub.read(|read| Ok(codex(read))).unwrap().reset_attempt.unwrap();
        assert_eq!(attempt.result, Some(Err("No Codex usage window is eligible for a reset.".into())));
        // Then another one can go.
        hub.apply(&Actor::Operator, &apply("two", 2, "b")).unwrap();
    }
}
