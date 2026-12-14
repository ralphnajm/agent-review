//! The MCP servers the app keeps, one list for every agent, and gives each
//! session as it starts it. The agents' own configuration files aren't
//! written to, and sessions don't load what's in them.
//!
//! - A [`McpServer`] is in the data layer: its name, how it's reached, and
//!   whether it's on. Every server is every session's: each chat, ticket
//!   worker and bot, in every repo, gets every one that's on.
//! - The values of its environment variables and headers are secrets: the
//!   data layer holds only their names. The values are in [`Secrets`], which
//!   the app keeps in the system keyring (or, without one, in a file only the
//!   user can read) and never puts in an action, a log or an export.
//! - [`applying`] says which servers sessions get, and
//!   [`McpServer::launch`] puts a server together with its values for the
//!   agent's adapter.
//! - The servers set up in the agents' own files come in only when the user
//!   imports them ([`plan_import`], [`McpAction::Import`]), choosing which;
//!   the ones that show up there later are offered, not loaded ([`seen`]).

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher as _, RandomState};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::AgentKind;
use ar_agents::config::Scope as FileScope;
use ar_agents::mcp::{Found, RemoteKind, Secret, Server, Transport as LaunchTransport};
use ar_data::usage::key;
use ar_data::{Action, Actor, Entity, Error, Reader, Refused, Tx};

/// The name of the app's own tool server, which no other server takes.
pub const RESERVED: &str = "agent-hub";

/// Whether `name` is one of the app's own servers': its tools', or the
/// gateway's the user's servers are behind ([`ar_agents::mcp::gateway`]).
pub fn reserved(name: &str) -> bool {
    name == RESERVED || name == ar_agents::mcp::GATEWAY
}
/// The kind of the effect that signs in to a server, for the sign-in connector.
pub const SIGN_IN: &str = "mcp_sign_in";
/// The connector that signs in to servers (a sign-in waits on the user, so it's not the probe's).
pub const SIGN_IN_CONNECTOR: &str = "mcp-sign-in";
/// The connector that checks how the servers are doing.
pub const PROBE_CONNECTOR: &str = "mcp";
/// The kinds a view of the servers follows.
pub const KINDS: &[&str] = &[McpServer::KIND, McpState::KIND, McpCheck::KIND, McpSeen::KIND];

/// An MCP server the app gives sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServer {
    pub id: String,
    /// What the agents call it: letters, digits, `-` and `_`.
    pub name: String,
    pub transport: Transport,
    /// Whether sessions get it.
    pub enabled: bool,
    /// When it was added (Unix seconds).
    pub created: i64,
    /// The agent whose own configuration it was brought in from, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_from: Option<AgentKind>,
}

impl Entity for McpServer {
    const KIND: &'static str = "mcp_server";
    fn id(&self) -> String {
        self.id.clone()
    }
}

/// How a server is reached. The values of `env` and `headers` are in [`Secrets`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Transport {
    /// A program the agent starts.
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        /// The names of the environment variables it gets.
        #[serde(default)]
        env: Vec<String>,
        /// The folder it starts in; the session's when unset.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
    },
    /// A server at a URL.
    Remote {
        #[serde(default)]
        kind: RemoteKind,
        url: String,
        /// The names of the headers it's sent.
        #[serde(default)]
        headers: Vec<String>,
    },
}

impl Transport {
    /// The names of the values it needs from [`Secrets`].
    pub fn secret_names(&self) -> &[String] {
        match self {
            Self::Stdio { env, .. } => env,
            Self::Remote { headers, .. } => headers,
        }
    }

    /// The command line or the URL, to show.
    pub fn summary(&self) -> String {
        match self {
            Self::Stdio { command, args, .. } => {
                std::iter::once(command.as_str()).chain(args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ")
            }
            Self::Remote { url, .. } => url.clone(),
        }
    }
}

impl McpServer {
    /// The server as a session is started with it: with the values of its
    /// environment variables or headers from `secrets` (one without a value is left out).
    pub fn launch(&self, secrets: &Secrets) -> Server {
        let kept = secrets.of(&self.id);
        let valued = |names: &[String]| -> Vec<(String, Secret)> {
            names
                .iter()
                .filter_map(|name| Some((name.clone(), Secret::new(kept.and_then(|kept| kept.get(name))?))))
                .collect()
        };
        let transport = match &self.transport {
            Transport::Stdio { command, args, env, cwd } => LaunchTransport::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: valued(env),
                cwd: cwd.clone(),
            },
            Transport::Remote { kind, url, headers } => {
                LaunchTransport::Remote { kind: *kind, url: url.clone(), headers: valued(headers) }
            }
        };
        Server { name: self.name.clone(), transport, trusted: false }
    }
}

