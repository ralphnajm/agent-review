//! The gateway: the one MCP server a session gets in place of the user's
//! own, run with `agent-hub --mcp-gateway <servers>` (see
//! [`ar_agents::mcp::gateway`]). The user's servers for the session are
//! behind it, and the agent sees two tools whatever their number:
//!
//! - `tool_search` finds tools across those servers and returns each with
//!   its input schema, and with its server's instructions;
//! - `tool_call` calls one, and gives back the server's answer as it is.
//!
//! This is the pattern of Anthropic's tool search tool and of the MCP
//! gateways (deferred tools found by search, then called by name), kept to
//! plain MCP so that every agent gets it.
//!
//! A server is started (or reached) the first time a search or a call needs
//! it, never as the session starts, and stays up for the session. One that
//! fails is said so in the search's answer and tried again later. The
//! servers' secret values are variables of the gateway's process, passed on
//! to each server by name ([`client`]).

mod client;

pub use client::Ask;

use std::io::{BufRead as _, Write as _};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use ar_agents::mcp::{
    GATEWAY, GATEWAY_APP_SOCKET as APP_SOCKET_VARIABLE, GATEWAY_CALL, GATEWAY_SEARCH, Planned, PlannedTransport,
    gateway_servers,
};

use client::{Client, Failure, Tool};

/// How long a tool of a server behind the gateway has to answer.
const CALL: Duration = Duration::from_mins(10);
/// How long a server that failed to start is left alone before it's tried again.
const RETRY: Duration = Duration::from_secs(30);
/// How many tools a search returns with their schemas, unless it asks.
const LIMIT: usize = 5;
const MOST: usize = 20;
/// How many more matches a search names without their schemas.
const ALSO: usize = 15;
/// How much of a tool's description a list of names shows.
const BRIEF: usize = 120;

/// What the user does about a server that needs a sign-in.
const SIGN_IN_HINT: &str = "it needs a sign-in: Settings → MCP servers → Sign in";

const PROTOCOL_VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// Runs the gateway over stdio for the servers in `argument`, until its input closes.
pub fn serve(argument: &str, version: &str) -> Result<()> {
    let servers = gateway_servers(argument).map_err(|err| anyhow!(err))?;
    let asker = std::env::var_os(APP_SOCKET_VARIABLE).map(|socket| app_tokens(std::path::PathBuf::from(socket)));
    let mut gateway = Gateway::new(servers, version, |name| std::env::var(name).ok());
    gateway.asker = asker;
    let gateway = Arc::new(gateway);
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let answer = |stdout: &Mutex<std::io::Stdout>, line: &str| {
        let mut stdout = stdout.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
    };
    let mut calls = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        // A call may take long, and the agent may make several at once: each has a thread.
        if line.contains("\"tools/call\"") {
            let (gateway, stdout) = (gateway.clone(), stdout.clone());
            calls.retain(|call: &std::thread::JoinHandle<()>| !call.is_finished());
            calls.push(std::thread::Builder::new().name("gateway-call".into()).spawn(move || {
                if let Some(response) = gateway.handle(&line) {
                    answer(&stdout, &response);
                }
            })?);
        } else if let Some(response) = gateway.handle(&line) {
            answer(&stdout, &response);
        }
    }
    // What was asked before the input closed is still answered.
    for call in calls {
        let _ = call.join();
    }
    gateway.close();
    Ok(())
}

type Lookup = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Where a server's token is asked for, by the server's name and the value it refused.
type Asker = Arc<dyn Fn(&str, Option<&str>) -> Option<String> + Send + Sync>;

/// Asks the app on `socket` for the tokens of the user's sign-ins (it refreshes them).
fn app_tokens(socket: std::path::PathBuf) -> Asker {
    use crate::ipc::{Request, Response, Token, ask};

    Arc::new(move |server, rejected| {
        let rejected = rejected.map(|value| Token(value.strip_prefix("Bearer ").unwrap_or(value).to_owned()));
        match ask(&socket, &Request::McpToken { server: server.to_owned(), rejected }) {
            Ok(Response::Token { token }) => Some(format!("Bearer {}", token.0)),
            _ => None,
        }
    })
}

