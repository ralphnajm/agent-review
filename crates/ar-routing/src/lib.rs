//! Routing: the agent, model and effort a ticket runs with, picked by the
//! app from the kind of work it is, with no setup.
//!
//! - [`WorkKind`]: the kinds of work a ticket states.
//! - [`preset`]: the built-in table, a pick and a fallback on the other
//!   vendor for each kind.
//! - [`resolve`]: what a ticket starts with, given the agents installed, their
//!   usage and their catalogs, and the agent or model the ticket names, if any.
//!   It says where its pick came from ([`Source`]), for recording outcomes.
//! - [`learn`]: the picks adjusted from this user's own outcomes, on top of
//!   the presets, with occasional exploration on low-risk kinds.
//!
//! Fable never runs above medium effort (the operator's rule): the resolver
//! clamps every route it returns, whether from a preset, a fallback, an
//! explicit choice or a learned pick ([`resolve_from`]).

pub mod learn;

use ar_agents::{AgentKind, ModelOption};
use serde::{Deserialize, Serialize};

/// The kind of work a ticket is, which decides what it runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    /// Well specified or small.
    SmallFix,
    Refactor,
    /// Big but well defined: a known pattern.
    Feature,
    /// Genuinely ambiguous or open-ended.
    Design,
    /// Hard debugging.
    Debugging,
    Ui,
    /// A long autonomous run.
    LongRun,
    /// Splits into parallel parts.
    Parallel,
    Review,
}

impl WorkKind {
    pub const ALL: [Self; 9] = [
        Self::SmallFix,
        Self::Refactor,
        Self::Feature,
        Self::Design,
        Self::Debugging,
        Self::Ui,
        Self::LongRun,
        Self::Parallel,
        Self::Review,
    ];

    /// As tools and storage write it: `small_fix`.
    pub fn name(self) -> &'static str {
        match self {
            Self::SmallFix => "small_fix",
            Self::Refactor => "refactor",
            Self::Feature => "feature",
            Self::Design => "design",
            Self::Debugging => "debugging",
            Self::Ui => "ui",
            Self::LongRun => "long_run",
            Self::Parallel => "parallel",
            Self::Review => "review",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name.trim())
    }

    /// In words, lowercase: `small fix`.
    pub fn label(self) -> &'static str {
        match self {
            Self::SmallFix => "small fix",
            Self::Refactor => "refactor",
            Self::Feature => "feature",
            Self::Design => "design",
            Self::Debugging => "debugging",
            Self::Ui => "UI",
            Self::LongRun => "long run",
            Self::Parallel => "parallel",
            Self::Review => "review",
        }
    }

    /// When a ticket is this kind, in a line, for agents picking one.
    pub fn description(self) -> &'static str {
        match self {
            Self::SmallFix => "well specified or small: a clear fix or change",
            Self::Refactor => "restructuring code without changing what it does",
            Self::Feature => "big but well defined: a feature following a known pattern",
            Self::Design => "genuinely ambiguous or open-ended: the approach itself is to be worked out",
            Self::Debugging => "hard debugging: a cause nobody has found yet",
            Self::Ui => "interface or frontend work",
            Self::LongRun => "a long autonomous run",
            Self::Parallel => "splits into parts worked on in parallel",
            Self::Review => "reviewing work: a change, a branch or a pull request",
        }
    }
}

/// The models of the pool the presets pick from, as their agents report them.
pub const SOL: &str = "gpt-6.2-sol";
pub const ASTRA: &str = "gpt-6.2-astra";
pub const OPUS: &str = "claude-opus-5-5";
pub const FABLE: &str = "claude-fable-5-2";

/// The highest effort Fable runs with.
pub const FABLE_MAX_EFFORT: &str = "medium";

/// An agent, a model and an effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pick {
    pub agent: AgentKind,
    /// The model as its agent reports it, such as [`SOL`].
    pub model: &'static str,
    pub effort: &'static str,
}

/// What a kind of work runs with, and the other vendor's equivalent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub pick: Pick,
    pub fallback: Pick,
}

impl Preset {
    /// Its entry for `agent`: the pick, else the fallback, when either is that agent's.
    pub fn for_agent(self, agent: AgentKind) -> Option<Pick> {
        [self.pick, self.fallback].into_iter().find(|pick| pick.agent == agent)
    }
}

const fn codex(model: &'static str, effort: &'static str) -> Pick {
    Pick { agent: AgentKind::Codex, model, effort }
}

const fn claude(model: &'static str, effort: &'static str) -> Pick {
    Pick { agent: AgentKind::Claude, model, effort }
}