/// The values of the servers' environment variables and headers, by server
/// id and name. Kept apart from everything else the app stores; its debug
/// output shows no value.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secrets {
    #[serde(default)]
    servers: BTreeMap<String, BTreeMap<String, String>>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: BTreeMap<&String, Vec<&String>> =
            self.servers.iter().map(|(server, values)| (server, values.keys().collect())).collect();
        f.debug_struct("Secrets").field("names", &names).finish()
    }
}

impl Secrets {
    /// The values of the server `id`, by name.
    pub fn of(&self, id: &str) -> Option<&BTreeMap<String, String>> {
        self.servers.get(id)
    }

    /// Keeps `values` as the server `id`'s, in place of what it had; none forgets it.
    pub fn set(&mut self, id: &str, values: BTreeMap<String, String>) {
        if values.is_empty() {
            self.servers.remove(id);
        } else {
            self.servers.insert(id.to_owned(), values);
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.servers.remove(id);
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Takes `newer`'s values over its own, server by server.
    pub fn merge(&mut self, newer: Self) {
        self.servers.extend(newer.servers);
    }

    /// As the keyring or the private file holds them.
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn from_bytes(bytes: &[u8]) -> std::io::Result<Self> {
        // The parser's message could quote a value: it isn't passed on.
        serde_json::from_slice(bytes).map_err(|_| std::io::Error::other("The kept MCP values can't be read"))
    }

    /// Reads them from the private file `path`; none when there's no file.
    pub fn read_file(path: &Path) -> std::io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Self::from_bytes(&bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Writes them to `path` whole, as a file only the user can read.
    pub fn write_file(&self, path: &Path) -> std::io::Result<()> {
        write_private(path, &self.to_bytes())
    }
}

/// A server of an agent's own configuration the app has dealt with (brought
/// in, or found the same as one it has), so it isn't offered again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSeen {
    pub key: String,
}

impl Entity for McpSeen {
    const KIND: &'static str = "mcp_seen";
    fn id(&self) -> String {
        self.key.clone()
    }
}

/// How a server is doing, as the app's own client found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Connected,
    NeedsSignIn,
    Failed,
}

/// Where the user's sign-in to a server stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SignInStatus {
    Pending,
    Failed { message: String },
}

/// One server's status: what the app's probe last found, the same for every
/// agent. Only the probe writes it (and the sign-in, for its own part).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpState {
    /// The server's id.
    pub server: String,
    pub health: Health,
    /// How many tools it lists.
    pub tools: u32,
    /// Why it isn't connected, for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When it was checked (Unix seconds).
    pub checked: i64,
    /// The [`McpCheck::asked`] count the probe started under.
    #[serde(default)]
    pub answered: u64,
    /// The sign-in in the browser, while there is one or after one failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<SignInStatus>,
}

impl Entity for McpState {
    const KIND: &'static str = "mcp_state";
    fn id(&self) -> String {
        self.server.clone()
    }
}

/// The id of the one [`McpCheck`].
const CHECK_ID: &str = "check";

/// Asks the probe to check every server that's on: it counts the asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpCheck {
    pub asked: u64,
}

impl Entity for McpCheck {
    const KIND: &'static str = "mcp_check";
    fn id(&self) -> String {
        CHECK_ID.to_owned()
    }
}

/// What the probe found out about a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    pub health: Health,
    pub tools: u32,
    pub error: Option<String>,
}

/// The tokens of the user's sign-in to one server, with what refreshing them takes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    pub found: ar_oauth::Discovery,
    pub client: ar_oauth::Client,
    pub grant: ar_oauth::Grant,
}

/// The sign-ins the user made, by server id. Kept apart from everything
/// else the app stores, as [`Secrets`] are (the keyring, or a private file);
/// its debug output shows no token.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    #[serde(default)]
    servers: BTreeMap<String, Signed>,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens").field("servers", &self.servers.keys().collect::<Vec<_>>()).finish()
    }
}

impl Tokens {
    pub fn of(&self, id: &str) -> Option<&Signed> {
        self.servers.get(id)
    }

    pub fn set(&mut self, id: &str, signed: Signed) {
        self.servers.insert(id.to_owned(), signed);
    }

