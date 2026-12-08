//! Learning: the pick each kind of work runs with, adjusted silently from
//! this user's own outcomes, on top of the built-in presets (the floor).
//!
//! - [`candidates`]: the picks learning may choose for a kind: the preset's
//!   pick and fallback, then a few alternatives. All from the pool (Sol,
//!   Astra, Opus 5.5, Fable 5.2), and none with Fable above medium.
//! - [`Evidence`]: how the finished work a pick started turned out.
//! - [`Policy`]: the learned picks over the floor, with the evidence. It
//!   [reconsiders](Policy::reconsider) a kind's pick conservatively: only
//!   after [`MIN_RUNS`] finished runs of both, when another does better by
//!   [`MARGIN`] on success and rework, at a cost worth it. It resolves a
//!   ticket with the learned pick, and now and then, on low-risk kinds,
//!   [explores](Policy::explore) an alternative to have evidence to compare.
//!
//! The resolver's Fable clamp stays authoritative: every route goes through
//! [`clamp`](crate::clamp).

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use ar_agents::{AgentKind, WorkUsage};

use crate::{
    ASTRA, Explicit, FABLE, OPUS, Offered, Pick, Preset, Route, SOL, Source, WorkKind, clamp, claude, codex, family,
    place, preset, resolve_from, version,
};

/// Finished runs a pick needs, and the one it would replace, before learning compares them.
pub const MIN_RUNS: u32 = 8;

/// How much better another pick must do to replace a kind's: its gain in the
/// share of runs done plus its drop in the share needing rework.
pub const MARGIN: f64 = 0.25;

/// How much more another pick may cost per run for each unit of gain: at the
/// [`MARGIN`], up to 50% more; any gain is worth a lower cost.
pub const EXTRA_COST_PER_GAIN: f64 = 2.0;

/// One start in this many, of a low-risk kind's, tries an alternative: every
/// tenth the app routes. Counted rather than random, so it's predictable.
pub const EXPLORE_EVERY: u32 = 10;

/// Finished runs after which an alternative isn't explored any more: enough to compare.
pub const EXPLORE_UNTIL: u32 = 2 * MIN_RUNS;

/// The kinds where trying an alternative costs little when it goes wrong.
pub fn is_low_risk(kind: WorkKind) -> bool {
    matches!(kind, WorkKind::SmallFix | WorkKind::Refactor | WorkKind::Review)
}

static SMALL_FIX: [Pick; 4] = [codex(SOL, "medium"), claude(OPUS, "medium"), codex(SOL, "low"), codex(ASTRA, "medium")];
static REFACTOR: [Pick; 4] = [codex(SOL, "high"), claude(OPUS, "high"), codex(SOL, "medium"), codex(ASTRA, "high")];
static FEATURE: [Pick; 2] = [claude(OPUS, "high"), codex(SOL, "high")];
static DESIGN: [Pick; 3] = [claude(FABLE, "medium"), codex(ASTRA, "high"), claude(FABLE, "low")];
static DEBUGGING: [Pick; 2] = [codex(ASTRA, "high"), claude(FABLE, "medium")];
static UI: [Pick; 2] = [claude(OPUS, "high"), codex(SOL, "high")];
static LONG_RUN: [Pick; 2] = [claude(OPUS, "high"), codex(SOL, "high")];
static PARALLEL: [Pick; 3] = [codex(SOL, "ultra"), claude(OPUS, "high"), codex(ASTRA, "ultra")];
static REVIEW: [Pick; 3] = [claude(OPUS, "high"), codex(SOL, "high"), claude(OPUS, "medium")];

/// The picks learning may choose for `kind`: the preset's pick and fallback
/// first, then the alternatives worth comparing with them.
pub fn candidates(kind: WorkKind) -> &'static [Pick] {
    match kind {
        WorkKind::SmallFix => &SMALL_FIX,
        WorkKind::Refactor => &REFACTOR,
        WorkKind::Feature => &FEATURE,
        WorkKind::Design => &DESIGN,
        WorkKind::Debugging => &DEBUGGING,
        WorkKind::Ui => &UI,
        WorkKind::LongRun => &LONG_RUN,
        WorkKind::Parallel => &PARALLEL,
        WorkKind::Review => &REVIEW,
    }
}

/// The pool model `model` is, as its agent reports it or by its catalog id:
/// `opus` and `claude-opus-5-5[1m]` are [`OPUS`]; another version of it is none.
pub fn pool_model(model: &str) -> Option<&'static str> {
    const POOL: [&str; 4] = [SOL, ASTRA, OPUS, FABLE];
    if let Some(known) = POOL.into_iter().find(|known| *known == model) {
        return Some(known);
    }
    let wanted = family(model)?;
    let known = POOL.into_iter().find(|known| family(known) == Some(wanted))?;
    let numbers = version(model);
    (numbers.is_empty() || numbers == version(known)).then_some(known)
}

/// The candidate of `kind` a recorded start ran with; none when it's not one
/// (a model outside the pool, another effort).
pub fn candidate(kind: WorkKind, agent: AgentKind, model: &str, effort: &str) -> Option<Pick> {
    let model = pool_model(model)?;
    candidates(kind).iter().copied().find(|pick| pick.agent == agent && pick.model == model && pick.effort == effort)
}

