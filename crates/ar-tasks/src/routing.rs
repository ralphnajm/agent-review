//! The agent a task starts with, picked from its kind of work
//! ([`ar_routing`]) when it states one.
//!
//! A task with a kind and no agent gets the preset's pick (or its fallback);
//! one whose agent was given keeps it, as an override, with what it leaves
//! out filled in from the preset. The app's own earlier pick is made again at
//! each start, as the agents' usage may have changed since. A task with
//! neither starts as it is. Fable is kept to medium effort on every path.

use ar_routing::{Explicit, Offered, Route, Source};

use crate::model::{AgentSpec, Task, TaskKind};
use crate::tasks::Op;

/// What `task` starts with among the agents `offered`, and where that came
/// from. None when it states no kind of work and names no agent, or when
/// none of the agents it could run with is installed.
pub fn route(task: &Task, offered: &[Offered]) -> Option<Route> {
    if task.kind != TaskKind::Work {
        return None;
    }
    let explicit = task
        .agent
        .as_ref()
        .filter(|_| !matches!(task.routed, Some(Source::Preset | Source::Fallback | Source::Exploration)))
        .map(|spec| Explicit { agent: spec.kind, model: spec.model.clone(), effort: spec.effort.clone() });
    match (task.work, explicit) {
        (Some(kind), explicit) => ar_routing::resolve(kind, explicit.as_ref(), offered),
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
    let route = route(task, offered)?;
    let agent = AgentSpec { kind: route.agent, model: route.model, effort: route.effort };
    if task.agent.as_ref() == Some(&agent) && (task.work.is_none() || task.routed == Some(route.source)) {
        return None;
    }
    Some(Op::Route { id: task.id, agent, source: route.source })
}
