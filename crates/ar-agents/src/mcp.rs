//! The MCP servers the app gives a session when it starts it, in words every
//! agent shares; each adapter turns them into what its CLI takes
//! ([`crate::StartOptions::mcp_servers`]).
//!
//! The values of a server's environment variables and headers are secrets:
//! they never go into a file or into what the app sends an agent. A session's
//! [`Plan`] names each by a variable of the agent's own process
//! (`AGENT_HUB_MCP_SECRET_<n>`), which the app sets as it starts the agent;
//! the configuration the agent is given says only the variable's name. Where
//! an agent's configuration can't say that (or a working folder), the server
//! is started through the app's launcher ([`launcher_args`], run by
//! `agent-hub --mcp-env`), which sets it up and becomes the server.
//!
//! A session isn't given the user's servers themselves but one server of the
//! app's, the gateway ([`gateway`], run by `agent-hub --mcp-gateway`), which
//! has them behind it: the agent sees its two tools, one to search the
//! servers' tools and one to call a tool, however many servers there are. A
//! call through it is shown, asked about and allowed as the tool it reaches
//! ([`proxied`]).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Scope;

/// The start of the variables a session's secrets are passed in.
pub const VARIABLE_PREFIX: &str = "AGENT_HUB_MCP_SECRET_";
/// The launcher's first argument (`agent-hub --mcp-env …`).
pub const LAUNCHER_FLAG: &str = "--mcp-env";
/// The name agents know the gateway by, which no other server takes.
pub const GATEWAY: &str = "gateway";
/// The gateway's first argument (`agent-hub --mcp-gateway <servers>`).
pub const GATEWAY_FLAG: &str = "--mcp-gateway";
/// The gateway's tool that searches the tools of the servers behind it.
pub const GATEWAY_SEARCH: &str = "tool_search";
/// The gateway's tool that calls a tool of a server behind it.
pub const GATEWAY_CALL: &str = "tool_call";
/// The start of the variables the gateway's own process gets the secrets in.
pub const GATEWAY_VARIABLE_PREFIX: &str = "AGENT_HUB_GATEWAY_SECRET_";

/// The variable of the gateway's process that names the app's socket, where it asks for a server's token.
pub const GATEWAY_APP_SOCKET: &str = "AGENT_HUB_APP_SOCKET";

/// A value that's never shown: its debug output hides it, and it isn't serialized.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value itself, for the one place that hands it on.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// How a remote server is spoken to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteKind {
    /// Streamable HTTP.
    #[default]
    Http,
    /// Server-sent events, the older way.
    Sse,
}

impl RemoteKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }

    /// The kind a URL is taken for when nothing says: `…/sse` is the older way.
    pub fn of_url(url: &str) -> Self {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        if path.trim_end_matches('/').ends_with("/sse") { Self::Sse } else { Self::Http }
    }
}

/// An MCP server a session is started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    pub transport: Transport,
    /// The app's own: its tools run without asking.
    pub trusted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// A program the agent starts.
    Stdio { command: String, args: Vec<String>, env: Vec<(String, Secret)>, cwd: Option<PathBuf> },
    /// A server at a URL.
    Remote { kind: RemoteKind, url: String, headers: Vec<(String, Secret)> },
}

/// An MCP server found in an agent's own configuration files, whole: what
/// the app imports into its own list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    /// Which of the agent's files it's in.
    pub scope: Scope,
    pub transport: Transport,
    /// Whether the agent's sessions used it.
    pub enabled: bool,
}

