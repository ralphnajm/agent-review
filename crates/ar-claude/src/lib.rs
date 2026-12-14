//! Claude Code's stream-json protocol: `claude -p` reads user messages and
//! control responses as JSON lines on stdin, and writes the conversation
//! (with partial messages for streaming text) and control requests, such as
//! asking to use a tool, as JSON lines on stdout.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use base64::Engine as _;

pub mod config;
pub mod mcp;
pub mod usage;
pub mod wire;

use wire::{Block, BlockStart, Delta, Message, Request, Streamed};

use ar_agents::delivery::Steering;
use ar_agents::policy::AllowRule;
use ar_agents::{Adapter, AgentKind, DetectedAgent, PermissionMode, PlanStep, Readiness, StepStatus, parse_version};
use ar_agents::{
    Attachment, Capabilities, Compaction, ContextCategory, ContextKind, ContextUsage, Decoded, Event, McpServer,
    McpStatus, ModelOption, PermissionRequest, Protocol, SlashCommand, Source, StartOptions, Subagent, ToolKind,
};
use ar_agents::{Choice, FileEdit, Prompt, PromptAnswer, Question, ToolCall};

/// The oldest Claude Code the adapter speaks to; it's tested with the
/// version its fixtures were recorded from (`tests/fixtures/`).
pub const MINIMUM_VERSION: (u32, u32, u32) = (2, 1, 0);

/// Claude Code, as the app drives it.
#[derive(Debug, Default)]
pub struct ClaudeAdapter;

impl Adapter for ClaudeAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Claude
    }

    fn worktrees(&self) -> bool {
        true
    }

    /// Fable when asked for the strongest; else `opusplan`, Claude Code's
    /// own setup for planned work: Opus while it plans, Sonnet once the plan
    /// is approved.
    fn ticket_model(&self, strongest: bool) -> Option<&'static str> {
        Some(if strongest { "fable" } else { "opusplan" })
    }

    fn protocol(&self) -> Box<dyn Protocol> {
        Box::new(Claude::default())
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
            .args(["auth", "status"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        match output.ok().and_then(|output| serde_json::from_slice::<wire::AuthStatus>(&output.stdout).ok()) {
            Some(status) if status.logged_in => Readiness::Ready,
            Some(_) => Readiness::SignedOut { command: "claude auth login".to_owned() },
            None => Readiness::Unknown("Couldn't ask Claude Code whether it's signed in".to_owned()),
        }
    }

    fn used_folders(&self, home: &Path) -> Vec<(PathBuf, u64)> {
        used_folders(home)
    }

    fn edits(&self, name: &str, input: &str) -> Vec<FileEdit> {
        edits(name, input)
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
        mcp::sign_in(agent, repo, server, options)
    }

    fn usage(&self, agent: &DetectedAgent) -> anyhow::Result<Option<ar_agents::usage::UsageUpdate>> {
        // Out of any repo, so none of its settings or hooks apply.
        let update = ar_agents::usage::read_usage(
            agent,
            Box::new(usage::UsageProbe),
            &std::env::temp_dir(),
            std::time::Duration::from_secs(30),
        )?;
        Ok(update
            .filter(|update| !update.windows.is_empty() || update.limited.is_some() || update.limit_resets.is_some()))
    }

    fn launch(&self, agent: &DetectedAgent, cwd: &Path, options: &StartOptions) -> anyhow::Result<ar_agents::Session> {
        // Claude Code makes its worktrees inside the repo; keep them out of its git status.
        if options.worktree.is_some()
            && options.resume.is_none()
            && let Err(err) = exclude_worktrees(cwd)
        {
            tracing::warn!("Couldn't keep Claude Code's worktrees out of git status: {err:#}");
        }
        // The session's MCP servers go in a file of its own, which only the user can
        // read and which goes with the session.
        let mut protocol = Claude {
            after_plan: plans_first(options).then_some(options.permission_mode).flatten(),
            ..Claude::default()
        };
        if let (Some(dir), false) = (&options.runtime_dir, options.mcp_servers.is_empty()) {
            let plan = ar_agents::mcp::Plan::from_env(&options.mcp_servers);
            let config = mcp::config(&plan, options.mcp_launcher.as_deref()).to_string();
            match ar_agents::mcp::write_private(&dir.join("mcp"), "claude", config.as_bytes()) {
                Ok(file) => protocol.mcp_config = Some(file),
                Err(err) => tracing::warn!("Couldn't write the session's MCP servers to a file: {err}"),
            }
        }
        let file = protocol.mcp_config.clone();
        let session = ar_agents::Session::start(agent, Box::new(protocol), cwd, options);
        match (&session, file) {
            (Ok(session), Some(file)) => session.remove_at_end(file),
            (Err(_), Some(file)) => drop(std::fs::remove_file(file)),
            (_, None) => {}
        }
        session
    }

    fn hint(&self, error: &str) -> Option<String> {
        let error = error.to_lowercase();
        let hint = if error.contains("/login") || error.contains("invalid api key") || error.contains("not logged in") {
            "Sign Claude Code in: run `claude auth login` in a terminal, then send your message again."
        } else if error.contains("selected model") {
            "Pick another model from the model menu, then send your message again."
        } else if ["usage limit", "rate limit", "session limit", "weekly limit", "spend limit"]
            .iter()
            .any(|limit| error.contains(limit))
        {
            "Your plan's limit is reached. The thread goes on by itself when it resets, or continue it with another agent."
        } else if error.contains("overloaded") {
            "Claude is busy right now; send your message again in a moment."
        } else if error.contains("permission-mode") || error.contains("permission mode") {
            // An older Claude Code without the mode, such as Auto.
            "Pick another permission mode, or update Claude Code, then send your message again."
        } else {
            return None;
        };
        Some(hint.to_owned())
    }
}

/// The stream-json protocol of one session.
#[derive(Debug, Default)]
pub struct Claude {
    reported_cost_usd_nanos: u64,
    /// The calls of the worktree tools waiting for their results, by id:
    /// whether each enters a worktree or leaves it.
    worktree_calls: HashMap<String, bool>,
    /// What the session offers, as far as Claude Code has said.
    offers: Offers,
    /// The messages sent into the running turn that Claude Code hasn't taken
    /// in yet: the app's id, by the uuid each was sent with.
    steered: HashMap<String, String>,
    /// How many messages were sent into turns, to give each a uuid of its own.
    steers: u64,
    /// The work the agent started that hasn't ended, by task id: subagents,
    /// and commands it runs in the background, which outlast its turn.
    running: HashSet<String>,
    /// The calls through the app's gateway the user is asked about, by
    /// request: each one's input as Claude Code sent it, which the answer
    /// gives back (the request shows the tool it reaches instead).
    through_gateway: HashMap<String, Value>,
    /// The file the session's MCP servers were written to, if they were
    /// ([`mcp::config`]); they're passed as an argument otherwise.
    mcp_config: Option<PathBuf>,
    /// Claude Code's own state file to read whether Claude in Chrome is on, in
    /// place of the user's `.claude.json` (for tests).
    state_file: Option<PathBuf>,
    /// The mode a session that started by planning works in once its plan
    /// is approved; none once it does.
    after_plan: Option<PermissionMode>,
}

/// Whether a session starts by planning: a new one asked to.
fn plans_first(options: &StartOptions) -> bool {
    options.plan_first && options.resume.is_none()
}

/// The subagents a ticket's session gets besides Claude Code's own, as
/// `--agents` takes them: a read-only search on Haiku, as cheap helper work.
fn ticket_agents() -> Value {
    json!({
        "Explore": {
            "description": "Fast read-only search of the codebase: finds files and code by pattern or keyword and \
                answers questions about how it works. Use it for searches across many files, so their output \
                stays out of your context; say how thorough to be.",
            "prompt": "You search a codebase and report what you find, without changing anything. Use Glob, \
                Grep and Read to find what you were asked for, and answer with the files and lines that matter, \
                quoting only what's needed. Say what you couldn't find.",
            "tools": ["Glob", "Grep", "Read"],
            "model": "haiku",
        }
    })
}

/// Claude Code's state file: `.claude.json` in `CLAUDE_CONFIG_DIR`, else in the home folder.
fn state_file() -> Option<PathBuf> {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from);
    dir.or_else(|| std::env::var_os("HOME").map(PathBuf::from)).map(|dir| dir.join(".claude.json"))
}

/// Whether Claude Code's state file turns Claude in Chrome on by default. Read only.
fn chrome_default_enabled(file: Option<&Path>) -> bool {
    file.and_then(|file| std::fs::read_to_string(file).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|state| state["claudeInChromeDefaultEnabled"].as_bool() == Some(true))
}

/// Claude Code's name for `mode`.
fn permission_mode(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Auto => "auto",
        PermissionMode::FullAccess => "bypassPermissions",
    }
}

/// The mode Claude Code reports by its name; `None` for one the app doesn't
/// use (`default`, `plan`, `acceptEdits`, `dontAsk`).
fn mode_named(name: &str) -> Option<PermissionMode> {
    PermissionMode::ALL.into_iter().find(|mode| permission_mode(*mode) == name)
}

