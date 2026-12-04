//! The adapters the app drives agents with: the one place that knows which
//! adapter speaks to each [`AgentKind`].

use ar_agents::{Adapter, AgentKind, DetectedAgent};
use ar_store::settings::Settings;

static CLAUDE: ar_claude::ClaudeAdapter = ar_claude::ClaudeAdapter;
static CODEX: ar_codex::CodexAdapter = ar_codex::CodexAdapter;

/// The adapter for `kind`; `None` for an agent the app can detect but not drive yet.
#[expect(clippy::unnecessary_wraps, reason = "agents the app detects but can't drive yet have no adapter")]
pub fn adapter(kind: AgentKind) -> Option<&'static dyn Adapter> {
    match kind {
        AgentKind::Claude => Some(&CLAUDE),
        AgentKind::Codex => Some(&CODEX),
    }
}

/// An agent with one of its models, in a few words: "Claude Opus", "Codex
/// GPT-6.2-Sol"; the agent's name alone without a model, or with its default one.
pub fn label(kind: AgentKind, model: Option<&ar_agents::ModelOption>) -> String {
    let brand = match kind {
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
    };
    match model.map(|model| model.name.trim()) {
        Some(name) if name.is_empty() || name.to_lowercase().starts_with("default") => kind.name().to_owned(),
        Some(name) if name.to_lowercase().starts_with(&brand.to_lowercase()) => name.to_owned(),
        Some(name) => format!("{brand} {name}"),
        None => kind.name().to_owned(),
    }
}

/// Whether the app can drive `kind` yet; others are only detected.
pub fn supported(kind: AgentKind) -> bool {
    adapter(kind).is_some()
}

/// `detected`, with the commands the settings name in place of those found
/// on `PATH`. A command that isn't there leaves the one found.
pub fn with_settings_paths(mut detected: Vec<DetectedAgent>, settings: &Settings) -> Vec<DetectedAgent> {
    for kind in AgentKind::ALL {
        let Some(path) = settings.agent_defaults(kind).path else { continue };
        if let Some(agent) = ar_agents::detect_at(kind, &path) {
            detected.retain(|found| found.kind != kind);
            detected.push(agent);
        } else {
            tracing::warn!("No {} at {}; using the one found", kind.name(), path.display());
        }
    }
    detected.sort_by_key(|agent| agent.kind);
    detected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_is_named_with_its_model() {
        let model = |name: &str| ar_agents::ModelOption {
            id: name.to_lowercase(),
            model: None,
            name: name.to_owned(),
            efforts: Vec::new(),
        };
        assert_eq!(label(AgentKind::Claude, Some(&model("Opus 5.5"))), "Claude Opus 5.5");
        assert_eq!(label(AgentKind::Codex, Some(&model("GPT-6.2-Sol"))), "Codex GPT-6.2-Sol");
        // A model already named after its agent isn't named twice.
        assert_eq!(label(AgentKind::Claude, Some(&model("Claude Opus"))), "Claude Opus");
        // No model, or the agent's own choice: the agent's name.
        assert_eq!(label(AgentKind::Claude, None), AgentKind::Claude.name());
        assert_eq!(label(AgentKind::Codex, Some(&model("Default (recommended)"))), AgentKind::Codex.name());
    }
}