    pub fn remove(&mut self, id: &str) -> bool {
        self.servers.remove(id).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Takes `newer`'s sign-ins over its own, server by server.
    pub fn merge(&mut self, newer: Self) {
        self.servers.extend(newer.servers);
    }

    /// As the keyring or the private file holds them.
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn from_bytes(bytes: &[u8]) -> std::io::Result<Self> {
        // The parser's message could quote a token: it isn't passed on.
        serde_json::from_slice(bytes).map_err(|_| std::io::Error::other("The kept MCP sign-ins can't be read"))
    }

    /// Reads them from the private file `path`; none when there's no file.
    pub fn read_file(path: &Path) -> std::io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Self::from_bytes(&bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Writes them to `path` whole, as a file only the user can read.
    pub fn write_file(&self, path: &Path) -> std::io::Result<()> {
        write_private(path, &self.to_bytes())
    }
}

/// Writes `bytes` to `path` whole, as a file only the user can read.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // A temporary file is the user's alone from the start.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// The changes to the servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAction {
    /// Adds `server`, or replaces the one with its id.
    Save {
        server: McpServer,
    },
    SetEnabled {
        id: String,
        enabled: bool,
    },
    Delete {
        id: String,
    },
    /// Brings in `servers` from the agents' own configuration, and notes
    /// `seen` as dealt with.
    Import {
        servers: Vec<McpServer>,
        seen: Vec<String>,
    },
    /// Has the probe check every server that's on, as the screen opens.
    Check,
    /// Asks the sign-in connector to sign the user in to the server `server`, in the browser.
    SignIn {
        server: String,
    },
    /// What the probe found about `server`, as it checked it for the ask counted `asked`.
    Probed {
        server: String,
        asked: u64,
        probed: Probed,
    },
    /// How the sign-in to `server` went, from the sign-in connector.
    SignedIn {
        server: String,
        result: Result<(), String>,
    },
}

impl Action for McpAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Save { .. } => "mcp.save",
            Self::SetEnabled { .. } => "mcp.set_enabled",
            Self::Delete { .. } => "mcp.delete",
            Self::Import { .. } => "mcp.import",
            Self::Check => "mcp.check",
            Self::SignIn { .. } => "mcp.sign_in",
            Self::Probed { .. } => "mcp.probed",
            Self::SignedIn { .. } => "mcp.signed_in",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        // An agent doesn't give itself servers: only the user does, and the app for them;
        // what the probe and the sign-in found is said by their own connectors.
        let users = matches!(tx.actor(), Actor::Operator | Actor::App);
        let from = |name: &str| matches!(tx.actor(), Actor::Connector { name: actor } if actor == name);
        match self {
            Self::Probed { .. } if !from(PROBE_CONNECTOR) => {
                return Err(Refused::NotAllowed("Only the probe says how a server is doing".into()));
            }
            Self::SignedIn { .. } if !from(SIGN_IN_CONNECTOR) => {
                return Err(Refused::NotAllowed("Only the sign-in connector says how a sign-in went".into()));
            }
            Self::Probed { .. } | Self::SignedIn { .. } => {}
            _ if !users => return Err(Refused::NotAllowed("Only the user changes the MCP servers".into())),
            _ => {}
        }
        match self {
            Self::Save { server } => {
                let others: Vec<McpServer> = tx.read().all().map_err(invalid)?;
                validate(server, &others).map_err(Refused::Invalid)?;
                tx.put(server);
                ask_check(tx)?;
            }
            Self::SetEnabled { id, enabled } => {
                let mut server = get(tx, id)?;
                if server.enabled != *enabled {
                    server.enabled = *enabled;
                    tx.put(&server);
                    ask_check(tx)?;
                }
            }
            Self::Delete { id } => {
                tx.delete::<McpServer>(id);
                tx.delete::<McpState>(id);
            }
            Self::Import { servers, seen } => {
                for server in servers {
                    tx.put(server);
                }
                for key in seen {
                    tx.put(&McpSeen { key: key.clone() });
                }
                ask_check(tx)?;
            }
            Self::Check => ask_check(tx)?,
            Self::SignIn { server } => {
                get(tx, server)?;
                let mut state = state_of(tx, server)?;
                state.sign_in = Some(SignInStatus::Pending);
                tx.put(&state);
                tx.effect(SIGN_IN_CONNECTOR, SIGN_IN, serde_json::json!({ "server": server }));
            }
            Self::Probed { server, asked, probed } => {
                // A server deleted while it was checked is gone.
                if tx.read().get::<McpServer>(server).map_err(invalid)?.is_none() {
                    return Ok(());
                }
                let signing = tx.read().get::<McpState>(server).map_err(invalid)?.and_then(|state| state.sign_in);
                // A sign-in that failed stays said while the server needs one; any ends when the
                // server connects.
                let sign_in = match (signing, probed.health) {
                    (_, Health::Connected) | (None, _) => None,
                    (kept, _) => kept,
                };
                let checked = tx.now();
                tx.put(&McpState {
                    server: server.clone(),
                    health: probed.health,
                    tools: probed.tools,
                    error: probed.error.clone(),
                    checked,
                    answered: *asked,
                    sign_in,
                });
            }
            Self::SignedIn { server, result } => {
                if tx.read().get::<McpServer>(server).map_err(invalid)?.is_none() {
                    return Ok(());
                }
                let mut state = state_of(tx, server)?;
                state.sign_in = result.as_ref().err().map(|message| SignInStatus::Failed { message: message.clone() });
                tx.put(&state);
                // Signed in, the servers are checked again with the token.
                if result.is_ok() {
                    ask_check(tx)?;
                }
            }
        }
        Ok(())
    }
}