impl Protocol for Claude {
    fn args(&self, options: &StartOptions) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            // Ask on stdin/stdout, as a control request, whether a tool may run.
            "--permission-prompt-tool",
            "stdio",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let flags = [
            ("--resume", &options.resume),
            ("--model", &options.model),
            ("--effort", &options.effort),
            // After Claude Code's own system prompt, which stays.
            ("--append-system-prompt", &options.system_prompt),
        ];
        for (flag, value) in flags {
            if let Some(value) = value {
                args.extend([OsString::from(flag), OsString::from(value)]);
            }
        }
        if plans_first(options) {
            // It works in the app's mode once the plan is approved ([`Claude::after_plan`]); bypassing
            // permissions then has to be allowed from the start.
            args.extend([OsString::from("--permission-mode"), OsString::from("plan")]);
            if options.permission_mode == Some(PermissionMode::FullAccess) {
                args.push(OsString::from("--allow-dangerously-skip-permissions"));
            }
        } else if let Some(mode) = options.permission_mode {
            args.extend([OsString::from("--permission-mode"), OsString::from(permission_mode(mode))]);
        }
        if options.ticket {
            args.extend([OsString::from("--agents"), OsString::from(ticket_agents().to_string())]);
        }
        // Not in `claude --help`: the Agent SDK's resumeSessionAt, which keeps the
        // conversation up to that message of the agent's and drops what followed.
        if let (Some(_), Some(at)) = (&options.resume, &options.resume_at) {
            args.extend([OsString::from("--resume-session-at"), OsString::from(at)]);
        }
        for dir in &options.extra_dirs {
            args.extend([OsString::from("--add-dir"), dir.clone().into_os_string()]);
        }
        // Claude Code makes .claude/worktrees/<name> on a branch worktree-<name>; a
        // resumed session goes back into its worktree by itself.
        if let (Some(name), None) = (&options.worktree, &options.resume) {
            args.extend([OsString::from("--worktree"), OsString::from(name)]);
        }
        // The session's MCP servers: the app's tools and the user's, as the app keeps them.
        if !options.mcp_servers.is_empty() {
            let config = self.mcp_config.clone().map_or_else(
                || {
                    let plan = ar_agents::mcp::Plan::from_env(&options.mcp_servers);
                    OsString::from(mcp::config(&plan, options.mcp_launcher.as_deref()).to_string())
                },
                PathBuf::into_os_string,
            );
            args.extend([OsString::from("--mcp-config"), config]);
        }
        // Only those: not the ones of Claude Code's own files, its plugins' or the
        // claude.ai account's connectors. The app's list is the only source.
        if options.without_own_mcp {
            args.push(OsString::from("--strict-mcp-config"));
            // Claude in Chrome is Claude Code's own integration, not an MCP server, and
            // `--strict-mcp-config` drops it: ask for it back when Claude Code's setting is on.
            if chrome_default_enabled(self.state_file.clone().or_else(state_file).as_deref()) {
                args.push(OsString::from("--chrome"));
            }
        }
        // The extra folders, such as the thread's scratch pad, are the agent's own to read and write.
        let mut allowed = options.allowed_tools.clone();
        for dir in &options.extra_dirs {
            let dir = dir.display().to_string();
            // Claude Code's rules take an absolute path with a leading `//`.
            let rule = format!("/{}/**", dir.trim_end_matches('/'));
            allowed.extend(["Read", "Edit", "Write"].map(|tool| format!("{tool}({rule})")));
        }
        if !allowed.is_empty() {
            args.extend([OsString::from("--allowedTools"), OsString::from(allowed.join(","))]);
        }
        args
    }

    /// The values the session's MCP configuration names by variable.
    fn env(&self, options: &StartOptions) -> Vec<(String, ar_agents::mcp::Secret)> {
        ar_agents::mcp::Plan::from_env(&options.mcp_servers).env
    }

    fn handshake(&mut self) -> Vec<String> {
        vec![
            control_request(INITIALIZE, &json!({"subtype": "initialize"})),
            control_request(SETTINGS, &json!({"subtype": "get_settings"})),
        ]
    }

    fn user_message(&mut self, text: &str, attachments: &[Attachment]) -> Vec<String> {
        let content = if attachments.is_empty() { json!(text) } else { content_blocks(text, attachments) };
        vec![json!({"type": "user", "message": {"role": "user", "content": content}}).to_string()]
    }

    fn steering(&self) -> Steering {
        // Claude Code queues a message sent during a turn and takes it in at
        // its next point, such as once the running tool calls end; until
        // then it can give it back.
        Steering::NextPoint
    }

    fn steer(&mut self, id: &str, text: &str, attachments: &[Attachment]) -> Option<Vec<String>> {
        self.steers += 1;
        let uuid = message_uuid(id, self.steers);
        self.steered.insert(uuid.clone(), id.to_owned());
        let content = if attachments.is_empty() { json!(text) } else { content_blocks(text, attachments) };
        // Claude Code reports where the message is by its uuid (`command_lifecycle`).
        Some(vec![json!({"type": "user", "message": {"role": "user", "content": content}, "uuid": uuid}).to_string()])
    }

    fn recall(&mut self, id: &str) -> Option<Vec<String>> {
        let uuid = self.steered.iter().find(|(_, steered)| *steered == id)?.0.clone();
        let request = json!({"subtype": "cancel_async_message", "message_uuid": uuid});
        Some(vec![control_request(&format!("{RECALL}{uuid}"), &request)])
    }

    fn answer(&mut self, request: &PermissionRequest, allow: bool) -> Vec<String> {
        // A call through the gateway goes on as Claude Code made it, not as it was shown.
        let input: Value = self
            .through_gateway
            .remove(&request.id)
            .unwrap_or_else(|| serde_json::from_str(&request.input).unwrap_or_else(|_| json!({})));
        let decision = if allow {
            json!({"behavior": "allow", "updatedInput": input})
        } else {
            json!({"behavior": "deny", "message": "The user declined this tool call."})
        };
        vec![control_response(&request.id, &decision)]
    }

    fn answer_prompt(&mut self, request: &PermissionRequest, answer: &PromptAnswer) -> Vec<String> {
        let mut input: Value = serde_json::from_str(&request.input).unwrap_or_else(|_| json!({}));
        let decision = match answer {
            // Claude Code takes the answers in the tool's input, by the question's
            // text: the labels picked, or the user's own words, as its own
            // "Other" answer gives them.
            PromptAnswer::Answers(given) => {
                let questions = match &request.prompt {
                    Some(Prompt::Questions { questions }) => questions.as_slice(),
                    _ => &[],
                };
                let answers: serde_json::Map<String, Value> = questions
                    .iter()
                    .zip(given)
                    .map(|(question, answer)| (question.question.clone(), json!(answer.text())))
                    .collect();
                input["answers"] = Value::Object(answers);
                json!({"behavior": "allow", "updatedInput": input})
            }
            // A session that started by planning works in the app's mode once its plan is approved.
            PromptAnswer::Approve => {
                match self.after_plan.take_if(|_| matches!(request.prompt, Some(Prompt::Plan { .. }))) {
                    Some(mode) => json!({
                        "behavior": "allow",
                        "updatedInput": input,
                        "updatedPermissions": [{"type": "setMode", "mode": permission_mode(mode), "destination": "session"}],
                    }),
                    None => json!({"behavior": "allow", "updatedInput": input}),
                }
            }
            PromptAnswer::KeepPlanning => json!({
                "behavior": "deny",
                "message": "The user wants to keep planning before you start. Ask what to change, or refine the plan."
            }),
        };
        vec![control_response(&request.id, &decision)]
    }

    fn allows(&self, rule: &AllowRule, request: &PermissionRequest) -> bool {
        rule_covers(rule, request)
    }

    fn set_model(&mut self, id: &str) -> Vec<String> {
        vec![control_request(SET_MODEL, &json!({"subtype": "set_model", "model": id}))]
    }

    fn set_effort(&mut self, effort: &str) -> Vec<String> {
        vec![
            control_request(
                SET_EFFORT,
                &json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": effort}}),
            ),
            control_request(SETTINGS, &json!({"subtype": "get_settings"})),
        ]
    }

    fn set_permission_mode(&mut self, mode: PermissionMode) -> Option<Vec<String>> {
        Some(vec![control_request(
            SET_PERMISSION_MODE,
            &json!({"subtype": "set_permission_mode", "mode": permission_mode(mode)}),
        )])
    }

    fn request_context_usage(&mut self) -> Vec<String> {
        // `summary` answers from the last response and local estimates, without counting tokens again.
        vec![control_request(CONTEXT, &json!({"subtype": "get_context_usage", "detail": "summary"}))]
    }

    fn request_mcp_status(&mut self) -> Vec<String> {
        vec![control_request(MCP_STATUS, &json!({"subtype": "mcp_status"}))]
    }

    fn decode(&mut self, line: &str) -> Decoded {
        let Ok(message) = serde_json::from_str::<Message>(line) else {
            tracing::debug!(line, "Claude Code wrote a line the adapter can't read");
            return Decoded::default();
        };
        let mut decoded = Decoded::default();
        match message {
            Message::System(system) => decoded.events.extend(self.decode_system(*system)),
            Message::StreamEvent(stream) => {
                let event = match stream.event {
                    Streamed::ContentBlockStart { content_block: BlockStart::Text } => Some(Event::TextStarted),
                    Streamed::ContentBlockStart { content_block: BlockStart::Thinking } => Some(Event::ThinkingStarted),
                    Streamed::ContentBlockDelta { delta: Delta::TextDelta { text } } => Some(Event::TextDelta(text)),
                    Streamed::ContentBlockDelta { delta: Delta::ThinkingDelta { thinking } } => {
                        Some(Event::ThinkingDelta(thinking))
                    }
                    _ => None,
                };
                decoded.events.extend(under(stream.parent_tool_use_id, event));
            }
            Message::Assistant(turn) => {
                // A turn the plan's limit refused says which limit, and when it resets.
                decoded.events.extend(usage::from_api_error(&turn).map(Event::Usage));
                let parent = turn.parent_tool_use_id;
                let mut events = Vec::new();
                for block in turn.message.blocks() {
                    match block {
                        // Claude Code's plan is a tool; the app shows it as the thread's plan.
                        Block::ToolUse { name, input, .. } if name == "TodoWrite" && parent.is_none() => {
                            events.push(Event::Plan(plan(&input)));
                        }
                        Block::ToolUse { id, name, input } => {
                            if parent.is_none() {
                                self.note_worktree_call(&id, &name);
                            }
                            events.push(Event::ToolCall(tool_call(id, name, &input)));
                        }
                        // The session's own text arrives streamed; a subagent's only whole.
                        Block::Text { text } if parent.is_some() => {
                            events.extend([Event::TextStarted, Event::TextDelta(text)]);
                        }
                        _ => {}
                    }
                }
                // The conversation can go back to just after the session's own messages.
                if parent.is_none()
                    && let Some(id) = turn.uuid
                {
                    events.push(Event::Checkpoint { id });
                }
                decoded.events.extend(under(parent, events));
            }
            Message::User(turn) => {
                let parent = turn.parent_tool_use_id;
                let mut events = Vec::new();
                for block in turn.message.blocks() {
                    if let Block::ToolResult { tool_use_id, content, is_error } = block {
                        let output = result_text(&content);
                        if parent.is_none() {
                            events.extend(self.worktree_move(&tool_use_id, &output, is_error));
                        }
                        events.push(Event::ToolResult { id: tool_use_id, output, is_error });
                    }
                }
                decoded.events.extend(under(parent, events));
            }
            Message::Result(result) => {
                let cost_usd_nanos = result.total_cost_usd.map(|total| {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let total = (total * 1_000_000_000.0).round() as u64;
                    let previous = std::mem::replace(&mut self.reported_cost_usd_nanos, total);
                    total.checked_sub(previous).unwrap_or(total)
                });
                let tokens = result.usage.as_ref().map(wire::TurnUsage::tokens);
                if tokens.is_some() || cost_usd_nanos.is_some() {
                    decoded.events.push(Event::WorkUsage(ar_agents::WorkUsage { tokens, cost_usd_nanos }));
                }
                if !result.model_usage.is_empty() {
                    decoded.events.push(Event::ModelsUsed(result.model_usage.keys().cloned().collect()));
                }
                let error = result.is_error.then(|| match result.result.filter(|text| !text.is_empty()) {
                    Some(text) => text,
                    None => result.subtype.replace('_', " "),
                });
                decoded.events.push(Event::TurnFinished { error });
            }
            Message::CommandLifecycle(lifecycle) => {
                let taken = match lifecycle.state.as_str() {
                    "started" => true,
                    "cancelled" => false,
                    _ => return decoded,
                };
                if let Some(id) = self.steered.remove(&lifecycle.command_uuid) {
                    decoded.events.push(Event::Steered { id, taken });
                }
            }
            Message::ControlResponse(answer) => {
                // Given back, as asked, when Claude Code didn't say so before.
                if let Some(uuid) = answer.response.request_id.strip_prefix(RECALL) {
                    let cancelled: wire::Cancelled = read(answer.response.response.clone());
                    if cancelled.cancelled
                        && let Some(id) = self.steered.remove(uuid)
                    {
                        decoded.events.push(Event::Steered { id, taken: false });
                    }
                    return decoded;
                }
                // How the MCP servers are doing now, as asked.
                if answer.response.request_id == MCP_STATUS {
                    if answer.response.subtype == "success" {
                        self.offers.mcp_status(read(answer.response.response));
                        decoded.events.push(Event::Capabilities(self.offers.capabilities()));
                    }
                    return decoded;
                }
                // The answer to initialize also describes the commands and subagents.
                let initialized = (answer.response.request_id == INITIALIZE && answer.response.subtype == "success")
                    .then(|| read::<wire::Initialized>(answer.response.response.clone()));
                decoded.events.extend(decode_response(answer.response));
                if let Some(initialized) = initialized
                    && !(initialized.commands.is_empty() && initialized.agents.is_empty())
                {
                    self.offers.describe_commands(initialized.commands);
                    self.offers.describe_subagents(initialized.agents);
                    decoded.events.push(Event::Capabilities(self.offers.capabilities()));
                }
            }
            Message::ControlRequest(asked) => match asked.request {
                Request::CanUseTool { tool_name, input, tool_use_id, permission_suggestions } => {
                    // A call through the app's gateway is asked about as the tool it
                    // reaches, and allowed from then on as that tool alone: Claude
                    // Code's own rule would allow every call through the gateway.
                    let (tool_name, input, permission_suggestions) = match through_gateway(&tool_name, &input) {
                        Some((reached, arguments)) => {
                            self.through_gateway.insert(asked.request_id.clone(), input);
                            (reached, arguments, Vec::new())
                        }
                        None => (tool_name, input, permission_suggestions),
                    };
                    decoded.events.push(Event::PermissionRequest(PermissionRequest {
                        id: asked.request_id,
                        tool_call_id: tool_use_id,
                        kind: kind(&tool_name),
                        summary: summary(&tool_name, &input),
                        input: input.to_string(),
                        always: always_rule(&tool_name, &permission_suggestions).map(Box::new),
                        prompt: prompt(&tool_name, &input),
                        tool: tool_name,
                    }));
                }
                // Answer what the app doesn't handle, so the agent doesn't wait forever.
                Request::Other => decoded.replies.push(
                    json!({"type": "control_response", "response": {"subtype": "error", "request_id": asked.request_id, "error": "Not supported"}})
                        .to_string(),
                ),
            },
            Message::RateLimitEvent(event) => {
                decoded.events.push(Event::Usage(usage::from_rate_limit(&event.rate_limit_info)));
            }
            Message::Other => {}
        }
        decoded
    }

    fn interrupt(&mut self) -> Vec<String> {
        vec![control_request(INTERRUPT, &json!({"subtype": "interrupt"}))]
    }
}

