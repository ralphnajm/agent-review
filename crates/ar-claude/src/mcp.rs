//! The MCP servers a Claude Code session is started with: the configuration
//! it's given (`--mcp-config`, a file of the session's own), keeping the
//! servers of Claude Code's own files out ([`denying`]), and signing in to one.
//!
//! A session isn't started with `--strict-mcp-config`: that loads nothing but
//! what's given, which drops the claude.ai account's connectors too. The
//! short session that signs in to one server is, as it needs no other.
//!
//! The configuration holds no secret: the value of each environment variable
//! and header is `${VARIABLE}`, which Claude Code fills in from its own
//! process's variables, set as the app starts it ([`ar_agents::mcp::Plan`]).

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde_json::{Map, Value, json};

use ar_agents::mcp::{Plan, PlannedTransport, Server, Transport, launcher_args};
use ar_agents::{DetectedAgent, StartOptions};

/// How long the user has to sign in, in their browser.
const SIGN_IN: Duration = Duration::from_mins(5);
/// How long Claude Code has to answer a request of the app's.
const ANSWER: Duration = Duration::from_secs(30);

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

/// What `--settings` takes to keep the servers of Claude Code's own files
/// (`own`, their names) out of a session given `given`: each is denied by
/// name (`deniedMcpServers`), which leaves the account's connectors and the
/// plugins' servers alone. One with the name of a given server isn't: Claude
/// Code starts the given one in its place, and a denied name would keep that
/// out too. `None` when there's nothing to keep out.
pub fn denying(own: &[String], given: &[Server]) -> Option<Value> {
    let denied: Vec<Value> = own
        .iter()
        .filter(|name| !given.iter().any(|server| server.name == **name))
        // Claude Code compares names as they are, and refuses an entry that could never match.
        .filter(|name| !name.is_empty() && name.trim() == name.as_str())
        .map(|name| json!({ "serverName": name }))
        .collect();
    (!denied.is_empty()).then(|| json!({ "deniedMcpServers": denied }))
}

/// Signs the user in to the remote server `name`, one of `options`'s: in a
/// short session given it, Claude Code is asked for the sign-in page, which
/// opens in the user's browser, and takes the sign-in back itself. Waits
/// until the server is connected. Claude Code keeps the sign-in with its
/// own, for every later session given the same server.
pub fn sign_in(agent: &DetectedAgent, project: &Path, name: &str, options: &StartOptions) -> anyhow::Result<()> {
    let Some(server) = options.mcp_servers.iter().find(|server| server.name == name) else {
        bail!("There's no MCP server named {name}.");
    };
    if !matches!(server.transport, Transport::Remote { .. }) {
        bail!("Only a server at a URL signs in.");
    }
    let plan = Plan::from_env(std::slice::from_ref(server));
    let config = config(&plan, options.mcp_launcher.as_deref());
    let file = match &options.runtime_dir {
        Some(dir) => {
            Some(ar_agents::mcp::write_private(&dir.join("mcp"), "claude-sign-in", config.to_string().as_bytes())?)
        }
        None => None,
    };
    let given = file.as_ref().map_or_else(|| config.to_string().into(), |file| file.clone().into_os_string());
    let mut command = Command::new(&agent.path);
    command
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
        .arg("--mcp-config")
        .arg(given)
        .arg("--strict-mcp-config")
        .envs(plan.env.iter().map(|(name, value)| (name, value.expose())))
        .current_dir(project)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let result = command.spawn().context("Couldn't start Claude Code to sign in").and_then(|mut child| {
        let result = converse(&mut child, name);
        let _ = child.kill();
        let _ = child.wait();
        result
    });
    if let Some(file) = file {
        let _ = std::fs::remove_file(file);
    }
    result
}

/// Asks the session `child` to sign in to `name` and waits for it to connect.
fn converse(child: &mut std::process::Child, name: &str) -> anyhow::Result<()> {
    let mut stdin = child.stdin.take().context("Claude Code has no input")?;
    let stdout = child.stdout.take().context("Claude Code has no output")?;
    let (sender, lines) = mpsc::channel::<Value>();
    std::thread::Builder::new().name("mcp-sign-in".into()).spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(message) = serde_json::from_str(&line)
                && sender.send(message).is_err()
            {
                break;
            }
        }
    })?;
    let mut ask = |id: &str, request: Value| -> anyhow::Result<()> {
        let line = json!({"type": "control_request", "request_id": id, "request": request});
        writeln!(stdin, "{line}").and_then(|()| stdin.flush()).context("Couldn't talk to Claude Code")
    };
    // The answer to the request `id`, or why it was refused.
    let answer = |id: &str, within: Duration| -> anyhow::Result<Value> {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = lines.recv_timeout(left).map_err(|_| anyhow::anyhow!("Claude Code didn't answer."))?;
            let response = &message["response"];
            if message["type"] != "control_response" || response["request_id"] != id {
                continue;
            }
            if response["subtype"] == "success" {
                return Ok(response["response"].clone());
            }
            bail!("{}", response["error"].as_str().unwrap_or("Claude Code refused the sign-in."));
        }
    };
    ask("initialize", json!({"subtype": "initialize"}))?;
    answer("initialize", ANSWER)?;
    ask("sign-in", json!({"subtype": "mcp_authenticate", "serverName": name}))?;
    let started = answer("sign-in", ANSWER)?;
    match started["authUrl"].as_str() {
        Some(url) => open_in_browser(url)?,
        // Signed in already.
        None => return Ok(()),
    }
    // Claude Code hears the browser come back; the server connects once it has.
    let deadline = Instant::now() + SIGN_IN;
    let mut asked = 0;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(1));
        asked += 1;
        let id = format!("status-{asked}");
        ask(&id, json!({"subtype": "mcp_status"}))?;
        let status = answer(&id, ANSWER)?;
        let server = status["mcpServers"].as_array().and_then(|servers| servers.iter().find(|s| s["name"] == name));
        if server.is_some_and(|server| server["status"] == "connected") {
            return Ok(());
        }
    }
    bail!("The sign-in took too long.")
}

/// Opens `url` in the user's browser.
fn open_in_browser(url: &str) -> anyhow::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        Command::new("xdg-open")
    };
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Couldn't open the sign-in page in a browser")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ar_agents::mcp::{RemoteKind, Secret, Server};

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

    #[test]
    fn only_a_remote_server_of_the_sessions_signs_in() {
        let agent =
            DetectedAgent { kind: ar_agents::AgentKind::Claude, path: "/nonexistent/claude".into(), version: None };
        let options = StartOptions { mcp_servers: servers(), ..StartOptions::default() };
        let dir = Path::new(".");
        assert!(sign_in(&agent, dir, "nowhere", &options).unwrap_err().to_string().contains("no MCP server"));
        assert!(sign_in(&agent, dir, "docs", &options).unwrap_err().to_string().contains("at a URL"));
    }
}
