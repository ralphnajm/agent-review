//! What each agent offers and how each project sets it up: its readiness and
//! models (with the defaults it uses), the commands, skills, subagents and MCP
//! servers it offers in a project, and the project's agent setup as its files
//! say. The agents' connectors pull them when asked: the app puts a
//! [`CatalogRequest`] (through [`CatalogAction::Ask`]) and the connector answers it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::config::ProjectConfig;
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

/// What an agent offers in one project, before a thread's own session says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectOffer {
    pub agent: AgentKind,
    pub project: PathBuf,
    pub capabilities: Capabilities,
}

impl Entity for ProjectOffer {
    const KIND: &'static str = "project_offer";
    fn id(&self) -> String {
        project_id(self.agent, &self.project)
    }
}

/// A project's setup for an agent, as the agent's files say.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectSetup {
    pub agent: AgentKind,
    pub project: PathBuf,
    pub config: ProjectConfig,
}

impl Entity for ProjectSetup {
    const KIND: &'static str = "project_setup";
    fn id(&self) -> String {
        project_id(self.agent, &self.project)
    }
}

/// What can be asked of an agent's connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    /// Its readiness, models and what it offers in the project (a short session there).
    Offer,
    /// The project's setup (its files).
    Setup,
}

/// Something asked of an agent's connector, until it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogRequest {
    pub agent: AgentKind,
    pub project: PathBuf,
    pub asked: Asked,
    /// When it was asked (Unix seconds); an answer started before it doesn't count.
    pub at: i64,
}

impl Entity for CatalogRequest {
    const KIND: &'static str = "catalog_request";
    fn id(&self) -> String {
        request_id(self.agent, &self.project, self.asked)
    }
}

/// The id of what `agent` does in `project`.
pub fn project_id(agent: AgentKind, project: &Path) -> String {
    format!("{}:{}", key(agent), project.display())
}

fn request_id(agent: AgentKind, project: &Path, asked: Asked) -> String {
    let asked = match asked {
        Asked::Offer => "offer",
        Asked::Setup => "setup",
    };
    format!("{}:{asked}:{}", key(agent), project.display())
}

/// The changes to the catalog.
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogAction {
    /// Asks `agent`'s connector for `asked` in `project`.
    Ask { agent: AgentKind, project: PathBuf, asked: Asked },
    /// Whether `agent` (CLI `version`) can be used.
    Checked { agent: AgentKind, version: String, readiness: Readiness },
    /// What `agent` offered in a session in `project`, asked at `asked_at`:
    /// what it didn't say stays as it was.
    Offered {
        agent: AgentKind,
        version: String,
        project: PathBuf,
        asked_at: i64,
        models: Option<Vec<ModelOption>>,
        model: Option<String>,
        effort: Option<String>,
        capabilities: Option<Capabilities>,
    },
    /// `project`'s setup for `agent`, read at `asked_at`.
    SetUp { agent: AgentKind, project: PathBuf, asked_at: i64, config: ProjectConfig },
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
            Self::Ask { agent, project, asked } => {
                tx.put(&CatalogRequest { agent: *agent, project: project.clone(), asked: *asked, at: tx.now() });
            }
            Self::Checked { agent, version, readiness } => {
                let mut offer = offer(tx, *agent);
                offer.version.clone_from(version);
                offer.readiness = Some(readiness.clone());
                tx.put(&offer);
            }
            Self::Offered { agent, version, project, asked_at, models, model, effort, capabilities } => {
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
                    tx.put(&ProjectOffer {
                        agent: *agent,
                        project: project.clone(),
                        capabilities: capabilities.clone(),
                    });
                }
                answered(tx, *agent, project, Asked::Offer, *asked_at);
            }
            Self::SetUp { agent, project, asked_at, config } => {
                store_setup(tx, *agent, project, config);
                answered(tx, *agent, project, Asked::Setup, *asked_at);
            }
        }
        Ok(())
    }
}

fn store_setup(tx: &mut Tx<'_>, agent: AgentKind, project: &Path, config: &ProjectConfig) {
    let setup = ProjectSetup { agent, project: project.to_path_buf(), config: config.clone() };
    if tx.read().get::<ProjectSetup>(&setup.id()).ok().flatten().as_ref() != Some(&setup) {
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
fn answered(tx: &mut Tx<'_>, agent: AgentKind, project: &Path, asked: Asked, asked_at: i64) {
    let id = request_id(agent, project, asked);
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

/// A change to a project's agent setup the user asked for, carried out by
/// the agent's connector (an effect): an MCP server turned on or off, added,
/// or signed in to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConfigChange {
    SetEnabled { server: ar_agents::config::ConfiguredServer, enabled: bool },
    Add { server: ar_agents::config::NewServer },
    SignIn { name: String },
}

impl ConfigChange {
    /// The server it's about.
    pub fn server(&self) -> &str {
        match self {
            Self::SetEnabled { server, .. } => &server.name,
            Self::Add { server } => &server.name,
            Self::SignIn { name } => name,
        }
    }
}

/// Where a change to a project's setup stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChangeStatus {
    Pending,
    Done,
    Failed { message: String },
}

/// The last change asked of a server of a project, for an agent, and where it stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupChange {
    pub agent: AgentKind,
    pub project: PathBuf,
    pub change: ConfigChange,
    #[serde(flatten)]
    pub status: ChangeStatus,
    /// When it was asked (Unix seconds).
    pub at: i64,
}

impl Entity for SetupChange {
    const KIND: &'static str = "setup_change";
    fn id(&self) -> String {
        format!("{}:{}", project_id(self.agent, &self.project), self.change.server())
    }
}

