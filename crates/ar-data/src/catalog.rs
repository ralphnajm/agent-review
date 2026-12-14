//! What each agent offers and how each repo sets it up: its readiness and
//! models (with the defaults it uses), the commands, skills, subagents and MCP
//! servers it offers in a repo, and the repo's agent setup as its files
//! say. The agents' connectors pull them when asked: the app puts a
//! [`CatalogRequest`] (through [`CatalogAction::Ask`]) and the connector answers it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::config::RepoConfig;
use ar_agents::{AgentKind, Capabilities, ModelOption, Readiness};

use crate::usage::key;
use crate::{Action, Entity, Reader, Refused, Tx};

/// What an agent offers wherever it runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentOffer {
    pub agent: AgentKind,
    /// The CLI version that said it.
    #[serde(default)]
    pub version: String,
    /// Whether it can be used, once checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<Readiness>,
    #[serde(default)]
    pub models: Vec<ModelOption>,
    /// The model and effort it uses unless told otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl Entity for AgentOffer {
    const KIND: &'static str = "agent_offer";
    fn id(&self) -> String {
        key(self.agent)
    }
}

/// What an agent offers in one repo, before a thread's own session says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoOffer {
    pub agent: AgentKind,
    pub repo: PathBuf,
    pub capabilities: Capabilities,
    /// When the session that said it was asked (Unix seconds); 0 if not known.
    #[serde(default)]
    pub answered: i64,
}

impl Entity for RepoOffer {
    const KIND: &'static str = "repo_offer";
    fn id(&self) -> String {
        repo_id(self.agent, &self.repo)
    }
}

/// A repo's setup for an agent, as the agent's files say.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoSetup {
    pub agent: AgentKind,
    pub repo: PathBuf,
    pub config: RepoConfig,
}

impl Entity for RepoSetup {
    const KIND: &'static str = "repo_setup";
    fn id(&self) -> String {
        repo_id(self.agent, &self.repo)
    }
}

/// What can be asked of an agent's connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    /// Its readiness, models and what it offers in the repo (a short session there).
    Offer,
    /// The repo's setup (its files).
    Setup,
}

/// Something asked of an agent's connector, until it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogRequest {
    pub agent: AgentKind,
    pub repo: PathBuf,
    pub asked: Asked,
    /// When it was asked (Unix seconds); an answer started before it doesn't count.
    pub at: i64,
}

impl Entity for CatalogRequest {
    const KIND: &'static str = "catalog_request";
    fn id(&self) -> String {
        request_id(self.agent, &self.repo, self.asked)
    }
}

/// The id of what `agent` does in `repo`.
pub fn repo_id(agent: AgentKind, repo: &Path) -> String {
    format!("{}:{}", key(agent), repo.display())
}

fn request_id(agent: AgentKind, repo: &Path, asked: Asked) -> String {
    let asked = match asked {
        Asked::Offer => "offer",
        Asked::Setup => "setup",
    };
    format!("{}:{asked}:{}", key(agent), repo.display())
}

/// The changes to the catalog.
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogAction {
    /// Asks `agent`'s connector for `asked` in `repo`.
    Ask { agent: AgentKind, repo: PathBuf, asked: Asked },
    /// Whether `agent` (CLI `version`) can be used.
    Checked { agent: AgentKind, version: String, readiness: Readiness },
    /// What `agent` offered in a session in `repo`, asked at `asked_at`:
    /// what it didn't say stays as it was.
    Offered {
        agent: AgentKind,
        version: String,
        repo: PathBuf,
        asked_at: i64,
        models: Option<Vec<ModelOption>>,
        model: Option<String>,
        effort: Option<String>,
        capabilities: Option<Capabilities>,
    },
    /// `repo`'s setup for `agent`, read at `asked_at`.
    SetUp { agent: AgentKind, repo: PathBuf, asked_at: i64, config: RepoConfig },
}

impl Action for CatalogAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "catalog.ask",
            Self::Checked { .. } => "catalog.checked",
            Self::Offered { .. } => "catalog.offered",
            Self::SetUp { .. } => "catalog.set_up",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        match self {
            Self::Ask { agent, repo, asked } => {
                tx.put(&CatalogRequest { agent: *agent, repo: repo.clone(), asked: *asked, at: tx.now() });
            }
            Self::Checked { agent, version, readiness } => {
                let mut offer = offer(tx, *agent);
                offer.version.clone_from(version);
                offer.readiness = Some(readiness.clone());
                tx.put(&offer);
            }
            Self::Offered { agent, version, repo, asked_at, models, model, effort, capabilities } => {
                let mut offer = offer(tx, *agent);
                offer.version.clone_from(version);
                if let Some(models) = models {
                    offer.models.clone_from(models);
                }
                if model.is_some() {
                    offer.model.clone_from(model);
                }
                if effort.is_some() {
                    offer.effort.clone_from(effort);
                }
                tx.put(&offer);
                if let Some(capabilities) = capabilities {
                    tx.put(&RepoOffer {
                        agent: *agent,
                        repo: repo.clone(),
                        capabilities: capabilities.clone(),
                        answered: *asked_at,
                    });
                }
                answered(tx, *agent, repo, Asked::Offer, *asked_at);
            }
            Self::SetUp { agent, repo, asked_at, config } => {
                store_setup(tx, *agent, repo, config);
                answered(tx, *agent, repo, Asked::Setup, *asked_at);
            }
        }
        Ok(())
    }
}

