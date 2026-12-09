use super::*;
use crate::model::{TaskId, ThreadRef};
use ar_agents::usage::{Limited, UsageStatus};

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
    Vendor { agent, usage: Some(usage), cooldown_until: None }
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

fn picked(vendors: &[Vendor]) -> AgentKind {
    pick(vendors, NOW).unwrap().agent
}

fn clock(at: i64) -> String {
    format!("+{}m", (at - NOW) / 60)
}

fn text(vendors: &[Vendor]) -> String {
    let pick = pick(vendors, NOW).unwrap();
    format!("{}: {}", pick.agent.name(), pick.why.text(pick.agent, clock))
}

#[test]
fn with_room_on_both_the_one_with_the_most_left_takes_it() {
    assert_eq!(picked(&[claude(70.0), codex(20.0)]), AgentKind::Codex);
    assert_eq!(picked(&[claude(10.0), codex(30.0)]), AgentKind::Claude);
    assert_eq!(text(&[claude(70.0), codex(20.0)]), "Codex: 80% left, Claude Code 30%");
    // The tightest window decides: Codex's weekly one is nearly used up.
    assert_eq!(picked(&[claude(50.0), vendor(AgentKind::Codex, 5.0, 80.0, 6 * DAY)]), AgentKind::Claude);
    // Even, with the weekly windows resetting together: Claude Code, whichever comes first.
    assert_eq!(picked(&[codex(40.0), claude(40.0)]), AgentKind::Claude);
}

#[test]
fn an_agent_at_85_percent_or_more_is_left_out() {
    assert_eq!(picked(&[claude(91.0), codex(60.0)]), AgentKind::Codex);
    assert_eq!(text(&[claude(91.0), codex(60.0)]), "Codex: Claude Code at 91% of its 5-hour limit");
    assert_eq!(picked(&[claude(85.0), codex(84.0)]), AgentKind::Codex);
    // Just under it, it's headroom like any other.
    assert_eq!(picked(&[claude(84.0), codex(90.0)]), AgentKind::Claude);
    // A window that has reset counts as unused.
    let mut reset = claude(95.0);
    reset.usage.as_mut().unwrap().windows[0].resets_at = Some(NOW - 1);
    assert_eq!(picked(&[reset, codex(30.0)]), AgentKind::Claude);
    // A window of one model doesn't decide the vendor.
    let mut fable = claude(10.0);
    fable.usage.as_mut().unwrap().windows.push(window("model:Fable", "Weekly Fable", 99.0, DAY));
    assert_eq!(picked(&[fable, codex(30.0)]), AgentKind::Claude);
}

#[test]
fn a_limited_agent_is_left_out() {
    let out = limited(claude(10.0), Some(NOW + 90 * 60));
    assert_eq!(picked(&[out.clone(), codex(70.0)]), AgentKind::Codex);
    assert_eq!(text(&[out, codex(70.0)]), "Codex: Claude Code hit its 5-hour limit (resets +90m)");
    // Its time passed: it takes work again.
    let over = limited(claude(10.0), Some(NOW - 1));
    assert_eq!(over.out(NOW), None);
    assert_eq!(picked(&[over, codex(5.0)]), AgentKind::Claude);
}

#[test]
fn an_agent_in_cooldown_is_left_out_until_it_ends() {
    let cooling = Vendor { cooldown_until: Some(NOW + 10 * 60), ..claude(5.0) };
    assert_eq!(picked(&[cooling.clone(), codex(60.0)]), AgentKind::Codex);
    assert_eq!(text(&[cooling.clone(), codex(60.0)]), "Codex: Claude Code back from its limit at +10m");
    assert_eq!(pick(&[cooling, codex(60.0)], NOW + 10 * 60).unwrap().agent, AgentKind::Claude);
}

#[test]
fn within_ten_points_the_weekly_window_that_resets_sooner_wins() {
    // Codex has 8 points more left, but Claude Code's weekly usage is lost in a day.
    let soon = vendor(AgentKind::Claude, 38.0, 20.0, DAY);
    let later = vendor(AgentKind::Codex, 30.0, 20.0, 5 * DAY);
    assert_eq!(picked(&[soon.clone(), later.clone()]), AgentKind::Claude);
    assert_eq!(text(&[soon, later.clone()]), "Claude Code: Weekly limit resets sooner (+1440m) than Codex's");
    // Ten points apart still counts; eleven doesn't.
    assert_eq!(picked(&[vendor(AgentKind::Claude, 40.0, 20.0, DAY), later.clone()]), AgentKind::Claude);
    assert_eq!(picked(&[vendor(AgentKind::Claude, 41.0, 20.0, DAY), later.clone()]), AgentKind::Codex);
    // The one with more left resetting sooner too keeps it.
    let codex_soon = vendor(AgentKind::Codex, 30.0, 20.0, HOUR * 30);
    assert_eq!(picked(&[vendor(AgentKind::Claude, 35.0, 20.0, 4 * DAY), codex_soon]), AgentKind::Codex);
}

