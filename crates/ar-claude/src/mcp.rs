//! The MCP servers a Claude Code session is started with: the configuration
//! it's given (`--mcp-config`, a file of the session's own, with
//! `--strict-mcp-config` so nothing else loads: not Claude Code's own files,
//! its plugins' servers or the claude.ai account's connectors).
//!
//! The configuration holds no secret: the value of each environment variable
//! and header is `${VARIABLE}`, which Claude Code fills in from its own
//! process's variables, set as the app starts it ([`ar_agents::mcp::Plan`]).

use std::path::Path;

use serde_json::{Map, Value, json};

use ar_agents::mcp::{Plan, PlannedTransport, launcher_args};

/// What `--mcp-config` takes for `plan`. A server with a working folder is
/// started through `launcher`, since Claude Code's configuration has no
/// place for one.
pub fn config(plan: &Plan, launcher: Option<&Path>) -> Value {
    let named = |pairs: &[(String, String)]| -> Map<String, Value> {
        pairs.iter().map(|(name, variable)| (name.clone(), json!(format!("${{{variable}}}")))).collect()
    };
    let mut servers = Map::new();
    for server in &plan.servers {
        let mut entry = Map::new();
        match &server.transport {
            PlannedTransport::Stdio { command, args, env, cwd } => {
                entry.insert("type".into(), json!("stdio"));
                if let (Some(cwd), Some(launcher)) = (cwd, launcher) {
                    entry.insert("command".into(), json!(launcher.display().to_string()));
                    entry.insert("args".into(), json!(launcher_args(command, args, &[], Some(cwd))));
                } else {
                    entry.insert("command".into(), json!(command));
                    entry.insert("args".into(), json!(args));
                }
                if !env.is_empty() {
                    entry.insert("env".into(), Value::Object(named(env)));
                }
            }
            PlannedTransport::Remote { kind, url, headers } => {
                entry.insert("type".into(), json!(kind.name()));
                entry.insert("url".into(), json!(url));
                if !headers.is_empty() {
                    entry.insert("headers".into(), Value::Object(named(headers)));
                }
            }
        }
        servers.insert(server.name.clone(), Value::Object(entry));
    }
    json!({ "mcpServers": servers })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ar_agents::mcp::{RemoteKind, Secret, Server, Transport};

    use super::*;

    fn servers() -> Vec<Server> {
        vec![
            Server {
                name: "agent-hub".into(),
                transport: Transport::Stdio {
                    command: "/usr/bin/agent-hub".into(),
                    args: vec!["--mcp-tools".into()],
                    env: Vec::new(),
                    cwd: None,
                },
                trusted: true,
            },
            Server {
                name: "docs".into(),
                transport: Transport::Stdio {
                    command: "npx".into(),
                    args: vec!["-y".into(), "docs-mcp".into()],
                    env: vec![("DOCS_TOKEN".into(), Secret::new("d-secret-1"))],
                    cwd: Some(PathBuf::from("/work/docs")),
                },
                trusted: false,
            },
            Server {
                name: "search".into(),
                transport: Transport::Remote {
                    kind: RemoteKind::Sse,
                    url: "https://mcp.example.com/sse".into(),
                    headers: vec![("Authorization".into(), Secret::new("Bearer s-secret-2"))],
                },
                trusted: false,
            },
        ]
    }

    #[test]
    fn the_configuration_names_secrets_by_variable_and_never_holds_them() {
        let plan = Plan::new(&servers(), &|_| None);
        let config = config(&plan, Some(Path::new("/usr/bin/agent-hub")));
        assert_eq!(
            config,
            json!({"mcpServers": {
                "agent-hub": {"type": "stdio", "command": "/usr/bin/agent-hub", "args": ["--mcp-tools"]},
                // Its working folder is set by the app's launcher, which becomes the server.
                "docs": {
                    "type": "stdio",
                    "command": "/usr/bin/agent-hub",
                    "args": ["--mcp-env", "--cwd", "/work/docs", "--", "npx", "-y", "docs-mcp"],
                    "env": {"DOCS_TOKEN": "${AGENT_HUB_MCP_SECRET_0}"},
                },
                "search": {
                    "type": "sse",
                    "url": "https://mcp.example.com/sse",
                    "headers": {"Authorization": "${AGENT_HUB_MCP_SECRET_1}"},
                },
            }})
        );
        let text = config.to_string();
        assert!(!text.contains("d-secret-1") && !text.contains("s-secret-2"), "{text}");
        // The values are the process's variables.
        let env: Vec<_> = plan.env.iter().map(|(name, value)| (name.as_str(), value.expose())).collect();
        assert_eq!(env, [("AGENT_HUB_MCP_SECRET_0", "d-secret-1"), ("AGENT_HUB_MCP_SECRET_1", "Bearer s-secret-2")]);
    }
}