/// Counts one more ask of the probe.
fn ask_check(tx: &mut Tx<'_>) -> Result<(), Refused> {
    let found = tx.read().get::<McpCheck>(CHECK_ID).map_err(|err| Refused::Invalid(err.to_string()))?;
    tx.put(&McpCheck { asked: found.map_or(0, |check| check.asked) + 1 });
    Ok(())
}

/// The state of `server`, or a blank one.
fn state_of(tx: &Tx<'_>, server: &str) -> Result<McpState, Refused> {
    let found = tx.read().get::<McpState>(server).map_err(|err| Refused::Invalid(err.to_string()))?;
    Ok(found.unwrap_or(McpState {
        server: server.to_owned(),
        health: Health::NeedsSignIn,
        tools: 0,
        error: None,
        checked: 0,
        answered: 0,
        sign_in: None,
    }))
}

fn get(tx: &Tx<'_>, id: &str) -> Result<McpServer, Refused> {
    tx.read()
        .get::<McpServer>(id)
        .map_err(|err| Refused::Invalid(err.to_string()))?
        .ok_or_else(|| Refused::NotFound("That MCP server is gone".into()))
}

/// Whether `name` is one every agent takes for a server.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `name` made one every agent takes: what isn't a letter, a digit, `-` or `_` becomes `_`.
pub fn safe_name(name: &str) -> String {
    name.trim().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// Why `server` can't be kept beside `others`, if it can't.
pub fn validate(server: &McpServer, others: &[McpServer]) -> Result<(), String> {
    if !valid_name(&server.name) {
        return Err("A server's name takes letters, digits, - and _.".into());
    }
    if reserved(&server.name) {
        return Err(format!("{} is the name of the app's own tools.", server.name));
    }
    match &server.transport {
        Transport::Stdio { command, .. } if command.trim().is_empty() => {
            return Err("A server needs a command or a URL.".into());
        }
        Transport::Remote { url, .. } if !(url.starts_with("http://") || url.starts_with("https://")) => {
            return Err("A server's URL starts with http:// or https://.".into());
        }
        _ => {}
    }
    let names = server.transport.secret_names();
    if names.iter().any(|name| name.trim().is_empty() || name.contains('=')) {
        return Err("Each variable or header needs a name.".into());
    }
    if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
        return Err("A variable or header is named twice.".into());
    }
    if others.iter().any(|other| other.id != server.id && other.name == server.name) {
        return Err(format!("There's already a server named {}.", server.name));
    }
    Ok(())
}

/// A new server's id.
pub fn new_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("m{:012x}", RandomState::new().hash_one(count) & 0xffff_ffff_ffff)
}

/// Every server, by name.
pub fn all(read: &Reader<'_>) -> Result<Vec<McpServer>, Error> {
    let mut servers: Vec<McpServer> = read.all()?;
    servers.sort_by(|a, b| (&a.name, a.created).cmp(&(&b.name, b.created)));
    Ok(servers)
}

/// How each server is doing, by server id.
pub fn states(read: &Reader<'_>) -> Result<BTreeMap<String, McpState>, Error> {
    Ok(read.all::<McpState>()?.into_iter().map(|state| (state.server.clone(), state)).collect())
}

/// How many times the probe was asked to check the servers.
pub fn asked(read: &Reader<'_>) -> Result<u64, Error> {
    Ok(read.get::<McpCheck>(CHECK_ID)?.map_or(0, |check| check.asked))
}

/// The keys of the servers of the agents' own configuration already dealt with.
pub fn seen(read: &Reader<'_>) -> Result<BTreeSet<String>, Error> {
    Ok(read.all::<McpSeen>()?.into_iter().map(|seen| seen.key).collect())
}

/// The servers every session gets, wherever it works and whoever it is
/// (a chat, a ticket's worker, a bot): those of `servers` that are on.
pub fn applying(servers: &[McpServer]) -> Vec<&McpServer> {
    servers.iter().filter(|server| server.enabled).collect()
}

/// A server found in an agent's own configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    pub agent: AgentKind,
    /// The repo whose files it was read with, for one that isn't the user's everywhere.
    pub repo: Option<PathBuf>,
    pub found: Found,
}

