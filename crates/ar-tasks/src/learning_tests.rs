//! Learning picks over simulated outcomes in the data layer.

use std::path::PathBuf;

use ar_agents::{AgentKind, ModelOption};
use ar_data::{Action, Actor as DataActor, Hub, Refused, Tx};
use ar_routing::learn::{self, EXPLORE_EVERY, MIN_RUNS};
use ar_routing::{FABLE, OPUS, Offered, SOL, Source, WorkKind};
use serde_json::json;

use crate::data::{self, TaskAction};
use crate::learning::{self, Learned, LearnedPick};
use crate::routing::{route_op_with, route_with};
use crate::routing_history::Work;
use crate::{AgentSpec, NewTask, Op, Role, Status, Task, TaskId, Tasks, ThreadRef};

const PROJECT: &str = "/home/user/projects/demo";

/// Puts entities as they are, for simulating what was recorded.
struct Put<T>(Vec<T>);

impl<T: ar_data::Entity> Action for Put<T> {
    fn name(&self) -> &'static str {
        "test.put"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for entity in &self.0 {
            tx.put(entity);
        }
        Ok(())
    }
}

/// A finished cycle of a ticket of `kind`, started at `at` by the app's pick.
struct Run {
    kind: WorkKind,
    agent: AgentKind,
    model: &'static str,
    effort: &'static str,
    source: Source,
    at: i64,
}

impl Run {
    fn new(kind: WorkKind, agent: AgentKind, model: &'static str, effort: &'static str) -> Self {
        Self { kind, agent, model, effort, source: Source::Preset, at: 1_000 }
    }

    fn source(self, source: Source) -> Self {
        Self { source, ..self }
    }

    fn at(self, at: i64) -> Self {
        Self { at, ..self }
    }

    /// `runs` cycles, `done` of them done and `reworked` needing rework, each
    /// costing `cost` dollars, numbered from `first`.
    fn cycles(&self, first: u64, runs: u64, done: u64, reworked: u64, cost: u64) -> Vec<Work> {
        (0..runs)
            .map(|n| {
                serde_json::from_value(json!({
                    "task": format!("t{}", first + n), "cycle": 1,
                    "picks": [{
                        "kind": self.kind, "agent": self.agent, "model": self.model, "effort": self.effort,
                        "source": self.source, "thread": { "project": PROJECT, "id": format!("w{}", first + n) },
                        "at": self.at, "usage": { "tokens": null, "cost_usd_nanos": cost * 10_000_000 },
                        "usage_limit_pauses": 0,
                    }],
                    "turns": 1, "review_rounds": 0, "review": null, "changes_requested": false,
                    "agent_swapped": false,
                    "outcome": {
                        "finished_at": self.at + 600, "wall_seconds": 600,
                        "succeeded": n < done, "needed_rework": n < reworked,
                    },
                }))
                .unwrap()
            })
            .collect()
    }
}

fn record(hub: &Hub, runs: Vec<Work>) {
    hub.apply(&DataActor::App, &Put(runs)).unwrap();
}

/// Small fixes: Sol medium (the preset) done 5 of 8, half reworked; Opus
/// medium (the fallback, when Codex was limited) done 8 of 8, one reworked,
/// at a similar cost.
fn opus_does_small_fixes_better(hub: &Hub, runs: u64, at: i64) {
    let sol = Run::new(WorkKind::SmallFix, AgentKind::Codex, SOL, "medium").at(at);
    let opus = Run::new(WorkKind::SmallFix, AgentKind::Claude, "opus", "medium").source(Source::Fallback).at(at);
    record(hub, sol.cycles(at.unsigned_abs() * 100, runs, runs * 5 / 8, runs / 2, 20));
    record(hub, opus.cycles(at.unsigned_abs() * 100 + 50, runs, runs, runs / 8, 24));
}

fn policy(hub: &Hub) -> learn::Policy {
    hub.read(learning::policy).unwrap()
}

fn learned(hub: &Hub) -> Vec<Learned> {
    hub.read(all_learned).unwrap()
}

fn all_learned(read: &ar_data::Reader<'_>) -> Result<Vec<Learned>, ar_data::Error> {
    read.all()
}

fn option(id: &str, model: &str) -> ModelOption {
    let efforts = ["low", "medium", "high", "xhigh", "max", "ultra"].map(str::to_owned).to_vec();
    ModelOption { id: id.into(), model: Some(model.into()), name: id.into(), efforts }
}

fn offered() -> Vec<Offered> {
    vec![
        Offered::new(AgentKind::Claude, false, vec![option("opus", OPUS), option("fable", FABLE)]),
        Offered::new(AgentKind::Codex, false, vec![option(SOL, SOL), option(ar_routing::ASTRA, ar_routing::ASTRA)]),
    ]
}