/// The kind of the effect that changes a project's setup.
pub const SETUP_CHANGE: &str = "setup_change";

/// The changes asked of `agent` in `project`, by server.
pub fn setup_changes(read: &Reader<'_>, agent: AgentKind, project: &Path) -> Result<Vec<SetupChange>, crate::Error> {
    let changes = read.filter::<SetupChange>("json_extract(body, '$.agent') = ?2", &[&key(agent)])?;
    Ok(changes.into_iter().filter(|change| change.project == project).collect())
}

/// The user's changes to a project's agent setup, and what came of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectConfigAction {
    /// Asks `agent`'s connector to make `change` in `project`.
    Change { agent: AgentKind, project: PathBuf, change: ConfigChange },
    /// What the connector did with it and the setup it read afterwards.
    Finished {
        agent: AgentKind,
        project: PathBuf,
        change: ConfigChange,
        result: Result<(), String>,
        config: Box<ProjectConfig>,
    },
}

impl Action for ProjectConfigAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Change { .. } => "setup.change",
            Self::Finished { .. } => "setup.finished",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        match self {
            Self::Change { agent, project, change } => {
                if !matches!(tx.actor(), crate::Actor::Operator | crate::Actor::App) {
                    return Err(Refused::NotAllowed("Only the user changes a project's setup".into()));
                }
                let entry = SetupChange {
                    agent: *agent,
                    project: project.clone(),
                    change: change.clone(),
                    status: ChangeStatus::Pending,
                    at: tx.now(),
                };
                tx.put(&entry);
                let payload = serde_json::to_value(&entry).map_err(|err| Refused::Invalid(err.to_string()))?;
                tx.effect(&key(*agent), SETUP_CHANGE, payload);
            }
            Self::Finished { agent, project, change, result, config } => {
                if !matches!(tx.actor(), crate::Actor::Connector { name } if *name == key(*agent)) {
                    return Err(Refused::NotAllowed("Only the agent's connector says what it changed".into()));
                }
                let status = match result {
                    Ok(()) => ChangeStatus::Done,
                    Err(message) => ChangeStatus::Failed { message: message.clone() },
                };
                let at = tx.now();
                tx.put(&SetupChange { agent: *agent, project: project.clone(), change: change.clone(), status, at });
                store_setup(tx, *agent, project, config);
            }
        }
        Ok(())
    }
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
        let project = PathBuf::from("/p");
        let ask = CatalogAction::Ask { agent: AgentKind::Claude, project: project.clone(), asked: Asked::Offer };
        hub.apply(&Actor::App, &ask).unwrap();
        let asked = hub.read(|read| requests(read, AgentKind::Claude)).unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(hub.read(|read| requests(read, AgentKind::Codex)).unwrap().len(), 0);
        let connector = Actor::Connector { name: "claude".into() };
        let offered = |asked_at, models| CatalogAction::Offered {
            agent: AgentKind::Claude,
            version: "2.1".into(),
            project: project.clone(),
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
        assert!(hub.read(|read| read.get::<ProjectOffer>(&project_id(AgentKind::Claude, &project))).unwrap().is_some());
    }

    #[test]
    fn an_unchanged_setup_isnt_written_again() {
        let hub = Hub::in_memory().unwrap();
        let set_up = CatalogAction::SetUp {
            agent: AgentKind::Codex,
            project: "/p".into(),
            asked_at: 0,
            config: ProjectConfig::default(),
        };
        let connector = Actor::Connector { name: "codex".into() };
        assert_eq!(hub.apply(&connector, &set_up).unwrap().changes.changes.len(), 1);
        assert_eq!(hub.apply(&connector, &set_up).unwrap().changes.changes.len(), 0);
    }

    #[test]
    fn a_setup_change_is_queued_for_the_connector_and_its_outcome_and_setup_kept_together() {
        let hub = Hub::in_memory().unwrap();
        let project = PathBuf::from("/p");
        let change = ConfigChange::SignIn { name: "docs".into() };
        let ask =
            ProjectConfigAction::Change { agent: AgentKind::Claude, project: project.clone(), change: change.clone() };
        let applied = hub.apply(&Actor::Operator, &ask).unwrap();
        assert_eq!((applied.effects[0].connector.as_str(), applied.effects[0].kind.as_str()), ("claude", SETUP_CHANGE));
        let read = |hub: &Hub| hub.read(|read| setup_changes(read, AgentKind::Claude, &project)).unwrap();
        assert_eq!(read(&hub)[0].status, ChangeStatus::Pending);
        let config =
            ProjectConfig { model: Some(("opus".into(), ar_agents::config::Scope::Project)), ..Default::default() };
        let failed = ProjectConfigAction::Finished {
            agent: AgentKind::Claude,
            project: project.clone(),
            change,
            result: Err("No browser".into()),
            config: Box::new(config.clone()),
        };
        // Only Claude's connector says what came of it.
        assert!(hub.apply(&Actor::Connector { name: "codex".into() }, &failed).is_err());
        let applied = hub.apply(&Actor::Connector { name: "claude".into() }, &failed).unwrap();
        assert!(applied.changes.touches(SetupChange::KIND));
        assert!(applied.changes.touches(ProjectSetup::KIND));
        assert_eq!(read(&hub)[0].status, ChangeStatus::Failed { message: "No browser".into() });
        let setup =
            hub.read(|read| read.get::<ProjectSetup>(&project_id(AgentKind::Claude, &project))).unwrap().unwrap();
        assert_eq!(setup.config, config);
    }
}