#[test]
fn with_one_agent_on_it_takes_every_ticket() {
    assert_eq!(text(&[codex(70.0)]), "Codex: The only agent on");
    assert_eq!(picked(&[claude(80.0)]), AgentKind::Claude);
    assert_eq!(pick(&[], NOW), None);
    // Usage not known yet: it has room as far as anyone knows; one that says comes first.
    let unknown = Vendor { agent: AgentKind::Codex, usage: None, cooldown_until: None };
    assert_eq!(picked(std::slice::from_ref(&unknown)), AgentKind::Codex);
    assert_eq!(text(&[claude(60.0), unknown.clone()]), "Claude Code: 40% left, Codex's usage unknown");
    let none = Vendor { agent: AgentKind::Claude, usage: None, cooldown_until: None };
    assert_eq!(text(&[unknown, none]), "Claude Code: No usage known yet");
}

#[test]
fn with_both_left_out_it_waits_for_the_one_that_frees_up_first() {
    let claude_out = limited(claude(10.0), Some(NOW + 30 * 60));
    let codex_out = limited(codex(10.0), Some(NOW + 90 * 60));
    let pick = pick(&[codex_out.clone(), claude_out.clone()], NOW).unwrap();
    assert_eq!((pick.agent, pick.waits(), pick.waits_until()), (AgentKind::Claude, true, Some(NOW + 30 * 60)));
    assert_eq!(text(&[codex_out.clone(), claude_out]), "Claude Code: Waiting for Claude Code's limit at +30m");
    // A cooldown past the reset keeps it out longer; one near its limit frees up at its reset.
    let cooling = Vendor { cooldown_until: Some(NOW + 100 * 60), ..limited(claude(10.0), Some(NOW + 30 * 60)) };
    assert_eq!(picked(&[cooling, codex_out.clone()]), AgentKind::Codex);
    assert_eq!(picked(&[claude(90.0), codex_out]), AgentKind::Codex);
    // One that doesn't say when comes last.
    let unknown = limited(codex(10.0), None);
    let mut far = claude(10.0);
    far.usage.as_mut().unwrap().windows[1].used_percent = 99.0;
    assert_eq!(picked(&[unknown.clone(), far]), AgentKind::Claude);
    assert_eq!(text(&[unknown]), "Codex: Waiting for Codex's limit: Codex hit its 5-hour limit");
}

fn task(any_agent: bool) -> Task {
    let mut tasks = crate::Tasks::default();
    let new = crate::NewTask { title: "Port".into(), any_agent, agent: (!any_agent).then(spec), ..Default::default() };
    tasks.apply(&crate::Role::Operator, Op::Create(new), 1).unwrap();
    tasks.get(TaskId(1)).unwrap().clone()
}

fn spec() -> AgentSpec {
    AgentSpec { kind: AgentKind::Claude, model: None, effort: None }
}

#[test]
fn a_pinned_ticket_keeps_its_agent_and_waits_at_its_limit() {
    let pinned = task(false);
    let pick = pick(&[claude(95.0), codex(10.0)], NOW);
    assert_eq!(route_op(&pinned, pick.as_ref(), |_| String::new()), None);
    let out = limited(claude(10.0), Some(NOW + HOUR));
    assert_eq!(handover(&pinned, AgentKind::Claude, &[out, codex(10.0)], NOW), None);
}

#[test]
fn a_ticket_naming_none_is_routed_once_and_its_thread_keeps_its_agent() {
    let mut open = task(true);
    let pick = pick(&[claude(95.0), codex(10.0)], NOW);
    let op = route_op(&open, pick.as_ref(), |pick| pick.why.text(pick.agent, clock)).unwrap();
    let codex_spec = AgentSpec { kind: AgentKind::Codex, model: None, effort: None };
    let why = Some("Claude Code at 95% of its 5-hour limit".to_owned());
    assert_eq!(op, Op::Route { id: open.id, agent: codex_spec, why });
    // Started in a thread, it keeps that thread's agent whatever usage says.
    open.threads.executing = Some(ThreadRef { project: "/p".into(), id: "w".into() });
    assert_eq!(route_op(&open, pick.as_ref(), |_| String::new()), None);
    // No agent on.
    open.threads.executing = None;
    assert_eq!(route_op(&open, None, |_| String::new()), None);
}

#[test]
fn a_limited_thread_moves_once_to_an_agent_with_room() {
    let mut open = task(true);
    let out = limited(claude(10.0), Some(NOW + HOUR));
    let (to, left) = handover(&open, AgentKind::Claude, &[out.clone(), codex(40.0)], NOW).unwrap();
    assert_eq!(to, AgentKind::Codex);
    assert_eq!(left.text(AgentKind::Claude, clock), "Claude Code hit its 5-hour limit (resets +60m)");
    assert_eq!(cooldown_until(&left), Some(NOW + HOUR + COOLDOWN_GRACE));
    // Not to one left out too: it waits.
    assert_eq!(handover(&open, AgentKind::Claude, &[out.clone(), codex(90.0)], NOW), None);
    // Nor when its own agent isn't out after all.
    assert_eq!(handover(&open, AgentKind::Claude, &[claude(20.0), codex(10.0)], NOW), None);
    // Moved once, it doesn't move back by itself.
    open.handed_over = true;
    let codex_out = limited(codex(10.0), Some(NOW + HOUR));
    assert_eq!(handover(&open, AgentKind::Codex, &[claude(10.0), codex_out], NOW), None);
}