impl Claude {
    /// The events of a message about the session.
    fn decode_system(&mut self, system: wire::System) -> Vec<Event> {
        match system.subtype.as_str() {
            "init" => {
                self.offers.init(&system);
                let mode = system.permission_mode.as_deref().and_then(mode_named);
                let mut events = vec![
                    Event::Started {
                        id: system.session_id,
                        model: system.model,
                        folder: system.cwd.map(PathBuf::from),
                    },
                    Event::Capabilities(self.offers.capabilities()),
                ];
                events.extend(mode.map(Event::PermissionMode));
                events
            }
            // The mode changed, as asked or by the agent itself (leaving plan mode).
            "status" => {
                system.permission_mode.as_deref().and_then(mode_named).map(Event::PermissionMode).into_iter().collect()
            }
            "commands_changed" => {
                self.offers.describe_commands(system.commands);
                vec![Event::Capabilities(self.offers.capabilities())]
            }
            "compact_boundary" => {
                let metadata = system.compact_metadata;
                vec![Event::Compacted(Compaction {
                    manual: metadata.as_ref().is_some_and(|metadata| metadata.trigger == "manual"),
                    tokens_before: metadata.as_ref().and_then(|metadata| metadata.pre_tokens),
                    tokens_after: metadata.and_then(|metadata| metadata.post_tokens),
                })]
            }
            "task_started" | "task_progress" | "task_updated" | "task_notification" => {
                let background = self.follow_task(&system);
                let Some(tool_call_id) = system.tool_use_id.filter(|_| system.subtype != "task_updated") else {
                    return background.into_iter().collect();
                };
                let description = system.description.unwrap_or_default();
                vec![match system.subtype.as_str() {
                    "task_started" => {
                        Event::SubagentStarted { tool_call_id, subagent: system.subagent_type, description }
                    }
                    "task_progress" => Event::SubagentProgress { tool_call_id, description },
                    _ => {
                        let status = system.status.unwrap_or_default();
                        let error = (status != "completed").then(|| system.summary.unwrap_or(status));
                        Event::SubagentFinished { tool_call_id, error }
                    }
                }]
                .into_iter()
                .chain(background)
                .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Follows the work the agent started through a message about it: what
    /// is still running when its turn ends goes on in the background. Returns
    /// how much is running when that changed.
    fn follow_task(&mut self, system: &wire::System) -> Option<Event> {
        let id = system.task_id.clone()?;
        let ended = match system.subtype.as_str() {
            "task_started" => false,
            "task_notification" => true,
            "task_updated" => system
                .patch
                .as_ref()
                .and_then(|patch| patch.status.as_deref())
                .is_some_and(|status| !matches!(status, "pending" | "running")),
            _ => return None,
        };
        let changed = if ended { self.running.remove(&id) } else { self.running.insert(id) };
        changed.then_some(Event::BackgroundWork { running: self.running.len() })
    }

    /// Remembers a call of a worktree tool, to follow the agent once it's done.
    fn note_worktree_call(&mut self, id: &str, name: &str) {
        let enters = match name {
            "EnterWorktree" => true,
            "ExitWorktree" => false,
            _ => return,
        };
        self.worktree_calls.insert(id.to_owned(), enters);
    }

    /// Where the agent moved, when `id` is a worktree tool's successful call.
    fn worktree_move(&mut self, id: &str, output: &str, is_error: bool) -> Option<Event> {
        let enters = self.worktree_calls.remove(id)?;
        if is_error {
            return None;
        }
        if enters {
            worktree_path(output).map(|folder| Event::WorkspaceChanged { folder: Some(folder) })
        } else {
            Some(Event::WorkspaceChanged { folder: None })
        }
    }
}

/// The rule for "Always allow" on a request for `tool`: the first rule
/// Claude Code suggests adding, or else the whole tool, except a shell, which
/// is only ever allowed for a command.
fn always_rule(tool: &str, suggestions: &[wire::Suggestion]) -> Option<AllowRule> {
    let suggested = suggestions
        .iter()
        .filter(|suggestion| suggestion.kind == "addRules" && suggestion.behavior == "allow")
        .flat_map(|suggestion| &suggestion.rules)
        .find(|rule| rule.tool_name == tool);
    match suggested {
        Some(rule) => Some(AllowRule {
            tool: rule.tool_name.clone(),
            content: rule.rule_content.clone().filter(|content| !content.is_empty()),
        }),
        None if kind(tool) == ToolKind::Run => None,
        None => Some(AllowRule { tool: tool.to_owned(), content: None }),
    }
}

/// Whether `rule`, in Claude Code's rule language, covers `request`: a
/// command prefix for Bash (`git status *` or `git status:*`), a file or
/// folder (`/src/**`) for file tools, a domain (`domain:docs.rs`) for
/// `WebFetch`.
fn rule_covers(rule: &AllowRule, request: &PermissionRequest) -> bool {
    if rule.tool != request.tool {
        return false;
    }
    let Some(content) = &rule.content else { return true };
    let input: Value = serde_json::from_str(&request.input).unwrap_or_default();
    let field = |name: &str| input.get(name).and_then(Value::as_str).unwrap_or_default().to_owned();
    if request.tool == "Bash" {
        let command = field("command");
        let command = command.trim();
        return match content.strip_suffix(" *").or_else(|| content.strip_suffix(":*")) {
            Some(prefix) => {
                command == prefix
                    || command.strip_prefix(prefix).is_some_and(|rest| rest.starts_with(char::is_whitespace))
            }
            None => command == content,
        };
    }
    if let Some(domain) = content.strip_prefix("domain:") {
        let url = field("url");
        let host = url.split("://").nth(1).unwrap_or(&url).split(['/', ':', '?']).next().unwrap_or_default();
        return host == domain || host.ends_with(&format!(".{domain}"));
    }
    let path = ["file_path", "notebook_path", "path"].into_iter().map(field).find(|path| !path.is_empty());
    let Some(path) = path else { return false };
    // Claude Code's absolute paths start with `//`.
    let pattern = content.strip_prefix('/').filter(|rest| rest.starts_with('/')).unwrap_or(content);
    match pattern.strip_suffix("/**") {
        Some(folder) => path.starts_with(&format!("{folder}/")),
        None => path == pattern,
    }
}

/// `events` as the app sees them: under the subagent's tool call when
/// `parent` is one.
fn under(parent: Option<String>, events: impl IntoIterator<Item = Event>) -> Vec<Event> {
    match parent {
        None => events.into_iter().collect(),
        Some(parent) => events
            .into_iter()
            .map(|event| Event::Subagent { tool_call_id: parent.clone(), event: Box::new(event) })
            .collect(),
    }
}

/// What a session offers, put together from what Claude Code says in `init`
/// (names only, and the MCP servers) and in its lists of commands and
/// subagents (described).
#[derive(Debug, Default)]
struct Offers {
    command_names: Vec<String>,
    skills: Vec<String>,
    subagent_names: Vec<String>,
    tools: Vec<String>,
    mcp_servers: Vec<wire::McpServer>,
    commands: Vec<wire::Command>,
    subagents: Vec<wire::Agent>,
}

impl Offers {
    fn init(&mut self, system: &wire::System) {
        self.command_names.clone_from(&system.slash_commands);
        self.skills.clone_from(&system.skills);
        self.subagent_names.clone_from(&system.agents);
        self.tools.clone_from(&system.tools);
        self.mcp_servers = system
            .mcp_servers
            .iter()
            .map(|server| wire::McpServer {
                name: server.name.clone(),
                status: server.status.clone(),
                source: server.source.clone(),
                error: server.error.clone(),
            })
            .collect();
    }

    /// Takes how the MCP servers are doing now, and their tools, from the answer to `mcp_status`.
    fn mcp_status(&mut self, status: wire::McpStatus) {
        self.tools.retain(|tool| !tool.starts_with("mcp__"));
        self.mcp_servers.clear();
        for server in status.mcp_servers {
            let prefix = format!("mcp__{}__", mcp_tool_server(&server.name));
            self.tools.extend(server.tools.iter().map(|tool| format!("{prefix}{}", tool.name)));
            self.mcp_servers.push(wire::McpServer {
                name: server.name,
                status: server.status,
                source: server.source,
                error: server.error,
            });
        }
    }

    fn describe_commands(&mut self, commands: Vec<wire::Command>) {
        if !commands.is_empty() {
            self.commands = commands;
        }
    }

    fn describe_subagents(&mut self, subagents: Vec<wire::Agent>) {
        if !subagents.is_empty() {
            self.subagents = subagents;
        }
    }

    fn capabilities(&self) -> Capabilities {
        let is_skill = |name: &str| self.skills.iter().any(|skill| skill == name);
        let mut commands: Vec<SlashCommand> = self
            .commands
            .iter()
            .map(|command| {
                let (description, source) = described_source(&command.name, &command.description, command.builtin);
                SlashCommand {
                    name: command.name.clone(),
                    description,
                    argument_hint: command.argument_hint.clone().filter(|hint| !hint.is_empty()),
                    skill: is_skill(&command.name),
                    source,
                }
            })
            .collect();
        // Those init names that no list described.
        for name in self.command_names.iter().chain(&self.skills) {
            if !commands.iter().any(|command| &command.name == name) {
                commands.push(SlashCommand {
                    name: name.clone(),
                    description: String::new(),
                    argument_hint: None,
                    skill: is_skill(name),
                    source: described_source(name, "", false).1,
                });
            }
        }
        let mut subagents: Vec<Subagent> = self
            .subagents
            .iter()
            .map(|agent| {
                let (description, source) = described_source(&agent.name, &agent.description, false);
                Subagent { name: agent.name.clone(), description, source }
            })
            .collect();
        for name in &self.subagent_names {
            if !subagents.iter().any(|agent| &agent.name == name) {
                subagents.push(Subagent {
                    name: name.clone(),
                    description: String::new(),
                    source: described_source(name, "", false).1,
                });
            }
        }
        let mcp_servers = self
            .mcp_servers
            .iter()
            .map(|server| {
                let prefix = format!("mcp__{}__", mcp_tool_server(&server.name));
                McpServer {
                    name: server.name.clone(),
                    status: match server.status.as_str() {
                        "connected" => McpStatus::Connected,
                        "needs-auth" => McpStatus::NeedsSignIn,
                        "failed" => McpStatus::Failed,
                        "disabled" => McpStatus::Disabled,
                        _ => McpStatus::Pending,
                    },
                    source: match server.source.as_str() {
                        "project" | "local" => Source::Project,
                        "user" => Source::User,
                        "plugin" => Source::Plugin,
                        "claudeai" => Source::Account,
                        _ => Source::Unknown,
                    },
                    tools: self.tools.iter().filter_map(|tool| tool.strip_prefix(&prefix)).map(str::to_owned).collect(),
                    error: server.error.clone().filter(|error| !error.is_empty()),
                }
            })
            .collect();
        Capabilities { commands, subagents, mcp_servers }
    }
}

/// A command's or subagent's description without the source Claude Code
/// adds to it (`… (project)`), and that source.
fn described_source(name: &str, description: &str, builtin: bool) -> (String, Source) {
    if builtin {
        return (description.to_owned(), Source::Builtin);
    }
    for (suffix, source) in [(" (project)", Source::Project), (" (user)", Source::User)] {
        if let Some(description) = description.strip_suffix(suffix) {
            return (description.to_owned(), source);
        }
    }
    let source = if name.contains(':') { Source::Plugin } else { Source::Unknown };
    (description.to_owned(), source)
}

/// Where Claude Code makes its worktrees, as a git exclude pattern.
const WORKTREES_PATTERN: &str = ".claude/worktrees/";

/// Adds Claude Code's worktree folder to the local excludes of the repository
/// at `cwd` (`.git/info/exclude`, never committed), if it isn't there yet.
fn exclude_worktrees(cwd: &Path) -> std::io::Result<()> {
    let output = std::process::Command::new("git")
        .args(["--no-optional-locks", "rev-parse", "--git-common-dir"])
        .current_dir(cwd)
        .output()?;
    if !output.status.success() {
        // Not a repository: Claude Code makes no worktree there either.
        return Ok(());
    }
    let git_dir = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    add_exclude(&cwd.join(git_dir).join("info/exclude"), WORKTREES_PATTERN)
}

/// Adds the line `pattern` to the exclude file `path`, unless it has it.
fn add_exclude(path: &Path, pattern: &str) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let has = |line: &str| line.trim().trim_start_matches('/') == pattern;
    if text.lines().any(has) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let separator = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    std::fs::write(path, format!("{text}{separator}{pattern}\n"))
}

/// The folders Claude Code was used in, with when it was last used there
/// (Unix seconds, 0 when unknown): those it keeps settings for in
/// `~/.claude.json`, and those of the sessions in `~/.claude/projects`.
pub fn used_folders(home: &Path) -> Vec<(PathBuf, u64)> {
    let mut folders: HashMap<PathBuf, u64> = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(home.join(".claude.json"))
        && let Ok(config) = serde_json::from_str::<Value>(&text)
        && let Some(repos) = config["projects"].as_object()
    {
        for path in repos.keys() {
            folders.entry(PathBuf::from(path)).or_default();
        }
    }
    let sessions = std::fs::read_dir(home.join(".claude/projects")).into_iter().flatten().flatten();
    for file in sessions.flat_map(|dir| std::fs::read_dir(dir.path()).into_iter().flatten().flatten()) {
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Some(cwd) = session_folder(&path) else { continue };
        let modified = file
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_secs());
        let last = folders.entry(cwd).or_default();
        *last = (*last).max(modified);
    }
    folders.into_iter().collect()
}

/// The folder a session ran in: the `cwd` of one of its first entries.
fn session_folder(path: &Path) -> Option<PathBuf> {
    let file = std::fs::File::open(path).ok()?;
    BufReader::new(file).lines().take(20).map_while(Result::ok).find_map(|line| {
        let entry = serde_json::from_str::<Value>(&line).ok()?;
        entry.get("cwd").and_then(Value::as_str).map(PathBuf::from)
    })
}

/// The message as content blocks: the text, naming the attached files for the
/// agent to read, then the images.
fn content_blocks(text: &str, attachments: &[Attachment]) -> Value {
    let mut text = text.to_owned();
    let paths: Vec<_> = attachments
        .iter()
        .filter_map(|attachment| match attachment {
            Attachment::Path(path) => Some(format!("- {}", path.display())),
            Attachment::Image(_) => None,
        })
        .collect();
    if !paths.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("Attached files:\n");
        text.push_str(&paths.join("\n"));
    }
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for attachment in attachments {
        if let Attachment::Image(image) = attachment {
            let data = base64::engine::general_purpose::STANDARD.encode(&image.data);
            blocks.push(
                json!({"type": "image", "source": {"type": "base64", "media_type": image.media_type, "data": data}}),
            );
        }
    }
    Value::Array(blocks)
}