/// A pick as the log says it: `Sol · medium`.
pub fn describe(pick: Pick) -> String {
    format!("{} · {}", crate::short_name(pick.model).unwrap_or(pick.model), pick.effort)
}

/// How the finished work a pick started turned out.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Evidence {
    /// Finished runs: tickets done, cancelled or deleted.
    pub runs: u32,
    /// Runs done.
    pub successes: u32,
    /// Runs that needed rework.
    pub reworked: u32,
    /// Reported cost, in US dollars, of the runs that reported one.
    pub cost_usd: f64,
    pub cost_samples: u32,
    /// Reported tokens of the runs that reported them.
    pub tokens: u64,
    pub token_samples: u32,
}

impl Evidence {
    /// One finished run.
    pub fn run(succeeded: bool, reworked: bool, usage: WorkUsage) -> Self {
        Self {
            runs: 1,
            successes: u32::from(succeeded),
            reworked: u32::from(reworked),
            cost_usd: usage.cost_usd().unwrap_or_default(),
            cost_samples: u32::from(usage.cost_usd_nanos.is_some()),
            tokens: usage.tokens.unwrap_or_default(),
            token_samples: u32::from(usage.tokens.is_some()),
        }
    }

    pub fn add(&mut self, other: Self) {
        self.runs += other.runs;
        self.successes += other.successes;
        self.reworked += other.reworked;
        self.cost_usd += other.cost_usd;
        self.cost_samples += other.cost_samples;
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.token_samples += other.token_samples;
    }

    /// The share of runs done; 0 without runs.
    pub fn success_rate(&self) -> f64 {
        share(self.successes, self.runs)
    }

    /// The share of runs that needed rework; 0 without runs.
    pub fn rework_rate(&self) -> f64 {
        share(self.reworked, self.runs)
    }

    /// The mean reported cost of a run, in US dollars.
    pub fn mean_cost_usd(&self) -> Option<f64> {
        (self.cost_samples != 0).then(|| self.cost_usd / f64::from(self.cost_samples))
    }

    /// The mean reported tokens of a run.
    #[allow(clippy::cast_precision_loss)]
    pub fn mean_tokens(&self) -> Option<f64> {
        (self.token_samples != 0).then(|| self.tokens as f64 / f64::from(self.token_samples))
    }
}

fn share(part: u32, whole: u32) -> f64 {
    if whole == 0 { 0.0 } else { f64::from(part) / f64::from(whole) }
}

impl fmt::Display for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let percent = |rate: f64| (rate * 100.0).round();
        write!(
            f,
            "{} runs, {}% done, {}% rework",
            self.runs,
            percent(self.success_rate()),
            percent(self.rework_rate())
        )?;
        if let Some(cost) = self.mean_cost_usd() {
            write!(f, ", ${cost:.2} a run")?;
        }
        if let Some(tokens) = self.mean_tokens() {
            write!(f, ", {tokens:.0} tokens a run")?;
        }
        Ok(())
    }
}

/// Learning changing the pick of a kind, with the evidence for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub kind: WorkKind,
    pub from: Pick,
    pub to: Pick,
    /// How `from` did.
    pub before: Evidence,
    /// How `to` did.
    pub after: Evidence,
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} → {} ({}: {}; {}: {})",
            self.kind.label(),
            describe(self.from),
            describe(self.to),
            describe(self.from),
            self.before,
            describe(self.to),
            self.after
        )
    }
}

/// How much better `challenger` did than `current`, when it's clearly better
/// (both with [`MIN_RUNS`], worse at neither success nor rework, better by
/// [`MARGIN`] across them) and its cost is worth it.
fn gain(current: &Evidence, challenger: &Evidence) -> Option<f64> {
    if current.runs < MIN_RUNS || challenger.runs < MIN_RUNS {
        return None;
    }
    let success = challenger.success_rate() - current.success_rate();
    let rework = current.rework_rate() - challenger.rework_rate();
    let gain = success + rework;
    // Rates of a handful of runs: allow for rounding at the margin.
    if success < 0.0 || rework < 0.0 || gain + 1e-9 < MARGIN {
        return None;
    }
    if let Some(ratio) = cost_ratio(current, challenger)
        && ratio > 1.0 + gain * EXTRA_COST_PER_GAIN
    {
        return None;
    }
    Some(gain)
}

/// What `challenger` costs per run for each of `current`'s: by reported cost
/// when both report one, else by tokens. None when they can't be compared.
fn cost_ratio(current: &Evidence, challenger: &Evidence) -> Option<f64> {
    let ratio = |current: Option<f64>, challenger: Option<f64>| {
        Some((current?, challenger?)).filter(|(current, _)| *current > 0.0).map(|(current, other)| other / current)
    };
    ratio(current.mean_cost_usd(), challenger.mean_cost_usd())
        .or_else(|| ratio(current.mean_tokens(), challenger.mean_tokens()))
}