struct Gateway {
    backends: Vec<Backend>,
    version: String,
    /// The values of the variables the servers' environments and headers name.
    lookup: Lookup,
    /// Where a token the servers refused is replaced, if the app can be reached.
    asker: Option<Asker>,
}

/// A server behind the gateway.
struct Backend {
    server: Planned,
    /// The link to it, once it's needed; held for the length of a call.
    link: Mutex<Option<Client>>,
    /// What it has, as last heard: read without waiting on a call.
    listing: Mutex<Listing>,
}

#[derive(Debug, Clone)]
enum Listing {
    /// Not started yet.
    Unknown,
    Known {
        instructions: Option<String>,
        tools: Vec<Tool>,
    },
    Failed {
        reason: String,
        at: Instant,
    },
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a server failed, as the user and the agent are told.
fn reason_of(failure: &Failure) -> String {
    match failure {
        Failure::Unauthorized { .. } => SIGN_IN_HINT.to_owned(),
        other => other.message().to_owned(),
    }
}

/// Why the app's own client couldn't reach a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// The server wants a sign-in the app doesn't have (or has lost).
    /// `metadata` is the `resource_metadata` URL it named, if it did.
    SignIn {
        metadata: Option<String>,
    },
    Failed(String),
}

/// Connects to the server `transport` says, greets it and lists its tools:
/// how many it has. The app's probe (Settings, and the sign-in) is the
/// gateway's own client, so its answer is the gateway's. `ask` replaces a
/// token the server refuses.
pub fn probe(
    transport: &PlannedTransport,
    lookup: &dyn Fn(&str) -> Option<String>,
    version: &str,
    ask: Option<Ask>,
) -> Result<usize, ProbeError> {
    let probed = Client::connect(transport, lookup, version, ask).and_then(|mut client| client.tools());
    match probed {
        Ok(tools) => Ok(tools.len()),
        Err(Failure::Unauthorized { metadata, .. }) => Err(ProbeError::SignIn { metadata }),
        Err(failure) => Err(ProbeError::Failed(failure.message().to_owned())),
    }
}

impl Backend {
    /// What the server has, starting it if it isn't up (or failed a while ago).
    fn listing(&self, gateway: &Gateway) -> Listing {
        let known = locked(&self.listing).clone();
        match known {
            Listing::Known { .. } => known,
            Listing::Failed { at, .. } if at.elapsed() < RETRY => known,
            _ => {
                let mut link = locked(&self.link);
                self.connect(&mut link, gateway);
                locked(&self.listing).clone()
            }
        }
    }

    /// Starts the server into `link`, unless it's up, and notes what it has.
    fn connect(&self, link: &mut Option<Client>, gateway: &Gateway) {
        if link.is_some() {
            return;
        }
        let ask: Option<Ask> = gateway.asker.clone().map(|asker| {
            let name = self.server.name.clone();
            Arc::new(move |rejected: Option<&str>| asker(&name, rejected)) as Ask
        });
        let connected = Client::connect(&self.server.transport, &gateway.lookup, &gateway.version, ask)
            .and_then(|mut client| client.tools().map(|tools| (client, tools)));
        *locked(&self.listing) = match connected {
            Ok((client, tools)) => {
                let instructions = client.instructions.clone();
                *link = Some(client);
                Listing::Known { instructions, tools }
            }
            Err(failure) => Listing::Failed { reason: reason_of(&failure), at: Instant::now() },
        };
    }