/// The folder a worktree tool's result names: the first absolute path in it
/// that is a folder.
fn worktree_path(output: &str) -> Option<PathBuf> {
    output
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']'))
        .map(|word| word.trim_end_matches(['.', ',', ':', ';']))
        .filter(|word| Path::new(word).is_absolute())
        .map(PathBuf::from)
        .find(|path| path.is_dir())
}

/// The ids of the requests the app sends, which their answers carry.
const INITIALIZE: &str = "initialize";
const SETTINGS: &str = "settings";
const SET_MODEL: &str = "set-model";
const SET_EFFORT: &str = "set-effort";
/// Answered with the mode, then a `status` message that reports it.
const SET_PERMISSION_MODE: &str = "set-permission-mode";
const CONTEXT: &str = "context";
const MCP_STATUS: &str = "mcp-status";
const INTERRUPT: &str = "interrupt";
/// Asking back a message sent into the turn, followed by its uuid.
const RECALL: &str = "recall-";

/// A uuid for the app's message `id`, sent into a turn for the `count`th
/// time: one of its own each time, as Claude Code keeps it with the message.
fn message_uuid(id: &str, count: u64) -> String {
    let hash = |seed: u64| {
        id.bytes()
            .chain(count.to_le_bytes())
            .fold(seed, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
    };
    let (high, low) = (hash(0xcbf2_9ce4_8422_2325), hash(0x8422_2325_cbf2_9ce4));
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        high >> 32,
        (high >> 16) & 0xffff,
        high & 0xfff,
        0x8000 | ((low >> 48) & 0x3fff),
        low & 0xffff_ffff_ffff
    )
}

fn control_request(id: &str, request: &Value) -> String {
    json!({"type": "control_request", "request_id": id, "request": request}).to_string()
}

/// An answer's body as `T`, or `T`'s default if it doesn't fit.
fn read<T: serde::de::DeserializeOwned + Default>(body: Value) -> T {
    serde_json::from_value(body).unwrap_or_default()
}

/// The events in the answer to one of the app's requests.
/// Claude Code names an MCP tool `mcp__<server>__<tool>`, with the server's name made safe.
fn mcp_tool_server(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect()
}

fn decode_response(response: wire::Response) -> Option<Event> {
    if response.subtype != "success" {
        return None;
    }
    let named = |text: Option<String>| text.filter(|text| !text.is_empty());
    match response.request_id.as_str() {
        INITIALIZE => {
            let initialized: wire::Initialized = read(response.response);
            Some(Event::Models(
                initialized
                    .models
                    .into_iter()
                    .filter(|model| model.value != "default")
                    .map(|model| ModelOption {
                        name: named(model.display_name).unwrap_or_else(|| model.value.clone()),
                        model: named(model.resolved_model),
                        efforts: model.supported_effort_levels,
                        id: model.value,
                    })
                    .collect(),
            ))
        }
        SETTINGS => {
            let settings: wire::Settings = read(response.response);
            Some(Event::Settings { model: named(settings.applied.model), effort: named(settings.applied.effort) })
        }
        SET_MODEL => {
            let set: wire::ModelSet = read(response.response);
            Some(Event::Settings { model: named(set.model), effort: None })
        }
        usage::USAGE => usage::from_get_usage(read(response.response)).map(Event::Usage),
        CONTEXT => {
            let context: wire::Context = read(response.response);
            Some(Event::ContextUsage(ContextUsage {
                used: context.total_tokens,
                max: context.max_tokens,
                categories: context
                    .categories
                    .into_iter()
                    .map(|category| ContextCategory {
                        kind: match category.kind.as_str() {
                            "free" => ContextKind::Free,
                            "buffer" => ContextKind::Buffer,
                            "deferred" => ContextKind::Deferred,
                            _ => ContextKind::Used,
                        },
                        name: category.name,
                        tokens: category.tokens,
                    })
                    .collect(),
            }))
        }
        _ => None,
    }
}

fn control_response(id: &str, response: &Value) -> String {
    json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": response}})
        .to_string()
}

/// A tool result's text: a string, or the text of its blocks.
fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

/// One line saying what a tool call does, from the input that matters most for the tool.
/// The plan in a `TodoWrite` call: `{"todos": [{"content", "status"}]}`.
fn plan(input: &Value) -> Vec<PlanStep> {
    let todos = input.get("todos").and_then(Value::as_array).map_or_default(Vec::as_slice);
    todos
        .iter()
        .filter_map(|todo| {
            let text = todo.get("content").and_then(Value::as_str)?.to_owned();
            let status = match todo.get("status").and_then(Value::as_str) {
                Some("in_progress") => StepStatus::InProgress,
                Some("completed") => StepStatus::Done,
                _ => StepStatus::Pending,
            };
            Some(PlanStep { text, status })
        })
        .collect()
}

/// The tool a call of `name` with `input` reaches when it goes through the
/// app's gateway (`ar_agents::mcp::proxied`), under the name Claude Code
/// would give it had it the server itself, and what it's called with.
fn through_gateway(name: &str, input: &Value) -> Option<(String, Value)> {
    let (server, tool) = name.strip_prefix("mcp__")?.split_once("__")?;
    let reached = ar_agents::mcp::proxied(server, tool, input)?;
    Some((format!("mcp__{}__{}", mcp_tool_server(&reached.server), reached.tool), reached.arguments))
}

