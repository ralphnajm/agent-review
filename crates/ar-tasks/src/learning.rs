//! Learning: the picks tickets run with, adjusted silently from how this
//! user's own work turned out ([`ar_routing::learn`]), over the recorded
//! routing history ([`crate::routing_history`]).
//!
//! What learning chose is kept as one [`Learned`] entity per kind of work,
//! on top of the built-in presets, which stay the floor: a kind without one,
//! or with a pick that's no longer a candidate, runs with its built-in pick.
//! [`learn`] reconsiders every kind and logs each change with its evidence;
//! [`reset`] puts every kind back on the floor, with its evidence starting afresh.

use std::sync::{Mutex, PoisonError};

use ar_agents::AgentKind;
use ar_data::{Action, Actor, Entity, Error, Hub, Reader, Refused, Tx};
use ar_routing::learn::{self, Change, Evidence, Policy};
use ar_routing::{Pick, Source, WorkKind};
use serde::{Deserialize, Serialize};

use crate::data::invalid;
use crate::routing_history::Work;

/// What learning chose for a kind of work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Learned {
    pub kind: WorkKind,
    /// The pick it runs with; none for its built-in pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick: Option<LearnedPick>,
    /// Unix seconds: work started before then isn't evidence (since a reset).
    #[serde(default)]
    pub since: i64,
    /// Unix seconds.
    pub changed_at: i64,
}

/// A learned pick, as kept: the pool model as its agent reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedPick {
    pub agent: AgentKind,
    pub model: String,
    pub effort: String,
}

impl Entity for Learned {
    const KIND: &'static str = "routing_learned";

    fn id(&self) -> String {
        self.kind.name().to_owned()
    }
}

impl Learned {
    fn new(kind: WorkKind, pick: Pick, since: i64, at: i64) -> Self {
        let pick = (pick != ar_routing::preset(kind).pick).then(|| LearnedPick {
            agent: pick.agent,
            model: pick.model.to_owned(),
            effort: pick.effort.to_owned(),
        });
        Self { kind, pick, since, changed_at: at }
    }
}

/// The picks tickets run with: the learned ones over the built-in presets,
/// with the evidence of every finished cycle the app picked for since the
/// kind's last reset. A cycle counts for its first pick, with the rework and
/// usage of the ones after; picks given by hand (overrides) aren't evidence.
/// It counts every start the app routed, for exploring.
pub fn policy(read: &Reader<'_>) -> Result<Policy, Error> {
    let learned = read.all::<Learned>()?;
    let since = |kind: WorkKind| learned.iter().find(|learned| learned.kind == kind).map_or(0, |learned| learned.since);
    let mut policy = Policy::default();
    for entry in &learned {
        if let Some(pick) = &entry.pick
            && let Some(pick) = learn::candidate(entry.kind, pick.agent, &pick.model, &pick.effort)
        {
            policy.learn(entry.kind, pick);
        }
    }
    for work in read.all::<Work>()? {
        let Some(first) = work.picks.first() else { continue };
        if !matches!(first.source, Source::Preset | Source::Fallback | Source::Exploration) {
            continue;
        }
        if let Some(kind) = first.route.kind {
            policy.started(kind);
        }
        let Some(outcome) = work.outcome else { continue };
        let route = &first.route;
        let Some(kind) = route.kind.filter(|kind| first.at >= since(*kind)) else { continue };
        let (Some(model), Some(effort)) = (&route.model, &route.effort) else { continue };
        if let Some(pick) = learn::candidate(kind, route.agent, model, effort) {
            policy.record(kind, pick, Evidence::run(outcome.succeeded, outcome.needed_rework, work.usage()));
        }
    }
    Ok(policy)
}

fn plan(policy: &Policy) -> Vec<Change> {
    WorkKind::ALL.into_iter().filter_map(|kind| policy.reconsider(kind)).collect()
}

/// Reconsiders the pick of every kind of work from the evidence, keeping
/// the changes it calls for and logging each. Writes nothing when none does.
pub fn learn(hub: &Hub) -> Result<Vec<Change>, Error> {
    if hub.read(|read| Ok(plan(&policy(read)?)))?.is_empty() {
        return Ok(Vec::new());
    }
    let action = Learn { changes: Mutex::new(Vec::new()) };
    hub.apply(&Actor::App, &action)?;
    let changes = action.changes.into_inner().unwrap_or_else(PoisonError::into_inner);
    for change in &changes {
        tracing::info!("Routing learned a better pick for {change}");
    }
    Ok(changes)
}

struct Learn {
    changes: Mutex<Vec<Change>>,
}

impl Action for Learn {
    fn name(&self) -> &'static str {
        "routing.learn"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let changes = plan(&policy(&tx.read()).map_err(invalid)?);
        for change in &changes {
            let since = tx.read().get::<Learned>(change.kind.name()).map_err(invalid)?.map_or(0, |old| old.since);
            tx.put(&Learned::new(change.kind, change.to, since, tx.now()));
        }
        *self.changes.lock().unwrap_or_else(PoisonError::into_inner) = changes;
        Ok(())
    }
}

/// Puts every kind of work back on its built-in pick, counting only work
/// started from now on as evidence, and logs the picks it drops.
pub fn reset(hub: &Hub) -> Result<(), Error> {
    let dropped = hub.read(|read| {
        let learned = policy(read)?;
        Ok(WorkKind::ALL
            .into_iter()
            .filter_map(|kind| learned.learned(kind).map(|pick| format!("{}: {}", kind.label(), learn::describe(pick))))
            .collect::<Vec<_>>())
    })?;
    hub.apply(&Actor::App, &Reset)?;
    if dropped.is_empty() {
        tracing::info!("Routing reset to the built-in presets");
    } else {
        tracing::info!("Routing reset to the built-in presets, dropping {}", dropped.join(", "));
    }
    Ok(())
}

struct Reset;

impl Action for Reset {
    fn name(&self) -> &'static str {
        "routing.reset"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let now = tx.now();
        for kind in WorkKind::ALL {
            tx.put(&Learned::new(kind, ar_routing::preset(kind).pick, now, now));
        }
        Ok(())
    }
}
