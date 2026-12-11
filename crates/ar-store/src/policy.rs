//! The tool calls each repo always allows ("Always allow"), kept in the
//! data layer (one `policy` entity per repo, by its hashed path), changed
//! through [`PolicyAction`]s; never in the repo.
//!
//! Before the data layer they were files, one per repo (`policies/<hash>.json`),
//! imported once by [`import`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_agents::policy::{AllowRule, ToolPolicy};
use ar_data::usage::Imported;
use ar_data::{Action, Actor, Entity, Error, Hub, Reader, Refused, Tx};

use crate::durable;
use crate::thread_data::{ImportError, repo_key};

const VERSION: u64 = 1;
/// What marks the policies imported.
pub const DOMAIN: &str = "policies";

/// A repo's rules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub repo_key: String,
    /// Where the rules apply, for a person reading them.
    #[serde(default)]
    pub repo: PathBuf,
    pub allow: Vec<AllowRule>,
}

impl Entity for Policy {
    const KIND: &'static str = "policy";
    fn id(&self) -> String {
        self.repo_key.clone()
    }
}

/// The changes to the rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyAction {
    /// Always allows what `rule` covers in `repo`.
    Allow { repo: PathBuf, rule: AllowRule },
    /// Asks again for what `rule` covered in `repo`.
    Revoke { repo: PathBuf, rule: AllowRule },
}

impl Action for PolicyAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Allow { .. } => "policy.allow",
            Self::Revoke { .. } => "policy.revoke",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        // Only the user allows: through the app, never an agent for itself.
        if !matches!(tx.actor(), Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only the user changes what's always allowed".into()));
        }
        let (Self::Allow { repo, rule } | Self::Revoke { repo, rule }) = self;
        let key = repo_key(repo);
        let mut policy = tx
            .read()
            .get::<Policy>(&key)
            .map_err(|err| Refused::Invalid(err.to_string()))?
            .unwrap_or(Policy { repo_key: key, repo: repo.clone(), allow: Vec::new() });
        let before = policy.allow.clone();
        policy.allow.retain(|kept| kept != rule);
        if matches!(self, Self::Allow { .. }) {
            policy.allow.push(rule.clone());
        }
        if policy.allow != before {
            tx.put(&policy);
        }
        Ok(())
    }
}

/// The rules of `repo`.
pub fn rules(read: &Reader<'_>, repo: &Path) -> Result<Vec<AllowRule>, Error> {
    Ok(read.get::<Policy>(&repo_key(repo))?.map_or_default(|policy| policy.allow))
}

/// The repos' rules, in the app's data.
#[derive(Debug, Clone)]
pub struct PolicyStore {
    hub: Arc<Hub>,
}

impl PolicyStore {
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }

    /// The rules of `repo`, as a policy to give its sessions.
    pub fn policy(&self, repo: &Path) -> ToolPolicy {
        ToolPolicy::new(self.rules(repo))
    }

    pub fn rules(&self, repo: &Path) -> Vec<AllowRule> {
        self.hub.read(|read| rules(read, repo)).unwrap_or_else(|err| {
            tracing::error!("Could not read what {} always allows: {err}", repo.display());
            Vec::new()
        })
    }

    /// Always allows what `rule` covers in `repo`, from now on: in the
    /// sessions sharing `policy` at once, and in later ones.
    pub fn allow(&self, repo: &Path, policy: &ToolPolicy, rule: AllowRule) -> Result<(), Error> {
        policy.add(rule.clone());
        self.hub.apply(&Actor::Operator, &PolicyAction::Allow { repo: repo.to_path_buf(), rule }).map(drop)
    }

    /// Asks again for what `rule` covered in `repo`.
    pub fn revoke(&self, repo: &Path, policy: &ToolPolicy, rule: &AllowRule) -> Result<(), Error> {
        policy.remove(rule);
        let action = PolicyAction::Revoke { repo: repo.to_path_buf(), rule: rule.clone() };
        self.hub.apply(&Actor::Operator, &action).map(drop)
    }
}

/// Puts the policies from the files in the data, once.
#[derive(Debug)]
struct Import(Vec<Policy>);

impl Action for Import {
    fn name(&self) -> &'static str {
        "policy.import"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("only the app can import legacy data".into()));
        }
        let read =
            |tx: &Tx<'_>, id: &str| tx.read().get::<Imported>(id).map_err(|err| Refused::Invalid(err.to_string()));
        if read(tx, DOMAIN)?.is_some() {
            return Ok(());
        }
        for policy in &self.0 {
            if tx.read().get::<Policy>(&policy.repo_key).map_err(|err| Refused::Invalid(err.to_string()))?.is_none() {
                tx.put(policy);
            }
        }
        tx.put(&Imported { domain: DOMAIN.into(), at: tx.now() });
        Ok(())
    }
}