impl Own {
    /// What marks it as dealt with: the agent, the file it's in and its name.
    pub fn key(&self) -> String {
        let (scope, repo) = match (self.found.scope, &self.repo) {
            (FileScope::User, _) | (_, None) => ("user", String::new()),
            (FileScope::Project, Some(repo)) => ("project", repo.display().to_string()),
            (FileScope::Local, Some(repo)) => ("local", repo.display().to_string()),
        };
        format!("{}:{scope}:{repo}:{}", key(self.agent), self.found.name)
    }
}

/// What an import brings in: the servers, their values, and the keys it dealt with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imports {
    pub servers: Vec<McpServer>,
    /// The values of each new server's environment variables or headers, by its id.
    pub values: Vec<(String, BTreeMap<String, String>)>,
    pub seen: Vec<String>,
}

/// Whether `own` is in `existing` already: a server reached the same way
/// (whatever its name there, or its values).
pub fn listed(own: &Own, existing: &[McpServer]) -> bool {
    let (transport, _) = split(&own.found.transport);
    existing.iter().any(|server| server.transport == transport)
}

/// Works out what to bring in of `own`, the servers of the agents' own
/// files, beside `existing` (with `secrets`): each not `seen` yet becomes a
/// server of the app's, for every session. One that's the same
/// as a server already there (as two agents set up alike are) is only noted;
/// one with the same name and a different setup gets its agent's name added.
pub fn plan_import(
    own: &[Own],
    existing: &[McpServer],
    secrets: &Secrets,
    seen: &BTreeSet<String>,
    now: i64,
) -> Imports {
    let mut imports = Imports::default();
    for own in own {
        let key = own.key();
        if seen.contains(&key) || imports.seen.contains(&key) {
            continue;
        }
        imports.seen.push(key);
        let name = safe_name(&own.found.name);
        if name.is_empty() || reserved(&name) {
            continue;
        }
        let (transport, values) = split(&own.found.transport);
        // The same server, set up alike: one is enough.
        let same = |server: &McpServer, kept: Option<&BTreeMap<String, String>>| {
            server.transport == transport && kept.cloned().unwrap_or_default() == values
        };
        let kept = |id: &str| imports.values.iter().find(|(server, _)| server == id).map(|(_, values)| values);
        let taken = |name: &str| -> Option<bool> {
            let there = existing.iter().find(|server| server.name == name);
            if let Some(server) = there {
                return Some(same(server, secrets.of(&server.id)));
            }
            let planned = imports.servers.iter().find(|server| server.name == name)?;
            Some(same(planned, kept(&planned.id)))
        };
        let mut candidate = name.clone();
        let mut attempt = 1;
        let free = loop {
            match taken(&candidate) {
                None => break true,
                Some(true) => break false,
                Some(false) => {
                    attempt += 1;
                    let agent = key_of(own.agent);
                    candidate =
                        if attempt == 2 { format!("{name}-{agent}") } else { format!("{name}-{agent}-{attempt}") };
                }
            }
        };
        if !free {
            // One of several agents had it on: it stays on.
            if own.found.enabled
                && let Some(planned) = imports.servers.iter_mut().find(|server| server.name == candidate)
            {
                planned.enabled = true;
            }
            continue;
        }
        let id = new_id();
        if !values.is_empty() {
            imports.values.push((id.clone(), values));
        }
        imports.servers.push(McpServer {
            id,
            name: candidate,
            transport,
            enabled: own.found.enabled,
            created: now,
            imported_from: Some(own.agent),
        });
    }
    imports
}

fn key_of(agent: AgentKind) -> String {
    key(agent)
}

