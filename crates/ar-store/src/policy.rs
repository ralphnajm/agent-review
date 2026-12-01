//! The tool calls each project always allows ("Always allow"), kept with
//! the app's data, never in the project.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::policy::{AllowRule, ToolPolicy};
use ar_repo::hash;

use crate::durable;

const VERSION: u64 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct PolicyFile {
    version: u64,
    /// Where the rules apply, for a person reading the file.
    #[serde(default)]
    project: PathBuf,
    allow: Vec<AllowRule>,
}

/// The projects' rules, one file each in a folder.
#[derive(Debug, Clone)]
pub struct PolicyStore {
    dir: PathBuf,
}

impl PolicyStore {
    /// The rules kept in `dir` (`settings::policies_dir()` for the app's own).
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The rules of `project`, as a policy to give its sessions.
    pub fn policy(&self, project: &Path) -> ToolPolicy {
        ToolPolicy::new(self.rules(project))
    }

    pub fn rules(&self, project: &Path) -> Vec<AllowRule> {
        durable::read_versioned::<PolicyFile>(&self.file(project), &[]).or_default().allow
    }

    /// Always allows what `rule` covers in `project`, from now on: in the
    /// sessions sharing `policy` at once, and in later ones.
    pub fn allow(&self, project: &Path, policy: &ToolPolicy, rule: AllowRule) -> std::io::Result<()> {
        policy.add(rule);
        self.save(project, policy)
    }

    /// Asks again for what `rule` covered in `project`.
    pub fn revoke(&self, project: &Path, policy: &ToolPolicy, rule: &AllowRule) -> std::io::Result<()> {
        policy.remove(rule);
        self.save(project, policy)
    }

    fn save(&self, project: &Path, policy: &ToolPolicy) -> std::io::Result<()> {
        let file = PolicyFile { version: VERSION, project: project.to_path_buf(), allow: policy.rules() };
        let json = serde_json::to_vec_pretty(&file).map_err(std::io::Error::other)?;
        durable::write_atomic(&self.file(project), &json)
    }

    fn file(&self, project: &Path) -> PathBuf {
        self.dir.join(format!("{}.json", hash::hex(project.as_os_str().as_encoded_bytes())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_per_project_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = PolicyStore::new(dir.path().to_path_buf());
        let (project, other) = (Path::new("/p"), Path::new("/q"));
        let policy = store.policy(project);
        let rule = AllowRule { tool: "Bash".into(), content: Some("cargo test *".into()) };
        store.allow(project, &policy, rule.clone()).unwrap();
        // The running session's policy has it, and so will the next session's.
        assert!(policy.allows(|kept| *kept == rule));
        assert_eq!(store.rules(project), std::slice::from_ref(&rule));
        assert_eq!(store.rules(other), []);
        store.revoke(project, &policy, &rule).unwrap();
        assert_eq!(store.rules(project), []);
        assert!(!policy.allows(|_| true));
    }
}
