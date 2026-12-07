use super::*;

fn option(id: &str, model: &str, efforts: &[&str]) -> ModelOption {
    ModelOption {
        id: id.into(),
        model: Some(model.into()),
        name: id.into(),
        efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
    }
}

const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const CODEX_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

/// Claude Code's catalog as it reports it: aliases and variants of one model.
fn claude_models() -> Vec<ModelOption> {
    vec![
        option("default", OPUS, CLAUDE_EFFORTS),
        option("opus", OPUS, CLAUDE_EFFORTS),
        option("fable", FABLE, CLAUDE_EFFORTS),
        option("claude-fable-5-2[1m]", FABLE, CLAUDE_EFFORTS),
        option("sonnet", "claude-sonnet-5-5", CLAUDE_EFFORTS),
    ]
}

fn codex_models() -> Vec<ModelOption> {
    vec![
        option(SOL, SOL, CODEX_EFFORTS),
        option(ASTRA, ASTRA, CODEX_EFFORTS),
        option("gpt-6.1-sol", "gpt-6.1-sol", CODEX_EFFORTS),
    ]
}

fn both() -> Vec<Offered> {
    vec![Offered::new(AgentKind::Claude, false, claude_models()), Offered::new(AgentKind::Codex, false, codex_models())]
}

fn route(agent: AgentKind, model: &str, effort: &str, source: Source) -> Route {
    Route { agent, model: Some(model.into()), effort: Some(effort.into()), source }
}

#[test]
fn each_kind_runs_with_its_pick_in_the_agents_catalog() {
    use AgentKind::{Claude, Codex};
    let expected = [
        (WorkKind::SmallFix, Codex, SOL, "medium"),
        (WorkKind::Refactor, Codex, SOL, "high"),
        (WorkKind::Feature, Claude, "opus", "high"),
        (WorkKind::Design, Claude, "fable", "medium"),
        (WorkKind::Debugging, Codex, ASTRA, "high"),
        (WorkKind::Ui, Claude, "opus", "high"),
        (WorkKind::LongRun, Claude, "opus", "high"),
        (WorkKind::Parallel, Codex, SOL, "ultra"),
        (WorkKind::Review, Claude, "opus", "high"),
    ];
    assert_eq!(expected.len(), WorkKind::ALL.len());
    for (kind, agent, model, effort) in expected {
        assert_eq!(resolve(kind, None, &both()), Some(route(agent, model, effort, Source::Preset)), "{kind:?}");
    }
}

#[test]
fn every_preset_falls_back_to_the_other_vendor() {
    for kind in WorkKind::ALL {
        let preset = preset(kind);
        assert_ne!(preset.pick.agent, preset.fallback.agent, "{kind:?}");
        for pick in [preset.pick, preset.fallback] {
            assert!([SOL, ASTRA, OPUS, FABLE].contains(&pick.model), "{kind:?} leaves the pool");
        }
    }
}

#[test]
fn kinds_read_and_write_by_name() {
    for kind in WorkKind::ALL {
        assert_eq!(WorkKind::parse(kind.name()), Some(kind));
        assert_eq!(serde_json::to_value(kind).unwrap(), kind.name());
        assert_ne!(kind.description(), "");
    }
    assert_eq!(WorkKind::parse("bugfix"), None);
}

#[test]
fn a_limited_or_missing_agent_falls_back_to_the_other_vendor() {
    let mut offered = both();
    offered[1].limited = true;
    assert_eq!(
        resolve(WorkKind::SmallFix, None, &offered),
        Some(route(AgentKind::Claude, "opus", "medium", Source::Fallback))
    );
    // Hard debugging falls back to Fable, at medium.
    assert_eq!(
        resolve(WorkKind::Debugging, None, &offered),
        Some(route(AgentKind::Claude, "fable", "medium", Source::Fallback))
    );
    // Not installed at all.
    let claude_only = [Offered::new(AgentKind::Claude, false, claude_models())];
    assert_eq!(
        resolve(WorkKind::Refactor, None, &claude_only),
        Some(route(AgentKind::Claude, "opus", "high", Source::Fallback))
    );
    // Both limited: the pick, which goes on once its limit is gone.
    offered[0].limited = true;
    assert_eq!(
        resolve(WorkKind::SmallFix, None, &offered),
        Some(route(AgentKind::Codex, SOL, "medium", Source::Preset))
    );
    assert_eq!(resolve(WorkKind::SmallFix, None, &[]), None);
}

#[test]
fn a_model_missing_from_the_catalog_becomes_the_nearest_of_the_vendor() {
    // No GPT-6.2 Astra: the latest Astra there is.
    let older = vec![option(SOL, SOL, CODEX_EFFORTS), option("gpt-6-astra", "gpt-6-astra", &["low", "medium", "high"])];
    let offered = [Offered::new(AgentKind::Codex, false, older)];
    assert_eq!(
        resolve(WorkKind::Debugging, None, &offered),
        Some(route(AgentKind::Codex, "gpt-6-astra", "high", Source::Preset))
    );
    // No Astra at all: Sol.
    let offered = [Offered::new(AgentKind::Codex, false, vec![option(SOL, SOL, CODEX_EFFORTS)])];
    assert_eq!(
        resolve(WorkKind::Debugging, None, &offered),
        Some(route(AgentKind::Codex, SOL, "high", Source::Preset))
    );
    // No Fable: Opus, at the same effort.
    let no_fable = vec![option("opus", OPUS, CLAUDE_EFFORTS)];
    let offered = [Offered::new(AgentKind::Claude, false, no_fable)];
    assert_eq!(
        resolve(WorkKind::Design, None, &offered),
        Some(route(AgentKind::Claude, "opus", "medium", Source::Preset))
    );
    // A model without ultra runs at its highest effort below it.
    let no_ultra = vec![option(SOL, SOL, &["low", "medium", "high", "xhigh"])];
    let offered = [Offered::new(AgentKind::Codex, false, no_ultra)];
    assert_eq!(
        resolve(WorkKind::Parallel, None, &offered),
        Some(route(AgentKind::Codex, SOL, "xhigh", Source::Preset))
    );
    // Nothing of the family or near it: the agent's own model.
    let offered = [Offered::new(AgentKind::Codex, false, vec![option("o9", "o9", &[])])];
    assert_eq!(
        resolve(WorkKind::SmallFix, None, &offered),
        Some(Route { agent: AgentKind::Codex, model: None, effort: None, source: Source::Preset })
    );
    // A catalog not known yet: the pick as it is.
    let offered = [Offered::new(AgentKind::Codex, false, Vec::new())];
    assert_eq!(
        resolve(WorkKind::SmallFix, None, &offered),
        Some(route(AgentKind::Codex, SOL, "medium", Source::Preset))
    );
}

