//! The `usage_status` tool: every agent's plan usage, from the app's local
//! copy (`ar_data::usage`), so agents and bots can see the limits and pick
//! an agent with room.

use serde_json::{Value, json};

use ar_agents::usage::UsageStatus;

/// The tool's name.
pub const TOOL: &str = "usage_status";

/// The tool, as `tools/list` lists it.
pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "How much of their plans' usage limits the agents Agent Hub runs have used, and when the limits reset, as Agent Hub last read them from each agent (it reads them every few minutes and after every turn). For each agent: used_percent, the share of its tightest current window used (0-100; 100 while limited); limited, true while the agent refuses work, with limited_until (ISO 8601, null when unknown); windows, each with its label (such as 5-hour or Weekly), used_percent, resets_at and resets_in_minutes; credits, paid usage past the plan's limits, when the agent reports it; limit_resets, the available count and any listed banked resets with their windows and expiry, when the agent reports them; read_at, when this was read. Read-only. Use it to know whether you or another agent has room before starting long work or delegating, and to pick an agent with headroom for a task, such as assigning a task away from an agent that's limited.",
        "inputSchema": { "type": "object", "properties": {} },
        "annotations": { "readOnlyHint": true },
    })
}

/// Unix seconds as ISO 8601.
fn iso(seconds: i64) -> Option<String> {
    jiff::Timestamp::from_second(seconds).ok().map(|at| at.to_string())
}

/// What the tool answers: every agent's usage at `now`, as JSON.
pub fn report(statuses: &[UsageStatus], now: i64) -> String {
    let agents: Vec<Value> = statuses
        .iter()
        .map(|status| {
            let windows: Vec<Value> = status
                .windows
                .iter()
                .map(|window| {
                    json!({
                        "label": window.label,
                        "used_percent": window.used_at(now).round(),
                        "resets_at": window.resets_at.and_then(iso),
                        "resets_in_minutes": window.resets_at.map(|at| (at - now).max(0) / 60),
                    })
                })
                .collect();
            let limit_resets = status.limit_resets.as_ref().map(|summary| {
                let resets: Vec<_> = summary.available(now).map(|reset| json!({
                    "id": reset.id,
                    "windows": reset.windows,
                    "expires_at": reset.expires_at.and_then(iso),
                    "count": reset.count,
                })).collect();
                json!({ "available_count": summary.remaining(now), "resets": resets })
            });
            json!({
                "agent": status.agent.name(),
                "plan": status.plan,
                "used_percent": status.used_percent(now).map(f64::round),
                "limited": status.is_limited(now),
                "limited_until": status.limited_until(now).and_then(iso),
                "limit_reason": status.limited.as_ref().filter(|_| status.is_limited(now)).and_then(|limited| limited.reason.clone()),
                "windows": windows,
                "credits": status.credits,
                "limit_resets": limit_resets,
                "read_at": iso(status.read_at),
            })
        })
        .collect();
    if agents.is_empty() {
        return "Agent Hub hasn't read any agent's usage yet.".to_owned();
    }
    serde_json::to_string_pretty(&json!({ "now": iso(now), "agents": agents })).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use ar_agents::AgentKind;
    use ar_agents::usage::{UsageUpdate, UsageWindow};

    use super::*;

    #[test]
    fn reports_each_agents_tightest_window_and_limit() {
        let window = |id: &str, label: &str, used, resets_at| UsageWindow {
            id: id.into(),
            label: label.into(),
            used_percent: used,
            resets_at: Some(resets_at),
        };
        let now = 1_796_131_652;
        let claude = UsageStatus::from_update(
            AgentKind::Claude,
            UsageUpdate {
                windows: vec![
                    window("five_hour", "5-hour", 34.2, now + 3600),
                    window("seven_day", "Weekly", 45.0, now + 86_400),
                ],
                complete: true,
                limited: Some(false),
                ..UsageUpdate::default()
            },
            now,
        );
        let codex = UsageStatus::from_update(
            AgentKind::Codex,
            UsageUpdate {
                windows: vec![window("primary", "5-hour", 100.0, now + 656)],
                complete: true,
                limited: Some(true),
                reason: Some("Out of credits".into()),
                ..UsageUpdate::default()
            },
            now,
        );
        let answer: Value = serde_json::from_str(&report(&[claude, codex], now)).unwrap();
        let agents = answer["agents"].as_array().unwrap();
        assert_eq!(agents[0]["agent"], "Claude Code");
        assert_eq!(agents[0]["used_percent"], 45.0);
        assert_eq!(agents[0]["limited"], false);
        assert_eq!(agents[0]["windows"][0]["resets_in_minutes"], 60);
        assert_eq!(agents[1]["limited"], true);
        assert_eq!(agents[1]["limited_until"], "2026-12-01T13:38:28Z");
        assert_eq!(agents[1]["limit_reason"], "Out of credits");
        assert_eq!(report(&[], now), "Agent Hub hasn't read any agent's usage yet.");
    }
}