/// The built-in preset for `kind` (the operator's decision of Dec 7, 2026).
pub fn preset(kind: WorkKind) -> Preset {
    let (pick, fallback) = match kind {
        WorkKind::SmallFix => (codex(SOL, "medium"), claude(OPUS, "medium")),
        WorkKind::Refactor => (codex(SOL, "high"), claude(OPUS, "high")),
        WorkKind::Feature | WorkKind::Ui | WorkKind::LongRun | WorkKind::Review => {
            (claude(OPUS, "high"), codex(SOL, "high"))
        }
        WorkKind::Design => (claude(FABLE, "medium"), codex(ASTRA, "high")),
        WorkKind::Debugging => (codex(ASTRA, "high"), claude(FABLE, "medium")),
        WorkKind::Parallel => (codex(SOL, "ultra"), claude(OPUS, "high")),
    };
    Preset { pick, fallback }
}

/// Where a route came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The kind's pick.
    Preset,
    /// The other vendor's, as the pick's agent was limited or isn't installed.
    Fallback,
    /// The agent or model the ticket names.
    Override,
    /// Learning tried another pick, to have evidence to compare ([`learn`]).
    Exploration,
}

/// An agent the user has on, as the app last heard of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offered {
    pub agent: AgentKind,
    /// Whether it refuses work now, at its usage limit.
    pub limited: bool,
    /// Its catalog; empty until it has said.
    pub models: Vec<ModelOption>,
    /// The model it runs unless told otherwise, as its agent reports it.
    pub default_model: Option<String>,
}

impl Offered {
    pub fn new(agent: AgentKind, limited: bool, models: Vec<ModelOption>) -> Self {
        Self { agent, limited, models, default_model: None }
    }
}

/// The agent and model a ticket names itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explicit {
    pub agent: AgentKind,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// What a ticket runs with: an agent, the id of a model in its catalog (its
/// own default without one) and an effort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub agent: AgentKind,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub source: Source,
}

/// What a ticket of `kind` runs with, among the agents `offered`: its
/// `explicit` choice when it names one, filled in from the preset and kept to
/// the Fable limit; else the preset's pick, or the fallback when the pick's
/// agent is limited or not installed. None when neither agent is installed.
pub fn resolve(kind: WorkKind, explicit: Option<&Explicit>, offered: &[Offered]) -> Option<Route> {
    resolve_from(preset(kind), explicit, offered)
}

/// [`resolve`] from `preset`, which needn't be the built-in one.
pub fn resolve_from(preset: Preset, explicit: Option<&Explicit>, offered: &[Offered]) -> Option<Route> {
    let catalog = |agent: AgentKind| offered.iter().find(|offer| offer.agent == agent);
    if let Some(explicit) = explicit {
        let entry = preset.for_agent(explicit.agent);
        let models = catalog(explicit.agent).map_or(&[][..], |offer| &offer.models);
        let (model, effort) = if let Some(model) = &explicit.model {
            // The preset's effort only goes with the preset's model.
            let same = entry.filter(|entry| runs(model, models) == entry.model);
            (Some(model.clone()), explicit.effort.clone().or_else(|| same.map(|entry| entry.effort.to_owned())))
        } else {
            let (model, effort) = entry.map_or((None, None), |entry| place(entry, models));
            (model, explicit.effort.clone().or(effort))
        };
        let route = Route { agent: explicit.agent, model, effort, source: Source::Override };
        return Some(clamp(route, offered));
    }
    let free = |agent| catalog(agent).is_some_and(|offer| !offer.limited);
    let installed = |agent| catalog(agent).is_some();
    let (pick, source) = [
        (preset.pick, Source::Preset, free(preset.pick.agent)),
        (preset.fallback, Source::Fallback, free(preset.fallback.agent)),
        (preset.pick, Source::Preset, installed(preset.pick.agent)),
        (preset.fallback, Source::Fallback, installed(preset.fallback.agent)),
    ]
    .into_iter()
    .find_map(|(pick, source, usable)| usable.then_some((pick, source)))?;
    let models = catalog(pick.agent).map_or(&[][..], |offer| &offer.models);
    let (model, effort) = place(pick, models);
    Some(clamp(Route { agent: pick.agent, model, effort, source }, offered))
}

/// `route`, with Fable kept to [`FABLE_MAX_EFFORT`]: lowered from above it,
/// and set when it would run at its agent's own effort.
pub fn clamp(mut route: Route, offered: &[Offered]) -> Route {
    let offer = offered.iter().find(|offer| offer.agent == route.agent);
    let models = offer.map_or(&[][..], |offer| &offer.models);
    let model = route.model.as_deref().map(|model| runs(model, models));
    let model = model.or_else(|| offer.and_then(|offer| offer.default_model.as_deref()).map(|id| runs(id, models)));
    if !model.is_some_and(is_fable) {
        return route;
    }
    let max = rank(FABLE_MAX_EFFORT).unwrap_or_default();
    if route.effort.as_deref().and_then(rank).is_none_or(|effort| effort > max) {
        let efforts = route
            .model
            .as_deref()
            .and_then(|id| models.iter().find(|option| option.id == id))
            .map_or(&[][..], |option| &option.efforts);
        route.effort = fit(FABLE_MAX_EFFORT, efforts).or_else(|| Some(FABLE_MAX_EFFORT.to_owned()));
    }
    route
}

