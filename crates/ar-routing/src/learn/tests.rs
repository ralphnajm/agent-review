use crate::is_fable;
use ar_agents::ModelOption;

use super::*;

/// `runs` simulated finished runs, `done` of them done and `reworked` needing
/// rework, each reporting `cost` dollars.
fn outcomes(runs: u32, done: u32, reworked: u32, cost: f64) -> Evidence {
    let mut evidence = Evidence::default();
    for run in 0..runs {
        // Cost in billionths, as the agents report it.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let usage = WorkUsage { tokens: None, cost_usd_nanos: Some((cost * 1e9).round() as u64) };
        evidence.add(Evidence::run(run < done, run < reworked, usage));
    }
    evidence
}

fn option(id: &str, model: &str) -> ModelOption {
    let efforts = ["low", "medium", "high", "xhigh", "max", "ultra"].map(str::to_owned).to_vec();
    ModelOption { id: id.into(), model: Some(model.into()), name: id.into(), efforts }
}

fn offered(claude_limited: bool, codex_limited: bool) -> Vec<Offered> {
    vec![
        Offered::new(AgentKind::Claude, claude_limited, vec![option("opus", OPUS), option("fable", FABLE)]),
        Offered::new(AgentKind::Codex, codex_limited, vec![option(SOL, SOL), option(ASTRA, ASTRA)]),
    ]
}

/// A policy whose next start of each kind is the one that explores.
fn due(mut policy: Policy) -> Policy {
    for kind in WorkKind::ALL {
        for _ in 1..EXPLORE_EVERY {
            policy.started(kind);
        }
    }
    policy
}

const SOL_MEDIUM: Pick = codex(SOL, "medium");
const OPUS_MEDIUM: Pick = claude(OPUS, "medium");
const SOL_LOW: Pick = codex(SOL, "low");

#[test]
fn candidates_start_with_the_preset_and_stay_in_the_pool_with_fable_at_medium_at_most() {
    let pool = [SOL, ASTRA, OPUS, FABLE];
    for kind in WorkKind::ALL {
        let candidates = candidates(kind);
        assert_eq!(&candidates[..2], &[preset(kind).pick, preset(kind).fallback], "{kind:?}");
        for pick in candidates {
            assert!(pool.contains(&pick.model), "{kind:?} {pick:?}");
            if is_fable(pick.model) {
                assert!(matches!(pick.effort, "low" | "medium"), "{kind:?} {pick:?}");
            }
            assert_eq!(candidates.iter().filter(|other| *other == pick).count(), 1, "{kind:?} {pick:?}");
        }
    }
}

#[test]
fn recorded_models_count_as_the_pool_model_they_are() {
    assert_eq!(pool_model("opus"), Some(OPUS));
    assert_eq!(pool_model(OPUS), Some(OPUS));
    assert_eq!(pool_model("claude-fable-5-2[1m]"), Some(FABLE));
    assert_eq!(pool_model("gpt-6.1-sol"), None);
    assert_eq!(pool_model("claude-sonnet-5-5"), None);
    assert_eq!(pool_model("default"), None);
    assert_eq!(candidate(WorkKind::SmallFix, AgentKind::Claude, "opus", "medium"), Some(OPUS_MEDIUM));
    assert_eq!(candidate(WorkKind::SmallFix, AgentKind::Claude, "opus", "xhigh"), None);
    assert_eq!(candidate(WorkKind::Design, AgentKind::Claude, "fable", "high"), None);
}

#[test]
fn nothing_changes_below_the_run_threshold() {
    // The preset did badly in 7 runs; the other did well in many.
    let mut policy = Policy::default();
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, outcomes(MIN_RUNS - 1, 1, 6, 0.1));
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(30, 30, 0, 0.1));
    assert_eq!(policy.reconsider(WorkKind::SmallFix), None);

    // Both well past it on one side, but the better one short of it.
    let mut policy = Policy::default();
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, outcomes(30, 10, 20, 0.1));
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(MIN_RUNS - 1, 7, 0, 0.1));
    assert_eq!(policy.reconsider(WorkKind::SmallFix), None);
}