    /// Calls `tool` with `arguments`: the server's answer, or why there's none.
    fn call(&self, tool: &str, arguments: &Value, gateway: &Gateway) -> Result<Value, String> {
        let mut link = locked(&self.link);
        self.connect(&mut link, gateway);
        let Some(client) = link.as_mut() else {
            let reason = match &*locked(&self.listing) {
                Listing::Failed { reason, .. } => reason.clone(),
                _ => "It didn't start.".into(),
            };
            return Err(format!("The MCP server {} isn't available: {reason}", self.server.name));
        };
        match client.call(tool, arguments, CALL) {
            Ok(answer) => Ok(answer),
            Err(Failure::Answer(message)) => Err(message),
            Err(failure @ (Failure::Link(_) | Failure::Unauthorized { .. })) => {
                // Started again at its next use.
                *link = None;
                *locked(&self.listing) = Listing::Unknown;
                Err(format!("The MCP server {} failed: {}", self.server.name, reason_of(&failure)))
            }
        }
    }
}

impl Gateway {
    fn new(
        servers: Vec<Planned>,
        version: &str,
        lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        let backends = servers
            .into_iter()
            .map(|server| Backend { server, link: Mutex::new(None), listing: Mutex::new(Listing::Unknown) })
            .collect();
        Self { backends, version: version.to_owned(), lookup: Box::new(lookup), asker: None }
    }

    /// Stops the servers that aren't in the middle of a call (those end with the gateway).
    fn close(&self) {
        for backend in &self.backends {
            if let Ok(mut link) = backend.link.try_lock() {
                *link = None;
            }
        }
    }

    fn names(&self) -> String {
        self.backends.iter().map(|backend| backend.server.name.as_str()).collect::<Vec<_>>().join(", ")
    }