/// A session's servers as an agent's configuration can say them: every
/// secret value replaced by the name of a variable of the agent's process.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    pub servers: Vec<Planned>,
    /// The variables the agent's process is started with, and their values.
    pub env: Vec<(String, Secret)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Planned {
    pub name: String,
    #[serde(default)]
    pub trusted: bool,
    pub transport: PlannedTransport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlannedTransport {
    /// `env`: each variable the server gets, and the variable of the agent's process that holds its value.
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
        #[serde(default)]
        cwd: Option<PathBuf>,
    },
    /// `headers`: each header, and the variable of the agent's process that holds its value.
    Remote {
        #[serde(default)]
        kind: RemoteKind,
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
}

impl Plan {
    /// Plans `servers`: their secret values (with the `${VARIABLE}`s in them
    /// filled in by `lookup`, as [`expand`] does) go to numbered variables.
    pub fn new(servers: &[Server], lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        Self::named(servers, VARIABLE_PREFIX, lookup)
    }

    /// [`Plan::new`], with variables that start with `prefix`.
    fn named(servers: &[Server], prefix: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let mut plan = Self::default();
        let variable = |value: &Secret, env: &mut Vec<(String, Secret)>| {
            let name = format!("{prefix}{}", env.len());
            env.push((name.clone(), Secret::new(expand(value.expose(), lookup))));
            name
        };
        for server in servers {
            let transport = match &server.transport {
                Transport::Stdio { command, args, env, cwd } => PlannedTransport::Stdio {
                    command: command.clone(),
                    args: args.clone(),
                    env: env.iter().map(|(name, value)| (name.clone(), variable(value, &mut plan.env))).collect(),
                    cwd: cwd.clone(),
                },
                Transport::Remote { kind, url, headers } => PlannedTransport::Remote {
                    kind: *kind,
                    url: url.clone(),
                    headers: headers
                        .iter()
                        .map(|(name, value)| (name.clone(), variable(value, &mut plan.env)))
                        .collect(),
                },
            };
            plan.servers.push(Planned { name: server.name.clone(), trusted: server.trusted, transport });
        }
        plan
    }

    /// Plans `servers` with the variables of the app's own process.
    pub fn from_env(servers: &[Server]) -> Self {
        Self::new(servers, &|name| std::env::var(name).ok())
    }
}

/// The gateway as a session's server: `program` (the app) run again with
/// `behind`, the servers it reaches for the session, in its arguments. Their
/// secret values aren't there: each is a variable of the gateway's own
/// process, which whoever starts it sets ([`Plan`], once more). The
/// `${VARIABLE}`s of their commands, arguments, folders and URLs are filled in
/// by `lookup` here, since the gateway may start with fewer variables.
///
/// `app_socket` is where the gateway asks the app for a server's token when
/// the server refuses the one it was started with.
pub fn gateway(
    program: &Path,
    behind: &[Server],
    lookup: &dyn Fn(&str) -> Option<String>,
    app_socket: Option<&Path>,
) -> Server {
    let mut plan = gateway_plan(behind, lookup);
    if let Some(socket) = app_socket {
        plan.env.push((GATEWAY_APP_SOCKET.to_owned(), Secret::new(socket.display().to_string())));
    }
    let servers = serde_json::json!({ "servers": plan.servers }).to_string();
    Server {
        name: GATEWAY.to_owned(),
        transport: Transport::Stdio {
            command: program.display().to_string(),
            args: vec![GATEWAY_FLAG.to_owned(), servers],
            env: plan.env,
            cwd: None,
        },
        trusted: false,
    }
}

/// The servers `behind` the gateway as it's started with them: their secret
/// values in numbered variables, and the `${VARIABLE}`s of their commands,
/// arguments, folders and URLs filled in by `lookup`. The app's own client
/// of the servers (their status) plans them the same way.
pub fn gateway_plan(behind: &[Server], lookup: &dyn Fn(&str) -> Option<String>) -> Plan {
    let mut plan = Plan::named(behind, GATEWAY_VARIABLE_PREFIX, lookup);
    for server in &mut plan.servers {
        match &mut server.transport {
            PlannedTransport::Stdio { command, args, cwd, .. } => {
                *command = expand(command, lookup);
                for arg in args {
                    *arg = expand(arg, lookup);
                }
                if let Some(folder) = cwd {
                    *folder = PathBuf::from(expand(&folder.to_string_lossy(), lookup));
                }
            }
            PlannedTransport::Remote { url, .. } => *url = expand(url, lookup),
        }
    }
    plan
}

/// The servers behind a gateway, read back from its argument ([`gateway`]).
pub fn gateway_servers(argument: &str) -> Result<Vec<Planned>, String> {
    #[derive(Deserialize)]
    struct Given {
        servers: Vec<Planned>,
    }
    serde_json::from_str::<Given>(argument)
        .map(|given| given.servers)
        .map_err(|err| format!("Can't read the gateway's servers: {err}"))
}

/// The tool a call through the gateway reaches.
#[derive(Debug, Clone, PartialEq)]
pub struct Proxied {
    pub server: String,
    pub tool: String,
    /// What the tool is called with.
    pub arguments: serde_json::Value,
}

/// What a call of `tool` on the server `server` with `input` reaches, when
/// it's the gateway's [`GATEWAY_CALL`]: the server and tool it names. An
/// adapter shows the call, asks about it and takes the rules for it under
/// that tool's own name, as if the agent had the server itself.
pub fn proxied(server: &str, tool: &str, input: &serde_json::Value) -> Option<Proxied> {
    if server != GATEWAY || tool != GATEWAY_CALL {
        return None;
    }
    let named = |key: &str| input.get(key).and_then(serde_json::Value::as_str).filter(|name| !name.is_empty());
    Some(Proxied {
        server: named("server")?.to_owned(),
        tool: named("tool")?.to_owned(),
        arguments: input.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({})),
    })
}