/// Imports the policies kept in the folder `dir` into `hub` once, after
/// copying it to `backup-<date>/` in `data_dir`; the files are left as they
/// were. One from a newer version stops the import.
pub fn import(hub: &Hub, dir: &Path, data_dir: &Path) -> Result<(), ImportError> {
    if hub.read(|read| read.get::<Imported>(DOMAIN)).map_err(ImportError::Data)?.is_some() {
        return Ok(());
    }
    let mut policies = Vec::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    files.sort();
    for file in files.iter().filter(|file| file.extension().is_some_and(|ext| ext == "json")) {
        let Ok(value) = serde_json::from_slice::<Value>(&std::fs::read(file)?) else {
            tracing::warn!("Skipped the unreadable {}", file.display());
            continue;
        };
        let found = durable::version_of(&value);
        if durable::keep_if_newer(file, found, VERSION) {
            return Err(ImportError::Newer { path: file.clone(), found, supported: VERSION });
        }
        let Some(key) = file.file_stem().and_then(|stem| stem.to_str()) else { continue };
        let repo = value.get("project").and_then(Value::as_str).map_or_default(PathBuf::from);
        let allow: Vec<AllowRule> =
            value.get("allow").cloned().and_then(|allow| serde_json::from_value(allow).ok()).unwrap_or_default();
        policies.push(Policy { repo_key: key.to_owned(), repo, allow });
    }
    if !policies.is_empty()
        && let Some(backup) = ar_data::backup_folder(dir, data_dir)?
    {
        tracing::info!("Backed up the policies as {}", backup.display());
    }
    hub.apply(&Actor::App, &Import(policies)).map_err(ImportError::Data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_per_repo_and_kept() {
        let hub = Arc::new(Hub::in_memory().unwrap());
        let store = PolicyStore::new(hub.clone());
        let (repo, other) = (Path::new("/p"), Path::new("/q"));
        let policy = store.policy(repo);
        let rule = AllowRule { tool: "Bash".into(), content: Some("cargo test *".into()) };
        store.allow(repo, &policy, rule.clone()).unwrap();
        // The running session's policy has it, and so will the next session's.
        assert!(policy.allows(|kept| *kept == rule));
        assert_eq!(store.rules(repo), std::slice::from_ref(&rule));
        assert_eq!(store.rules(other), []);
        store.revoke(repo, &policy, &rule).unwrap();
        assert_eq!(store.rules(repo), []);
        assert!(!policy.allows(|_| true));
        // An agent can't allow itself anything.
        let by_agent = hub.apply(
            &Actor::Agent { thread: "t".into() },
            &PolicyAction::Allow { repo: repo.into(), rule: rule.clone() },
        );
        assert!(matches!(by_agent, Err(Error::Refused(Refused::NotAllowed(_)))));
    }

    #[test]
    fn the_files_are_imported_once_and_a_newer_one_stops_it() {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("policies");
        std::fs::create_dir_all(&dir).unwrap();
        let key = repo_key(Path::new("/p"));
        let file = dir.join(format!("{key}.json"));
        let text = r#"{"version":1,"project":"/p","allow":[{"tool":"Bash","content":"cargo test *"}]}"#;
        std::fs::write(&file, text).unwrap();
        let hub = Hub::in_memory().unwrap();
        import(&hub, &dir, data.path()).unwrap();
        let rules = hub.read(|read| rules(read, Path::new("/p"))).unwrap();
        assert_eq!(rules, [AllowRule { tool: "Bash".into(), content: Some("cargo test *".into()) }]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        let backup = std::fs::read_dir(data.path()).unwrap().flatten().any(|e| {
            e.file_name().to_string_lossy().starts_with("backup-")
                && e.path().join("policies").join(format!("{key}.json")).exists()
        });
        assert!(backup);

        let newer = data.path().join("newer");
        std::fs::create_dir_all(&newer).unwrap();
        std::fs::write(newer.join("x.json"), r#"{"version":2,"allow":[]}"#).unwrap();
        let fresh = Hub::in_memory().unwrap();
        assert!(matches!(import(&fresh, &newer, data.path()), Err(ImportError::Newer { found: 2, .. })));
    }
}