    /// Answers one JSON-RPC message; notifications get no answer.
    fn handle(&self, line: &str) -> Option<String> {
        if line.trim().is_empty() {
            return None;
        }
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return Some(error(&Value::Null, -32700, "Parse error").to_string());
        };
        let id = message.get("id")?.clone();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let result = match message.get("method").and_then(Value::as_str) {
            Some("initialize") => self.initialize(&params),
            Some("ping") => json!({}),
            Some("tools/list") => json!({ "tools": self.tools() }),
            Some("tools/call") => self.call_tool(&params),
            Some(method) => return Some(error(&id, -32601, &format!("Unknown method {method}")).to_string()),
            None => return Some(error(&id, -32600, "Invalid request").to_string()),
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string())
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let version = requested.filter(|v| PROTOCOL_VERSIONS.contains(v)).unwrap_or(PROTOCOL_VERSIONS[2]);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": GATEWAY, "title": "Agent Hub's MCP gateway", "version": self.version },
            // The one line an agent starts with, whatever the number of servers.
            "instructions": format!(
                "The user's MCP servers ({}) are behind this one: find their tools with {GATEWAY_SEARCH}, then run \
                 one with {GATEWAY_CALL}.",
                self.names()
            ),
        })
    }

    fn tools(&self) -> Value {
        json!([
            {
                "name": GATEWAY_SEARCH,
                "description": format!(
                    "Search the tools of the user's MCP servers enabled for this session ({}). Returns the tools \
                     that match, each with its input schema, and their server's instructions. Without a query it \
                     lists every tool by name. Run one with {GATEWAY_CALL}.",
                    self.names()
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Words to look for in the tools' names and descriptions, or a tool's exact name." },
                        "server": { "type": "string", "description": "Only this server's tools." },
                        "limit": { "type": "integer", "description": format!("How many tools to return with their schemas ({LIMIT} unless given, {MOST} at most).") },
                    },
                },
                "annotations": { "readOnlyHint": true },
            },
            {
                "name": GATEWAY_CALL,
                "description": format!(
                    "Call a tool of one of the user's MCP servers, as {GATEWAY_SEARCH} returned it. Returns the \
                     tool's own answer."
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "server": { "type": "string", "description": "The server's name." },
                        "tool": { "type": "string", "description": "The tool's name." },
                        "arguments": { "type": "object", "description": "The tool's arguments, as its input schema says." },
                    },
                    "required": ["server", "tool"],
                },
            },
        ])
    }

    fn call_tool(&self, params: &Value) -> Value {
        let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let text = |key: &str| arguments.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
        let failed = |message: &str| json!({ "content": [{ "type": "text", "text": message }], "isError": true });
        match params.get("name").and_then(Value::as_str) {
            Some(GATEWAY_SEARCH) => {
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map_or(LIMIT, |limit| usize::try_from(limit).unwrap_or(MOST).clamp(1, MOST));
                match self.search(text("query").unwrap_or_default(), text("server"), limit) {
                    Ok(found) => json!({ "content": [{ "type": "text", "text": found.to_string() }] }),
                    Err(message) => failed(&message),
                }
            }
            Some(GATEWAY_CALL) => {
                let (Some(server), Some(tool)) = (text("server"), text("tool")) else {
                    return failed("server and tool are needed: the names tool_search returned.");
                };
                let Some(backend) = self.backend(server) else { return failed(&self.unknown(server)) };
                let given = arguments.get("arguments").cloned().unwrap_or_else(|| json!({}));
                // The server's answer goes back as it is: its content, and whether it's an error.
                backend.call(tool, &given, self).unwrap_or_else(|message| failed(&message))
            }
            other => failed(&format!("Unknown tool {}", other.unwrap_or("(none)"))),
        }
    }

    fn backend(&self, name: &str) -> Option<&Backend> {
        self.backends.iter().find(|backend| backend.server.name == name)
    }

    fn unknown(&self, server: &str) -> String {
        format!("There's no MCP server named {server} here. The servers: {}.", self.names())
    }

    /// The tools matching `query` (every tool, by name, without one) of the
    /// servers, or of `server` alone.
    fn search(&self, query: &str, server: Option<&str>, limit: usize) -> Result<Value, String> {
        if let Some(server) = server
            && self.backend(server).is_none()
        {
            return Err(self.unknown(server));
        }
        let asked: Vec<&Backend> =
            self.backends.iter().filter(|backend| server.is_none_or(|name| backend.server.name == name)).collect();
        // The servers not up yet start side by side.
        let listings: Vec<Listing> = std::thread::scope(|scope| {
            let starting: Vec<_> = asked.iter().map(|backend| scope.spawn(|| backend.listing(self))).collect();
            starting
                .into_iter()
                .map(|started| {
                    started.join().unwrap_or_else(|_| Listing::Failed {
                        reason: "It couldn't be started.".into(),
                        at: Instant::now(),
                    })
                })
                .collect()
        });
        let mut listed = Vec::new();
        let mut unavailable = Vec::new();
        for (backend, listing) in asked.iter().zip(listings) {
            match listing {
                Listing::Known { instructions, tools } => {
                    listed.push(Listed { server: backend.server.name.clone(), instructions, tools });
                }
                Listing::Failed { reason, .. } => {
                    unavailable.push(json!({ "server": backend.server.name, "reason": reason }));
                }
                Listing::Unknown => {}
            }
        }
        let mut answer = found(&listed, query, limit, server.is_some());
        if !unavailable.is_empty() {
            answer["unavailable"] = Value::Array(unavailable);
        }
        Ok(answer)
    }
}

/// A server's tools, as a search reads them.
struct Listed {
    server: String,
    instructions: Option<String>,
    tools: Vec<Tool>,
}

