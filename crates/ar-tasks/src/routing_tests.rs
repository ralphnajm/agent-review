use super::*;
use ar_agents::usage::Limited;

const NOW: i64 = 1_000_000;
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

fn window(id: &str, label: &str, used: f64, resets_in: i64) -> UsageWindow {
    UsageWindow { id: id.into(), label: label.into(), used_percent: used, resets_at: Some(NOW + resets_in) }
}

/// An agent with its 5-hour window at `short` percent and its weekly one at
/// `weekly`, resetting in 2 hours and `week_resets_in` seconds.
fn vendor(agent: AgentKind, short: f64, weekly: f64, week_resets_in: i64) -> Vendor {
    let (short_id, weekly_id) = match agent {
        AgentKind::Claude => ("five_hour", "seven_day"),
        AgentKind::Codex => ("primary", "secondary"),
    };
    let mut usage = UsageStatus::new(agent);
    usage.windows =
        vec![window(short_id, "5-hour", short, 2 * HOUR), window(weekly_id, "Weekly", weekly, week_resets_in)];
    usage.read_at = NOW;
    Vendor { agent, usage: Some(usage) }
}

fn claude(short: f64) -> Vendor {
    vendor(AgentKind::Claude, short, 10.0, 3 * DAY)
}

fn codex(short: f64) -> Vendor {
    vendor(AgentKind::Codex, short, 10.0, 3 * DAY)
}

fn limited(mut vendor: Vendor, until: Option<i64>) -> Vendor {
    let usage = vendor.usage.as_mut().unwrap();
    // Its 5-hour window is used up, and resets as the limit ends.
    usage.windows[0].used_percent = 100.0;
    usage.windows[0].resets_at = until;
    usage.limited = Some(Limited { until, reason: None });
    vendor
}

fn clock(at: i64) -> String {
    format!("+{}m", (at - NOW) / 60)
}

#[test]
fn the_other_agent_is_offered_when_available_and_has_room() {
    let source = limited(claude(0.0), Some(NOW + HOUR));
    let offer_codex = |other| offer(AgentKind::Claude, &[source.clone(), other], NOW);
    assert_eq!(
        source.limit(NOW).unwrap().text(AgentKind::Claude, clock),
        "Claude Code hit its 5-hour limit (resets +60m)"
    );
    assert_eq!(offer(AgentKind::Claude, std::slice::from_ref(&source), NOW), None);
    assert_eq!(offer_codex(codex(84.0)), Some(AgentKind::Codex));
    assert_eq!(offer_codex(codex(85.0)), None);
    assert_eq!(offer_codex(limited(codex(0.0), None)), None);

    let mut scoped = codex(84.0);
    scoped.usage.as_mut().unwrap().windows.push(window("model:astra", "Astra", 100.0, DAY));
    assert_eq!(offer_codex(scoped), Some(AgentKind::Codex));
}
