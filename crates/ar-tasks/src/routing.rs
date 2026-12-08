//! The agent a task starts with, picked from its kind of work
//! ([`ar_routing`]) when it states one.
//!
//! A task with a kind and no agent gets the preset's pick (or its fallback);
//! one whose agent was given keeps it, as an override, with what it leaves
//! out filled in from the preset. The app's own earlier pick is made again at
//! each start, as the agents' usage may have changed since. A task with
//! neither starts as it is. Fable is kept to medium effort on every path.
//!
//! [`route_with`] picks from what learning chose ([`crate::learning`]) and
//! may explore an alternative at a ticket's first start; an exploration's
//! pick then holds at its later starts, while its agent is free.

use ar_routing::learn::Policy;
use ar_routing::{Explicit, Offered, Route, Source};

use crate::model::{AgentSpec, Task, TaskKind};
use crate::tasks::Op;

/// What `task` starts with among the agents `offered`, and where that came
/// from, by the built-in presets. None when it states no kind of work and
/// names no agent, or when none of the agents it could run with is installed.
pub fn route(task: &Task, offered: &[Offered]) -> Option<Route> {
    route_with(task, offered, &Policy::default(), false)
}

/// [`route`] by `policy`: its learned picks, and an exploration when it's
/// due, the ticket hasn't started before and it may `explore` (not in a
/// thread it was given).
pub fn route_with(task: &Task, offered: &[Offered], policy: &Policy, explore: bool) -> Option<Route> {
    if task.kind != TaskKind::Work {
        return None;
    }
    // An exploration holds at later starts, such as for rework, so its run is measured whole.
    if task.work.is_some()
        && task.routed == Some(Source::Exploration)
        && let Some(spec) = &task.agent
        && offered.iter().any(|offer| offer.agent == spec.kind && !offer.limited)
    {
        let route = Route {
            agent: spec.kind,
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            source: Source::Exploration,
        };
        return Some(ar_routing::clamp(route, offered));
    }
    let explicit = task
        .agent
        .as_ref()
        .filter(|_| !matches!(task.routed, Some(Source::Preset | Source::Fallback | Source::Exploration)))
        .map(|spec| Explicit { agent: spec.kind, model: spec.model.clone(), effort: spec.effort.clone() });
    match (task.work, explicit) {
        (Some(kind), explicit) => {
            let explore = explore && task.threads.executing.is_none();
            policy.resolve(kind, explicit.as_ref(), offered, explore)
        }
        // No kind: its agent as it is, only kept to the Fable limit.
        (None, Some(explicit)) => {
            let given = Route {
                agent: explicit.agent,
                model: explicit.model,
                effort: explicit.effort,
                source: Source::Override,
            };
            Some(ar_routing::clamp(given, offered))
        }
        (None, None) => None,
    }
}

/// The op giving `task` the agent it starts with ([`route`]), applied by the
/// app before it starts it; none when that's the agent it has.
pub fn route_op(task: &Task, offered: &[Offered]) -> Option<Op> {
    route_op_with(task, offered, &Policy::default(), false)
}

/// [`route_op`] by `policy` ([`route_with`]).
pub fn route_op_with(task: &Task, offered: &[Offered], policy: &Policy, explore: bool) -> Option<Op> {
    let route = route_with(task, offered, policy, explore)?;
    let agent = AgentSpec { kind: route.agent, model: route.model, effort: route.effort };
    if task.agent.as_ref() == Some(&agent) && (task.work.is_none() || task.routed == Some(route.source)) {
        return None;
    }
    Some(Op::Route { id: task.id, agent, source: route.source })
}