/// The words of `text`, in lower case: split at what isn't a letter or a
/// digit, and where a lower-case letter is followed by an upper-case one.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut lower = false;
    for c in text.chars() {
        if (!c.is_alphanumeric() || (lower && c.is_uppercase())) && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if c.is_alphanumeric() {
            word.extend(c.to_lowercase());
        }
        lower = c.is_lowercase();
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// The names and descriptions of the arguments the input schema `schema` lists.
fn arguments_text(schema: &Value) -> String {
    let mut text = String::new();
    for (name, argument) in schema.get("properties").and_then(Value::as_object).into_iter().flatten() {
        text.push_str(name);
        text.push(' ');
        text.push_str(argument.get("description").and_then(Value::as_str).unwrap_or_default());
        text.push(' ');
    }
    text
}

/// How well `tool` of `server` answers the words `sought`, and `query` as a
/// whole: its name counts most, then its server's, then its description, then
/// its arguments' names and descriptions (what Anthropic's tool search looks
/// at too). 0: not at all.
fn score(query: &str, sought: &[String], server: &str, tool: &Tool) -> u32 {
    let name = tool.name.to_lowercase();
    let name_words = words(&tool.name);
    let server_words = words(server);
    let described = words(&tool.description);
    let arguments = words(&arguments_text(&tool.schema));
    let whole = query.trim().to_lowercase();
    let mut score = 0;
    if whole == name || whole == format!("{}.{name}", server.to_lowercase()) {
        score += 20;
    }
    for word in sought {
        score += if name_words.contains(word) {
            6
        } else if name.contains(word.as_str()) {
            4
        } else {
            0
        };
        if server_words.contains(word) {
            score += 3;
        }
        if described.contains(word) {
            score += 2;
        } else if arguments.contains(word)
            || (word.len() > 3 && described.iter().any(|known| known.starts_with(word.as_str())))
        {
            score += 1;
        }
    }
    score
}

/// `text`'s first line, cut to a list's width.
fn brief(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() <= BRIEF {
        return line.to_owned();
    }
    let cut: String = line.chars().take(BRIEF - 1).collect();
    format!("{}…", cut.trim_end())
}

/// A search's answer over `listed`: the `limit` best matches of `query` with
/// their schemas, by server and with its instructions, and the names of a
/// few more. Without a query, or with nothing matching, every tool by name
/// (with the servers' instructions when `one` server was asked about).
fn found(listed: &[Listed], query: &str, limit: usize, one: bool) -> Value {
    // The words that say nothing about a tool aren't looked for.
    const PASSED_OVER: [&str; 12] = ["a", "an", "the", "of", "to", "in", "on", "for", "and", "or", "with", "by"];
    let sought: Vec<String> = words(query).into_iter().filter(|word| !PASSED_OVER.contains(&word.as_str())).collect();
    let mut matches: Vec<(u32, usize, usize)> = Vec::new();
    for (at, server) in listed.iter().enumerate() {
        for (index, tool) in server.tools.iter().enumerate() {
            let score = score(query, &sought, &server.server, tool);
            if score > 0 {
                matches.push((score, at, index));
            }
        }
    }
    if matches.is_empty() {
        let servers: Vec<Value> = listed
            .iter()
            .map(|server| {
                let tools: Vec<Value> = server
                    .tools
                    .iter()
                    .map(|tool| json!({ "tool": tool.name, "description": brief(&tool.description) }))
                    .collect();
                let mut entry = json!({ "server": server.server, "tools": tools });
                if let Some(instructions) = server.instructions.as_ref().filter(|_| one) {
                    entry["instructions"] = json!(instructions);
                }
                entry
            })
            .collect();
        let note = if sought.is_empty() {
            format!(
                "Every tool, by name. Search with a query for a tool's input schema, then run it with {GATEWAY_CALL}."
            )
        } else {
            format!(
                "Nothing matches \"{}\". These are all the tools: search again with one's name for its input schema.",
                query.trim()
            )
        };
        return json!({ "servers": servers, "note": note });
    }
    // The best first; among equals, as the servers list them.
    matches.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let shown = &matches[..matches.len().min(limit)];
    let mut servers: Vec<Value> = Vec::new();
    for (at, server) in listed.iter().enumerate() {
        let tools: Vec<Value> = shown
            .iter()
            .filter(|(_, of, _)| *of == at)
            .map(|(_, _, index)| {
                let tool = &server.tools[*index];
                json!({ "tool": tool.name, "description": tool.description, "input_schema": tool.schema })
            })
            .collect();
        if tools.is_empty() {
            continue;
        }
        let mut entry = json!({ "server": server.server });
        if let Some(instructions) = &server.instructions {
            entry["instructions"] = json!(instructions);
        }
        entry["tools"] = Value::Array(tools);
        servers.push(entry);
    }
    let mut answer = json!({ "servers": servers });
    let also: Vec<String> = matches[shown.len()..]
        .iter()
        .take(ALSO)
        .map(|(_, at, index)| format!("{}.{}", listed[*at].server, listed[*at].tools[*index].name))
        .collect();
    if !also.is_empty() {
        answer["also_matching"] = json!(also);
    }
    answer
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use ar_agents::mcp::PlannedTransport;

    use super::*;

    fn tool(name: &str, description: &str) -> Tool {
        Tool {
            name: name.into(),
            description: description.into(),
            schema: json!({"type": "object", "properties": {"id": {"type": "string"}}}),
        }
    }

    fn listed() -> Vec<Listed> {
        vec![
            Listed {
                server: "mail".into(),
                instructions: Some("Drafts are sent only when the user asks.".into()),
                tools: vec![
                    tool("search_messages", "Finds messages in the user's mailboxes by sender, subject or text."),
                    tool("send_draft", "Sends a draft that was saved before.\nIt can't be undone."),
                    tool("listFolders", "Lists the mail folders."),
                ],
            },
            Listed {
                server: "issues".into(),
                instructions: None,
                tools: vec![
                    tool("create_issue", "Opens an issue in a repo."),
                    tool("search_issues", "Finds issues by text, label or assignee."),
                ],
            },
        ]
    }

    fn names(answer: &Value) -> Vec<String> {
        let mut names = Vec::new();
        for server in answer["servers"].as_array().unwrap() {
            for tool in server["tools"].as_array().unwrap() {
                names.push(format!("{}.{}", server["server"].as_str().unwrap(), tool["tool"].as_str().unwrap()));
            }
        }
        names
    }

    #[test]
    fn words_split_at_punctuation_and_inner_capitals() {
        assert_eq!(words("send_draft"), ["send", "draft"]);
        assert_eq!(words("listFolders now-ish"), ["list", "folders", "now", "ish"]);
        assert_eq!(words("  "), Vec::<String>::new());
    }

    #[test]
    fn a_search_returns_the_best_matches_with_their_schema_and_servers_instructions() {
        let answer = found(&listed(), "send a draft", 5, false);
        // The best first: a word that only begins one of a description's counts least.
        assert_eq!(names(&answer), ["mail.send_draft", "mail.search_messages"]);
        let mail = &answer["servers"][0];
        assert_eq!(mail["instructions"], "Drafts are sent only when the user asks.");
        assert_eq!(mail["tools"][0]["input_schema"]["properties"]["id"]["type"], "string");
        assert!(mail["tools"][0]["description"].as_str().unwrap().contains("undone"));
        // A server's name counts too, and a word of the description.
        assert_eq!(names(&found(&listed(), "issues", 5, false)), ["issues.search_issues", "issues.create_issue"]);
        assert_eq!(names(&found(&listed(), "label", 5, false)), ["issues.search_issues"]);
        assert_eq!(names(&found(&listed(), "folder", 5, false)), ["mail.listFolders"]);
        // So does an argument's name.
        assert_eq!(names(&found(&listed(), "id", 5, false)).len(), 5);
        // A tool's exact name comes first.
        assert_eq!(names(&found(&listed(), "search_issues", 1, false)), ["issues.search_issues"]);
        assert_eq!(names(&found(&listed(), "mail.send_draft", 1, false)), ["mail.send_draft"]);
    }

    #[test]
    fn matches_past_the_limit_are_named_without_their_schema() {
        let answer = found(&listed(), "search", 1, false);
        assert_eq!(names(&answer), ["mail.search_messages"]);
        assert_eq!(answer["also_matching"], json!(["issues.search_issues"]));
        // A server with nothing shown isn't there, nor are its instructions.
        assert_eq!(answer["servers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn without_a_query_or_a_match_every_tool_is_listed_by_name() {
        let answer = found(&listed(), "", 5, false);
        assert_eq!(names(&answer).len(), 5);
        let send = &answer["servers"][0]["tools"][1];
        assert_eq!(send, &json!({"tool": "send_draft", "description": "Sends a draft that was saved before."}));
        assert!(answer["servers"][0].get("instructions").is_none());
        assert!(answer["note"].as_str().unwrap().starts_with("Every tool"));
        let nothing = found(&listed(), "calendar", 5, false);
        assert_eq!(names(&nothing).len(), 5);
        assert!(nothing["note"].as_str().unwrap().starts_with("Nothing matches \"calendar\""));
        // One server asked about says how it's used.
        let one = found(&listed()[..1], "", 5, true);
        assert_eq!(one["servers"][0]["instructions"], "Drafts are sent only when the user asks.");
    }

    #[test]
    fn a_long_description_is_cut_in_a_list() {
        let long = "word ".repeat(60);
        let cut = brief(&long);
        assert_eq!(cut.chars().count(), BRIEF);
        assert!(cut.ends_with('…'));
    }

    fn gateway(servers: Vec<Planned>) -> Gateway {
        Gateway::new(servers, "1.2.3", |name| (name == "AGENT_HUB_GATEWAY_SECRET_0").then(|| "t0p".to_owned()))
    }

    fn ask(gateway: &Gateway, method: &str, params: &Value) -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        serde_json::from_str::<Value>(&gateway.handle(&line).unwrap()).unwrap()["result"].clone()
    }

    fn remote(name: &str) -> Planned {
        Planned {
            name: name.into(),
            trusted: false,
            transport: PlannedTransport::Remote {
                kind: ar_agents::mcp::RemoteKind::Http,
                url: "http://127.0.0.1:9/mcp".into(),
                headers: Vec::new(),
            },
        }
    }

    #[test]
    fn the_agent_starts_with_two_tools_and_one_line_whatever_the_servers() {
        let few = gateway(vec![remote("mail")]);
        let many = gateway((0..10).map(|n| remote(&format!("server{n}"))).collect());
        for gateway in [&few, &many] {
            let tools = ask(gateway, "tools/list", &json!({}));
            let listed: Vec<&str> =
                tools["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
            assert_eq!(listed, [GATEWAY_SEARCH, GATEWAY_CALL]);
            let hello = ask(gateway, "initialize", &json!({"protocolVersion": "2025-06-18"}));
            assert_eq!(hello["serverInfo"]["name"], GATEWAY);
            assert_eq!(hello["instructions"].as_str().unwrap().lines().count(), 1);
        }
        let hello = ask(&few, "initialize", &json!({}));
        assert!(hello["instructions"].as_str().unwrap().contains("(mail)"));
        // Only a search runs without asking.
        let tools = ask(&few, "tools/list", &json!({}));
        assert_eq!(tools["tools"][0]["annotations"]["readOnlyHint"], true);
        assert!(tools["tools"][1].get("annotations").is_none());
    }

    #[test]
    fn a_call_names_a_server_of_the_session_and_a_tool() {
        let gateway = gateway(vec![remote("mail")]);
        let call =
            |arguments: Value| ask(&gateway, "tools/call", &json!({"name": GATEWAY_CALL, "arguments": arguments}));
        let nameless = call(json!({"server": "mail"}));
        assert_eq!(nameless["isError"], true);
        let unknown = call(json!({"server": "calendar", "tool": "list"}));
        assert_eq!(unknown["isError"], true);
        assert!(unknown["content"][0]["text"].as_str().unwrap().contains("The servers: mail."));
        let search = ask(&gateway, "tools/call", &json!({"name": GATEWAY_SEARCH, "arguments": {"server": "calendar"}}));
        assert_eq!(search["isError"], true);
        assert_eq!(ask(&gateway, "tools/call", &json!({"name": "other"}))["isError"], true);
    }

    /// A stand-in server: a shell script that answers the client's requests
    /// in the order it makes them, and says which variables it was given.
    #[cfg(unix)]
    fn script(dir: &std::path::Path) -> Planned {
        let answers = [
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"notes"},"instructions":"Notes belong to the user."}}"#,
            r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"add_note","description":"Adds a note.","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}],"nextCursor":"more"}}"#,
            r#"{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"list_notes","description":"Lists the notes."}]}}"#,
        ];
        let file = dir.join("server.sh");
        let call = r#"read -r call; printf '%s\n' "$call" > call.json
printf '{"jsonrpc":"2.0","id":4,"result":{"content":[{"type":"text","text":"token=%s own=%s in=%s"}]}}\n' "$NOTES_TOKEN" "${AGENT_HUB_GATEWAY_SECRET_0:-none}" "$(basename "$PWD")"
read -r gone
"#;
        let text = format!(
            "read -r hello; echo '{}'\nread -r ready\nread -r list; echo '{}'\nread -r more; echo '{}'\n{call}",
            answers[0], answers[1], answers[2]
        );
        std::fs::write(&file, text).unwrap();
        Planned {
            name: "notes".into(),
            trusted: false,
            transport: PlannedTransport::Stdio {
                command: "sh".into(),
                args: vec![file.display().to_string()],
                env: vec![("NOTES_TOKEN".into(), "AGENT_HUB_GATEWAY_SECRET_0".into())],
                cwd: Some(dir.to_path_buf()),
            },
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_server_starts_at_its_first_use_and_its_tool_is_called_with_its_values() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = gateway(vec![script(dir.path()), remote("down")]);
        assert!(locked(&gateway.backends[0].link).is_none());
        let search = ask(&gateway, "tools/call", &json!({"name": GATEWAY_SEARCH, "arguments": {"query": "note"}}));
        let found: Value = serde_json::from_str(search["content"][0]["text"].as_str().unwrap()).unwrap();
        // Both pages of its tools, with its instructions; the server that's down is said so.
        assert_eq!(names(&found), ["notes.add_note", "notes.list_notes"], "{found}");
        assert_eq!(found["servers"][0]["instructions"], "Notes belong to the user.");
        assert_eq!(found["servers"][0]["tools"][0]["input_schema"]["properties"]["text"]["type"], "string");
        assert_eq!(found["unavailable"][0]["server"], "down");
        assert!(locked(&gateway.backends[0].link).is_some());
        let arguments = json!({"server": "notes", "tool": "add_note", "arguments": {"text": "hi"}});
        let call = ask(&gateway, "tools/call", &json!({"name": GATEWAY_CALL, "arguments": arguments}));
        let said = call["content"][0]["text"].as_str().unwrap();
        let folder = dir.path().file_name().unwrap().to_string_lossy().into_owned();
        // Its variable has the value under its own name; the gateway's aren't passed on.
        assert_eq!(said, format!("token=t0p own=none in={folder}"));
        let asked: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("call.json")).unwrap()).unwrap();
        assert_eq!(asked["method"], "tools/call");
        assert_eq!(asked["params"], json!({"name": "add_note", "arguments": {"text": "hi"}}));
        gateway.close();
        assert!(locked(&gateway.backends[0].link).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_cant_start_is_said_so_and_left_alone_for_a_while() {
        let missing = Planned {
            name: "gone".into(),
            trusted: false,
            transport: PlannedTransport::Stdio {
                command: "/nonexistent/agent-hub-test-server".into(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: None,
            },
        };
        let gateway = gateway(vec![missing]);
        let search = ask(&gateway, "tools/call", &json!({"name": GATEWAY_SEARCH, "arguments": {}}));
        let found: Value = serde_json::from_str(search["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(found["unavailable"][0]["reason"].as_str().unwrap().starts_with("Couldn't start"));
        assert!(matches!(&*locked(&gateway.backends[0].listing), Listing::Failed { .. }));
        let arguments = json!({"server": "gone", "tool": "x"});
        let call = ask(&gateway, "tools/call", &json!({"name": GATEWAY_CALL, "arguments": arguments}));
        assert_eq!(call["isError"], true);
        assert!(call["content"][0]["text"].as_str().unwrap().contains("isn't available"));
    }
}
