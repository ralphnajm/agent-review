//! Codex's app server: `codex app-server` speaks JSON-RPC 2.0 on
//! stdin/stdout, one message a line. The app starts one server per
//! session, opens (or resumes) a thread in it, and starts a turn for each
//! message; the server streams the turn's items and asks before commands,
//! edits and MCP tools run.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

mod config;
pub mod mcp;
pub mod usage;
pub mod wire;

use ar_agents::delivery::Steering;
use ar_agents::policy::AllowRule;
use ar_agents::{
    Adapter, AgentKind, Attachment, Capabilities, Compaction, ContextUsage, Decoded, DetectedAgent, Event, FileEdit,
    McpServer, McpStatus, ModelOption, PermissionMode, PermissionRequest, PlanStep, Protocol, Readiness, Session,
    SlashCommand, Source, StartOptions, StepStatus, ToolCall, ToolKind, parse_version,
};

/// The oldest Codex the adapter speaks to; it's tested with the version its
/// fixtures were recorded from (`tests/fixtures/`).
pub const MINIMUM_VERSION: (u32, u32, u32) = (0, 172, 0);

/// How Codex works unless a rule says otherwise: freely inside the
/// workspace, asking for anything outside it or for the network.
const APPROVAL_POLICY: &str = "on-request";
const SANDBOX: &str = "workspace-write";

/// Codex's approval policy and sandbox for `mode`.
fn permission_mode(mode: PermissionMode) -> (&'static str, &'static str) {
    match mode {
        // Codex's own Auto preset, with its approvals reviewed by Codex ([`reviewer`]).
        PermissionMode::Auto => (APPROVAL_POLICY, SANDBOX),
        PermissionMode::FullAccess => ("never", "danger-full-access"),
    }
}

/// Who answers Codex's approval requests in `mode`: in Auto, Codex's own
/// reviewer, which weighs each request's risk and approves or denies it;
/// in Full access none come.
fn reviewer(mode: PermissionMode) -> &'static str {
    if mode == PermissionMode::Auto { "auto_review" } else { "user" }
}

/// The names the adapter gives Codex's own tools in tool calls and rules.
const SHELL: &str = "Shell";
const EDIT: &str = "Edit";

/// Codex, as the app drives it.
#[derive(Debug, Default)]
pub struct CodexAdapter;

impl Adapter for CodexAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Codex
    }

    fn worktrees(&self) -> bool {
        true
    }

    /// Astra when asked for the strongest; else none, so Codex runs its own
    /// recommended model at its default effort.
    fn ticket_model(&self, strongest: bool) -> Option<&'static str> {
        strongest.then_some("gpt-6.2-astra")
    }

    fn protocol(&self) -> Box<dyn Protocol> {
        Box::new(Codex::default())
    }

    fn check(&self, agent: &DetectedAgent) -> Readiness {
        let version = agent.version.as_deref().unwrap_or_default();
        match parse_version(version) {
            Some(found) if found < MINIMUM_VERSION => {
                let (major, minor, patch) = MINIMUM_VERSION;
                return Readiness::Unsupported {
                    version: version.to_owned(),
                    minimum: format!("{major}.{minor}.{patch}"),
                };
            }
            Some(_) => {}
            None => return Readiness::Unknown(format!("Couldn't read the version of {}", agent.path.display())),
        }
        let output = std::process::Command::new(&agent.path)
            .args(["login", "status"])
            .stdin(std::process::Stdio::null())
            .output();
        let Ok(output) = output else {
            return Readiness::Unknown("Couldn't ask Codex whether it's signed in".to_owned());
        };
        // `codex login status` writes where its version does.
        let said = String::from_utf8_lossy(&output.stdout).to_string() + &String::from_utf8_lossy(&output.stderr);
        if output.status.success() && said.contains("Logged in") {
            Readiness::Ready
        } else {
            Readiness::SignedOut { command: "codex login".to_owned() }
        }
    }

    fn used_folders(&self, home: &Path) -> Vec<(PathBuf, u64)> {
        used_folders(home)
    }

    fn repo_config(&self, repo: &Path, home: &Path) -> ar_agents::config::RepoConfig {
        config::repo_config(repo, home)
    }

    fn own_mcp_servers(&self, repo: Option<&Path>, home: &Path) -> Vec<ar_agents::mcp::Found> {
        config::own_servers(repo, home)
    }

    fn mcp_config_files(&self, repo: Option<&Path>, home: &Path) -> Vec<PathBuf> {
        config::mcp_files(repo, home)
    }

    fn sign_in_mcp(
        &self,
        agent: &DetectedAgent,
        repo: &Path,
        server: &str,
        options: &StartOptions,
    ) -> anyhow::Result<()> {
        let Some(server) = options.mcp_servers.iter().find(|given| given.name == server) else {
            anyhow::bail!("There's no MCP server named {server}.");
        };
        config::sign_in_mcp(agent, repo, server)
    }

    fn hint(&self, error: &str) -> Option<String> {
        let error = error.to_lowercase();
        let hint = if error.contains("usage limit") || error.contains("rate limit") || error.contains("out of credits")
        {
            "You've reached Codex's usage limit. The thread goes on by itself when it resets, or continue it with another agent."
        } else if error.contains("not logged in") || error.contains("unauthorized") || error.contains("sign in") {
            "Sign in to Codex with `codex login` in a terminal, then send your message again."
        } else if error.contains("model") && (error.contains("not found") || error.contains("not supported")) {
            "Pick another model from the model menu, then send your message again."
        } else {
            return None;
        };
        Some(hint.to_owned())
    }

    fn edits(&self, name: &str, input: &str) -> Vec<FileEdit> {
        if name != EDIT {
            return Vec::new();
        }
        let changes: Vec<wire::Change> = serde_json::from_str::<Value>(input)
            .ok()
            .and_then(|input| serde_json::from_value(input["changes"].clone()).ok())
            .unwrap_or_default();
        changes.iter().map(edit_of).collect()
    }

    fn usage(&self, agent: &DetectedAgent) -> anyhow::Result<Option<ar_agents::usage::UsageUpdate>> {
        let update = ar_agents::usage::read_usage(
            agent,
            Box::new(usage::UsageProbe::default()),
            &std::env::temp_dir(),
            std::time::Duration::from_secs(30),
        )?;
        Ok(update
            .filter(|update| !update.windows.is_empty() || update.limited.is_some() || update.limit_resets.is_some()))
    }

    fn apply_limit_reset(&self, agent: &DetectedAgent, request: &ar_agents::usage::ResetRequest) -> anyhow::Result<()> {
        ar_agents::usage::usage_session(
            agent,
            Box::new(usage::UsageProbe::redeem(request.clone())),
            &std::env::temp_dir(),
            std::time::Duration::from_secs(30),
            |event| match event {
                Event::LimitResetApplied(result) => Some(result),
                _ => None,
            },
        )?
        .ok_or_else(|| anyhow::anyhow!("Codex closed before confirming the reset."))?
        .map_err(anyhow::Error::msg)
    }

    fn launch(&self, agent: &DetectedAgent, cwd: &Path, options: &StartOptions) -> anyhow::Result<Session> {
        // A new session in a worktree of its own: the app makes it, since Codex doesn't.
        let mut folder = cwd.to_path_buf();
        if let (Some(name), None) = (&options.worktree, &options.resume) {
            match add_worktree(cwd, name) {
                Ok(worktree) => folder = worktree,
                Err(err) => tracing::warn!("Couldn't make a worktree for Codex, so it works in the repo: {err:#}"),
            }
        }
        let mut protocol = Codex::new(options.clone(), folder);
        // A thread given only the app's MCP servers turns off those of Codex's own files.
        if options.without_own_mcp {
            let home = std::env::home_dir().unwrap_or_default();
            protocol.own_servers = config::own_server_names(&[cwd, &protocol.folder], &home);
        }
        Session::start(agent, Box::new(protocol), cwd, options)
    }
}

