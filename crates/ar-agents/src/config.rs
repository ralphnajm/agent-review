//! How a project sets up its agent, as the agent's files on disk say:
//! what [`crate::Adapter::project_config`] reads, read-only, for a project's
//! settings view and to fill in what a session doesn't say.

use serde::{Deserialize, Serialize};

use crate::{Capabilities, SlashCommand, Source, Subagent};

/// A project's agent setup, from the user's, the project's and the user's
/// private project files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub mcp_servers: Vec<ConfiguredServer>,
    pub hooks: Vec<Hook>,
    pub permissions: Vec<PermissionRule>,
    /// How tool calls are approved unless a rule says otherwise, as the
    /// agent names the mode (such as `acceptEdits`).
    pub default_mode: Option<(String, Scope)>,
    /// The names of the environment variables the agent gets (never their values).
    pub env: Vec<(String, Scope)>,
    /// The model the settings choose, if they do.
    pub model: Option<(String, Scope)>,
    /// Commands and skills, from their files.
    pub commands: Vec<SlashCommand>,
    pub subagents: Vec<Subagent>,
}

/// Which file a setting comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// The user's, for every project.
    User,
    /// The project's, shared with everyone who works on it.
    Project,
    /// The user's own for this project, not shared.
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfiguredServer {
    pub name: String,
    pub scope: Scope,
    pub transport: Transport,
    /// Whether sessions in the project use it: a project's servers need the
    /// user's approval, and any can be turned off.
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// A program the agent starts.
    Stdio { command: String, args: Vec<String> },
    /// A server at a URL (`http` or `sse`).
    Remote { url: String },
}

/// An MCP server for the user to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewServer {
    pub name: String,
    pub scope: Scope,
    pub transport: Transport,
}

/// A command the agent runs at a point of its work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hook {
    /// When it runs, as the agent names it (such as `PreToolUse`).
    pub event: String,
    /// Which tools it runs for, when it's about tools; `None` for all.
    pub matcher: Option<String>,
    pub command: String,
    pub scope: Scope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub decision: Decision,
    /// The rule, in the agent's terms (such as `Bash(cargo test:*)`).
    pub rule: String,
    pub scope: Scope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

impl Capabilities {
    /// Fills in where the subagents and commands a session named come
    /// from, when it didn't say, from the project's `config`. What no file
    /// defines is the agent's own, except a plugin's (`plugin:name`).
    pub fn fill_sources(&mut self, config: &ProjectConfig) {
        for subagent in &mut self.subagents {
            if subagent.source == Source::Unknown {
                subagent.source = config
                    .subagents
                    .iter()
                    .find(|defined| defined.name == subagent.name)
                    .map_or_else(|| unfiled(&subagent.name), |defined| defined.source);
            }
        }
        for command in &mut self.commands {
            if command.source == Source::Unknown {
                command.source = config
                    .commands
                    .iter()
                    .find(|defined| defined.name == command.name)
                    .map_or_else(|| unfiled(&command.name), |defined| defined.source);
            }
        }
    }
}

/// Where something no file defines comes from.
fn unfiled(name: &str) -> Source {
    if name.contains(':') { Source::Plugin } else { Source::Builtin }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_the_session_left_out_come_from_the_files() {
        let unknown = |name: &str| Subagent { name: name.into(), description: String::new(), source: Source::Unknown };
        let mut capabilities = Capabilities {
            subagents: vec![unknown("reviewer"), unknown("Explore"), unknown("tools:helper")],
            ..Capabilities::default()
        };
        let config = ProjectConfig {
            subagents: vec![Subagent {
                name: "reviewer".into(),
                description: "Reviews".into(),
                source: Source::Project,
            }],
            ..ProjectConfig::default()
        };
        capabilities.fill_sources(&config);
        let sources: Vec<Source> = capabilities.subagents.iter().map(|subagent| subagent.source).collect();
        assert_eq!(sources, [Source::Project, Source::Builtin, Source::Plugin]);
    }
}