fn apply(hub: &Hub, role: &Role, op: Op) -> (crate::Applied, Tasks) {
    let action = TaskAction::new(role.clone(), op);
    hub.apply(&data::actor(role), &action).unwrap();
    action.take().unwrap()
}

fn ticket(hub: &Hub, kind: WorkKind) -> TaskId {
    let new = NewTask {
        title: "Fix it".into(),
        project: Some(PathBuf::from(PROJECT)),
        ready: true,
        work: Some(kind),
        review: Some(crate::Review::None),
        ..NewTask::default()
    };
    apply(hub, &Role::Operator, Op::Create(new)).0.created.unwrap()
}

fn task(hub: &Hub, id: TaskId) -> Task {
    hub.read(data::load).unwrap().get(id).unwrap().clone()
}

#[test]
fn nothing_is_learned_below_the_run_threshold() {
    let hub = Hub::in_memory().unwrap();
    opus_does_small_fixes_better(&hub, u64::from(MIN_RUNS) - 1, 1_000);
    assert_eq!(learning::learn(&hub).unwrap(), vec![]);
    assert_eq!(learned(&hub), vec![]);
    assert_eq!(policy(&hub).pick(WorkKind::SmallFix), ar_routing::preset(WorkKind::SmallFix).pick);
}

#[test]
fn a_clear_margin_is_learned_once_and_tickets_then_start_with_it() {
    let hub = Hub::in_memory().unwrap();
    opus_does_small_fixes_better(&hub, u64::from(MIN_RUNS), 1_000);
    let changes = learning::learn(&hub).unwrap();
    assert_eq!(changes.len(), 1);
    let change = &changes[0];
    assert_eq!(
        (change.kind, change.from.model, change.to.model, change.to.effort),
        (WorkKind::SmallFix, SOL, OPUS, "medium")
    );
    assert_eq!((change.before.runs, change.after.runs), (MIN_RUNS, MIN_RUNS));
    let kept = learned(&hub);
    assert_eq!(kept.len(), 1);
    assert_eq!(
        kept[0].pick,
        Some(LearnedPick { agent: AgentKind::Claude, model: OPUS.into(), effort: "medium".into() })
    );
    // Nothing more to learn from the same evidence.
    assert_eq!(learning::learn(&hub).unwrap(), vec![]);

    // A new small fix starts with the learned pick, as its preset.
    let id = ticket(&hub, WorkKind::SmallFix);
    let policy = policy(&hub);
    let route = route_with(&task(&hub, id), &offered(), &policy, true).unwrap();
    assert_eq!((route.agent, route.model.as_deref(), route.source), (AgentKind::Claude, Some("opus"), Source::Preset));
    // Without learning, the built-in pick.
    assert_eq!(crate::routing::route(&task(&hub, id), &offered()).unwrap().agent, AgentKind::Codex);
}

#[test]
fn picks_given_by_hand_are_not_evidence() {
    let hub = Hub::in_memory().unwrap();
    let sol = Run::new(WorkKind::SmallFix, AgentKind::Codex, SOL, "medium");
    let opus = Run::new(WorkKind::SmallFix, AgentKind::Claude, "opus", "medium").source(Source::Override);
    record(&hub, sol.cycles(100, 10, 5, 5, 20));
    record(&hub, opus.cycles(200, 10, 10, 0, 20));
    assert_eq!(learning::learn(&hub).unwrap(), vec![]);
    assert_eq!(policy(&hub).evidence(WorkKind::SmallFix, learn::candidates(WorkKind::SmallFix)[1]).runs, 0);
}

#[test]
fn reset_puts_every_kind_back_on_the_floor_and_starts_the_evidence_afresh() {
    let hub = Hub::in_memory().unwrap();
    opus_does_small_fixes_better(&hub, 10, 1_000);
    assert_eq!(learning::learn(&hub).unwrap().len(), 1);
    assert_ne!(policy(&hub).pick(WorkKind::SmallFix), ar_routing::preset(WorkKind::SmallFix).pick);

    learning::reset(&hub).unwrap();
    let policy_after = policy(&hub);
    for kind in WorkKind::ALL {
        assert_eq!(policy_after.preset(kind), ar_routing::preset(kind), "{kind:?}");
    }
    assert!(learned(&hub).iter().all(|learned| learned.pick.is_none() && learned.since > 1_000));
    // The old evidence no longer counts, so it isn't learned again.
    assert_eq!(learning::learn(&hub).unwrap(), vec![]);
    assert_eq!(policy_after.evidence(WorkKind::SmallFix, learn::candidates(WorkKind::SmallFix)[0]).runs, 0);
    // New evidence does.
    let later = hub.now() + 60;
    opus_does_small_fixes_better(&hub, u64::from(MIN_RUNS), later);
    assert_eq!(learning::learn(&hub).unwrap().len(), 1);
}