/// The JSON-RPC protocol of one session.
#[derive(Debug, Default)]
pub struct Codex {
    options: StartOptions,
    /// Where the thread works: the repo, or a worktree made for it.
    folder: PathBuf,
    next_id: u64,
    /// What the app's requests waiting for an answer were, by id.
    pending: HashMap<u64, Asked>,
    thread: Option<String>,
    /// The turn running, to interrupt it.
    turn: Option<String>,
    /// Asked to stop a turn that was sent but whose id hadn't come yet: it's
    /// interrupted as soon as it does.
    interrupt_pending: bool,
    reported_tokens: Option<u64>,
    /// Messages sent before the thread was open, to start turns with once it is.
    waiting: Vec<Vec<Value>>,
    /// The app's messages sent into the running turn, by the id of the request that sent each.
    steered: HashMap<u64, String>,
    model: Option<String>,
    effort: Option<String>,
    /// Whether the permission mode changed since the thread opened, to pass
    /// on with the next turn.
    mode_changed: bool,
    /// The server's requests the user answers, by their id as text.
    asks: HashMap<String, Ask>,
    /// Items whose text has started, so each starts a block once.
    started_text: HashSet<String>,
    started_thinking: HashSet<String>,
    /// Tool calls already reported, by item id.
    calls: HashSet<String>,
    /// What the session offers, as far as Codex has said.
    skills: Vec<wire::Skill>,
    servers: Vec<wire::McpServerStatus>,
    /// The MCP servers Codex's own files name, which the thread turns off
    /// when it's given only the app's.
    own_servers: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Initialize,
    Models,
    Thread,
    Turn,
    /// A message sent into the running turn (`turn/steer`).
    Steer,
    Skills,
    McpStatus,
    Other,
}

/// A request of the server's, waiting for the user's answer.
#[derive(Debug, Clone)]
struct Ask {
    /// Its JSON-RPC id, as the server sent it.
    id: Value,
    /// An MCP tool's approval comes as an elicitation, answered differently.
    elicitation: bool,
}

impl Codex {
    pub fn new(options: StartOptions, folder: PathBuf) -> Self {
        let (model, effort) = (options.model.clone(), options.effort.clone());
        Self { options, folder, model, effort, ..Self::default() }
    }

