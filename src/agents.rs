//! The adapters the app drives agents with: the one place that knows which
//! agent CLI each [`AgentKind`] is spoken to through.

use std::path::{Path, PathBuf};

use ar_agents::{AgentKind, Protocol};

/// The adapter for `kind`; `None` for an agent the app can detect but not drive yet.
pub fn protocol(kind: AgentKind) -> Option<Box<dyn Protocol>> {
    match kind {
        AgentKind::Claude => Some(Box::new(ar_claude::Claude::default())),
        AgentKind::Codex => None,
    }
}

/// Whether the app can drive `kind` yet; others are only detected.
pub fn supported(kind: AgentKind) -> bool {
    protocol(kind).is_some()
}

/// The folders the user used `kind` in, with when they last did (Unix
/// seconds, 0 when unknown), from the agent's own records in `home`.
pub fn used_folders(kind: AgentKind, home: &Path) -> Vec<(PathBuf, u64)> {
    match kind {
        AgentKind::Claude => ar_claude::used_folders(home),
        AgentKind::Codex => Vec::new(),
    }
}