/// `text` with each `${VARIABLE}` replaced by what `lookup` says it holds, and
/// each `${VARIABLE:-fallback}` by the fallback when it holds nothing. One
/// that holds nothing and has no fallback stays as written.
pub fn expand(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut expanded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let Some(length) = rest[start..].find('}') else { break };
        let end = start + length;
        let inner = &rest[start + 2..end];
        let (name, fallback) = match inner.split_once(":-") {
            Some((name, fallback)) => (name, Some(fallback)),
            None => (inner, None),
        };
        let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        let value = if valid { lookup(name).filter(|value| !value.is_empty()) } else { None };
        expanded.push_str(&rest[..start]);
        match (value, fallback.filter(|_| valid)) {
            (Some(value), _) => expanded.push_str(&value),
            (None, Some(fallback)) => expanded.push_str(fallback),
            (None, None) => expanded.push_str(&rest[start..=end]),
        }
        rest = &rest[end + 1..];
    }
    expanded.push_str(rest);
    expanded
}

/// The arguments that have the app's launcher start `command` with `args` in
/// `cwd`, each variable of `env` set from the variable of its own process
/// named beside it (which it then drops): what follows the launcher's program.
pub fn launcher_args(command: &str, args: &[String], env: &[(String, String)], cwd: Option<&Path>) -> Vec<String> {
    let mut launcher = vec![LAUNCHER_FLAG.to_owned()];
    if let Some(cwd) = cwd {
        launcher.extend(["--cwd".to_owned(), cwd.display().to_string()]);
    }
    launcher.extend(env.iter().map(|(name, variable)| format!("{name}={variable}")));
    launcher.extend(["--".to_owned(), command.to_owned()]);
    launcher.extend(args.iter().cloned());
    launcher
}

/// What the launcher is asked to start ([`launcher_args`], read back).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launcher {
    pub cwd: Option<PathBuf>,
    /// Each variable to set, and the variable that holds its value.
    pub env: Vec<(String, String)>,
    pub command: String,
    pub args: Vec<String>,
}

impl Launcher {
    /// Reads the arguments after [`LAUNCHER_FLAG`].
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut args = args.into_iter();
        let (mut cwd, mut env) = (None, Vec::new());
        loop {
            let arg = args.next().ok_or("Expected `--` and the server's command")?;
            if arg == "--" {
                break;
            }
            if arg == "--cwd" {
                cwd = Some(PathBuf::from(args.next().ok_or("Expected a folder after --cwd")?));
                continue;
            }
            let (name, variable) = arg.split_once('=').ok_or_else(|| format!("Expected NAME=VARIABLE, not {arg}"))?;
            env.push((name.to_owned(), variable.to_owned()));
        }
        let command = args.next().ok_or("Expected the server's command after `--`")?;
        Ok(Self { cwd, env, command, args: args.collect() })
    }

    /// The command that is the server: its variables set from those that
    /// hold their values in `lookup`, which it doesn't get itself.
    pub fn command(&self, lookup: &dyn Fn(&str) -> Option<String>) -> std::process::Command {
        let mut command = std::process::Command::new(&self.command);
        command.args(&self.args);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        for (name, variable) in &self.env {
            if let Some(value) = lookup(variable) {
                command.env(name, value);
            }
        }
        // The variables that held the values aren't the server's to see.
        for (_, variable) in &self.env {
            if !self.env.iter().any(|(name, _)| name == variable) {
                command.env_remove(variable);
            }
        }
        command
    }

    /// Becomes the server (on Unix, in this process's place; elsewhere it
    /// runs it and ends with its exit code). Returns only if it couldn't start.
    pub fn run(&self) -> std::io::Error {
        let mut command = self.command(&|name| std::env::var(name).ok());
        #[cfg(unix)]
        {
            std::os::unix::process::CommandExt::exec(&mut command)
        }
        #[cfg(not(unix))]
        {
            match command.status() {
                Ok(status) => std::process::exit(status.code().unwrap_or(1)),
                Err(err) => err,
            }
        }
    }
}