#[test]
fn an_explicit_agent_or_model_wins_filled_in_from_the_preset() {
    // The agent alone: its entry in the preset.
    let codex = Explicit { agent: AgentKind::Codex, model: None, effort: None };
    assert_eq!(
        resolve(WorkKind::Design, Some(&codex), &both()),
        Some(route(AgentKind::Codex, ASTRA, "high", Source::Override))
    );
    // Even while it's limited.
    let mut offered = both();
    offered[1].limited = true;
    assert_eq!(
        resolve(WorkKind::SmallFix, Some(&codex), &offered),
        Some(route(AgentKind::Codex, SOL, "medium", Source::Override))
    );
    // A model of its own, with the effort it gives or the agent's own.
    let model = Explicit { agent: AgentKind::Codex, model: Some("gpt-6.1-sol".into()), effort: Some("low".into()) };
    assert_eq!(
        resolve(WorkKind::Refactor, Some(&model), &both()),
        Some(route(AgentKind::Codex, "gpt-6.1-sol", "low", Source::Override))
    );
    let model = Explicit { agent: AgentKind::Codex, model: Some("gpt-6.1-sol".into()), effort: None };
    assert_eq!(
        resolve(WorkKind::Refactor, Some(&model), &both()),
        Some(Route {
            agent: AgentKind::Codex,
            model: Some("gpt-6.1-sol".into()),
            effort: None,
            source: Source::Override
        })
    );
    // The preset's model, named: the preset's effort.
    let model = Explicit { agent: AgentKind::Codex, model: Some(SOL.into()), effort: None };
    assert_eq!(
        resolve(WorkKind::Refactor, Some(&model), &both()),
        Some(route(AgentKind::Codex, SOL, "high", Source::Override))
    );
    // Only an effort.
    let effort = Explicit { agent: AgentKind::Claude, model: None, effort: Some("max".into()) };
    assert_eq!(
        resolve(WorkKind::Review, Some(&effort), &both()),
        Some(route(AgentKind::Claude, "opus", "max", Source::Override))
    );
}

#[test]
fn fable_never_runs_above_medium() {
    // An override asking for Fable high, by alias or by name, or without an effort.
    for (model, effort) in [("fable", Some("high")), (FABLE, Some("max")), ("claude-fable-5-2[1m]", None)] {
        let explicit =
            Explicit { agent: AgentKind::Claude, model: Some(model.into()), effort: effort.map(str::to_owned) };
        let routed = resolve(WorkKind::LongRun, Some(&explicit), &both()).unwrap();
        assert_eq!(routed.effort.as_deref(), Some("medium"), "{model}");
        assert_eq!(routed.source, Source::Override);
    }
    // Lower efforts stay.
    let low = Explicit { agent: AgentKind::Claude, model: Some("fable".into()), effort: Some("low".into()) };
    assert_eq!(resolve(WorkKind::Design, Some(&low), &both()).unwrap().effort.as_deref(), Some("low"));
    // A preset (or a learned pick) asking for more is clamped too.
    let greedy = Preset { pick: claude(FABLE, "xhigh"), fallback: codex(ASTRA, "high") };
    assert_eq!(resolve_from(greedy, None, &both()), Some(route(AgentKind::Claude, "fable", "medium", Source::Preset)));
    // An unknown catalog, too.
    let offered = [Offered::new(AgentKind::Claude, false, Vec::new())];
    assert_eq!(resolve_from(greedy, None, &offered), Some(route(AgentKind::Claude, FABLE, "medium", Source::Preset)));
    // So is an agent whose own model is Fable, when the ticket names no model.
    let mut offered = both();
    offered[0].default_model = Some(FABLE.into());
    let agent_only =
        Route { agent: AgentKind::Claude, model: None, effort: Some("xhigh".into()), source: Source::Override };
    assert_eq!(clamp(agent_only, &offered).effort.as_deref(), Some("medium"));
    // Other models keep their effort.
    let opus = route(AgentKind::Claude, "opus", "max", Source::Override);
    assert_eq!(clamp(opus.clone(), &both()), opus);
}

#[test]
fn pool_models_have_short_names() {
    assert_eq!(short_name(SOL), Some("Sol"));
    assert_eq!(short_name(FABLE), Some("Fable 5.2"));
    assert_eq!(short_name("gpt-5"), None);
    assert_eq!(runs("opus", &claude_models()), OPUS);
    assert_eq!(runs("unknown", &claude_models()), "unknown");
}