#[test]
fn a_clear_margin_changes_the_pick_and_the_fallback_moves_to_the_other_vendor() {
    let mut policy = Policy::default();
    let before = outcomes(MIN_RUNS, 5, 4, 0.20);
    let after = outcomes(MIN_RUNS, 8, 1, 0.24);
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, before);
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, after);
    let change = policy.reconsider(WorkKind::SmallFix).unwrap();
    assert_eq!(change, Change { kind: WorkKind::SmallFix, from: SOL_MEDIUM, to: OPUS_MEDIUM, before, after });
    assert_eq!(
        change.to_string(),
        "small fix: Sol · medium → Opus 5.5 · medium (Sol · medium: 8 runs, 63% done, 50% rework, $0.20 a run; \
         Opus 5.5 · medium: 8 runs, 100% done, 13% rework, $0.24 a run)"
    );

    assert!(policy.learn(WorkKind::SmallFix, change.to));
    assert_eq!(policy.preset(WorkKind::SmallFix), Preset { pick: OPUS_MEDIUM, fallback: SOL_MEDIUM });
    assert_eq!(
        policy.resolve(WorkKind::SmallFix, None, &offered(false, false), true),
        Some(Route {
            agent: AgentKind::Claude,
            model: Some("opus".into()),
            effort: Some("medium".into()),
            source: Source::Preset
        })
    );
    // At the learned pick's usage limit, the other vendor's.
    assert_eq!(policy.resolve(WorkKind::SmallFix, None, &offered(true, false), true).unwrap().source, Source::Fallback);
    assert_eq!(policy.resolve(WorkKind::SmallFix, None, &offered(true, false), true).unwrap().agent, AgentKind::Codex);
    // The learned pick holds until another beats it by the margin.
    assert_eq!(policy.reconsider(WorkKind::SmallFix), None);
}

#[test]
fn the_best_of_several_clearly_better_picks_wins() {
    let mut policy = Policy::default();
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, outcomes(10, 5, 5, 0.2));
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(10, 8, 3, 0.2));
    policy.record(WorkKind::SmallFix, SOL_LOW, outcomes(10, 9, 1, 0.1));
    assert_eq!(policy.reconsider(WorkKind::SmallFix).unwrap().to, SOL_LOW);
}

#[test]
fn nothing_changes_without_a_clear_margin() {
    // Better, but by less than the margin.
    let mut policy = Policy::default();
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, outcomes(10, 7, 3, 0.2));
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(10, 8, 2, 0.2));
    assert_eq!(policy.reconsider(WorkKind::SmallFix), None);

    // More done, but more rework.
    let mut policy = Policy::default();
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, outcomes(10, 5, 2, 0.2));
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(10, 10, 3, 0.2));
    assert_eq!(policy.reconsider(WorkKind::SmallFix), None);

    // Clearly better, but at three times the cost: not worth it.
    let mut policy = Policy::default();
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, outcomes(10, 6, 4, 0.1));
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(10, 9, 1, 0.3));
    assert_eq!(policy.reconsider(WorkKind::SmallFix), None);
    // The same gain at a little more cost is.
    let mut policy = Policy::default();
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, outcomes(10, 6, 4, 0.1));
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(10, 9, 1, 0.15));
    assert_eq!(policy.reconsider(WorkKind::SmallFix).unwrap().to, OPUS_MEDIUM);
}

#[test]
fn a_learned_pick_goes_back_to_the_floor_when_the_built_in_one_beats_it() {
    let mut policy = Policy::default();
    assert!(policy.learn(WorkKind::SmallFix, OPUS_MEDIUM));
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(10, 5, 5, 0.2));
    policy.record(WorkKind::SmallFix, SOL_MEDIUM, outcomes(10, 9, 1, 0.2));
    let change = policy.reconsider(WorkKind::SmallFix).unwrap();
    assert_eq!((change.from, change.to), (OPUS_MEDIUM, SOL_MEDIUM));
    assert!(policy.learn(WorkKind::SmallFix, change.to));
    assert_eq!(policy.learned(WorkKind::SmallFix), None);
    assert_eq!(policy.preset(WorkKind::SmallFix), preset(WorkKind::SmallFix));
}

#[test]
fn exploration_only_happens_on_low_risk_kinds_one_start_in_ten() {
    let offered = offered(false, false);
    let mut policy = Policy::default();
    for kind in WorkKind::ALL {
        let mut explored = Vec::new();
        for start in 1..=3 * EXPLORE_EVERY {
            let route = policy.resolve(kind, None, &offered, true).unwrap();
            if route.source == Source::Exploration {
                let pick = policy.explore(kind, &offered).unwrap();
                assert_ne!(pick, policy.pick(kind));
                assert!(candidates(kind).contains(&pick));
                assert_eq!(route.agent, pick.agent);
                explored.push(start);
            } else {
                assert_eq!(policy.explore(kind, &offered), None);
            }
            policy.started(kind);
        }
        let expected = if is_low_risk(kind) { vec![10, 20, 30] } else { vec![] };
        assert_eq!(explored, expected, "{kind:?}");
    }
    assert!([WorkKind::SmallFix, WorkKind::Refactor, WorkKind::Review].into_iter().all(is_low_risk));
    assert!(!is_low_risk(WorkKind::Design));
    assert!(!is_low_risk(WorkKind::Debugging));

    let policy = due(Policy::default());
    // A ticket naming its agent isn't explored with.
    let explicit = Explicit { agent: AgentKind::Codex, model: None, effort: None };
    let route = policy.resolve(WorkKind::SmallFix, Some(&explicit), &offered, true).unwrap();
    assert_eq!(route.source, Source::Override);
    // Nor one that may not explore (started before, or in a thread it was given).
    assert_eq!(policy.resolve(WorkKind::SmallFix, None, &offered, false).unwrap().source, Source::Preset);
    assert_eq!(policy.resolve(WorkKind::SmallFix, None, &offered, true).unwrap().source, Source::Exploration);
}

