//! Which tool calls run without asking: the rules the user made with
//! "Always allow", per project (kept by `ar_store::policy`).
//!
//! A session gets the project's [`ToolPolicy`] when it starts, and answers
//! the agent's permission requests a rule covers itself, so the user isn't
//! asked again. The policy is shared: a rule added while the session runs
//! applies to its next request.

use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

/// Lets the agent use `tool` without asking; only for what `content`
/// narrows it to, when set, in the agent's own terms (such as a command
/// prefix for a shell tool, or a folder for a file tool). Only the agent's
/// adapter knows what a rule covers ([`crate::Protocol::allows`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AllowRule {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// The rules a session follows.
#[derive(Debug, Clone, Default)]
pub struct ToolPolicy(Arc<RwLock<Vec<AllowRule>>>);

impl ToolPolicy {
    pub fn new(rules: Vec<AllowRule>) -> Self {
        Self(Arc::new(RwLock::new(rules)))
    }

    pub fn rules(&self) -> Vec<AllowRule> {
        self.0.read().unwrap().clone()
    }

    /// Adds `rule`, for every session sharing the policy; false if it was there.
    pub fn add(&self, rule: AllowRule) -> bool {
        let mut rules = self.0.write().unwrap();
        if rules.contains(&rule) {
            return false;
        }
        rules.push(rule);
        true
    }

    /// Removes `rule`; false if it wasn't there.
    pub fn remove(&self, rule: &AllowRule) -> bool {
        let mut rules = self.0.write().unwrap();
        let before = rules.len();
        rules.retain(|kept| kept != rule);
        rules.len() != before
    }

    /// Whether a rule `covers` (as the agent's adapter judges it).
    pub fn allows(&self, covers: impl Fn(&AllowRule) -> bool) -> bool {
        self.0.read().unwrap().iter().any(covers)
    }
}

/// Policies are equal when they hold the same rules.
impl PartialEq for ToolPolicy {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.rules() == other.rules()
    }
}

impl Eq for ToolPolicy {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_rules_apply_to_every_holder() {
        let policy = ToolPolicy::default();
        let session = policy.clone();
        let rule = AllowRule { tool: "Bash".into(), content: Some("cargo test *".into()) };
        assert!(!session.allows(|candidate| candidate.tool == "Bash"));
        assert!(policy.add(rule.clone()));
        assert!(!policy.add(rule.clone()));
        assert!(session.allows(|candidate| candidate.tool == "Bash"));
        assert!(policy.remove(&rule));
        assert!(!session.allows(|_| true));
        assert_eq!(policy, ToolPolicy::new(Vec::new()));
    }
}
