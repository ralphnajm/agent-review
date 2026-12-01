//! The adapters the app drives agents with: the one place that knows which
//! adapter speaks to each [`AgentKind`].

use ar_agents::{Adapter, AgentKind};

static CLAUDE: ar_claude::ClaudeAdapter = ar_claude::ClaudeAdapter;

/// The adapter for `kind`; `None` for an agent the app can detect but not drive yet.
pub fn adapter(kind: AgentKind) -> Option<&'static dyn Adapter> {
    match kind {
        AgentKind::Claude => Some(&CLAUDE),
        AgentKind::Codex => None,
    }
}

/// Whether the app can drive `kind` yet; others are only detected.
pub fn supported(kind: AgentKind) -> bool {
    adapter(kind).is_some()
}