/// A found server's setup as the app keeps it: the names, and the values apart.
fn split(transport: &LaunchTransport) -> (Transport, BTreeMap<String, String>) {
    let apart = |pairs: &[(String, Secret)]| -> (Vec<String>, BTreeMap<String, String>) {
        let values: BTreeMap<String, String> =
            pairs.iter().map(|(name, value)| (name.clone(), value.expose().to_owned())).collect();
        let mut names = Vec::new();
        for (name, _) in pairs {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        (names, values)
    };
    match transport {
        LaunchTransport::Stdio { command, args, env, cwd } => {
            let (names, values) = apart(env);
            (Transport::Stdio { command: command.clone(), args: args.clone(), env: names, cwd: cwd.clone() }, values)
        }
        LaunchTransport::Remote { kind, url, headers } => {
            let (names, values) = apart(headers);
            (Transport::Remote { kind: *kind, url: url.clone(), headers: names }, values)
        }
    }
}

#[cfg(test)]
mod tests {
    use ar_data::Hub;

    use super::*;

    fn stdio(name: &str, enabled: bool) -> McpServer {
        McpServer {
            id: format!("{name}-id"),
            name: name.into(),
            transport: Transport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), format!("{name}-mcp")],
                env: vec!["TOKEN".into()],
                cwd: None,
            },
            enabled,
            created: 1,
            imported_from: None,
        }
    }

    #[test]
    fn sessions_get_every_server_thats_on() {
        let servers = [stdio("search", true), stdio("docs", true), stdio("off", false)];
        let names: Vec<&str> = applying(&servers).into_iter().map(|server| server.name.as_str()).collect();
        assert_eq!(names, ["search", "docs"]);
    }

    #[test]
    fn a_server_launches_with_its_values_which_the_data_never_holds() {
        let hub = Hub::in_memory().unwrap();
        let server = stdio("docs", true);
        hub.apply(&Actor::Operator, &McpAction::Save { server: server.clone() }).unwrap();
        let mut secrets = Secrets::default();
        secrets.set(&server.id, BTreeMap::from([("TOKEN".to_owned(), "t-secret-9".to_owned())]));
        let launched = hub.read(all).unwrap()[0].launch(&secrets);
        let LaunchTransport::Stdio { env, .. } = &launched.transport else { panic!() };
        assert_eq!((env[0].0.as_str(), env[0].1.expose()), ("TOKEN", "t-secret-9"));
        // The data has the name, not the value; nor does anything that prints the values.
        let body = serde_json::to_string(&hub.read(all).unwrap()).unwrap();
        assert!(body.contains("TOKEN") && !body.contains("t-secret-9"));
        assert!(!format!("{secrets:?} {launched:?}").contains("t-secret-9"));
        // A variable without a value isn't passed on.
        let LaunchTransport::Stdio { env, .. } = server.launch(&Secrets::default()).transport else { panic!() };
        assert_eq!(env.len(), 0);
    }

    #[test]
    fn only_the_user_changes_the_servers() {
        let hub = Hub::in_memory().unwrap();
        let server = stdio("docs", true);
        let save = McpAction::Save { server: server.clone() };
        for actor in [Actor::Agent { thread: "t".into() }, Actor::Bot { id: "b".into() }] {
            assert!(matches!(hub.apply(&actor, &save), Err(Error::Refused(Refused::NotAllowed(_)))));
        }
        hub.apply(&Actor::Operator, &save).unwrap();
        // Off, then gone: both for the next session.
        hub.apply(&Actor::Operator, &McpAction::SetEnabled { id: server.id.clone(), enabled: false }).unwrap();
        let servers = hub.read(all).unwrap();
        assert_eq!(applying(&servers).len(), 0);
        hub.apply(&Actor::Operator, &McpAction::Delete { id: server.id.clone() }).unwrap();
        assert_eq!(hub.read(all).unwrap().len(), 0);
    }

    #[test]
    fn a_server_needs_a_usable_name_of_its_own() {
        let server = stdio("docs", true);
        let named = |name: &str| McpServer { id: "new".into(), name: name.into(), ..server.clone() };
        let others = [server.clone()];
        assert!(validate(&named("docs"), &others).unwrap_err().contains("already"));
        assert!(validate(&named("my docs"), &others).is_err());
        // The names of the app's own servers: its tools' and the gateway's.
        assert!(validate(&named("agent-hub"), &others).is_err());
        assert!(validate(&named("gateway"), &others).unwrap_err().contains("gateway is the name"));
        assert!(validate(&named("docs_2"), &others).is_ok());
        // Saving it again changes it.
        assert!(validate(&server, &others).is_ok());
        let remote = |url: &str| McpServer {
            transport: Transport::Remote { kind: RemoteKind::Http, url: url.into(), headers: Vec::new() },
            ..named("remote")
        };
        assert!(validate(&remote("ftp://x"), &others).is_err());
        assert!(validate(&remote("https://mcp.example.com/mcp"), &others).is_ok());
        assert_eq!(safe_name("claude.ai Docs"), "claude_ai_Docs");
    }

    fn found(name: &str, scope: FileScope, token: &str, enabled: bool) -> Found {
        Found {
            name: name.into(),
            scope,
            transport: LaunchTransport::Stdio {
                command: "npx".into(),
                args: vec![format!("{name}-mcp")],
                env: vec![("TOKEN".into(), Secret::new(token))],
                cwd: None,
            },
            enabled,
        }
    }

    #[test]
    fn the_agents_own_servers_come_in_once_with_their_values_apart() {
        let repo = PathBuf::from("/a");
        let own = [
            Own {
                agent: AgentKind::Claude,
                repo: Some(repo.clone()),
                found: found("search", FileScope::User, "s-1", false),
            },
            // Read again with another repo: the same server of the user's.
            Own {
                agent: AgentKind::Claude,
                repo: Some("/b".into()),
                found: found("search", FileScope::User, "s-1", false),
            },
            Own {
                agent: AgentKind::Claude,
                repo: Some(repo.clone()),
                found: found("docs", FileScope::Project, "d-1", true),
            },
            // Codex has the same search, on, and a docs of its own for the repo.
            Own { agent: AgentKind::Codex, repo: None, found: found("search", FileScope::User, "s-1", true) },
            Own {
                agent: AgentKind::Codex,
                repo: Some(repo.clone()),
                found: found("docs", FileScope::Project, "d-2", true),
            },
            Own {
                agent: AgentKind::Codex,
                repo: Some(repo.clone()),
                found: found("agent-hub", FileScope::Project, "x", true),
            },
        ];
        let imports = plan_import(&own, &[], &Secrets::default(), &BTreeSet::new(), 7);
        let servers: Vec<_> =
            imports.servers.iter().map(|server| (server.name.as_str(), server.enabled, server.imported_from)).collect();
        // A repo's server comes in as every session's, as the user's do.
        assert_eq!(
            servers,
            [
                ("search", true, Some(AgentKind::Claude)),
                ("docs", true, Some(AgentKind::Claude)),
                ("docs-codex", true, Some(AgentKind::Codex)),
            ]
        );
        assert_eq!(
            imports.seen,
            [
                "claude:user::search",
                "claude:project:/a:docs",
                "codex:user::search",
                "codex:project:/a:docs",
                "codex:project:/a:agent-hub"
            ]
        );
        // The values go with the servers' ids, and the servers hold only the names.
        let values: Vec<&str> = imports.values.iter().map(|(_, values)| values["TOKEN"].as_str()).collect();
        assert_eq!(values, ["s-1", "d-1", "d-2"]);
        assert!(!serde_json::to_string(&imports.servers).unwrap().contains("s-1"));

        // Brought in, they aren't again; one added to an agent's files later is new.
        let hub = Hub::in_memory().unwrap();
        let import = McpAction::Import { servers: imports.servers.clone(), seen: imports.seen.clone() };
        hub.apply(&Actor::App, &import).unwrap();
        assert_eq!(hub.read(all).unwrap().len(), 3);
        // They're in the list now, whatever their name there; another isn't.
        let existing = hub.read(all).unwrap();
        assert!(own.iter().all(|own| own.found.name == "agent-hub" || listed(own, &existing)));
        let mail = Own { agent: AgentKind::Claude, repo: None, found: found("mail", FileScope::User, "m-1", true) };
        assert!(!listed(&mail, &existing));
        let mut secrets = Secrets::default();
        for (id, values) in &imports.values {
            secrets.set(id, values.clone());
        }
        let mut later = own.to_vec();
        later.push(mail.clone());
        let known = hub.read(seen).unwrap();
        let more = plan_import(&later, &existing, &secrets, &known, 9);
        assert_eq!(more.servers.iter().map(|server| server.name.as_str()).collect::<Vec<_>>(), ["mail"]);
        assert_eq!(more.seen, ["claude:user::mail"]);
        // A deleted server's key stays, so it isn't offered back.
        let search = existing.iter().find(|server| server.name == "search").unwrap();
        hub.apply(&Actor::Operator, &McpAction::Delete { id: search.id.clone() }).unwrap();
        let after = plan_import(&own, &hub.read(all).unwrap(), &secrets, &hub.read(seen).unwrap(), 9);
        assert_eq!(after, Imports::default());
        // Unless the user imports it again: what's chosen comes in, seen or not.
        let chosen = plan_import(&own[..1], &hub.read(all).unwrap(), &secrets, &BTreeSet::new(), 9);
        assert_eq!(chosen.servers.iter().map(|server| server.name.as_str()).collect::<Vec<_>>(), ["search"]);
    }

    fn connector(name: &str) -> Actor {
        Actor::Connector { name: name.into() }
    }

    #[test]
    fn the_probe_writes_one_status_per_server_and_only_the_probe_does() {
        let hub = Hub::in_memory().unwrap();
        let server = stdio("docs", true);
        hub.apply(&Actor::Operator, &McpAction::Save { server: server.clone() }).unwrap();
        assert_eq!(hub.read(asked).unwrap(), 1, "saving asks for a check");
        let found = McpAction::Probed {
            server: server.id.clone(),
            asked: 1,
            probed: Probed { health: Health::Connected, tools: 3, error: None },
        };
        assert!(hub.apply(&Actor::Operator, &found).is_err());
        assert!(hub.apply(&connector("codex"), &found).is_err());
        hub.apply(&connector(PROBE_CONNECTOR), &found).unwrap();
        let state = &hub.read(states).unwrap()[&server.id];
        assert_eq!((state.health, state.tools, state.answered), (Health::Connected, 3, 1));
        hub.apply(&Actor::Operator, &McpAction::Check).unwrap();
        assert_eq!(hub.read(asked).unwrap(), 2);
        hub.apply(&Actor::Operator, &McpAction::SetEnabled { id: server.id.clone(), enabled: false }).unwrap();
        assert_eq!(hub.read(asked).unwrap(), 3);
        // A server deleted while it was checked leaves nothing behind.
        hub.apply(&Actor::Operator, &McpAction::Delete { id: server.id.clone() }).unwrap();
        hub.apply(&connector(PROBE_CONNECTOR), &found).unwrap();
        assert!(hub.read(states).unwrap().is_empty());
    }

    #[test]
    fn a_sign_in_is_queued_for_the_sign_in_connector_which_says_how_it_went() {
        let hub = Hub::in_memory().unwrap();
        let server = stdio("docs", true);
        hub.apply(&Actor::Operator, &McpAction::Save { server: server.clone() }).unwrap();
        let ask = McpAction::SignIn { server: server.id.clone() };
        let applied = hub.apply(&Actor::Operator, &ask).unwrap();
        assert_eq!(
            (applied.effects[0].connector.as_str(), applied.effects[0].kind.as_str()),
            (SIGN_IN_CONNECTOR, SIGN_IN)
        );
        assert_eq!(hub.read(states).unwrap()[&server.id].sign_in, Some(SignInStatus::Pending));
        let failed = McpAction::SignedIn { server: server.id.clone(), result: Err("No browser".into()) };
        assert!(hub.apply(&connector(PROBE_CONNECTOR), &failed).is_err());
        hub.apply(&connector(SIGN_IN_CONNECTOR), &failed).unwrap();
        assert_eq!(
            hub.read(states).unwrap()[&server.id].sign_in,
            Some(SignInStatus::Failed { message: "No browser".into() })
        );
        // Signed in, the servers are checked again; and the state goes with its server.
        let before = hub.read(asked).unwrap();
        hub.apply(&connector(SIGN_IN_CONNECTOR), &McpAction::SignedIn { server: server.id.clone(), result: Ok(()) })
            .unwrap();
        assert_eq!(hub.read(asked).unwrap(), before + 1);
        assert_eq!(hub.read(states).unwrap()[&server.id].sign_in, None);
        hub.apply(&Actor::Operator, &McpAction::Delete { id: server.id }).unwrap();
        assert!(hub.read(states).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_tokens_are_kept_like_the_values_and_show_in_no_debug_output() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-tokens.json");
        assert_eq!(Tokens::read_file(&path).unwrap(), Tokens::default());
        let mut tokens = Tokens::default();
        let found = ar_oauth::Discovery {
            resource: "https://mcp.test".into(),
            server: ar_oauth::AuthServer {
                issuer: "https://a.test".into(),
                authorization_endpoint: "https://a.test/authorize".into(),
                token_endpoint: "https://a.test/token".into(),
                registration_endpoint: None,
                scopes: Vec::new(),
            },
        };
        let client =
            ar_oauth::Client { id: "c".into(), secret: None, redirect_uri: "http://127.0.0.1:1/callback".into() };
        let grant =
            ar_oauth::Grant { access: "at-secret".into(), refresh: Some("rt-secret".into()), expires_at: Some(5) };
        tokens.set("m1", Signed { found, client, grant });
        let shown = format!("{tokens:?}");
        assert!(!shown.contains("secret"), "{shown}");
        tokens.write_file(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(Tokens::read_file(&path).unwrap(), tokens);
        assert!(tokens.remove("m1") && tokens.is_empty());
        std::fs::write(&path, "{ \"servers\": {\"m1\": {\"grant\": {\"access\": \"at-secret\" ").unwrap();
        assert!(!Tokens::read_file(&path).unwrap_err().to_string().contains("secret"));
    }

    #[cfg(unix)]
    #[test]
    fn without_a_keyring_the_values_are_in_a_file_only_the_user_reads() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private").join("mcp-secrets.json");
        assert_eq!(Secrets::read_file(&path).unwrap(), Secrets::default());
        let mut secrets = Secrets::default();
        secrets.set("m1", BTreeMap::from([("TOKEN".to_owned(), "t-secret".to_owned())]));
        secrets.write_file(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(Secrets::read_file(&path).unwrap(), secrets);
        std::fs::write(&path, "{ \"servers\": {\"m1\": {\"TOKEN\": \"t-secret\" ").unwrap();
        let unreadable = Secrets::read_file(&path).unwrap_err().to_string();
        assert!(!unreadable.contains("t-secret"), "{unreadable}");
    }
}