#[test]
fn a_kept_fable_pick_above_medium_is_ignored_and_fable_runs_at_medium() {
    let hub = Hub::in_memory().unwrap();
    // As if written by hand, or by a build with another table.
    let high = LearnedPick { agent: AgentKind::Claude, model: FABLE.into(), effort: "high".into() };
    let entries = [WorkKind::Design, WorkKind::Debugging]
        .map(|kind| Learned { kind, pick: Some(high.clone()), since: 0, changed_at: 0 })
        .to_vec();
    record_learned(&hub, entries);
    let policy = policy(&hub);
    assert_eq!(policy.learned(WorkKind::Design), None);
    assert_eq!(policy.learned(WorkKind::Debugging), None);
    let id = ticket(&hub, WorkKind::Design);
    let route = route_with(&task(&hub, id), &offered(), &policy, true).unwrap();
    assert_eq!((route.model.as_deref(), route.effort.as_deref()), (Some("fable"), Some("medium")));

    // Evidence for Fable high, however good, isn't a candidate's.
    let fable_high = Run::new(WorkKind::Design, AgentKind::Claude, "fable", "high").source(Source::Fallback);
    let fable_medium = Run::new(WorkKind::Design, AgentKind::Claude, "fable", "medium");
    record(&hub, fable_high.cycles(100, 20, 20, 0, 10));
    record(&hub, fable_medium.cycles(200, 20, 10, 10, 10));
    assert_eq!(learning::learn(&hub).unwrap(), vec![]);
}

fn record_learned(hub: &Hub, entries: Vec<Learned>) {
    hub.apply(&DataActor::App, &Put(entries)).unwrap();
}

#[test]
fn every_tenth_first_start_of_a_low_risk_kind_explores_and_the_exploration_holds() {
    let hub = Hub::in_memory().unwrap();
    let offered = offered();
    // Nine design tickets and nine small fixes the app routed before.
    let before = u64::from(EXPLORE_EVERY) - 1;
    record(&hub, Run::new(WorkKind::Design, AgentKind::Claude, "fable", "medium").cycles(100, before, before, 0, 10));
    record(&hub, Run::new(WorkKind::SmallFix, AgentKind::Codex, SOL, "medium").cycles(200, before, before, 0, 10));
    let policy = policy(&hub);

    // The tenth design ticket doesn't explore: it isn't low risk.
    let design = ticket(&hub, WorkKind::Design);
    assert_eq!(route_with(&task(&hub, design), &offered, &policy, true).unwrap().source, Source::Preset);

    // The tenth small fix does, unless it may not (in a thread it was given).
    let id = ticket(&hub, WorkKind::SmallFix);
    assert_eq!(route_with(&task(&hub, id), &offered, &policy, false).unwrap().source, Source::Preset);
    let op = route_op_with(&task(&hub, id), &offered, &policy, true).unwrap();
    let Op::Route { agent, source: Source::Exploration, .. } = &op else { panic!("{op:?}") };
    assert_eq!(
        agent,
        &AgentSpec { kind: AgentKind::Claude, model: Some("opus".into()), effort: Some("medium".into()) }
    );
    apply(&hub, &Role::App, op.clone());
    let thread = ThreadRef { project: PathBuf::from(PROJECT), id: "worker".into() };
    apply(&hub, &Role::Operator, Op::Start { id, thread });

    // Its pick and source are recorded, as evidence for that candidate once it's done.
    let work = hub.read(|read| crate::routing_history::for_task(read, id)).unwrap();
    assert_eq!(work[0].picks[0].source, Source::Exploration);
    apply(&hub, &Role::Operator, Op::SetStatus { id, status: Status::Done, comment: None });
    let policy = hub.read(learning::policy).unwrap();
    let evidence = policy.evidence(WorkKind::SmallFix, learn::candidates(WorkKind::SmallFix)[1]);
    assert_eq!((evidence.runs, evidence.successes), (1, 1));

    // The next small fix doesn't explore.
    let next = ticket(&hub, WorkKind::SmallFix);
    assert_eq!(route_with(&task(&hub, next), &offered, &policy, true).unwrap().source, Source::Preset);

    // At a later start (reopened for rework), it keeps the explored pick.
    apply(&hub, &Role::Operator, Op::SetStatus { id, status: Status::ToDo, comment: None });
    assert_eq!(route_op_with(&task(&hub, id), &offered, &policy, true), None);
    // While its agent is limited, the usual pick.
    let limited: Vec<Offered> =
        offered.iter().cloned().map(|offer| Offered { limited: offer.agent == AgentKind::Claude, ..offer }).collect();
    let route = route_with(&task(&hub, id), &limited, &policy, true).unwrap();
    assert_eq!((route.agent, route.source), (AgentKind::Codex, Source::Preset));
}