/// What Claude Code's tool `name` does.
/// A call of the tool `name`: an MCP server's tool (`mcp__<server>__<tool>`)
/// shows its own name, with the server's beside it.
fn tool_call(id: String, name: String, input: &Value) -> ToolCall {
    // A call through the app's gateway is the call of the tool it reaches.
    if let Some((name, arguments)) = through_gateway(&name, input) {
        return tool_call(id, name, &arguments);
    }
    let (label, server) = match name.strip_prefix("mcp__").and_then(|rest| rest.split_once("__")) {
        Some((server, tool)) => (tool.to_owned(), Some(server.to_owned())),
        None => (name.clone(), None),
    };
    ToolCall { kind: kind(&name), summary: summary(&name, input), input: input.to_string(), id, name, label, server }
}

/// The changes Claude Code's `Edit`, `MultiEdit` and `Write` make.
fn edits(name: &str, input: &str) -> Vec<FileEdit> {
    let input: Value = serde_json::from_str(input).unwrap_or_default();
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    let path = PathBuf::from(text(&input, "file_path"));
    if path.as_os_str().is_empty() {
        return Vec::new();
    }
    let change =
        |value: &Value| FileEdit { path: path.clone(), old: text(value, "old_string"), new: text(value, "new_string") };
    match name {
        "Edit" => vec![change(&input)],
        "MultiEdit" => {
            input.get("edits").and_then(Value::as_array).map_or_default(|edits| edits.iter().map(change).collect())
        }
        "Write" => vec![FileEdit { path: path.clone(), old: String::new(), new: text(&input, "content") }],
        _ => Vec::new(),
    }
}

fn kind(name: &str) -> ToolKind {
    match name {
        "Read" | "WebFetch" => ToolKind::Read,
        "Grep" | "Glob" | "WebSearch" | "ToolSearch" => ToolKind::Search,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ToolKind::Edit,
        "Bash" | "BashOutput" | "KillShell" => ToolKind::Run,
        "Task" | "Agent" => ToolKind::Delegate,
        "Skill" => ToolKind::Skill,
        _ => ToolKind::Other,
    }
}

/// What the agent asks the user, when `tool` is one of Claude Code's ways of asking.
fn prompt(tool: &str, input: &Value) -> Option<Prompt> {
    match tool {
        "AskUserQuestion" => {
            let questions: Vec<wire::AskedQuestion> = serde_json::from_value(input["questions"].clone()).ok()?;
            Some(Prompt::Questions {
                questions: questions
                    .into_iter()
                    .map(|asked| Question {
                        question: asked.question,
                        header: asked.header,
                        multiple: asked.multi_select,
                        options: asked
                            .options
                            .into_iter()
                            .map(|option| Choice { label: option.label, description: option.description })
                            .collect(),
                    })
                    .collect(),
            })
        }
        "ExitPlanMode" => Some(Prompt::Plan { plan: input["plan"].as_str()?.to_owned() }),
        _ => None,
    }
}

fn summary(tool: &str, input: &Value) -> String {
    if tool == "AskUserQuestion" {
        let first = input["questions"][0]["question"].as_str();
        return first.map_or_else(String::new, str::to_owned);
    }
    if tool == "ExitPlanMode" {
        return "The plan".to_owned();
    }
    let key = match tool {
        "Bash" => "command",
        "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => "file_path",
        "Grep" | "Glob" => "pattern",
        "WebFetch" => "url",
        "WebSearch" => "query",
        "Task" | "Agent" => "description",
        "Skill" => "skill",
        _ => "",
    };
    let text = input.get(key).and_then(Value::as_str).map_or_else(|| compact(input), str::to_owned);
    let line = text.lines().next().unwrap_or_default();
    if line.chars().count() > 200 || text.lines().nth(1).is_some() {
        format!("{}…", line.chars().take(200).collect::<String>())
    } else {
        line.to_owned()
    }
}

