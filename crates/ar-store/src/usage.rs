//! The agents' plan usage as last read: one status per agent, in
//! `usage.json` under the data folder.
//!
//! The app writes it as it learns more (each turn's updates, the background
//! reads); the app's tools read it, never the agents themselves, so what
//! they answer is local and instant.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_agents::AgentKind;
use ar_agents::usage::{UsageStatus, UsageUpdate};

use crate::durable::{self, Migration};

/// The current version of the file.
const VERSION: u64 = 1;
/// Version 0 never existed, so the first migration is the identity.
const MIGRATIONS: &[Migration] = &[identity];

fn identity(value: Value) -> Value {
    value
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct UsageFile {
    version: u64,
    agents: Vec<UsageStatus>,
}

/// Every agent's usage, as known.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    statuses: Vec<UsageStatus>,
}

impl Usage {
    /// What's known of `agent`'s usage.
    pub fn get(&self, agent: AgentKind) -> Option<&UsageStatus> {
        self.statuses.iter().find(|status| status.agent == agent)
    }

    /// Every agent's, in the order of [`AgentKind::ALL`].
    pub fn all(&self) -> &[UsageStatus] {
        &self.statuses
    }

    /// Takes in what `agent` said about its usage at `now`; returns its status after.
    pub fn record(&mut self, agent: AgentKind, update: UsageUpdate, now: i64) -> &UsageStatus {
        if !self.statuses.iter().any(|status| status.agent == agent) {
            self.statuses.push(UsageStatus::new(agent));
            self.statuses.sort_by_key(|status| status.agent);
        }
        let index = self.statuses.iter().position(|status| status.agent == agent).unwrap_or_default();
        self.statuses[index].apply(update, now);
        &self.statuses[index]
    }
}

/// Where the usage is kept.
#[derive(Debug, Clone)]
pub struct UsageStore {
    path: PathBuf,
}

impl UsageStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The usage as last saved; nothing when there's none yet or it can't be read.
    pub fn load(&self) -> Usage {
        let file: UsageFile = durable::read_versioned(&self.path, MIGRATIONS).or_default();
        let mut statuses = file.agents;
        statuses.sort_by_key(|status| status.agent);
        statuses.dedup_by_key(|status| status.agent);
        Usage { statuses }
    }

    pub fn save(&self, usage: &Usage) -> std::io::Result<()> {
        let file = UsageFile { version: VERSION, agents: usage.statuses.clone() };
        let json = serde_json::to_vec_pretty(&file).map_err(std::io::Error::other)?;
        durable::write_atomic(&self.path, &json)
    }
}

#[cfg(test)]
mod tests {
    use ar_agents::usage::UsageWindow;

    use super::*;

    fn update(used: f64, limited: bool) -> UsageUpdate {
        UsageUpdate {
            plan: Some("team".into()),
            windows: vec![UsageWindow {
                id: "five_hour".into(),
                label: "5-hour".into(),
                used_percent: used,
                resets_at: Some(5000),
            }],
            complete: true,
            limited: Some(limited),
            ..UsageUpdate::default()
        }
    }

    #[test]
    fn keeps_one_status_per_agent_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path().join("usage.json"));
        assert_eq!(store.load().all(), []);
        let mut usage = Usage::default();
        usage.record(AgentKind::Codex, update(100.0, true), 10);
        usage.record(AgentKind::Claude, update(40.0, false), 11);
        let claude = usage.record(AgentKind::Claude, update(41.0, false), 12);
        assert_eq!(claude.read_at, 12);
        store.save(&usage).unwrap();
        let loaded = store.load();
        assert_eq!(loaded, usage);
        assert_eq!(loaded.all().iter().map(|status| status.agent).collect::<Vec<_>>(), AgentKind::ALL);
        let codex = loaded.get(AgentKind::Codex).unwrap();
        assert!(codex.is_limited(10));
        assert_eq!(codex.limited_until(10), Some(5000));
        let text = std::fs::read_to_string(dir.path().join("usage.json")).unwrap();
        assert!(text.contains(r#""version": 1"#));
    }

    #[test]
    fn sets_an_unreadable_file_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        std::fs::write(&path, "{ nope").unwrap();
        assert_eq!(UsageStore::new(path.clone()).load().all(), []);
        assert!(!path.exists());
    }
}