/// The picks tickets run with: the built-in presets, with what learning chose
/// on top, and the evidence it chose from.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    learned: BTreeMap<WorkKind, Pick>,
    evidence: HashMap<(WorkKind, Pick), Evidence>,
    /// Starts the app routed, finished or not, by kind.
    starts: BTreeMap<WorkKind, u32>,
}

impl Policy {
    /// Has `kind` run with `pick`; false, changing nothing, when it isn't one
    /// of the kind's [`candidates`]. The kind's built-in pick puts it back on the floor.
    pub fn learn(&mut self, kind: WorkKind, pick: Pick) -> bool {
        if !candidates(kind).contains(&pick) {
            return false;
        }
        if pick == preset(kind).pick {
            self.learned.remove(&kind);
        } else {
            self.learned.insert(kind, pick);
        }
        true
    }

    /// Adds a finished run of `kind` that `pick` started.
    pub fn record(&mut self, kind: WorkKind, pick: Pick, evidence: Evidence) {
        self.evidence.entry((kind, pick)).or_default().add(evidence);
    }

    /// Counts a start of `kind` the app routed, for [exploring](Self::explore).
    pub fn started(&mut self, kind: WorkKind) {
        *self.starts.entry(kind).or_default() += 1;
    }

    /// The pick learning chose for `kind`, if it isn't the built-in one.
    pub fn learned(&self, kind: WorkKind) -> Option<Pick> {
        self.learned.get(&kind).copied()
    }

    /// The pick `kind` runs with: the learned one, else the built-in one.
    pub fn pick(&self, kind: WorkKind) -> Pick {
        self.learned(kind).unwrap_or(preset(kind).pick)
    }

    /// The preset `kind` resolves with: its [pick](Self::pick), and of the
    /// built-in pick and fallback the one on the other vendor.
    pub fn preset(&self, kind: WorkKind) -> Preset {
        let floor = preset(kind);
        let pick = self.pick(kind);
        let fallback = [floor.fallback, floor.pick].into_iter().find(|other| other.agent != pick.agent);
        Preset { pick, fallback: fallback.unwrap_or(floor.fallback) }
    }

    pub fn evidence(&self, kind: WorkKind, pick: Pick) -> Evidence {
        self.evidence.get(&(kind, pick)).copied().unwrap_or_default()
    }

    /// The change of `kind`'s pick the evidence calls for: to the candidate
    /// that did best by a clear margin and is worth its cost. None keeps it.
    pub fn reconsider(&self, kind: WorkKind) -> Option<Change> {
        let from = self.pick(kind);
        let before = self.evidence(kind, from);
        let mut best: Option<(f64, Change)> = None;
        for &to in candidates(kind).iter().filter(|to| **to != from) {
            let after = self.evidence(kind, to);
            let Some(gain) = gain(&before, &after) else { continue };
            if best.as_ref().is_none_or(|(best, _)| gain > *best) {
                best = Some((gain, Change { kind, from, to, before, after }));
            }
        }
        best.map(|(_, change)| change)
    }

    /// The alternative the next start of `kind` tries, on a low-risk kind
    /// when it's the [`EXPLORE_EVERY`]th: of the kind's other candidates whose
    /// agent is on, free and offers the model, the one with the fewest runs,
    /// while it has under [`EXPLORE_UNTIL`].
    pub fn explore(&self, kind: WorkKind, offered: &[Offered]) -> Option<Pick> {
        let next = self.starts.get(&kind).copied().unwrap_or_default() + 1;
        if !is_low_risk(kind) || !next.is_multiple_of(EXPLORE_EVERY) {
            return None;
        }
        let current = self.pick(kind);
        let usable = |pick: &Pick| {
            offered.iter().any(|offer| {
                offer.agent == pick.agent
                    && !offer.limited
                    && (offer.models.is_empty()
                        || offer.models.iter().any(|option| crate::runs(&option.id, &offer.models) == pick.model))
            })
        };
        candidates(kind)
            .iter()
            .copied()
            .filter(|pick| *pick != current && usable(pick))
            .map(|pick| (self.evidence(kind, pick).runs, pick))
            .filter(|(runs, _)| *runs < EXPLORE_UNTIL)
            .min_by_key(|(runs, _)| *runs)
            .map(|(_, pick)| pick)
    }

    /// What a ticket of `kind` runs with ([`crate::resolve`]), from this
    /// policy's preset; or, when it names no agent and may `explore`, an
    /// [exploration](Self::explore) if it's due. Kept to the Fable limit either way.
    pub fn resolve(
        &self,
        kind: WorkKind,
        explicit: Option<&Explicit>,
        offered: &[Offered],
        explore: bool,
    ) -> Option<Route> {
        if explore
            && explicit.is_none()
            && let Some(pick) = self.explore(kind, offered)
        {
            let models = offered.iter().find(|offer| offer.agent == pick.agent).map_or(&[][..], |offer| &offer.models);
            let (model, effort) = place(pick, models);
            return Some(clamp(Route { agent: pick.agent, model, effort, source: Source::Exploration }, offered));
        }
        resolve_from(self.preset(kind), explicit, offered)
    }
}

#[cfg(test)]
mod tests;
