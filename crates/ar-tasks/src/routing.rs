//! The agent a task that names none starts with ([`Task::any_agent`]).
//!
//! Agent Hub has no routing of its own beyond the vendor: each agent runs
//! its own defaults for a ticket's work (the adapters' ticket profiles), and
//! a model or effort named on the ticket is used as it is. Until the vendor
//! is chosen from what each subscription has left ([`vendor`] is the place),
//! it's the agent with more of its tightest usage window left.

use ar_agents::AgentKind;

use crate::model::{AgentSpec, Task};
use crate::tasks::Op;

/// An agent the user has on, with how much of its tightest usage window it
/// has used, in percent (100 while it's limited), when known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Offered {
    pub agent: AgentKind,
    pub used: Option<f64>,
}

/// The agent a task that names none goes to, among those `offered`: the one
/// that has used less of its tightest window (unknown counts as none used),
/// or Claude Code on a tie. None when no agent is on.
pub fn vendor(offered: &[Offered]) -> Option<AgentKind> {
    let used = |offer: &Offered| offer.used.unwrap_or(0.0);
    offered
        .iter()
        .min_by(|a, b| {
            used(a)
                .total_cmp(&used(b))
                .then_with(|| (b.agent == AgentKind::Claude).cmp(&(a.agent == AgentKind::Claude)))
        })
        .map(|offer| offer.agent)
}

/// The op giving `task` the agent it starts with, applied by the app as it
/// starts it: for a task that names no agent, the [`vendor`] picked again at
/// each start, as usage changes; none when that's the agent it has, when it
/// names its agent, or when no agent is on.
pub fn route_op(task: &Task, offered: &[Offered]) -> Option<Op> {
    if !task.any_agent {
        return None;
    }
    let agent = AgentSpec { kind: vendor(offered)?, model: None, effort: None };
    (task.agent.as_ref() != Some(&agent)).then_some(Op::Route { id: task.id, agent })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(agent: AgentKind, used: Option<f64>) -> Offered {
        Offered { agent, used }
    }

    #[test]
    fn the_agent_with_more_left_of_its_tightest_window_takes_it() {
        let claude = |used| offer(AgentKind::Claude, used);
        let codex = |used| offer(AgentKind::Codex, used);
        assert_eq!(vendor(&[claude(Some(70.0)), codex(Some(20.0))]), Some(AgentKind::Codex));
        assert_eq!(vendor(&[claude(Some(10.0)), codex(Some(20.0))]), Some(AgentKind::Claude));
        // A tie goes to Claude Code, whichever comes first.
        assert_eq!(vendor(&[codex(Some(40.0)), claude(Some(40.0))]), Some(AgentKind::Claude));
        assert_eq!(vendor(&[codex(None), claude(None)]), Some(AgentKind::Claude));
        // Unknown usage counts as none used; a limited agent reports 100.
        assert_eq!(vendor(&[claude(Some(100.0)), codex(None)]), Some(AgentKind::Codex));
        assert_eq!(vendor(&[codex(Some(90.0))]), Some(AgentKind::Codex));
        assert_eq!(vendor(&[]), None);
    }
}