/// Writes `contents` to a new file in `dir` that only the user can read (and
/// makes `dir`, the user's alone, if it isn't there): a session's
/// configuration, removed with the session. Its path.
pub fn write_private(dir: &Path, prefix: &str, contents: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    loop {
        let name = format!("{prefix}-{}-{}.json", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = dir.join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(contents)?;
                return Ok(path);
            }
            // Left by an earlier run of the app with this process id.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(&path)?;
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(name: &str) -> Option<String> {
        match name {
            "HOME_TOKEN" => Some("from-env".into()),
            "EMPTY" => Some(String::new()),
            _ => None,
        }
    }

    fn servers() -> Vec<Server> {
        vec![
            Server {
                name: "docs".into(),
                transport: Transport::Stdio {
                    command: "npx".into(),
                    args: vec!["-y".into(), "docs-mcp".into()],
                    env: vec![("API_KEY".into(), Secret::new("k-123")), ("TOKEN".into(), Secret::new("${HOME_TOKEN}"))],
                    cwd: Some("/work".into()),
                },
                trusted: false,
            },
            Server {
                name: "search".into(),
                transport: Transport::Remote {
                    kind: RemoteKind::Http,
                    url: "https://mcp.example.com/search".into(),
                    headers: vec![("Authorization".into(), Secret::new("Bearer s-456"))],
                },
                trusted: false,
            },
        ]
    }

    #[test]
    fn a_plan_names_every_secret_by_a_variable_and_holds_no_value_itself() {
        let plan = Plan::new(&servers(), &lookup);
        let PlannedTransport::Stdio { env, .. } = &plan.servers[0].transport else { panic!() };
        assert_eq!(
            *env,
            [
                ("API_KEY".to_owned(), "AGENT_HUB_MCP_SECRET_0".to_owned()),
                ("TOKEN".to_owned(), "AGENT_HUB_MCP_SECRET_1".to_owned())
            ]
        );
        let PlannedTransport::Remote { headers, .. } = &plan.servers[1].transport else { panic!() };
        assert_eq!(*headers, [("Authorization".to_owned(), "AGENT_HUB_MCP_SECRET_2".to_owned())]);
        // The values go to the agent's process only, with the variables in them filled in.
        let values: Vec<(&str, &str)> = plan.env.iter().map(|(name, value)| (name.as_str(), value.expose())).collect();
        assert_eq!(
            values,
            [
                ("AGENT_HUB_MCP_SECRET_0", "k-123"),
                ("AGENT_HUB_MCP_SECRET_1", "from-env"),
                ("AGENT_HUB_MCP_SECRET_2", "Bearer s-456")
            ]
        );
        let shown = format!("{:?} {:?}", plan.servers, servers());
        assert!(!shown.contains("k-123") && !shown.contains("s-456"), "{shown}");
    }

    #[test]
    fn the_gateway_carries_its_servers_without_their_values() {
        let gateway = gateway(Path::new("/usr/bin/agent-hub"), &servers(), &lookup, None);
        assert_eq!((gateway.name.as_str(), gateway.trusted), (GATEWAY, false));
        let Transport::Stdio { command, args, env, cwd } = &gateway.transport else { panic!() };
        assert_eq!((command.as_str(), args[0].as_str(), cwd), ("/usr/bin/agent-hub", GATEWAY_FLAG, &None));
        assert!(!args[1].contains("k-123") && !args[1].contains("s-456") && !args[1].contains("from-env"), "{args:?}");
        // The values are its own process's variables, which the agent's plan passes on.
        let values: Vec<(&str, &str)> = env.iter().map(|(name, value)| (name.as_str(), value.expose())).collect();
        assert_eq!(
            values,
            [
                ("AGENT_HUB_GATEWAY_SECRET_0", "k-123"),
                ("AGENT_HUB_GATEWAY_SECRET_1", "from-env"),
                ("AGENT_HUB_GATEWAY_SECRET_2", "Bearer s-456")
            ]
        );
        let behind = gateway_servers(&args[1]).unwrap();
        assert_eq!(behind.iter().map(|server| server.name.as_str()).collect::<Vec<_>>(), ["docs", "search"]);
        let PlannedTransport::Stdio { env, cwd, .. } = &behind[0].transport else { panic!() };
        assert_eq!(env[0], ("API_KEY".to_owned(), "AGENT_HUB_GATEWAY_SECRET_0".to_owned()));
        assert_eq!(cwd.as_deref(), Some(Path::new("/work")));
        assert!(gateway_servers("{}").is_err());
    }

    #[test]
    fn a_variable_in_a_command_is_filled_in_for_the_gateway() {
        let server = Server {
            name: "local".into(),
            transport: Transport::Stdio {
                command: "${HOME_TOKEN}/bin/serve".into(),
                args: vec!["--root=${MISSING:-.}".into()],
                env: Vec::new(),
                cwd: None,
            },
            trusted: false,
        };
        let gateway = gateway(Path::new("agent-hub"), &[server], &lookup, None);
        let Transport::Stdio { args, .. } = &gateway.transport else { panic!() };
        let PlannedTransport::Stdio { command, args, .. } = &gateway_servers(&args[1]).unwrap()[0].transport else {
            panic!()
        };
        assert_eq!((command.as_str(), args[0].as_str()), ("from-env/bin/serve", "--root=."));
    }

    #[test]
    fn a_call_through_the_gateway_is_the_tool_it_reaches() {
        let input = serde_json::json!({"server": "mail", "tool": "send_draft", "arguments": {"id": 4}});
        assert_eq!(
            proxied(GATEWAY, GATEWAY_CALL, &input),
            Some(Proxied { server: "mail".into(), tool: "send_draft".into(), arguments: serde_json::json!({"id": 4}) })
        );
        let bare = serde_json::json!({"server": "mail", "tool": "list"});
        assert_eq!(proxied(GATEWAY, GATEWAY_CALL, &bare).unwrap().arguments, serde_json::json!({}));
        // A search, another server's tool of that name, or a call that names nothing, is itself.
        assert_eq!(proxied(GATEWAY, GATEWAY_SEARCH, &input), None);
        assert_eq!(proxied("mail", GATEWAY_CALL, &input), None);
        assert_eq!(proxied(GATEWAY, GATEWAY_CALL, &serde_json::json!({"tool": "send_draft"})), None);
    }

    #[test]
    fn variables_expand_with_fallbacks_and_unknown_ones_stay() {
        assert_eq!(expand("a ${HOME_TOKEN} b", &lookup), "a from-env b");
        assert_eq!(expand("${MISSING:-fallback}/${HOME_TOKEN:-x}", &lookup), "fallback/from-env");
        assert_eq!(expand("${EMPTY:-none}", &lookup), "none");
        assert_eq!(expand("${MISSING} ${not a name} ${open", &lookup), "${MISSING} ${not a name} ${open");
        assert_eq!(expand("plain", &lookup), "plain");
    }

    #[test]
    fn the_launcher_reads_its_arguments_back_and_renames_the_variables() {
        let env = vec![("API_KEY".to_owned(), "AGENT_HUB_MCP_SECRET_0".to_owned())];
        let args = launcher_args("npx", &["-y".into(), "docs-mcp".into()], &env, Some(Path::new("/work")));
        assert_eq!(
            args,
            ["--mcp-env", "--cwd", "/work", "API_KEY=AGENT_HUB_MCP_SECRET_0", "--", "npx", "-y", "docs-mcp"]
        );
        let launcher = Launcher::parse(args.into_iter().skip(1)).unwrap();
        assert_eq!(
            launcher,
            Launcher {
                cwd: Some("/work".into()),
                env,
                command: "npx".into(),
                args: vec!["-y".into(), "docs-mcp".into()]
            }
        );
        let command = launcher.command(&|name| (name == "AGENT_HUB_MCP_SECRET_0").then(|| "k-123".to_owned()));
        let set: Vec<_> =
            command.get_envs().map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned))).collect();
        assert_eq!(set, [("AGENT_HUB_MCP_SECRET_0".into(), None), ("API_KEY".into(), Some("k-123".into()))]);
        assert_eq!(command.get_current_dir(), Some(Path::new("/work")));
        assert!(Launcher::parse(["API_KEY=X".to_owned()]).is_err());
        assert!(Launcher::parse(["--".to_owned()]).is_err());
    }

    #[test]
    fn a_remote_url_ending_in_sse_is_the_older_kind() {
        assert_eq!(RemoteKind::of_url("http://localhost:9000/sse"), RemoteKind::Sse);
        assert_eq!(RemoteKind::of_url("https://mcp.example.com/sse/?x=1"), RemoteKind::Sse);
        assert_eq!(RemoteKind::of_url("https://mcp.example.com/mcp"), RemoteKind::Http);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_is_the_users_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("mcp");
        let first = write_private(&folder, "mcp", b"{}").unwrap();
        let second = write_private(&folder, "mcp", b"{}").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::metadata(&first).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777, 0o700);
    }
}