fn compact(input: &Value) -> String {
    match input {
        Value::Object(map) if map.is_empty() => String::new(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(line: &Value) -> Decoded {
        Claude::default().decode(&line.to_string())
    }

    /// A stand-in for the CLI that answers `auth status` with `status`.
    #[cfg(unix)]
    fn fake_cli(dir: &Path, status: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("claude");
        std::fs::write(&path, format!("#!/bin/sh\ncat <<'END'\n{status}\nEND\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn checks_the_version_and_the_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let agent = |path: PathBuf, version: &str| DetectedAgent {
            kind: AgentKind::Claude,
            path,
            version: Some(version.into()),
        };
        let signed_in = fake_cli(dir.path(), r#"{"loggedIn": true, "authMethod": "claude.ai"}"#);
        assert_eq!(ClaudeAdapter.check(&agent(signed_in.clone(), "2.1.332 (Claude Code)")), Readiness::Ready);
        assert!(matches!(
            ClaudeAdapter.check(&agent(signed_in.clone(), "2.0.9 (Claude Code)")),
            Readiness::Unsupported { minimum, .. } if minimum == "2.1.0"
        ));
        assert!(matches!(ClaudeAdapter.check(&agent(signed_in, "unknown")), Readiness::Unknown(_)));
        let signed_out = fake_cli(dir.path(), r#"{"loggedIn": false}"#);
        assert!(matches!(ClaudeAdapter.check(&agent(signed_out, "2.1.332")), Readiness::SignedOut { .. }));
    }

    #[test]
    fn its_todo_list_is_the_threads_plan() {
        let line = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t1", "name": "TodoWrite", "input": {"todos": [
            {"content": "Read the code", "status": "completed", "activeForm": "Reading the code"},
            {"content": "Fix the bug", "status": "in_progress", "activeForm": "Fixing the bug"},
            {"content": "Run the tests", "status": "pending", "activeForm": "Running the tests"}
        ]}}]}});
        let decoded = Claude::default().decode(&line.to_string());
        let step = |text: &str, status| PlanStep { text: text.into(), status };
        assert_eq!(
            decoded.events,
            [Event::Plan(vec![
                step("Read the code", StepStatus::Done),
                step("Fix the bug", StepStatus::InProgress),
                step("Run the tests", StepStatus::Pending),
            ])]
        );
    }

    #[test]
    fn says_what_to_do_about_known_errors() {
        assert!(
            ClaudeAdapter.hint("Invalid API key · Please run /login").is_some_and(|h| h.contains("claude auth login"))
        );
        assert!(
            ClaudeAdapter.hint("There's an issue with the selected model").is_some_and(|h| h.contains("model menu"))
        );
        assert_eq!(ClaudeAdapter.hint("Something else went wrong"), None);
    }

    /// The lines Claude Code 2.1.335 writes about a message sent with a uuid.
    fn lifecycle(uuid: &str, state: &str) -> String {
        json!({"type": "command_lifecycle", "command_uuid": uuid, "state": state, "uuid": "u", "session_id": "s"})
            .to_string()
    }

    #[test]
    fn a_message_sent_into_the_turn_is_followed_by_its_uuid() {
        let mut claude = Claude::default();
        assert_eq!(claude.steering(), Steering::NextPoint);
        let sent: Value = serde_json::from_str(&claude.steer("m1", "Also this", &[]).unwrap()[0]).unwrap();
        assert_eq!(sent["message"]["content"], "Also this");
        let uuid = sent["uuid"].as_str().unwrap().to_owned();
        assert_eq!(uuid.len(), 36);
        assert_eq!(&uuid[14..15], "4");
        assert_eq!(claude.decode(&lifecycle(&uuid, "queued")).events, []);
        assert_eq!(
            claude.decode(&lifecycle(&uuid, "started")).events,
            [Event::Steered { id: "m1".into(), taken: true }]
        );
        // Reported once; then it's Claude Code's own.
        assert_eq!(claude.decode(&lifecycle(&uuid, "completed")).events, []);
        assert_eq!(claude.recall("m1"), None);
        // Sent again, such as joined with a later message: a uuid of its own.
        let again: Value = serde_json::from_str(&claude.steer("m1", "Also this", &[]).unwrap()[0]).unwrap();
        assert_ne!(again["uuid"], uuid.as_str());
    }

    #[test]
    fn a_message_sent_into_the_turn_can_be_asked_back() {
        let mut claude = Claude::default();
        let sent: Value = serde_json::from_str(&claude.steer("m1", "Also this", &[]).unwrap()[0]).unwrap();
        let uuid = sent["uuid"].as_str().unwrap().to_owned();
        let asked: Value = serde_json::from_str(&claude.recall("m1").unwrap()[0]).unwrap();
        assert_eq!(asked["request"], json!({"subtype": "cancel_async_message", "message_uuid": uuid}));
        let request_id = asked["request_id"].as_str().unwrap();
        assert_eq!(
            claude.decode(&lifecycle(&uuid, "cancelled")).events,
            [Event::Steered { id: "m1".into(), taken: false }]
        );
        let answer = json!({"type": "control_response", "response": {"subtype": "success", "request_id": request_id,
            "response": {"cancelled": true, "message_uuid": uuid}}});
        assert_eq!(claude.decode(&answer.to_string()).events, []);
        // Without the lifecycle line, the answer says it.
        let sent: Value = serde_json::from_str(&claude.steer("m2", "And that", &[]).unwrap()[0]).unwrap();
        let asked: Value = serde_json::from_str(&claude.recall("m2").unwrap()[0]).unwrap();
        let answer = json!({"type": "control_response", "response": {"subtype": "success", "request_id": asked["request_id"],
            "response": {"cancelled": true, "message_uuid": sent["uuid"]}}});
        assert_eq!(claude.decode(&answer.to_string()).events, [Event::Steered { id: "m2".into(), taken: false }]);
    }

    #[test]
    fn asks_to_stop_the_turn() {
        let line: Value = serde_json::from_str(&Claude::default().interrupt()[0]).unwrap();
        assert_eq!(line["request"]["subtype"], "interrupt");
    }

    #[test]
    fn says_how_the_mcp_servers_are_doing_when_asked() {
        let mut claude = Claude::default();
        let asked: Value = serde_json::from_str(&claude.request_mcp_status()[0]).unwrap();
        assert_eq!(asked["request"]["subtype"], "mcp_status");
        // As Claude Code 2.1.335 answers.
        let answer = json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": asked["request_id"],
        "response": {"mcpServers": [
            {"name": "docs", "status": "connected", "transport": "stdio", "scope": "dynamic",
             "source": "dynamic", "tools": [{"name": "search"}, {"name": "read"}]},
            {"name": "issues", "status": "needs-auth", "transport": "http", "source": "dynamic"},
            {"name": "files", "status": "pending", "source": "dynamic"},
            {"name": "broken", "status": "failed", "source": "dynamic", "error": "Connection refused"},
        ]}}});
        let [Event::Capabilities(offered)] = &claude.decode(&answer.to_string()).events[..] else {
            panic!("expected what it offers")
        };
        let servers: Vec<_> = offered
            .mcp_servers
            .iter()
            .map(|server| (server.name.as_str(), server.status, server.tools.len()))
            .collect();
        assert_eq!(
            servers,
            [
                ("docs", McpStatus::Connected, 2),
                ("issues", McpStatus::NeedsSignIn, 0),
                ("files", McpStatus::Pending, 0),
                ("broken", McpStatus::Failed, 0)
            ]
        );
        // Why one failed, as it says.
        assert_eq!(offered.mcp_servers[3].error.as_deref(), Some("Connection refused"));
        assert_eq!(offered.mcp_servers[0].error, None);
        // A CLI that doesn't know the request says nothing.
        let unknown = json!({"type": "control_response", "response": {
            "subtype": "error", "request_id": asked["request_id"], "error": "Unsupported control request subtype"}});
        assert_eq!(claude.decode(&unknown.to_string()).events, []);
    }

    #[test]
    fn follows_the_agent_into_a_worktree_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let mut claude = Claude::default();
        let call = |id: &str, name: &str| {
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": {}}]}})
                .to_string()
        };
        let result = |id: &str, text: &str| {
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": text}]}})
                .to_string()
        };
        claude.decode(&call("w1", "EnterWorktree"));
        let entered = claude.decode(&result("w1", &format!("Created worktree at {} on branch fix.", folder.display())));
        assert_eq!(entered.events[0], Event::WorkspaceChanged { folder: Some(folder.clone()) });
        claude.decode(&call("w2", "ExitWorktree"));
        let left = claude.decode(&result("w2", "Back in the original directory"));
        assert_eq!(left.events[0], Event::WorkspaceChanged { folder: None });
        // Other tools' results don't move the workspace.
        claude.decode(&call("b1", "Bash"));
        let other = claude.decode(&result("b1", &folder.display().to_string()));
        assert!(matches!(other.events.as_slice(), [Event::ToolResult { .. }]));
    }

    #[test]
    fn a_session_gets_only_the_apps_servers() {
        let given = |name: &str| ar_agents::mcp::Server {
            name: name.into(),
            transport: ar_agents::mcp::Transport::Stdio {
                command: "x".into(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: None,
            },
            trusted: false,
        };
        let options = StartOptions {
            mcp_servers: vec![given("agent-hub"), given("notes")],
            without_own_mcp: true,
            ..StartOptions::default()
        };
        let args = Claude::default().args(&options);
        let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        // The app's configuration, and nothing else: not Claude Code's files, nor the account's connectors.
        assert!(args.contains(&"--strict-mcp-config"));
        let config: Value =
            serde_json::from_str(args[args.iter().position(|a| *a == "--mcp-config").unwrap() + 1]).unwrap();
        let names: Vec<&String> = config["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["agent-hub", "notes"]);
        // Claude Code's own settings are left alone.
        assert!(!args.contains(&"--settings"));
        // A session that isn't the app's (a probe, say) loads what Claude Code would.
        let args = Claude::default().args(&StartOptions::default());
        assert!(!args.iter().any(|arg| arg == "--strict-mcp-config" || arg == "--mcp-config"));
    }

    #[test]
    fn a_session_keeps_claude_in_chrome_when_claude_codes_setting_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        let options = StartOptions { without_own_mcp: true, ..StartOptions::default() };
        let has_chrome = |claude: &Claude| claude.args(&options).iter().any(|arg| arg == "--chrome");
        let claude = Claude { state_file: Some(file.clone()), ..Claude::default() };
        // No file, or the setting off or absent: nothing is passed.
        assert!(!has_chrome(&claude));
        std::fs::write(&file, r#"{"claudeInChromeDefaultEnabled": false}"#).unwrap();
        assert!(!has_chrome(&claude));
        std::fs::write(&file, "{}").unwrap();
        assert!(!has_chrome(&claude));
        // On: passed with `--strict-mcp-config`, and the file is left as it was.
        std::fs::write(&file, r#"{"claudeInChromeDefaultEnabled": true}"#).unwrap();
        assert!(has_chrome(&claude));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), r#"{"claudeInChromeDefaultEnabled": true}"#);
        // A session that doesn't restrict MCP (a probe) doesn't get it.
        assert!(!claude.args(&StartOptions::default()).iter().any(|arg| arg == "--chrome"));
    }

    #[test]
    fn resumes_with_the_model_and_effort() {
        let options = StartOptions {
            resume: Some("abc".into()),
            model: Some("opus".into()),
            effort: None,
            mcp_servers: vec![ar_agents::mcp::Server {
                name: "tools".into(),
                transport: ar_agents::mcp::Transport::Stdio {
                    command: "x".into(),
                    args: Vec::new(),
                    env: vec![("TOKEN".into(), ar_agents::mcp::Secret::new("t-secret"))],
                    cwd: None,
                },
                trusted: true,
            }],
            without_own_mcp: true,
            mcp_launcher: None,
            runtime_dir: None,
            allowed_tools: vec!["mcp__tools__a".into(), "mcp__tools__b".into()],
            system_prompt: Some("You're in Agent Hub.".into()),
            extra_dirs: vec![PathBuf::from("/scratch/t1")],
            worktree: None,
            resume_at: Some("m1".into()),
            permission_mode: Some(PermissionMode::FullAccess),
            ticket: false,
            plan_first: false,
        };
        let args = Claude::default().args(&options);
        // The secret is the process's, never an argument.
        assert!(!args.iter().any(|arg| arg.to_string_lossy().contains("t-secret")));
        let env = Claude::default().env(&options);
        assert_eq!((env[0].0.as_str(), env[0].1.expose()), ("AGENT_HUB_MCP_SECRET_0", "t-secret"));
        let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        assert!(!args.contains(&"--settings"));
        assert!(args.windows(2).any(|pair| pair == ["--permission-mode", "bypassPermissions"]));
        assert!(args.windows(2).any(|pair| pair == ["--resume", "abc"]));
        assert!(args.windows(2).any(|pair| pair == ["--resume-session-at", "m1"]));
        assert!(args.windows(2).any(|pair| pair == ["--model", "opus"]));
        assert!(!args.contains(&"--effort"));
        let config: Value =
            serde_json::from_str(args[args.iter().position(|a| *a == "--mcp-config").unwrap() + 1]).unwrap();
        assert_eq!(config["mcpServers"]["tools"]["command"], "x");
        assert_eq!(config["mcpServers"]["tools"]["env"]["TOKEN"], "${AGENT_HUB_MCP_SECRET_0}");
        // Written to a file of the session's, the file is what's passed.
        let filed = Claude { mcp_config: Some(PathBuf::from("/run/mcp/claude-1.json")), ..Claude::default() };
        let args = filed.args(&options);
        assert!(args.windows(2).any(|pair| pair == ["--mcp-config", "/run/mcp/claude-1.json"]));
        assert!(args.windows(2).any(|pair| pair
            == [
                "--allowedTools",
                "mcp__tools__a,mcp__tools__b,Read(//scratch/t1/**),Edit(//scratch/t1/**),Write(//scratch/t1/**)"
            ]));
        assert!(args.windows(2).any(|pair| pair == ["--append-system-prompt", "You're in Agent Hub."]));
        assert!(args.windows(2).any(|pair| pair == ["--add-dir", "/scratch/t1"]));
    }

    #[test]
    fn permission_modes_start_switch_and_come_back_by_claude_codes_names() {
        let named = |mode| {
            let args = Claude::default().args(&StartOptions { permission_mode: Some(mode), ..StartOptions::default() });
            let at = args.iter().position(|arg| arg == "--permission-mode").unwrap();
            args[at + 1].to_str().unwrap().to_owned()
        };
        let all = PermissionMode::ALL.map(named);
        assert_eq!(all, ["auto", "bypassPermissions"]);
        assert!(!Claude::default().args(&StartOptions::default()).iter().any(|arg| arg == "--permission-mode"));

        // Switched while the session runs, by a control request.
        let lines = Claude::default().set_permission_mode(PermissionMode::Auto).unwrap();
        let [line] = lines.as_slice() else { panic!("{lines:?}") };
        let line: Value = serde_json::from_str(line).unwrap();
        assert_eq!(line["type"], "control_request");
        assert_eq!(line["request"], json!({"subtype": "set_permission_mode", "mode": "auto"}));

        // Claude Code says the mode it works in when it starts, and each time it changes.
        let init = decode(&json!({"type": "system", "subtype": "init", "session_id": "s", "permissionMode": "auto"}));
        assert_eq!(init.events.last(), Some(&Event::PermissionMode(PermissionMode::Auto)));
        let status = |mode: &str| {
            decode(&json!({"type": "system", "subtype": "status", "status": null, "permissionMode": mode})).events
        };
        assert_eq!(status("bypassPermissions"), [Event::PermissionMode(PermissionMode::FullAccess)]);
        // Modes the app doesn't use, such as plan mode the agent enters itself, show nothing.
        assert_eq!(status("plan"), []);
        assert_eq!(status("default"), []);
        let requesting = decode(&json!({"type": "system", "subtype": "status", "status": "requesting"}));
        assert_eq!(requesting.events, []);
    }

    #[test]
    fn reads_models_settings_and_context_usage() {
        let response = |id: &str, body: Value| {
            decode(&json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": body}}))
                .events
        };
        let models = response(
            "initialize",
            json!({"models": [
                {"value": "default", "displayName": "Default"},
                {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5", "supportedEffortLevels": ["low", "high"]},
                {"value": "claude-haiku-4-5", "displayName": "Haiku 4.5"}
            ]}),
        );
        assert_eq!(
            models,
            [Event::Models(vec![
                ModelOption {
                    id: "opus".into(),
                    model: Some("claude-opus-5-5".into()),
                    name: "Opus 5.5".into(),
                    efforts: vec!["low".into(), "high".into()],
                },
                ModelOption { id: "claude-haiku-4-5".into(), model: None, name: "Haiku 4.5".into(), efforts: vec![] },
            ])]
        );
        assert_eq!(
            response("settings", json!({"applied": {"model": "claude-opus-5-5", "effort": "high"}})),
            [Event::Settings { model: Some("claude-opus-5-5".into()), effort: Some("high".into()) }]
        );
        assert_eq!(
            response("set-model", json!({"model": "claude-sonnet-5-5"})),
            [Event::Settings { model: Some("claude-sonnet-5-5".into()), effort: None }]
        );
        let usage = response(
            "context",
            json!({"totalTokens": 26000, "maxTokens": 1_000_000, "categories": [
                {"name": "System prompt", "tokens": 3000, "kind": "used"},
                {"name": "System tools (deferred)", "tokens": 25000, "kind": "deferred"},
                {"name": "Free space", "tokens": 941_000, "kind": "free"}
            ]}),
        );
        let [Event::ContextUsage(usage)] = usage.as_slice() else { panic!("{usage:?}") };
        assert_eq!((usage.used, usage.max), (26000, 1_000_000));
        assert_eq!(
            usage.categories.iter().map(|c| c.kind).collect::<Vec<_>>(),
            [ContextKind::Used, ContextKind::Deferred, ContextKind::Free]
        );
        assert_eq!(
            decode(&json!({"type": "control_response", "response": {"subtype": "error", "request_id": "context"}}))
                .events,
            []
        );
    }

    #[test]
    fn finds_the_folders_it_was_used_in() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        std::fs::write(home.join(".claude.json"), r#"{"projects": {"/a": {}, "/b": {}}}"#).unwrap();
        let sessions = home.join(".claude/projects/-b");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("1.jsonl"), "{\"type\":\"summary\"}\n{\"cwd\":\"/b\"}\n").unwrap();
        let other = home.join(".claude/projects/-c");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("2.jsonl"), "{\"cwd\":\"/c\"}\n").unwrap();
        std::fs::write(other.join("notes.txt"), "{\"cwd\":\"/d\"}\n").unwrap();

        let mut folders = used_folders(home);
        folders.sort();
        let paths: Vec<_> = folders.iter().map(|(path, _)| path.to_str().unwrap()).collect();
        assert_eq!(paths, ["/a", "/b", "/c"]);
        assert_eq!(folders[0].1, 0);
        assert!(folders[1].1 > 0);
    }

    #[test]
    fn sends_plain_text_or_blocks_with_attachments() {
        let plain: Value = serde_json::from_str(&Claude::default().user_message("hi", &[])[0]).unwrap();
        assert_eq!(plain["message"]["content"], json!("hi"));

        let attachments = [
            Attachment::Path("/tmp/notes.md".into()),
            Attachment::Image(ar_agents::Image { media_type: "image/png", data: vec![1, 2, 3] }),
        ];
        let line: Value = serde_json::from_str(&Claude::default().user_message("Look", &attachments)[0]).unwrap();
        assert_eq!(
            line["message"]["content"],
            json!([
                {"type": "text", "text": "Look\n\nAttached files:\n- /tmp/notes.md"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AQID"}},
            ])
        );

        let image_only = [Attachment::Image(ar_agents::Image { media_type: "image/png", data: vec![1] })];
        let line: Value = serde_json::from_str(&Claude::default().user_message("", &image_only)[0]).unwrap();
        assert_eq!(line["message"]["content"].as_array().unwrap().len(), 1);
    }

    /// A `can_use_tool` request as Claude Code sends it, for `tool` with `input`.
    fn asked(tool: &str, input: &Value) -> PermissionRequest {
        let line = json!({"type": "control_request", "request_id": "q1", "request": {
            "subtype": "can_use_tool", "tool_name": tool, "input": input, "tool_use_id": "toolu_1"
        }});
        let decoded = Claude::default().decode(&line.to_string());
        let [Event::PermissionRequest(request)] = decoded.events.as_slice() else { panic!("{decoded:?}") };
        request.clone()
    }

    #[test]
    fn the_sessions_own_messages_are_checkpoints() {
        let line = |parent: Option<&str>| {
            json!({"type": "assistant", "uuid": "a1", "parent_tool_use_id": parent,
                   "message": {"content": [{"type": "text", "text": "OK"}]}})
            .to_string()
        };
        let own = Claude::default().decode(&line(None));
        assert!(own.events.contains(&Event::Checkpoint { id: "a1".into() }), "{own:?}");
        let subagents = Claude::default().decode(&line(Some("toolu_1")));
        assert!(!subagents.events.iter().any(|event| matches!(event, Event::Checkpoint { .. })));
    }

    #[test]
    fn questions_are_asked_and_answered_in_the_tools_input() {
        let input = json!({"questions": [
            {"question": "Which library?", "header": "Library", "multiSelect": false,
             "options": [{"label": "serde", "description": "The usual"}, {"label": "miniserde"}]},
            {"question": "Which targets?", "header": "Targets", "multiSelect": true,
             "options": [{"label": "Linux"}, {"label": "macOS"}]}
        ]});
        let request = asked("AskUserQuestion", &input);
        assert_eq!(request.summary, "Which library?");
        let Some(Prompt::Questions { questions }) = &request.prompt else { panic!("{request:?}") };
        assert_eq!((questions[0].header.as_str(), questions[0].multiple), ("Library", false));
        assert_eq!(questions[0].options[0], Choice { label: "serde".into(), description: "The usual".into() });
        assert!(questions[1].multiple);
        let answer = |answers: Vec<ar_agents::Answer>| {
            let reply = Claude::default().answer_prompt(&request, &PromptAnswer::Answers(answers));
            let reply: Value = serde_json::from_str(&reply[0]).unwrap();
            let decision = reply["response"]["response"].clone();
            assert_eq!(decision["behavior"], "allow");
            assert_eq!(decision["updatedInput"]["questions"], input["questions"]);
            decision["updatedInput"]["answers"].clone()
        };
        let picked = vec![ar_agents::Answer::picked(["serde"]), ar_agents::Answer::picked(["Linux", "macOS"])];
        assert_eq!(answer(picked), json!({"Which library?": "serde", "Which targets?": "Linux, macOS"}));
        // The user's own words answer a question, alone or after the options picked.
        let typed = vec![
            ar_agents::Answer::typed("nanoserde"),
            ar_agents::Answer { picked: vec!["Linux".into()], typed: "FreeBSD".into() },
        ];
        assert_eq!(answer(typed), json!({"Which library?": "nanoserde", "Which targets?": "Linux, FreeBSD"}));
    }

    #[test]
    fn a_plan_is_approved_or_planned_further() {
        let request = asked("ExitPlanMode", &json!({"plan": "1. Read\n2. Change"}));
        assert_eq!(request.prompt, Some(Prompt::Plan { plan: "1. Read\n2. Change".into() }));
        let answer = |answer| {
            let reply = Claude::default().answer_prompt(&request, &answer);
            serde_json::from_str::<Value>(&reply[0]).unwrap()["response"]["response"]["behavior"].clone()
        };
        assert_eq!(answer(PromptAnswer::Approve), "allow");
        assert_eq!(answer(PromptAnswer::KeepPlanning), "deny");
        assert_eq!(asked("Bash", &json!({"command": "ls"})).prompt, None);
    }

    #[test]
    fn a_tickets_new_session_plans_first_on_opusplan_with_a_haiku_explore_agent() {
        let adapter = ClaudeAdapter;
        assert_eq!(adapter.ticket_model(false), Some("opusplan"));
        assert_eq!(adapter.ticket_model(true), Some("fable"));
        let ticket = StartOptions {
            model: adapter.ticket_model(false).map(str::to_owned),
            permission_mode: Some(PermissionMode::Auto),
            ticket: true,
            plan_first: true,
            ..StartOptions::default()
        };
        let args = |options: &StartOptions| -> Vec<String> {
            Claude::default().args(options).iter().map(|arg| arg.to_str().unwrap().to_owned()).collect()
        };
        let has = |args: &[String], pair: [&str; 2]| args.windows(2).any(|found| found == pair);
        let started = args(&ticket);
        assert!(has(&started, ["--model", "opusplan"]));
        assert!(has(&started, ["--permission-mode", "plan"]));
        assert!(!started.iter().any(|arg| arg == "--effort" || arg == "--allow-dangerously-skip-permissions"));
        let agents: Value =
            serde_json::from_str(&started[started.iter().position(|a| a == "--agents").unwrap() + 1]).unwrap();
        assert_eq!(agents["Explore"]["model"], "haiku");
        assert_eq!(agents["Explore"]["tools"], json!(["Glob", "Grep", "Read"]));
        // Full access once the plan is approved has to be allowed from the start.
        let full = StartOptions { permission_mode: Some(PermissionMode::FullAccess), ..ticket.clone() };
        let started = args(&full);
        assert!(has(&started, ["--permission-mode", "plan"]));
        assert!(started.iter().any(|arg| arg == "--allow-dangerously-skip-permissions"));
        // Resumed, it goes on in the app's mode, with the same helpers.
        let resumed = args(&StartOptions { resume: Some("abc".into()), ..ticket.clone() });
        assert!(has(&resumed, ["--permission-mode", "auto"]));
        assert!(resumed.iter().any(|arg| arg == "--agents"));
        // A new session that carries a ticket on from another agent doesn't plan again.
        let handed = args(&StartOptions { plan_first: false, ..ticket.clone() });
        assert!(has(&handed, ["--permission-mode", "auto"]));
        assert!(handed.iter().any(|arg| arg == "--agents"));
        // Any other session is as it was.
        let chat = args(&StartOptions { ticket: false, plan_first: false, ..ticket });
        assert!(has(&chat, ["--permission-mode", "auto"]));
        assert!(!chat.iter().any(|arg| arg == "--agents"));
    }

    #[test]
    fn a_plan_approved_switches_a_session_that_planned_first_to_the_apps_mode() {
        let plan = asked("ExitPlanMode", &json!({"plan": "1. Read\n2. Change"}));
        let mut claude = Claude { after_plan: Some(PermissionMode::Auto), ..Claude::default() };
        let decision = |claude: &mut Claude, answer| {
            let reply = claude.answer_prompt(&plan, &answer);
            serde_json::from_str::<Value>(&reply[0]).unwrap()["response"]["response"].clone()
        };
        // Planned further, it stays in plan mode.
        assert_eq!(decision(&mut claude, PromptAnswer::KeepPlanning).get("updatedPermissions"), None);
        let approved = decision(&mut claude, PromptAnswer::Approve);
        assert_eq!(approved["behavior"], "allow");
        assert_eq!(
            approved["updatedPermissions"],
            json!([{"type": "setMode", "mode": "auto", "destination": "session"}])
        );
        // Once: a later plan of the session leaves the mode to Claude Code.
        assert_eq!(decision(&mut claude, PromptAnswer::Approve).get("updatedPermissions"), None);
    }

    #[test]
    fn a_turns_end_says_the_models_it_ran_on() {
        let result = json!({
            "type": "result", "subtype": "success", "is_error": false, "result": "ok",
            "modelUsage": {"claude-opus-5-5": {"inputTokens": 1}, "claude-haiku-5-5": {"inputTokens": 2}}
        });
        assert_eq!(
            decode(&result).events,
            [
                Event::ModelsUsed(vec!["claude-opus-5-5".into(), "claude-haiku-5-5".into()]),
                Event::TurnFinished { error: None }
            ]
        );
    }

    #[test]
    fn always_allow_follows_claude_codes_rules() {
        let request = |tool: &str, input: Value| PermissionRequest {
            id: "r".into(),
            tool_call_id: None,
            tool: tool.into(),
            kind: kind(tool),
            summary: String::new(),
            input: input.to_string(),
            always: None,
            prompt: None,
        };
        let rule =
            |tool: &str, content: Option<&str>| AllowRule { tool: tool.into(), content: content.map(str::to_owned) };
        let bash = |command: &str| request("Bash", json!({"command": command}));
        let tests = rule("Bash", Some("cargo test *"));
        assert!(rule_covers(&tests, &bash("cargo test")));
        assert!(rule_covers(&tests, &bash("cargo test -p ar-store")));
        assert!(!rule_covers(&tests, &bash("cargo testify")));
        assert!(!rule_covers(&tests, &bash("cargo build")));
        assert!(rule_covers(&rule("Bash", Some("git status:*")), &bash("git status --short")));
        assert!(
            rule_covers(&rule("Bash", Some("ls")), &bash("ls"))
                && !rule_covers(&rule("Bash", Some("ls")), &bash("ls -a"))
        );
        let edit = |path: &str| request("Edit", json!({"file_path": path}));
        assert!(rule_covers(&rule("Edit", None), &edit("/p/a.rs")));
        assert!(rule_covers(&rule("Edit", Some("//p/src/**")), &edit("/p/src/a.rs")));
        assert!(!rule_covers(&rule("Edit", Some("//p/src/**")), &edit("/p/srcs/a.rs")));
        assert!(!rule_covers(&rule("Write", None), &edit("/p/a.rs")));
        let fetch = |url: &str| request("WebFetch", json!({"url": url}));
        assert!(rule_covers(&rule("WebFetch", Some("domain:docs.rs")), &fetch("https://docs.rs/serde")));
        assert!(!rule_covers(&rule("WebFetch", Some("domain:docs.rs")), &fetch("https://evil.com/docs.rs")));
    }

    #[test]
    fn worktrees_are_excluded_once_and_other_excludes_kept() {
        let dir = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("git").args(["init", "-q"]).current_dir(dir.path()).status().unwrap();
        assert!(ok.success());
        let exclude = dir.path().join(".git/info/exclude");
        std::fs::write(&exclude, "# mine\n*.log").unwrap();
        exclude_worktrees(dir.path()).unwrap();
        exclude_worktrees(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&exclude).unwrap(), "# mine\n*.log\n.claude/worktrees/\n");
        // Outside a repository there's nothing to do.
        let plain = tempfile::tempdir().unwrap();
        exclude_worktrees(plain.path()).unwrap();
        assert!(!plain.path().join(".git").exists());
    }

    #[test]
    fn a_new_session_can_start_in_a_worktree_and_a_resumed_one_goes_back() {
        let args = |options: &StartOptions| -> Vec<String> {
            Claude::default().args(options).iter().map(|arg| arg.to_string_lossy().into_owned()).collect()
        };
        let new = StartOptions { worktree: Some("fix-login".into()), ..StartOptions::default() };
        assert!(args(&new).windows(2).any(|pair| pair == ["--worktree", "fix-login"]));
        let resumed = StartOptions { resume: Some("abc".into()), ..new };
        assert!(!args(&resumed).iter().any(|arg| arg == "--worktree"));
    }

    #[test]
    fn starts_with_the_session_id_and_model() {
        let decoded = decode(
            &json!({"type": "system", "subtype": "init", "session_id": "abc", "model": "claude-opus-5-5", "cwd": "/repo/.claude/worktrees/w"}),
        );
        assert_eq!(
            decoded.events[0],
            Event::Started {
                id: "abc".into(),
                model: Some("claude-opus-5-5".into()),
                folder: Some(PathBuf::from("/repo/.claude/worktrees/w")),
            }
        );
    }

    #[test]
    fn streams_text_and_puts_a_subagents_under_its_call() {
        let start = json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}});
        let delta = json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}});
        let nested = json!({"type": "stream_event", "parent_tool_use_id": "toolu_1", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "inner"}}});
        assert_eq!(decode(&start).events, [Event::TextStarted]);
        assert_eq!(decode(&delta).events, [Event::TextDelta("hi".into())]);
        assert_eq!(
            decode(&nested).events,
            [Event::Subagent { tool_call_id: "toolu_1".into(), event: Box::new(Event::TextDelta("inner".into())) }]
        );
    }

    #[test]
    fn mcp_tools_show_their_own_name_and_skills_theirs() {
        let call = tool_call("t".into(), "mcp__agent-review__set_plan".into(), &json!({"steps": []}));
        assert_eq!((call.label.as_str(), call.server.as_deref()), ("set_plan", Some("agent-review")));
        assert_eq!(call.name, "mcp__agent-review__set_plan");
        let skill = tool_call("s".into(), "Skill".into(), &json!({"skill": "tidy"}));
        assert_eq!((skill.label.as_str(), skill.summary.as_str(), skill.server), ("Skill", "tidy", None));
    }

    #[test]
    fn reads_the_changes_of_file_tools() {
        let edit = |name: &str, input: Value| edits(name, &input.to_string());
        let one = edit("Edit", json!({"file_path": "/p/a.rs", "old_string": "a", "new_string": "b"}));
        assert_eq!(one, [FileEdit { path: "/p/a.rs".into(), old: "a".into(), new: "b".into() }]);
        let many = edit(
            "MultiEdit",
            json!({"file_path": "/p/a.rs", "edits": [{"old_string": "a", "new_string": "b"}, {"old_string": "c", "new_string": ""}]}),
        );
        assert_eq!(many.len(), 2);
        assert_eq!(many[1].new, "");
        let written = edit("Write", json!({"file_path": "/p/n.md", "content": "# N\n"}));
        assert_eq!((written[0].old.as_str(), written[0].new.as_str()), ("", "# N\n"));
        assert_eq!(edit("Bash", json!({"command": "ls"})), []);
    }

    #[test]
    fn reports_tool_calls_and_results() {
        let call = json!({"type": "assistant", "parent_tool_use_id": null, "message": {"content": [
            {"type": "text", "text": "Running it"},
            {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "touch a\ntouch b", "description": "Make files"}}
        ]}});
        assert_eq!(
            decode(&call).events,
            [Event::ToolCall(ToolCall {
                id: "toolu_1".into(),
                name: "Bash".into(),
                label: "Bash".into(),
                server: None,
                kind: ToolKind::Run,
                summary: "touch a…".into(),
                input: json!({"command": "touch a\ntouch b", "description": "Make files"}).to_string(),
            })]
        );
        let result = json!({"type": "user", "parent_tool_use_id": null, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "done"}], "is_error": true}
        ]}});
        assert_eq!(
            decode(&result).events,
            [Event::ToolResult { id: "toolu_1".into(), output: "done".into(), is_error: true }]
        );
    }

    #[test]
    fn reports_turn_tokens_and_only_the_new_cost_from_each_result() {
        let mut claude = Claude::default();
        let usage: Vec<_> = include_str!("../tests/fixtures/2.1.332/compact.jsonl")
            .lines()
            .flat_map(|line| claude.decode(line).events)
            .filter_map(|event| match event {
                Event::WorkUsage(usage) => Some(usage),
                _ => None,
            })
            .collect();
        assert_eq!(
            usage,
            [
                ar_agents::WorkUsage { tokens: Some(38_500), cost_usd_nanos: Some(2_696_370) },
                ar_agents::WorkUsage { tokens: Some(0), cost_usd_nanos: Some(1_877_065) },
            ],
        );
    }

    #[test]
    fn finishes_turns_with_their_error() {
        assert_eq!(
            decode(&json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok"})).events,
            [Event::TurnFinished { error: None }]
        );
        assert_eq!(
            decode(&json!({"type": "result", "subtype": "error_max_turns", "is_error": true})).events,
            [Event::TurnFinished { error: Some("error max turns".into()) }]
        );
    }

    #[test]
    fn asks_permission_and_answers_with_the_input() {
        let line = json!({"type": "control_request", "request_id": "req-1", "request": {
            "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "toolu_1", "input": {"command": "ls"}
        }});
        let decoded = decode(&line);
        let [Event::PermissionRequest(request)] = decoded.events.as_slice() else { panic!("{decoded:?}") };
        assert_eq!(request.tool_call_id.as_deref(), Some("toolu_1"));
        assert_eq!(request.summary, "ls");

        let allow: Value = serde_json::from_str(&Claude::default().answer(request, true)[0]).unwrap();
        assert_eq!(allow["response"]["request_id"], "req-1");
        assert_eq!(allow["response"]["response"], json!({"behavior": "allow", "updatedInput": {"command": "ls"}}));
        let deny: Value = serde_json::from_str(&Claude::default().answer(request, false)[0]).unwrap();
        assert_eq!(deny["response"]["response"]["behavior"], "deny");
    }

    #[test]
    fn a_call_through_the_gateway_is_shown_asked_and_allowed_as_the_tool_it_reaches() {
        let input = json!({"server": "mail box", "tool": "send_draft", "arguments": {"id": "d4"}});
        let call = tool_call("t".into(), "mcp__gateway__tool_call".into(), &input);
        assert_eq!(call.name, "mcp__mail_box__send_draft");
        assert_eq!((call.label.as_str(), call.server.as_deref()), ("send_draft", Some("mail_box")));
        assert_eq!(call.input, json!({"id": "d4"}).to_string());
        // A search is the gateway's own.
        let search = tool_call("s".into(), "mcp__gateway__tool_search".into(), &json!({"query": "draft"}));
        assert_eq!((search.label.as_str(), search.server.as_deref()), ("tool_search", Some("gateway")));

        // Claude Code suggests allowing the gateway's tool as a whole, which isn't taken.
        let line = json!({"type": "control_request", "request_id": "req-1", "request": {
            "subtype": "can_use_tool", "tool_name": "mcp__gateway__tool_call", "tool_use_id": "toolu_1", "input": input,
            "permission_suggestions": [{"type": "addRules", "behavior": "allow", "destination": "localSettings",
                "rules": [{"toolName": "mcp__gateway__tool_call"}]}]
        }});
        let mut claude = Claude::default();
        let decoded = claude.decode(&line.to_string());
        let [Event::PermissionRequest(request)] = decoded.events.as_slice() else { panic!("{decoded:?}") };
        assert_eq!(request.tool, "mcp__mail_box__send_draft");
        assert_eq!(request.input, json!({"id": "d4"}).to_string());
        let always = request.always.as_deref().unwrap();
        assert_eq!(always, &AllowRule { tool: "mcp__mail_box__send_draft".into(), content: None });
        // The rule allows that tool's next call, and no other tool's through the gateway.
        assert!(claude.allows(always, request));
        let other = PermissionRequest { tool: "mcp__mail_box__delete_message".into(), ..request.clone() };
        assert!(!claude.allows(always, &other));
        // The answer gives Claude Code its own call back.
        let allow: Value = serde_json::from_str(&claude.answer(request, true)[0]).unwrap();
        assert_eq!(allow["response"]["response"], json!({"behavior": "allow", "updatedInput": input}));
    }

    #[test]
    fn declines_control_requests_it_does_not_handle() {
        let decoded =
            decode(&json!({"type": "control_request", "request_id": "req-2", "request": {"subtype": "hook_callback"}}));
        assert_eq!(decoded.events, []);
        let reply: Value = serde_json::from_str(&decoded.replies[0]).unwrap();
        assert_eq!(reply["response"]["subtype"], "error");
        assert_eq!(reply["response"]["request_id"], "req-2");
    }

    #[test]
    fn work_left_running_at_the_end_of_a_turn_goes_on_in_the_background() {
        let mut claude = Claude::default();
        let mut send = |line: Value| claude.decode(&line.to_string()).events;
        let shell = json!({"type": "system", "subtype": "task_started", "task_id": "b1", "task_type": "local_bash",
            "description": "make check", "session_id": "s"});
        assert_eq!(send(shell.clone()), [Event::BackgroundWork { running: 1 }]);
        // Said again, it's the same work.
        assert_eq!(send(shell), []);
        let agent = json!({"type": "system", "subtype": "task_started", "task_id": "a1", "tool_use_id": "call",
            "description": "Count", "subagent_type": "general-purpose", "session_id": "s"});
        let started = Event::SubagentStarted {
            tool_call_id: "call".into(),
            subagent: Some("general-purpose".into()),
            description: "Count".into(),
        };
        assert_eq!(send(agent), [started, Event::BackgroundWork { running: 2 }]);
        let running = json!({"type": "system", "subtype": "task_updated", "task_id": "a1",
            "patch": {"status": "running"}, "session_id": "s"});
        assert_eq!(send(running), []);
        let done = json!({"type": "system", "subtype": "task_updated", "task_id": "a1",
            "patch": {"status": "completed"}, "session_id": "s"});
        assert_eq!(send(done), [Event::BackgroundWork { running: 1 }]);
        let notified = json!({"type": "system", "subtype": "task_notification", "task_id": "b1",
            "status": "completed", "summary": "passed", "session_id": "s"});
        assert_eq!(send(notified), [Event::BackgroundWork { running: 0 }]);
    }
}