/// Whether `model`, as its agent reports it, is Fable.
pub fn is_fable(model: &str) -> bool {
    family(model) == Some("fable")
}

/// A short name for a pool model, as its agent reports it: `Sol`.
pub fn short_name(model: &str) -> Option<&'static str> {
    match model {
        SOL => Some("Sol"),
        ASTRA => Some("Astra"),
        OPUS => Some("Opus 5.5"),
        FABLE => Some("Fable 5.2"),
        _ => None,
    }
}

/// The model `id` of `models` runs, as its agent reports it; `id` when the catalog doesn't say.
pub fn runs<'a>(id: &'a str, models: &'a [ModelOption]) -> &'a str {
    models.iter().find(|option| option.id == id).and_then(|option| option.model.as_deref()).unwrap_or(id)
}

/// `pick` in its agent's catalog `models`: the id of its model or the
/// nearest one there, and its effort as that model takes it. The pick as it
/// is while the catalog is unknown; the agent's own model when nothing's near.
fn place(pick: Pick, models: &[ModelOption]) -> (Option<String>, Option<String>) {
    if models.is_empty() {
        return (Some(pick.model.to_owned()), Some(pick.effort.to_owned()));
    }
    match nearest(pick.model, models) {
        Some(option) => (Some(option.id.clone()), fit(pick.effort, &option.efforts)),
        None => (None, None),
    }
}

/// The option of `models` closest to `model`: the model itself, else the
/// latest of its family, else of the families nearest it.
fn nearest<'a>(model: &str, models: &'a [ModelOption]) -> Option<&'a ModelOption> {
    // The plainest name for it: not the default alias, nor a variant like `[1m]`.
    let plain = |option: &&ModelOption| (option.id == "default", option.id.contains('['), option.id.len());
    let exact = models.iter().filter(|option| option.id == model || option.model.as_deref() == Some(model));
    if let Some(option) = exact.min_by_key(plain) {
        return Some(option);
    }
    let wanted = family(model)?;
    std::iter::once(wanted).chain(substitutes(wanted).iter().copied()).find_map(|wanted| {
        models.iter().filter(|option| family(runs(&option.id, models)) == Some(wanted)).max_by(|a, b| {
            let (va, vb) = (version(runs(&a.id, models)), version(runs(&b.id, models)));
            va.cmp(&vb).then_with(|| plain(b).cmp(&plain(a)))
        })
    })
}

/// The models nearest a family's, from the same vendor, nearest first.
fn substitutes(family: &str) -> &'static [&'static str] {
    match family {
        "fable" => &["opus", "sonnet"],
        "opus" => &["sonnet", "fable"],
        "sol" => &["astra", "terra", "luna"],
        "astra" => &["sol", "terra", "luna"],
        _ => &[],
    }
}

/// A model's family: `opus` of `claude-opus-5-5`, `sol` of `gpt-6.2-sol`.
fn family(model: &str) -> Option<&str> {
    model
        .split(['-', '['])
        .find(|part| !part.is_empty() && part.chars().all(char::is_alphabetic) && !matches!(*part, "claude" | "gpt"))
}

/// A model's version numbers: `[5, 5]` of `claude-opus-5-5`, `[6, 2]` of `gpt-6.2-sol`.
fn version(model: &str) -> Vec<u32> {
    model
        .split(['-', '.', '[', ']'])
        .filter(|part| (1..8).contains(&part.len()))
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// The efforts, lowest first.
const EFFORTS: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

fn rank(effort: &str) -> Option<usize> {
    EFFORTS.iter().position(|known| *known == effort)
}

/// `effort` as a model taking `efforts` runs it: itself, else the highest
/// below it, else the lowest. None for a model without efforts.
fn fit(effort: &str, efforts: &[String]) -> Option<String> {
    if efforts.is_empty() {
        return None;
    }
    if efforts.iter().any(|known| known == effort) {
        return Some(effort.to_owned());
    }
    let wanted = rank(effort).unwrap_or(usize::MAX);
    let below = efforts.iter().filter(|known| rank(known).is_some_and(|known| known <= wanted));
    below.max_by_key(|known| rank(known)).or_else(|| efforts.first()).cloned()
}

#[cfg(test)]
mod tests;
