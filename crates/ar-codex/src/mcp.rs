//! The MCP servers a Codex thread is started with: the `mcp_servers` part of
//! the configuration a thread opens with (`thread/start` and `thread/resume`
//! take settings for the thread alone, over Codex's own files).
//!
//! Codex has no switch for "only these": the servers its own `config.toml`
//! files name are turned off for the thread one by one, by name.
//!
//! The settings hold no secret. A header's value is named by a variable of
//! Codex's process (`env_http_headers`), set as the app starts it
//! ([`ar_agents::mcp::Plan`]). Codex passes a variable on to a server it
//! starts only under the same name (`env_vars`), so a server with
//! environment variables is started through the app's launcher, which gives
//! each its own name and becomes the server.

use std::path::Path;

use serde_json::{Map, Value, json};

use ar_agents::mcp::{Plan, PlannedTransport, expand, launcher_args};

use crate::config::server_name;

/// The `mcp_servers` settings a thread opens with: `plan`'s servers, on, and
/// each of `own` (the names in Codex's own files) that isn't one of them, off.
/// `lookup` fills in the `${VARIABLE}`s of a command, its arguments and a
/// URL, which Codex takes as written.
pub fn overrides(
    plan: &Plan,
    launcher: Option<&Path>,
    own: &[String],
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Map<String, Value> {
    let mut servers = Map::new();
    for server in &plan.servers {
        let mut entry = Map::new();
        match &server.transport {
            PlannedTransport::Stdio { command, args, env, cwd } => {
                let command = expand(command, lookup);
                let args: Vec<String> = args.iter().map(|arg| expand(arg, lookup)).collect();
                match (env.is_empty(), launcher) {
                    (true, _) => {
                        entry.insert("command".into(), json!(command));
                        entry.insert("args".into(), json!(args));
                    }
                    (false, Some(launcher)) => {
                        entry.insert("command".into(), json!(launcher.display().to_string()));
                        entry.insert("args".into(), json!(launcher_args(&command, &args, env, None)));
                        let variables: Vec<&String> = env.iter().map(|(_, variable)| variable).collect();
                        entry.insert("env_vars".into(), json!(variables));
                    }
                    (false, None) => {
                        tracing::warn!(server = %server.name, "No launcher to pass the server its environment");
                        entry.insert("command".into(), json!(command));
                        entry.insert("args".into(), json!(args));
                    }
                }
                if let Some(cwd) = cwd {
                    entry.insert("cwd".into(), json!(cwd.display().to_string()));
                }
            }
            PlannedTransport::Remote { url, headers, .. } => {
                entry.insert("url".into(), json!(expand(url, lookup)));
                if !headers.is_empty() {
                    let named: Map<String, Value> =
                        headers.iter().map(|(header, variable)| (header.clone(), json!(variable))).collect();
                    entry.insert("env_http_headers".into(), Value::Object(named));
                }
            }
        }
        entry.insert("enabled".into(), json!(true));
        // The app's own tools only look and show: they run without asking.
        if server.trusted {
            entry.insert("default_tools_approval_mode".into(), json!("approve"));
        }
        servers.insert(server_name(&server.name), Value::Object(entry));
    }
    for name in own {
        if !servers.contains_key(name) {
            servers.insert(name.clone(), json!({ "enabled": false }));
        }
    }
    servers
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ar_agents::mcp::{RemoteKind, Secret, Server, Transport};

    use super::*;

    #[test]
    fn a_threads_settings_name_secrets_by_variable_and_turn_codexs_own_servers_off() {
        let servers = [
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
                name: "docs server".into(),
                transport: Transport::Stdio {
                    command: "${TOOLS}/docs".into(),
                    args: vec!["--root".into(), "${MISSING:-.}".into()],
                    env: vec![("DOCS_TOKEN".into(), Secret::new("d-secret-1"))],
                    cwd: Some(PathBuf::from("/work/docs")),
                },
                trusted: false,
            },
            Server {
                name: "search".into(),
                transport: Transport::Remote {
                    kind: RemoteKind::Http,
                    url: "https://mcp.example.com/search".into(),
                    headers: vec![("Authorization".into(), Secret::new("Bearer s-secret-2"))],
                },
                trusted: false,
            },
        ];
        let lookup = |name: &str| (name == "TOOLS").then(|| "/opt/tools".to_owned());
        let plan = Plan::new(&servers, &lookup);
        let own = ["search".to_owned(), "indexer".to_owned()];
        let settings = Value::Object(overrides(&plan, Some(Path::new("/usr/bin/agent-hub")), &own, &lookup));
        assert_eq!(
            settings,
            json!({
                "agent-hub": {
                    "command": "/usr/bin/agent-hub",
                    "args": ["--mcp-tools"],
                    "enabled": true,
                    "default_tools_approval_mode": "approve",
                },
                // Its variable gets its own name from the app's launcher, which Codex
                // passes the numbered one on to.
                "docs_server": {
                    "command": "/usr/bin/agent-hub",
                    "args": ["--mcp-env", "DOCS_TOKEN=AGENT_HUB_MCP_SECRET_0", "--", "/opt/tools/docs", "--root", "."],
                    "env_vars": ["AGENT_HUB_MCP_SECRET_0"],
                    "cwd": "/work/docs",
                    "enabled": true,
                },
                "search": {
                    "url": "https://mcp.example.com/search",
                    "env_http_headers": {"Authorization": "AGENT_HUB_MCP_SECRET_1"},
                    "enabled": true,
                },
                // Codex's own, which the thread doesn't get.
                "indexer": {"enabled": false},
            })
        );
        let text = settings.to_string();
        assert!(!text.contains("d-secret-1") && !text.contains("s-secret-2"), "{text}");
    }
}
