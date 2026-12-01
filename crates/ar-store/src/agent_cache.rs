//! What each agent said it offers last time (its models, and the commands,
//! skills and MCP servers in each project), so the app shows them at once
//! on start and asks again in the background. One file per agent and CLI
//! version, under the cache directory: a new version starts empty.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ar_agents::{AgentKind, Capabilities, ModelOption};
use serde::{Deserialize, Serialize};

use crate::durable;

const VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentCache {
    pub version: u64,
    pub models: Vec<ModelOption>,
    /// The model and effort the agent uses unless told otherwise.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// What it offers in each project, by the project's folder.
    pub capabilities: BTreeMap<PathBuf, Capabilities>,
}

impl Default for AgentCache {
    fn default() -> Self {
        Self { version: VERSION, models: Vec::new(), model: None, effort: None, capabilities: BTreeMap::new() }
    }
}

/// The cache of `kind` at CLI `version` in `dir`; empty when there's none.
pub fn load(dir: &Path, kind: AgentKind, version: &str) -> AgentCache {
    durable::read_versioned(&file(dir, kind, version), &[]).or_default()
}

/// Changes the cache of `kind` at `version` in `dir` with `change`, and saves it if that changed it.
pub fn update(dir: &Path, kind: AgentKind, version: &str, change: impl FnOnce(&mut AgentCache)) -> std::io::Result<()> {
    let mut cache = load(dir, kind, version);
    let before = cache.clone();
    change(&mut cache);
    if cache == before {
        return Ok(());
    }
    cache.version = VERSION;
    let json = serde_json::to_vec(&cache).map_err(std::io::Error::other)?;
    durable::write_atomic(&file(dir, kind, version), &json)
}

/// Where the caches live.
pub fn dir() -> PathBuf {
    crate::settings::cache_dir().join("agents")
}

fn file(dir: &Path, kind: AgentKind, version: &str) -> PathBuf {
    let kind = serde_json::to_value(kind).ok().and_then(|kind| kind.as_str().map(str::to_owned)).unwrap_or_default();
    let version: String =
        version.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    dir.join(format!("{kind}-{version}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_agent_and_version_keeps_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let model = ModelOption { id: "m".into(), model: None, name: "M".into(), efforts: vec!["high".into()] };
        let project = PathBuf::from("/work/demo");
        update(dir.path(), AgentKind::Codex, "codex-cli 0.172.0", |cache| {
            cache.models = vec![model.clone()];
            cache.capabilities.insert(project.clone(), Capabilities::default());
        })
        .unwrap();
        let read = load(dir.path(), AgentKind::Codex, "codex-cli 0.172.0");
        assert_eq!(read.models, [model]);
        assert!(read.capabilities.contains_key(&project));
        assert_eq!(load(dir.path(), AgentKind::Codex, "codex-cli 0.173.0"), AgentCache::default());
        assert_eq!(load(dir.path(), AgentKind::Claude, "codex-cli 0.172.0"), AgentCache::default());
    }
}