fn store_setup(tx: &mut Tx<'_>, agent: AgentKind, repo: &Path, config: &RepoConfig) {
    let setup = RepoSetup { agent, repo: repo.to_path_buf(), config: config.clone() };
    if tx.read().get::<RepoSetup>(&setup.id()).ok().flatten().as_ref() != Some(&setup) {
        tx.put(&setup);
    }
}

fn offer(tx: &Tx<'_>, agent: AgentKind) -> AgentOffer {
    tx.read().get::<AgentOffer>(&key(agent)).ok().flatten().unwrap_or(AgentOffer {
        agent,
        version: String::new(),
        readiness: None,
        models: Vec::new(),
        model: None,
        effort: None,
    })
}

/// Removes the request answered, unless it was asked again since.
fn answered(tx: &mut Tx<'_>, agent: AgentKind, repo: &Path, asked: Asked, asked_at: i64) {
    let id = request_id(agent, repo, asked);
    if tx.read().get::<CatalogRequest>(&id).ok().flatten().is_some_and(|request| request.at <= asked_at) {
        tx.delete::<CatalogRequest>(&id);
    }
}

/// What's asked of `agent`'s connector, oldest first.
pub fn requests(read: &Reader<'_>, agent: AgentKind) -> Result<Vec<CatalogRequest>, crate::Error> {
    let mut requests = read.filter::<CatalogRequest>("json_extract(body, '$.agent') = ?2", &[&key(agent)])?;
    requests.sort_by_key(|request| request.at);
    Ok(requests)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Actor, Hub};

    fn model(id: &str) -> ModelOption {
        ModelOption { id: id.into(), model: None, name: id.into(), efforts: Vec::new() }
    }

    #[test]
    fn an_answer_merges_and_retires_its_request_unless_asked_again() {
        let hub = Hub::in_memory().unwrap();
        let repo = PathBuf::from("/p");
        let ask = CatalogAction::Ask { agent: AgentKind::Claude, repo: repo.clone(), asked: Asked::Offer };
        hub.apply(&Actor::App, &ask).unwrap();
        let asked = hub.read(|read| requests(read, AgentKind::Claude)).unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(hub.read(|read| requests(read, AgentKind::Codex)).unwrap().len(), 0);
        let connector = Actor::Connector { name: "claude".into() };
        let offered = |asked_at, models| CatalogAction::Offered {
            agent: AgentKind::Claude,
            version: "2.1".into(),
            repo: repo.clone(),
            asked_at,
            models,
            model: Some("opus".into()),
            effort: None,
            capabilities: Some(Capabilities::default()),
        };
        // An answer begun before the request was made leaves it.
        hub.apply(&connector, &offered(asked[0].at - 1, Some(vec![model("opus")]))).unwrap();
        assert_eq!(hub.read(|read| requests(read, AgentKind::Claude)).unwrap().len(), 1);
        hub.apply(&connector, &offered(asked[0].at, None)).unwrap();
        assert_eq!(hub.read(|read| requests(read, AgentKind::Claude)).unwrap().len(), 0);
        let offer = hub.read(|read| read.get::<AgentOffer>("claude")).unwrap().unwrap();
        // What the second answer didn't say stays.
        assert_eq!((offer.models.len(), offer.model.as_deref()), (1, Some("opus")));
        let offer = hub.read(|read| read.get::<RepoOffer>(&repo_id(AgentKind::Claude, &repo))).unwrap().unwrap();
        // It says when it was asked, for a view to tell an old answer from a new one.
        assert_eq!(offer.answered, asked[0].at);
    }

    #[test]
    fn an_unchanged_setup_isnt_written_again() {
        let hub = Hub::in_memory().unwrap();
        let set_up = CatalogAction::SetUp {
            agent: AgentKind::Codex,
            repo: "/p".into(),
            asked_at: 0,
            config: RepoConfig::default(),
        };
        let connector = Actor::Connector { name: "codex".into() };
        assert_eq!(hub.apply(&connector, &set_up).unwrap().changes.changes.len(), 1);
        assert_eq!(hub.apply(&connector, &set_up).unwrap().changes.changes.len(), 0);
    }
}
