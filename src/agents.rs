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