    fn request(&mut self, asked: Asked, method: &str, params: &Value) -> String {
        self.next_id += 1;
        self.pending.insert(self.next_id, asked);
        json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}).to_string()
    }

    /// Opens the session's thread: a new one, or the one it resumes.
    fn open_thread(&mut self) -> String {
        let mut config = serde_json::Map::new();
        // The thread's MCP servers: the app's tools and the user's, as the app keeps
        // them, with those of Codex's own files turned off.
        let plan = ar_agents::mcp::Plan::from_env(&self.options.mcp_servers);
        let servers = mcp::overrides(&plan, self.options.mcp_launcher.as_deref(), &self.own_servers, &|name| {
            std::env::var(name).ok()
        });
        if !servers.is_empty() {
            config.insert("mcp_servers".into(), Value::Object(servers));
        }
        // Folders beside the workspace, such as the thread's scratch pad, are the agent's to write.
        if !self.options.extra_dirs.is_empty() {
            let roots: Vec<String> = self.options.extra_dirs.iter().map(|dir| dir.display().to_string()).collect();
            config.insert("sandbox_workspace_write".into(), json!({ "writable_roots": roots }));
        }
        let (approval, sandbox) = self.options.permission_mode.map_or((APPROVAL_POLICY, SANDBOX), permission_mode);
        let mut params = json!({
            "cwd": self.folder.display().to_string(),
            "approvalPolicy": approval,
            "sandbox": sandbox,
            "config": config,
        });
        if let Some(instructions) = &self.options.system_prompt {
            params["developerInstructions"] = json!(instructions);
        }
        if let Some(mode) = self.options.permission_mode {
            params["approvalsReviewer"] = json!(reviewer(mode));
        }
        if let Some(model) = &self.model {
            params["model"] = json!(model);
        }
        match self.options.resume.clone() {
            Some(thread) => {
                params["threadId"] = json!(thread);
                // A resumed thread keeps the folder it worked in.
                if let Some(params) = params.as_object_mut() {
                    params.remove("cwd");
                }
                self.request(Asked::Thread, "thread/resume", &params)
            }
            None => self.request(Asked::Thread, "thread/start", &params),
        }
    }

    /// The input items of a message: its text and attachments, and the
    /// skill it uses when it starts with a skill's /name.
    fn message_input(&self, text: &str, attachments: &[Attachment]) -> Vec<Value> {
        let mut input = input_items(text, attachments);
        let named = text.strip_prefix('/').and_then(|rest| rest.split_whitespace().next());
        if let Some(skill) = named.and_then(|name| self.skills.iter().find(|skill| skill.name == name)) {
            input.insert(0, json!({"type": "skill", "name": skill.name, "path": skill.path}));
        }
        input
    }

    fn start_turn(&mut self, input: &[Value]) -> String {
        let mut params = json!({ "threadId": self.thread, "input": input });
        if let Some(model) = &self.model {
            params["model"] = json!(model);
        }
        if let Some(effort) = &self.effort {
            params["effort"] = json!(effort);
        }
        // A mode switched in the session holds from this turn on.
        if let Some(mode) = self.options.permission_mode.filter(|_| std::mem::take(&mut self.mode_changed)) {
            let (approval, sandbox) = permission_mode(mode);
            params["approvalPolicy"] = json!(approval);
            params["sandboxPolicy"] = self.sandbox_policy(sandbox);
            params["approvalsReviewer"] = json!(reviewer(mode));
        }
        self.request(Asked::Turn, "turn/start", &params)
    }

    /// The sandbox `mode` as a turn takes it, with the folders the thread
    /// opened with to write beside the workspace.
    fn sandbox_policy(&self, mode: &str) -> Value {
        if mode == "danger-full-access" {
            return json!({"type": "dangerFullAccess"});
        }
        let roots: Vec<String> = self.options.extra_dirs.iter().map(|dir| dir.display().to_string()).collect();
        json!({"type": "workspaceWrite", "writableRoots": roots})
    }

    /// The events and replies of the answer to the app's request `id`.
    fn answered(&mut self, id: u64, line: wire::Line, decoded: &mut Decoded) {
        let asked = self.pending.remove(&id).unwrap_or(Asked::Other);
        // Taken into the turn, or refused, such as when it had just finished or can't be steered.
        if asked == Asked::Steer {
            if let Some(message) = self.steered.remove(&id) {
                decoded.events.push(Event::Steered { id: message, taken: line.error.is_none() });
            }
            return;
        }
        if let Some(error) = line.error {
            match asked {
                Asked::Thread | Asked::Turn | Asked::Initialize => {
                    // No turn started: there's nothing left to stop.
                    self.interrupt_pending = false;
                    decoded.events.push(Event::TurnFinished { error: Some(error.message) });
                }
                Asked::Models | Asked::Skills | Asked::McpStatus | Asked::Steer | Asked::Other => {
                    tracing::debug!("Codex refused a request: {}", error.message);
                }
            }
            return;
        }
        let result = line.result.unwrap_or_default();
        match asked {
            Asked::Initialize => {
                decoded.replies.push(json!({"jsonrpc": "2.0", "method": "initialized"}).to_string());
                let models = self.request(Asked::Models, "model/list", &json!({}));
                let thread = self.open_thread();
                decoded.replies.extend([models, thread]);
            }
            Asked::Models => {
                let models: wire::Models = serde_json::from_value(result).unwrap_or_default();
                decoded.events.push(Event::Models(
                    models
                        .data
                        .into_iter()
                        .filter(|model| !model.hidden)
                        .map(|model| ModelOption {
                            name: model.display_name.unwrap_or_else(|| model.id.clone()),
                            model: model.model.or_else(|| Some(model.id.clone())),
                            efforts: model
                                .supported_reasoning_efforts
                                .into_iter()
                                .map(|effort| effort.reasoning_effort)
                                .collect(),
                            id: model.id,
                        })
                        .collect(),
                ));
            }
            Asked::Thread => {
                let opened: wire::ThreadOpened = serde_json::from_value(result).unwrap_or_default();
                let folder = opened
                    .thread
                    .environments
                    .first()
                    .and_then(|environment| environment.cwd.clone())
                    .or(opened.cwd)
                    .map(PathBuf::from);
                self.thread = Some(opened.thread.id.clone());
                decoded.events.push(Event::Started { id: opened.thread.id, model: opened.model.clone(), folder });
                decoded.events.push(Event::Settings { model: opened.model, effort: opened.reasoning_effort });
                // What the session offers: its skills and MCP servers.
                let cwds = json!({ "cwds": [self.folder.display().to_string()] });
                let skills = self.request(Asked::Skills, "skills/list", &cwds);
                let status = json!({ "threadId": self.thread, "detail": "toolsAndAuthOnly" });
                let servers = self.request(Asked::McpStatus, "mcpServerStatus/list", &status);
                decoded.replies.extend([skills, servers]);
                // The messages that came before the thread was open start their turns now.
                for input in std::mem::take(&mut self.waiting) {
                    let turn = self.start_turn(&input);
                    decoded.replies.push(turn);
                }
            }
            Asked::Skills => {
                let list: wire::SkillsList = serde_json::from_value(result).unwrap_or_default();
                // A skill found in two places shows once.
                let mut seen = HashSet::new();
                self.skills = list
                    .data
                    .into_iter()
                    .flat_map(|entry| entry.skills)
                    .filter(|skill| skill.enabled && seen.insert(skill.name.clone()))
                    .collect();
                decoded.events.push(Event::Capabilities(self.capabilities()));
            }
            Asked::McpStatus => {
                let list: wire::McpStatusList = serde_json::from_value(result).unwrap_or_default();
                // The startup statuses said why one failed; the list doesn't.
                let said = std::mem::take(&mut self.servers);
                self.servers = list.data;
                for server in &mut self.servers {
                    if let Some(before) = said.iter().find(|before| before.name == server.name) {
                        server.error.clone_from(&before.error);
                        server.reauthenticate = before.reauthenticate;
                    }
                }
                decoded.events.push(Event::Capabilities(self.capabilities()));
            }
            Asked::Turn => {
                // The turn's id comes with the answer, ahead of `turn/started`.
                let started: wire::TurnEvent = serde_json::from_value(result).unwrap_or_default();
                if !matches!(started.turn.status.as_str(), "completed" | "interrupted" | "failed") {
                    self.turn_started(started.turn.id, decoded);
                }
            }
            Asked::Steer | Asked::Other => {}
        }
    }

    /// The running turn is `id`: interrupted at once when a stop came before it was known.
    fn turn_started(&mut self, id: String, decoded: &mut Decoded) {
        if id.is_empty() {
            return;
        }
        self.turn = Some(id);
        if std::mem::take(&mut self.interrupt_pending) {
            decoded.replies.extend(self.interrupt());
        }
    }

    /// Whether a turn was asked for that hasn't started or been refused yet.
    fn turn_coming(&self) -> bool {
        !self.waiting.is_empty() || self.pending.values().any(|asked| *asked == Asked::Turn)
    }

    /// What the session offers: Codex's skills (used with `$name` or the
    /// picker's `/name`) and its MCP servers, with their status and tools.
    fn capabilities(&self) -> Capabilities {
        let commands = self
            .skills
            .iter()
            .map(|skill| SlashCommand {
                name: skill.name.clone(),
                description: skill.short_description.clone().unwrap_or_else(|| skill.description.clone()),
                argument_hint: None,
                skill: true,
                source: match skill.scope.as_str() {
                    "user" => Source::User,
                    "repo" => Source::Project,
                    "system" => Source::Builtin,
                    "admin" => Source::Account,
                    _ => Source::Unknown,
                },
            })
            .collect();
        // Codex still lists the servers of its own files the thread turned off: they aren't its.
        let given = |name: &str| {
            !self.own_servers.iter().any(|own| own == name)
                || self.options.mcp_servers.iter().any(|server| config::server_name(&server.name) == name)
        };
        let mcp_servers = self
            .servers
            .iter()
            .filter(|server| given(&server.name))
            .map(|server| McpServer {
                name: server.name.clone(),
                status: match (server.runtime_status.as_deref(), server.auth_status.as_str()) {
                    (_, "notLoggedIn") | (Some("authenticationRequired"), _) => McpStatus::NeedsSignIn,
                    (Some("failed"), _) if server.reauthenticate => McpStatus::NeedsSignIn,
                    (Some("connected" | "ready"), _) => McpStatus::Connected,
                    (Some("failed" | "cancelled"), _) => McpStatus::Failed,
                    (Some("disabled"), _) => McpStatus::Disabled,
                    _ => McpStatus::Pending,
                },
                source: Source::Unknown,
                tools: server.tools.keys().cloned().collect(),
                error: server.error.clone().filter(|error| !error.is_empty()),
            })
            .collect();
        Capabilities { commands, subagents: Vec::new(), mcp_servers }
    }

    /// The events of a notification.
    fn notified(&mut self, method: &str, params: Value, decoded: &mut Decoded) {
        let events = &mut decoded.events;
        match method {
            "turn/started" => {
                let started: wire::TurnEvent = serde_json::from_value(params).unwrap_or_default();
                if self.turn.as_ref() != Some(&started.turn.id) {
                    self.turn_started(started.turn.id, decoded);
                }
            }
            "turn/completed" => {
                let completed: wire::TurnEvent = serde_json::from_value(params).unwrap_or_default();
                self.turn = None;
                self.interrupt_pending = false;
                // A turn the plan's limit refused: the app pauses the thread until it resets.
                if let Some(limit) = completed.turn.error.as_ref().and_then(usage::from_turn_error) {
                    events.push(Event::Usage(limit));
                }
                let error = match completed.turn.status.as_str() {
                    "failed" => {
                        Some(completed.turn.error.map_or_else(|| "The turn failed".to_owned(), |error| error.message))
                    }
                    "interrupted" => Some("Interrupted".to_owned()),
                    _ => None,
                };
                events.push(Event::TurnFinished { error });
            }
            "item/agentMessage/delta" => {
                let delta: wire::Delta = serde_json::from_value(params).unwrap_or_default();
                if self.started_text.insert(delta.item_id) {
                    events.push(Event::TextStarted);
                }
                events.push(Event::TextDelta(delta.delta));
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                let delta: wire::Delta = serde_json::from_value(params).unwrap_or_default();
                if self.started_thinking.insert(delta.item_id) {
                    events.push(Event::ThinkingStarted);
                }
                events.push(Event::ThinkingDelta(delta.delta));
            }
            "item/started" => {
                let started: wire::ItemEvent = serde_json::from_value(params).unwrap_or_default();
                if let Ok(item) = serde_json::from_value::<wire::Item>(started.item) {
                    match &item {
                        wire::Item::Reasoning { id } => {
                            if self.started_thinking.insert(id.clone()) {
                                events.push(Event::ThinkingStarted);
                            }
                        }
                        _ => events.extend(self.call(&item)),
                    }
                }
            }
            "item/completed" => {
                let completed: wire::ItemEvent = serde_json::from_value(params).unwrap_or_default();
                if let Ok(item) = serde_json::from_value::<wire::Item>(completed.item) {
                    // A message streamed nothing when it came whole.
                    if let wire::Item::AgentMessage { id, text } = &item
                        && !self.started_text.contains(id)
                        && !text.is_empty()
                    {
                        self.started_text.insert(id.clone());
                        events.extend([Event::TextStarted, Event::TextDelta(text.clone())]);
                    }
                    // A call that started and ended between two lines still gets its card.
                    events.extend(self.call(&item));
                    events.extend(result_of(&item));
                }
            }
            "turn/plan/updated" => {
                let updated: wire::PlanUpdated = serde_json::from_value(params).unwrap_or_default();
                events.push(Event::Plan(
                    updated
                        .plan
                        .into_iter()
                        .map(|step| PlanStep {
                            text: step.step,
                            status: match step.status.as_str() {
                                "completed" => StepStatus::Done,
                                "inProgress" | "in_progress" => StepStatus::InProgress,
                                _ => StepStatus::Pending,
                            },
                        })
                        .collect(),
                ));
            }
            "thread/tokenUsage/updated" => {
                let usage: wire::TokenUsage = serde_json::from_value(params).unwrap_or_default();
                let last = usage.token_usage.last.total_tokens;
                let tokens = match usage.token_usage.total.total_tokens {
                    Some(total) => {
                        let previous = self.reported_tokens.replace(total);
                        previous.and_then(|previous| total.checked_sub(previous)).or(last)
                    }
                    None => last,
                };
                if self.turn.is_some()
                    && let Some(tokens) = tokens
                {
                    events.push(Event::WorkUsage(ar_agents::WorkUsage { tokens: Some(tokens), cost_usd_nanos: None }));
                }
                if let Some(max) = usage.token_usage.model_context_window {
                    events.push(Event::ContextUsage(ContextUsage {
                        used: last.unwrap_or_default(),
                        max,
                        categories: Vec::new(),
                    }));
                }
            }
            "mcpServer/startupStatus/updated" => {
                let startup: wire::McpStartup = serde_json::from_value(params).unwrap_or_default();
                let status = Some(startup.status.clone());
                let reauthenticate = startup.failure_reason.as_deref() == Some("reauthenticationRequired");
                let error = startup.error.clone();
                match self.servers.iter_mut().find(|server| server.name == startup.name) {
                    Some(server) => {
                        server.runtime_status = status;
                        server.error = error;
                        server.reauthenticate = reauthenticate;
                    }
                    None => self.servers.push(wire::McpServerStatus {
                        name: startup.name,
                        runtime_status: status,
                        error,
                        reauthenticate,
                        ..wire::McpServerStatus::default()
                    }),
                }
                events.push(Event::Capabilities(self.capabilities()));
            }
            "account/rateLimits/updated" => {
                let updated: wire::RateLimitsUpdated = serde_json::from_value(params).unwrap_or_default();
                events.push(Event::Usage(usage::from_updated(&updated)));
            }
            "thread/compacted" => {
                events.push(Event::Compacted(Compaction { manual: false, tokens_before: None, tokens_after: None }));
            }
            _ => {}
        }
    }

    /// The tool call an item makes, the first time it's seen.
    fn call(&mut self, item: &wire::Item) -> Option<Event> {
        let call = match item {
            wire::Item::CommandExecution { id, command, .. } => {
                let command = unwrap_shell(command);
                ToolCall {
                    id: id.clone(),
                    name: SHELL.into(),
                    label: SHELL.into(),
                    server: None,
                    kind: ToolKind::Run,
                    summary: first_line(&command),
                    input: json!({ "command": command }).to_string(),
                }
            }
            wire::Item::FileChange { id, changes, .. } => ToolCall {
                id: id.clone(),
                name: EDIT.into(),
                label: EDIT.into(),
                server: None,
                kind: ToolKind::Edit,
                summary: changes.iter().map(|change| change.path.as_str()).collect::<Vec<_>>().join(", "),
                input: json!({ "changes": changes }).to_string(),
            },
            wire::Item::McpToolCall { id, server, tool, arguments, .. } => {
                let (server, tool, arguments) = reached(server, tool, arguments);
                ToolCall {
                    id: id.clone(),
                    name: format!("mcp__{server}__{tool}"),
                    label: tool,
                    server: Some(server),
                    kind: ToolKind::Other,
                    summary: first_line(&compact(&arguments)),
                    input: arguments.to_string(),
                }
            }
            wire::Item::WebSearch { id, query } => ToolCall {
                id: id.clone(),
                name: "WebSearch".into(),
                label: "WebSearch".into(),
                server: None,
                kind: ToolKind::Search,
                summary: query.clone(),
                input: json!({ "query": query }).to_string(),
            },
            _ => return None,
        };
        self.calls.insert(call.id.clone()).then_some(Event::ToolCall(call))
    }

    /// The permission request in one of the server's requests, or the reply
    /// to one the app doesn't handle.
    fn asked(&mut self, id: Value, method: &str, params: Value, decoded: &mut Decoded) {
        let key = id.to_string();
        let (tool, kind, summary, input, tool_call_id, always, elicitation) = match method {
            "item/commandExecution/requestApproval" | "execCommandApproval" => {
                let asked: wire::CommandApproval = serde_json::from_value(params.clone()).unwrap_or_default();
                let actions = params
                    .get("commandActions")
                    .and_then(Value::as_array)
                    .and_then(|actions| actions.first())
                    .and_then(|action| action.get("command"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let command = actions.or_else(|| asked.command.as_deref().map(unwrap_shell)).unwrap_or_default();
                let always = asked
                    .proposed_execpolicy_amendment
                    .map(|argv| AllowRule { tool: SHELL.into(), content: Some(unwrap_shell(&argv.join(" "))) });
                (
                    SHELL.to_owned(),
                    ToolKind::Run,
                    first_line(&command),
                    json!({ "command": command, "reason": asked.reason }).to_string(),
                    Some(asked.item_id),
                    always,
                    false,
                )
            }
            "item/fileChange/requestApproval" | "applyPatchApproval" => {
                let asked: wire::FileApproval = serde_json::from_value(params).unwrap_or_default();
                (
                    EDIT.to_owned(),
                    ToolKind::Edit,
                    asked.reason.unwrap_or_default(),
                    "{}".to_owned(),
                    Some(asked.item_id),
                    Some(AllowRule { tool: EDIT.into(), content: None }),
                    false,
                )
            }
            "mcpServer/elicitation/request" => {
                let asked: wire::Elicitation = serde_json::from_value(params).unwrap_or_default();
                if asked.meta.codex_approval_kind != "mcp_tool_call" {
                    // A server asking the user for input the app can't show yet: decline it.
                    decoded.replies.push(answer_line(&id, &json!({"action": "decline"})));
                    return;
                }
                // Looking through the app's gateway is free; only a call is asked about.
                if asked.server_name == ar_agents::mcp::GATEWAY
                    && asked.meta.tool_name == ar_agents::mcp::GATEWAY_SEARCH
                {
                    decoded.replies.push(answer_line(&id, &json!({"action": "accept"})));
                    return;
                }
                // A call through it is asked about, and allowed, as the tool it reaches.
                let (server, tool, arguments) =
                    reached(&asked.server_name, &asked.meta.tool_name, &asked.meta.tool_params);
                let name = format!("mcp__{server}__{tool}");
                let always = Some(AllowRule { tool: name.clone(), content: None });
                (name, ToolKind::Other, first_line(&compact(&arguments)), arguments.to_string(), None, always, true)
            }
            _ => {
                decoded.replies.push(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Not supported by Agent Hub"}}).to_string());
                return;
            }
        };
        self.asks.insert(key.clone(), Ask { id, elicitation });
        decoded.events.push(Event::PermissionRequest(PermissionRequest {
            id: key,
            tool_call_id,
            tool,
            kind,
            summary,
            input,
            always: always.map(Box::new),
            prompt: None,
        }));
    }
}

impl Protocol for Codex {
    fn args(&self, _options: &StartOptions) -> Vec<OsString> {
        vec!["app-server".into()]
    }

    /// The values the thread's MCP settings name by variable.
    fn env(&self, options: &StartOptions) -> Vec<(String, ar_agents::mcp::Secret)> {
        ar_agents::mcp::Plan::from_env(&options.mcp_servers).env
    }

    fn handshake(&mut self) -> Vec<String> {
        let version = env!("CARGO_PKG_VERSION");
        vec![self.request(
            Asked::Initialize,
            "initialize",
            &json!({"clientInfo": {"name": "agent-hub", "version": version}}),
        )]
    }

    fn user_message(&mut self, text: &str, attachments: &[Attachment]) -> Vec<String> {
        let input = self.message_input(text, attachments);
        if self.thread.is_none() {
            self.waiting.push(input);
            return Vec::new();
        }
        vec![self.start_turn(&input)]
    }

    fn steering(&self) -> Steering {
        // Codex takes a message into the running turn as it comes (`turn/steer`).
        Steering::AtOnce
    }

    fn steer(&mut self, id: &str, text: &str, attachments: &[Attachment]) -> Option<Vec<String>> {
        let (thread, turn) = (self.thread.clone()?, self.turn.clone()?);
        let input = self.message_input(text, attachments);
        let params = json!({"threadId": thread, "input": input, "expectedTurnId": turn});
        let line = self.request(Asked::Steer, "turn/steer", &params);
        self.steered.insert(self.next_id, id.to_owned());
        Some(vec![line])
    }

    fn answer(&mut self, request: &PermissionRequest, allow: bool) -> Vec<String> {
        let Some(ask) = self.asks.remove(&request.id) else { return Vec::new() };
        let result = if ask.elicitation {
            json!({"action": if allow { "accept" } else { "decline" }})
        } else {
            json!({"decision": if allow { "accept" } else { "decline" }})
        };
        vec![answer_line(&ask.id, &result)]
    }

    fn allows(&self, rule: &AllowRule, request: &PermissionRequest) -> bool {
        if rule.tool != request.tool {
            return false;
        }
        let Some(content) = &rule.content else { return true };
        // A shell rule allows its command, and the commands it begins.
        let command = serde_json::from_str::<Value>(&request.input)
            .ok()
            .and_then(|input| input.get("command").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        let command = command.trim();
        command == content
            || command.strip_prefix(content.as_str()).is_some_and(|rest| rest.starts_with(char::is_whitespace))
    }

    fn set_model(&mut self, id: &str) -> Vec<String> {
        // Codex takes the model with each turn.
        self.model = Some(id.to_owned());
        Vec::new()
    }

    fn set_effort(&mut self, effort: &str) -> Vec<String> {
        self.effort = Some(effort.to_owned());
        Vec::new()
    }

    fn set_permission_mode(&mut self, mode: PermissionMode) -> Option<Vec<String>> {
        // Codex takes it with the next turn, for that turn and the ones after.
        self.options.permission_mode = Some(mode);
        self.mode_changed = true;
        Some(Vec::new())
    }

    fn request_context_usage(&mut self) -> Vec<String> {
        // Codex reports it after every turn by itself.
        Vec::new()
    }

    fn interrupt(&mut self) -> Vec<String> {
        let (Some(thread), Some(turn)) = (self.thread.clone(), self.turn.clone()) else {
            // Sent, but its id isn't known yet: it's stopped once it is.
            self.interrupt_pending = self.turn_coming();
            return Vec::new();
        };
        vec![self.request(Asked::Other, "turn/interrupt", &json!({"threadId": thread, "turnId": turn}))]
    }

    fn decode(&mut self, line: &str) -> Decoded {
        let mut decoded = Decoded::default();
        let Ok(message) = serde_json::from_str::<wire::Line>(line) else {
            tracing::debug!(line, "Codex wrote a line the adapter can't read");
            return decoded;
        };
        match (message.id.clone(), message.method.clone()) {
            (Some(id), Some(method)) => self.asked(id, &method, message.params, &mut decoded),
            (Some(id), None) => {
                if let Some(id) = id.as_u64() {
                    self.answered(id, message, &mut decoded);
                }
            }
            (None, Some(method)) => self.notified(&method, message.params, &mut decoded),
            (None, None) => {}
        }
        decoded
    }
}

/// A message as Codex's input items: its text, pasted images as data URLs,
/// image files by their path, and other files listed for the agent to read.
fn input_items(text: &str, attachments: &[Attachment]) -> Vec<Value> {
    use base64::Engine as _;
    let is_image = |path: &Path| {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"))
    };
    let mut text = text.to_owned();
    let mut images = Vec::new();
    let mut files = Vec::new();
    for attachment in attachments {
        match attachment {
            Attachment::Image(image) => {
                let data = base64::engine::general_purpose::STANDARD.encode(&image.data);
                images.push(json!({"type": "image", "url": format!("data:{};base64,{data}", image.media_type)}));
            }
            Attachment::Path(path) if is_image(path) => {
                images.push(json!({"type": "localImage", "path": path.display().to_string()}));
            }
            Attachment::Path(path) => files.push(path.display().to_string()),
        }
    }
    if !files.is_empty() {
        text.push_str("\n\nAttached files:\n");
        text.push_str(&files.join("\n"));
    }
    let mut items = Vec::new();
    if !text.trim().is_empty() || images.is_empty() {
        items.push(json!({"type": "text", "text": text}));
    }
    items.extend(images);
    items
}

fn answer_line(id: &Value, result: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

/// The result a finished item reports.
fn result_of(item: &wire::Item) -> Option<Event> {
    match item {
        wire::Item::CommandExecution { id, status, exit_code, aggregated_output, .. } => Some(Event::ToolResult {
            id: id.clone(),
            output: aggregated_output.clone().unwrap_or_default(),
            is_error: status == "failed" || status == "declined" || exit_code.is_some_and(|code| code != 0),
        }),
        wire::Item::FileChange { id, status, .. } => Some(Event::ToolResult {
            id: id.clone(),
            output: String::new(),
            is_error: status == "failed" || status == "declined",
        }),
        wire::Item::McpToolCall { id, status, result, error, .. } => Some(Event::ToolResult {
            id: id.clone(),
            output: if error.is_null() { result_text(result) } else { compact(error) },
            is_error: status == "failed" || !error.is_null(),
        }),
        wire::Item::WebSearch { id, .. } => {
            Some(Event::ToolResult { id: id.clone(), output: String::new(), is_error: false })
        }
        _ => None,
    }
}

/// An MCP result's text: its text blocks, or the whole thing.
fn result_text(result: &Value) -> String {
    let blocks = result.get("content").and_then(Value::as_array);
    blocks.map_or_else(
        || compact(result),
        |blocks| {
            blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        },
    )
}

/// A file change as the text it replaces and the text it puts in, read
/// from its diff: an added file is all new, an update its hunks' lines.
fn edit_of(change: &wire::Change) -> FileEdit {
    let kind = change.kind.get("type").and_then(Value::as_str).unwrap_or_default();
    let path = PathBuf::from(&change.path);
    if kind == "add" {
        return FileEdit { path, old: String::new(), new: change.diff.clone() };
    }
    let (mut old, mut new) = (String::new(), String::new());
    for line in change.diff.lines() {
        if line.starts_with("@@") || line.starts_with("---") || line.starts_with("+++") {
            continue;
        }
        if let Some(removed) = line.strip_prefix('-') {
            old.push_str(removed);
            old.push('\n');
        } else if let Some(added) = line.strip_prefix('+') {
            new.push_str(added);
            new.push('\n');
        } else {
            let same = line.strip_prefix(' ').unwrap_or(line);
            for text in [&mut old, &mut new] {
                text.push_str(same);
                text.push('\n');
            }
        }
    }
    if kind == "delete" {
        return FileEdit { path, old: change.diff.clone(), new: String::new() };
    }
    FileEdit { path, old, new }
}

/// A shell command without the `bash -lc '…'` Codex wraps it in.
fn unwrap_shell(command: &str) -> String {
    for shell in ["/bin/bash -lc ", "bash -lc ", "/bin/sh -c ", "sh -c "] {
        if let Some(inner) = command.strip_prefix(shell) {
            let inner = inner.trim();
            let quoted =
                (inner.starts_with('\'') && inner.ends_with('\'')) || (inner.starts_with('"') && inner.ends_with('"'));
            return if quoted && inner.len() >= 2 { inner[1..inner.len() - 1].to_owned() } else { inner.to_owned() };
        }
    }
    command.to_owned()
}

/// The server, tool and arguments a call of `tool` on `server` is of: those
/// it reaches when it goes through the app's gateway
/// (`ar_agents::mcp::proxied`), the server under the name Codex would know
/// it by, or else its own.
fn reached(server: &str, tool: &str, arguments: &Value) -> (String, String, Value) {
    match ar_agents::mcp::proxied(server, tool, arguments) {
        Some(reached) => (config::server_name(&reached.server), reached.tool, reached.arguments),
        None => (server.to_owned(), tool.to_owned(), arguments.clone()),
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    if line.chars().count() > 200 || text.lines().nth(1).is_some() {
        format!("{}…", line.chars().take(200).collect::<String>())
    } else {
        line.to_owned()
    }
}

fn compact(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Makes a git worktree named `name` for a new Codex session in the
/// repository at `repo`, on a branch of its own, kept out of git status.
fn add_worktree(repo: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let folder = repo.join(".codex/worktrees").join(name);
    let branch = format!("codex-{name}");
    let output = std::process::Command::new("git")
        .args(["worktree", "add", "-b", &branch])
        .arg(&folder)
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    exclude(repo, ".codex/worktrees/");
    Ok(folder)
}

/// Adds `pattern` to the repository's local excludes, unless it's there.
fn exclude(repo: &Path, pattern: &str) {
    let git_dir = std::process::Command::new("git")
        .args(["--no-optional-locks", "rev-parse", "--git-common-dir"])
        .current_dir(repo)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| repo.join(String::from_utf8_lossy(&output.stdout).trim()));
    let Some(git_dir) = git_dir else { return };
    let path = git_dir.join("info/exclude");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    if text.lines().any(|line| line.trim().trim_start_matches('/') == pattern) {
        return;
    }
    let separator = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    let _ = std::fs::create_dir_all(git_dir.join("info"));
    let _ = std::fs::write(&path, format!("{text}{separator}{pattern}\n"));
}

/// The folders Codex was used in, with when (Unix seconds), from the start
/// of each session it recorded in `~/.codex/sessions`.
pub fn used_folders(home: &Path) -> Vec<(PathBuf, u64)> {
    let mut folders: HashMap<PathBuf, u64> = HashMap::new();
    let mut stack = vec![home.join(".codex/sessions")];
    let mut seen = 0;
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "jsonl") || seen > 2000 {
                continue;
            }
            seen += 1;
            let Ok(file) = std::fs::File::open(&path) else { continue };
            let mut first = String::new();
            let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(file), &mut first);
            let Ok(meta) = serde_json::from_str::<Value>(&first) else { continue };
            let Some(cwd) = meta.pointer("/payload/cwd").and_then(Value::as_str) else { continue };
            let when = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_secs());
            let known = folders.entry(PathBuf::from(cwd)).or_default();
            *known = (*known).max(when);
        }
    }
    folders.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_permission_mode_sets_approvals_and_sandbox() {
        let params = |mode| {
            let options = StartOptions { permission_mode: mode, ..StartOptions::default() };
            let line: Value = serde_json::from_str(&Codex::new(options, PathBuf::from("/p")).open_thread()).unwrap();
            (line["params"]["approvalPolicy"].clone(), line["params"]["sandbox"].clone())
        };
        assert_eq!(params(None), (json!("on-request"), json!("workspace-write")));
        assert_eq!(params(Some(PermissionMode::Auto)), (json!("on-request"), json!("workspace-write")));
        assert_eq!(params(Some(PermissionMode::FullAccess)), (json!("never"), json!("danger-full-access")));
        // Auto has Codex review its approvals; in Full access none come.
        let reviewer = |mode| {
            let options = StartOptions { permission_mode: mode, ..StartOptions::default() };
            let line: Value = serde_json::from_str(&Codex::new(options, PathBuf::from("/p")).open_thread()).unwrap();
            line["params"]["approvalsReviewer"].clone()
        };
        assert_eq!(reviewer(Some(PermissionMode::Auto)), json!("auto_review"));
        assert_eq!(reviewer(Some(PermissionMode::FullAccess)), json!("user"));
        assert_eq!(reviewer(None), Value::Null);
    }

    #[test]
    fn a_call_through_the_gateway_is_shown_asked_and_allowed_as_the_tool_it_reaches() {
        let mut codex = Codex::default();
        let arguments = json!({"server": "mail box", "tool": "send_draft", "arguments": {"id": "d4"}});
        let item = wire::Item::McpToolCall {
            id: "call-1".into(),
            server: "gateway".into(),
            tool: "tool_call".into(),
            arguments: arguments.clone(),
            status: "inProgress".into(),
            result: Value::Null,
            error: Value::Null,
        };
        let Some(Event::ToolCall(call)) = codex.call(&item) else { panic!() };
        assert_eq!(call.name, "mcp__mail_box__send_draft");
        assert_eq!((call.label.as_str(), call.server.as_deref()), ("send_draft", Some("mail_box")));
        assert_eq!(call.input, json!({"id": "d4"}).to_string());

        let elicitation = |tool: &str, params: &Value| {
            json!({"serverName": "gateway", "message": "Allow?", "_meta": {
                "codex_approval_kind": "mcp_tool_call", "tool_name": tool, "tool_params": params
            }})
        };
        let mut decoded = Decoded::default();
        codex.asked(json!(7), "mcpServer/elicitation/request", elicitation("tool_call", &arguments), &mut decoded);
        let [Event::PermissionRequest(request)] = decoded.events.as_slice() else { panic!("{decoded:?}") };
        assert_eq!(request.tool, "mcp__mail_box__send_draft");
        assert_eq!(request.input, json!({"id": "d4"}).to_string());
        let always = request.always.as_deref().unwrap();
        assert_eq!(always, &AllowRule { tool: "mcp__mail_box__send_draft".into(), content: None });
        assert!(codex.allows(always, request));
        let other = PermissionRequest { tool: "mcp__mail_box__delete_message".into(), ..request.clone() };
        assert!(!codex.allows(always, &other));
        let accept: Value = serde_json::from_str(&codex.answer(request, true)[0]).unwrap();
        assert_eq!(accept, json!({"jsonrpc": "2.0", "id": 7, "result": {"action": "accept"}}));

        // A search isn't asked about: it's accepted as it comes.
        let mut decoded = Decoded::default();
        let search = elicitation("tool_search", &json!({"query": "draft"}));
        codex.asked(json!(8), "mcpServer/elicitation/request", search, &mut decoded);
        assert_eq!(decoded.events, [] as [Event; 0]);
        let accepted: Value = serde_json::from_str(&decoded.replies[0]).unwrap();
        assert_eq!(accepted["result"], json!({"action": "accept"}));
    }

    #[test]
    fn a_ticket_runs_codexs_own_model_and_effort_unless_it_asks_for_the_strongest() {
        let adapter = CodexAdapter;
        assert_eq!(adapter.ticket_model(false), None);
        assert_eq!(adapter.ticket_model(true), Some("gpt-6.2-astra"));
        let opened = |model: Option<&str>| {
            let options = StartOptions { model: model.map(str::to_owned), ticket: true, ..StartOptions::default() };
            let mut codex = Codex::new(options, PathBuf::from("/p"));
            let thread: Value = serde_json::from_str(&codex.open_thread()).unwrap();
            codex.thread = Some("t".into());
            let turn: Value = serde_json::from_str(&codex.start_turn(&[])).unwrap();
            (thread["params"].clone(), turn["params"].clone())
        };
        let (thread, turn) = opened(adapter.ticket_model(false));
        for params in [&thread, &turn] {
            assert!(params.get("model").is_none() && params.get("effort").is_none(), "{params}");
        }
        let (thread, turn) = opened(adapter.ticket_model(true));
        assert_eq!((thread["model"].clone(), turn["model"].clone()), (json!("gpt-6.2-astra"), json!("gpt-6.2-astra")));
        assert!(turn.get("effort").is_none());
    }

    #[test]
    fn a_mode_switched_in_the_session_goes_with_the_next_turn() {
        let options = StartOptions { extra_dirs: vec![PathBuf::from("/scratch")], ..StartOptions::default() };
        let mut codex = Codex::new(options, PathBuf::from("/p"));
        codex.thread = Some("t".into());
        let turn = |codex: &mut Codex| serde_json::from_str::<Value>(&codex.start_turn(&[])).unwrap()["params"].clone();
        assert!(turn(&mut codex).get("approvalPolicy").is_none());

        assert_eq!(codex.set_permission_mode(PermissionMode::Auto), Some(Vec::new()));
        let switched = turn(&mut codex);
        assert_eq!(switched["approvalPolicy"], "on-request");
        assert_eq!(switched["approvalsReviewer"], "auto_review");
        assert_eq!(switched["sandboxPolicy"], json!({"type": "workspaceWrite", "writableRoots": ["/scratch"]}));
        // It holds in Codex from then on: the turns after don't repeat it.
        assert!(turn(&mut codex).get("approvalPolicy").is_none());

        codex.set_permission_mode(PermissionMode::FullAccess);
        let full = turn(&mut codex);
        assert_eq!(
            (full["approvalPolicy"].clone(), full["sandboxPolicy"].clone()),
            (json!("never"), json!({"type": "dangerFullAccess"}))
        );
    }

    #[test]
    fn reports_deltas_from_cumulative_token_snapshots_during_the_turn() {
        let mut codex = Codex::default();
        let mut notify = |method, params| {
            let mut decoded = Decoded::default();
            codex.notified(method, params, &mut decoded);
            decoded.events
        };
        let usage = |total, last| {
            json!({"tokenUsage": {
                "total": {"totalTokens": total}, "last": {"totalTokens": last}
            }})
        };
        // Codex can report the resumed thread's tokens before the new turn.
        assert_eq!(notify("thread/tokenUsage/updated", usage(100, 25)), []);
        notify("turn/started", json!({"turn": {"id": "turn"}}));
        for (total, last, expected) in [(140, 40, 40), (160, 20, 20), (160, 20, 0)] {
            assert_eq!(
                notify("thread/tokenUsage/updated", usage(total, last)),
                [Event::WorkUsage(ar_agents::WorkUsage { tokens: Some(expected), cost_usd_nanos: None })],
            );
        }
        notify("turn/completed", json!({"turn": {"id": "turn"}}));
        assert_eq!(notify("thread/tokenUsage/updated", usage(160, 20)), []);
    }

    #[test]
    fn a_stop_before_the_turn_has_its_id_interrupts_it_once_it_does() {
        let mut codex = Codex::default();
        // Nothing sent: nothing to stop, and nothing stopped later.
        assert_eq!(codex.interrupt(), Vec::<String>::new());
        assert!(!codex.interrupt_pending);
        // Sent before the thread is open, and stopped before Codex says the turn's id.
        assert_eq!(codex.user_message("go slow", &[]), Vec::<String>::new());
        assert_eq!(codex.interrupt(), Vec::<String>::new());
        let opened = json!({"jsonrpc": "2.0", "id": 9, "result": {"thread": {"id": "t"}}});
        codex.pending.insert(9, Asked::Thread);
        let replies = codex.decode(&opened.to_string()).replies;
        let start: Value = serde_json::from_str(replies.last().unwrap()).unwrap();
        assert_eq!(start["method"], "turn/start");
        // The answer to turn/start says the id: interrupted then, once.
        let answer =
            json!({"jsonrpc": "2.0", "id": start["id"], "result": {"turn": {"id": "u1", "status": "inProgress"}}});
        let replies = codex.decode(&answer.to_string()).replies;
        let interrupt: Value = serde_json::from_str(&replies[0]).unwrap();
        assert_eq!(interrupt["method"], "turn/interrupt");
        assert_eq!(interrupt["params"]["turnId"], "u1");
        let started =
            json!({"jsonrpc": "2.0", "method": "turn/started", "params": {"threadId": "t", "turn": {"id": "u1"}}});
        assert_eq!(codex.decode(&started.to_string()).replies, Vec::<String>::new());
        // Stopped as `turn/started` comes, when the answer didn't say.
        let completed = json!({"jsonrpc": "2.0", "method": "turn/completed", "params": {"turn": {"id": "u1", "status": "interrupted"}}});
        codex.decode(&completed.to_string());
        let start: Value = serde_json::from_str(&codex.user_message("again", &[])[0]).unwrap();
        assert_eq!(codex.interrupt(), Vec::<String>::new());
        let answer = json!({"jsonrpc": "2.0", "id": start["id"], "result": {}});
        assert_eq!(codex.decode(&answer.to_string()).replies, Vec::<String>::new());
        let started =
            json!({"jsonrpc": "2.0", "method": "turn/started", "params": {"threadId": "t", "turn": {"id": "u2"}}});
        let replies = codex.decode(&started.to_string()).replies;
        let interrupt: Value = serde_json::from_str(&replies[0]).unwrap();
        assert_eq!(
            (interrupt["method"].as_str(), interrupt["params"]["turnId"].as_str()),
            (Some("turn/interrupt"), Some("u2"))
        );
    }

    #[test]
    fn a_message_during_a_turn_is_steered_into_it() {
        let mut codex = Codex::default();
        assert_eq!(codex.steering(), Steering::AtOnce);
        codex.thread = Some("t".into());
        // Not before the turn has started: it waits for the next.
        assert_eq!(codex.steer("m1", "Also this", &[]), None);
        let started =
            json!({"jsonrpc": "2.0", "method": "turn/started", "params": {"threadId": "t", "turn": {"id": "u1"}}});
        codex.decode(&started.to_string());
        let line: Value = serde_json::from_str(&codex.steer("m1", "Also this", &[]).unwrap()[0]).unwrap();
        assert_eq!(line["method"], "turn/steer");
        assert_eq!(line["params"]["expectedTurnId"], "u1");
        assert_eq!(line["params"]["input"][0]["text"], "Also this");
        let answer = json!({"jsonrpc": "2.0", "id": line["id"], "result": {"turnId": "u1"}});
        assert_eq!(codex.decode(&answer.to_string()).events, [Event::Steered { id: "m1".into(), taken: true }]);
        // Refused, such as when the turn had just finished: given back.
        let line: Value = serde_json::from_str(&codex.steer("m2", "And that", &[]).unwrap()[0]).unwrap();
        let refused =
            json!({"jsonrpc": "2.0", "id": line["id"], "error": {"code": -32600, "message": "no active turn"}});
        assert_eq!(codex.decode(&refused.to_string()).events, [Event::Steered { id: "m2".into(), taken: false }]);
        assert_eq!(codex.recall("m2"), None);
    }

    #[test]
    fn codexs_own_plan_becomes_the_threads_plan() {
        let mut codex = Codex::default();
        let line = json!({"jsonrpc": "2.0", "method": "turn/plan/updated", "params": {"threadId": "t", "turnId": "u", "plan": [
            {"step": "Read", "status": "completed"}, {"step": "Fix", "status": "inProgress"}, {"step": "Test", "status": "pending"}
        ]}});
        let events = codex.decode(&line.to_string()).events;
        let statuses: Vec<StepStatus> = match &events[..] {
            [Event::Plan(plan)] => plan.iter().map(|step| step.status).collect(),
            other => panic!("{other:?}"),
        };
        assert_eq!(statuses, [StepStatus::Done, StepStatus::InProgress, StepStatus::Pending]);
    }

    #[test]
    fn images_go_as_input_items_and_files_as_a_list() {
        let pasted = Attachment::Image(ar_agents::Image { media_type: "image/png", data: vec![1, 2, 3] });
        let items = input_items(
            "Look",
            &[pasted, Attachment::Path("/p/shot.PNG".into()), Attachment::Path("/p/notes.md".into())],
        );
        assert_eq!(items[0]["text"], "Look\n\nAttached files:\n/p/notes.md");
        assert_eq!(items[1], json!({"type": "image", "url": "data:image/png;base64,AQID"}));
        assert_eq!(items[2], json!({"type": "localImage", "path": "/p/shot.PNG"}));
        // An image alone needs no empty text.
        let only = input_items("", &[Attachment::Path("/p/a.jpg".into())]);
        assert_eq!(only.len(), 1);
    }

    #[test]
    fn shell_commands_lose_their_wrapper() {
        assert_eq!(unwrap_shell("/bin/bash -lc 'echo hi > probe.txt'"), "echo hi > probe.txt");
        assert_eq!(unwrap_shell("ls -a"), "ls -a");
    }

    #[test]
    fn a_diff_becomes_an_edit() {
        let change = wire::Change {
            path: "/p/a.txt".into(),
            kind: json!({"type": "update"}),
            diff: "@@ -1,2 +1,2 @@\n hello\n-world\n+there\n".into(),
        };
        let edit = edit_of(&change);
        assert_eq!((edit.old.as_str(), edit.new.as_str()), ("hello\nworld\n", "hello\nthere\n"));
        let added = wire::Change { path: "/p/n.txt".into(), kind: json!({"type": "add"}), diff: "hi\n".into() };
        assert_eq!(edit_of(&added).new, "hi\n");
    }

    #[test]
    fn a_shell_rule_allows_its_command_and_longer_ones() {
        let codex = Codex::default();
        let request = |command: &str| PermissionRequest {
            id: "1".into(),
            tool_call_id: None,
            tool: SHELL.into(),
            kind: ToolKind::Run,
            summary: String::new(),
            input: json!({ "command": command }).to_string(),
            always: None,
            prompt: None,
        };
        let rule = AllowRule { tool: SHELL.into(), content: Some("cargo test".into()) };
        assert!(codex.allows(&rule, &request("cargo test")));
        assert!(codex.allows(&rule, &request("cargo test -p a")));
        assert!(!codex.allows(&rule, &request("cargo testify")));
    }
}
