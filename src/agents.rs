//! The adapters the app drives agents with: the one place that knows which
//! adapter speaks to each [`AgentKind`].

use ar_agents::{Adapter, AgentKind};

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