#[test]
fn exploration_tries_the_least_measured_usable_alternative_until_there_is_enough() {
    let mut policy = due(Policy::default());
    let offered_both = offered(false, false);
    policy.record(WorkKind::SmallFix, OPUS_MEDIUM, outcomes(3, 3, 0, 0.2));
    policy.record(WorkKind::SmallFix, SOL_LOW, outcomes(1, 1, 0, 0.1));
    // Astra medium has none yet.
    assert_eq!(policy.explore(WorkKind::SmallFix, &offered_both), Some(codex(ASTRA, "medium")));
    policy.record(WorkKind::SmallFix, codex(ASTRA, "medium"), outcomes(2, 2, 0, 0.1));
    assert_eq!(policy.explore(WorkKind::SmallFix, &offered_both), Some(SOL_LOW));
    // Not on an agent at its limit.
    assert_eq!(policy.explore(WorkKind::SmallFix, &offered(false, true)), Some(OPUS_MEDIUM));
    assert_eq!(policy.explore(WorkKind::SmallFix, &offered(true, true)), None);
    // Not a model the agent doesn't offer.
    let no_astra = vec![
        Offered::new(AgentKind::Claude, true, vec![option("opus", OPUS)]),
        Offered::new(AgentKind::Codex, false, vec![option(SOL, SOL)]),
    ];
    assert_eq!(policy.explore(WorkKind::SmallFix, &no_astra), Some(SOL_LOW));
    // Each alternative with enough runs to compare: no more exploring.
    for pick in &candidates(WorkKind::SmallFix)[1..] {
        policy.record(WorkKind::SmallFix, *pick, outcomes(EXPLORE_UNTIL, EXPLORE_UNTIL, 0, 0.1));
    }
    assert_eq!(policy.explore(WorkKind::SmallFix, &offered_both), None);
}

#[test]
fn learning_never_runs_fable_above_medium() {
    let mut policy = Policy::default();
    // Fable high isn't a pick learning can take, however well it would do.
    assert!(!policy.learn(WorkKind::Design, claude(FABLE, "high")));
    assert!(!policy.learn(WorkKind::Design, claude(FABLE, "xhigh")));
    assert_eq!(policy.learned(WorkKind::Design), None);
    // Nor anything outside the pool.
    assert!(!policy.learn(WorkKind::SmallFix, claude("claude-sonnet-5-5", "medium")));

    // Debugging learns Fable medium from the evidence: it runs at medium.
    policy.record(WorkKind::Debugging, codex(ASTRA, "high"), outcomes(10, 5, 5, 0.3));
    policy.record(WorkKind::Debugging, claude(FABLE, "medium"), outcomes(10, 10, 0, 0.3));
    let change = policy.reconsider(WorkKind::Debugging).unwrap();
    assert!(policy.learn(WorkKind::Debugging, change.to));
    let route = policy.resolve(WorkKind::Debugging, None, &offered(false, false), true).unwrap();
    assert_eq!((route.model.as_deref(), route.effort.as_deref()), (Some("fable"), Some("medium")));
    // An explicit Fable high on a learned kind is still kept to medium.
    let explicit = Explicit { agent: AgentKind::Claude, model: Some("fable".into()), effort: Some("max".into()) };
    let route = policy.resolve(WorkKind::Debugging, Some(&explicit), &offered(false, false), true).unwrap();
    assert_eq!(route.effort.as_deref(), Some("medium"));
    // Exploring on a low-risk kind never reaches Fable above medium either.
    for kind in WorkKind::ALL.into_iter().filter(|kind| is_low_risk(*kind)) {
        for pick in candidates(kind) {
            assert!(!is_fable(pick.model) || pick.effort == "medium" || pick.effort == "low");
        }
    }
}
