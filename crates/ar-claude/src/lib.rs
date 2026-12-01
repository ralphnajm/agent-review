//! Claude Code's stream-json protocol: `claude -p` reads user messages and
//! control responses as JSON lines on stdin, and writes the conversation
//! (with partial messages for streaming text) and control requests, such as
//! asking to use a tool, as JSON lines on stdout.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use base64::Engine as _;

pub mod wire;

use wire::{Block, BlockStart, Delta, Message, Request, Streamed};

use ar_agents::{Adapter, AgentKind, DetectedAgent, PlanStep, Readiness, StepStatus, parse_version};
use ar_agents::{
    Attachment, ContextCategory, ContextKind, ContextUsage, Decoded, Event, ModelOption, PermissionRequest, Protocol,
    StartOptions, ToolKind,
};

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

    fn launch(&self, agent: &DetectedAgent, cwd: &Path, options: &StartOptions) -> anyhow::Result<ar_agents::Session> {
        // Claude Code makes its worktrees inside the project; keep them out of its git status.
        if options.worktree.is_some()
            && options.resume.is_none()
            && let Err(err) = exclude_worktrees(cwd)
        {
            tracing::warn!("Couldn't keep Claude Code's worktrees out of git status: {err:#}");
        }
        ar_agents::Session::start(agent, self.protocol(), cwd, options)
    }

    fn hint(&self, error: &str) -> Option<String> {
        let error = error.to_lowercase();
        let hint = if error.contains("/login") || error.contains("invalid api key") || error.contains("not logged in") {
            "Sign Claude Code in: run `claude auth login` in a terminal, then send your message again."
        } else if error.contains("selected model") {
            "Pick another model from the model menu, then send your message again."
        } else if error.contains("usage limit") || error.contains("rate limit") {
            "Your plan's limit is reached; it resets later. Your thread keeps its place."
        } else if error.contains("overloaded") {
            "Claude is busy right now; send your message again in a moment."
        } else {
            return None;
        };
        Some(hint.to_owned())
    }
}

/// The stream-json protocol of one session.
#[derive(Debug, Default)]
pub struct Claude {
    /// The calls of the worktree tools waiting for their results, by id:
    /// whether each enters a worktree or leaves it.
    worktree_calls: HashMap<String, bool>,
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
        for dir in &options.extra_dirs {
            args.extend([OsString::from("--add-dir"), dir.clone().into_os_string()]);
        }
        // Claude Code makes .claude/worktrees/<name> on a branch worktree-<name>; a
        // resumed session goes back into its worktree by itself.
        if let (Some(name), None) = (&options.worktree, &options.resume) {
            args.extend([OsString::from("--worktree"), OsString::from(name)]);
        }
        // Added to the user's own MCP servers, which stay.
        if !options.mcp_servers.is_empty() {
            let servers: serde_json::Map<String, Value> = options.mcp_servers.iter().cloned().collect();
            args.extend([OsString::from("--mcp-config"), OsString::from(json!({"mcpServers": servers}).to_string())]);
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

    fn answer(&mut self, request: &PermissionRequest, allow: bool) -> Vec<String> {
        let input: Value = serde_json::from_str(&request.input).unwrap_or_else(|_| json!({}));
        let decision = if allow {
            json!({"behavior": "allow", "updatedInput": input})
        } else {
            json!({"behavior": "deny", "message": "The user declined this tool call."})
        };
        vec![control_response(&request.id, &decision)]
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

    fn request_context_usage(&mut self) -> Vec<String> {
        // `summary` answers from the last response and local estimates, without counting tokens again.
        vec![control_request(CONTEXT, &json!({"subtype": "get_context_usage", "detail": "summary"}))]
    }

    fn decode(&mut self, line: &str) -> Decoded {
        let Ok(message) = serde_json::from_str::<Message>(line) else {
            tracing::debug!(line, "Claude Code wrote a line the adapter can't read");
            return Decoded::default();
        };
        let mut decoded = Decoded::default();
        match message {
            Message::System(system) if system.subtype == "init" => {
                decoded.events.push(Event::Started {
                    id: system.session_id,
                    model: system.model,
                    folder: system.cwd.map(PathBuf::from),
                });
            }
            // Messages of subagents carry the tool call that started them; the chat shows the top level.
            Message::StreamEvent(stream) if stream.parent_tool_use_id.is_none() => match stream.event {
                Streamed::ContentBlockStart { content_block: BlockStart::Text } => {
                    decoded.events.push(Event::TextStarted);
                }
                Streamed::ContentBlockDelta { delta: Delta::TextDelta { text } } => {
                    decoded.events.push(Event::TextDelta(text));
                }
                _ => {}
            },
            Message::Assistant(turn) if turn.parent_tool_use_id.is_none() => {
                for block in turn.message.blocks() {
                    if let Block::ToolUse { id, name, input } = block {
                        // Claude Code's plan is a tool; the app shows it as the thread's plan.
                        if name == "TodoWrite" {
                            decoded.events.push(Event::Plan(plan(&input)));
                            continue;
                        }
                        self.note_worktree_call(&id, &name);
                        decoded.events.push(Event::ToolCall {
                            kind: kind(&name),
                            summary: summary(&name, &input),
                            id,
                            name,
                        });
                    }
                }
            }
            Message::User(turn) if turn.parent_tool_use_id.is_none() => {
                for block in turn.message.blocks() {
                    if let Block::ToolResult { tool_use_id, content, is_error } = block {
                        let output = result_text(&content);
                        decoded.events.extend(self.worktree_move(&tool_use_id, &output, is_error));
                        decoded.events.push(Event::ToolResult { id: tool_use_id, output, is_error });
                    }
                }
            }
            Message::Result(result) => {
                let error = result.is_error.then(|| match result.result.filter(|text| !text.is_empty()) {
                    Some(text) => text,
                    None => result.subtype.replace('_', " "),
                });
                decoded.events.push(Event::TurnFinished { error });
            }
            Message::ControlResponse(answer) => decoded.events.extend(decode_response(answer.response)),
            Message::ControlRequest(asked) => match asked.request {
                Request::CanUseTool { tool_name, input, tool_use_id } => {
                    decoded.events.push(Event::PermissionRequest(PermissionRequest {
                        id: asked.request_id,
                        tool_call_id: tool_use_id,
                        kind: kind(&tool_name),
                        summary: summary(&tool_name, &input),
                        input: input.to_string(),
                        tool: tool_name,
                    }));
                }
                // Answer what the app doesn't handle, so the agent doesn't wait forever.
                Request::Other => decoded.replies.push(
                    json!({"type": "control_response", "response": {"subtype": "error", "request_id": asked.request_id, "error": "Not supported"}})
                        .to_string(),
                ),
            },
            _ => {}
        }
        decoded
    }

    fn interrupt(&mut self) -> Vec<String> {
        vec![control_request(INTERRUPT, &json!({"subtype": "interrupt"}))]
    }
}

impl Claude {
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

/// The folders Claude Code was used in, with when it was last used there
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

/// (Unix seconds, 0 when unknown): those it keeps settings for in
/// `~/.claude.json`, and those of the sessions in `~/.claude/projects`.
pub fn used_folders(home: &Path) -> Vec<(PathBuf, u64)> {
    let mut folders: HashMap<PathBuf, u64> = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(home.join(".claude.json"))
        && let Ok(config) = serde_json::from_str::<Value>(&text)
        && let Some(projects) = config["projects"].as_object()
    {
        for path in projects.keys() {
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
const CONTEXT: &str = "context";
const INTERRUPT: &str = "interrupt";

fn control_request(id: &str, request: &Value) -> String {
    json!({"type": "control_request", "request_id": id, "request": request}).to_string()
}

/// An answer's body as `T`, or `T`'s default if it doesn't fit.
fn read<T: serde::de::DeserializeOwned + Default>(body: Value) -> T {
    serde_json::from_value(body).unwrap_or_default()
}

/// The events in the answer to one of the app's requests.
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

/// What Claude Code's tool `name` does.
fn kind(name: &str) -> ToolKind {
    match name {
        "Read" | "WebFetch" => ToolKind::Read,
        "Grep" | "Glob" | "WebSearch" | "ToolSearch" => ToolKind::Search,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ToolKind::Edit,
        "Bash" | "BashOutput" | "KillShell" => ToolKind::Run,
        "Task" | "Agent" => ToolKind::Delegate,
        _ => ToolKind::Other,
    }
}

fn summary(tool: &str, input: &Value) -> String {
    let key = match tool {
        "Bash" => "command",
        "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => "file_path",
        "Grep" | "Glob" => "pattern",
        "WebFetch" => "url",
        "WebSearch" => "query",
        "Task" | "Agent" => "description",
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

    #[test]
    fn asks_to_stop_the_turn() {
        let line: Value = serde_json::from_str(&Claude::default().interrupt()[0]).unwrap();
        assert_eq!(line["request"]["subtype"], "interrupt");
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
    fn resumes_with_the_model_and_effort() {
        let args = Claude::default().args(&StartOptions {
            resume: Some("abc".into()),
            model: Some("opus".into()),
            effort: None,
            mcp_servers: vec![("tools".into(), json!({"type": "stdio", "command": "x"}))],
            allowed_tools: vec!["mcp__tools__a".into(), "mcp__tools__b".into()],
            system_prompt: Some("You're in Agent Review.".into()),
            extra_dirs: vec![PathBuf::from("/scratch/t1")],
            worktree: None,
        });
        let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        assert!(args.windows(2).any(|pair| pair == ["--resume", "abc"]));
        assert!(args.windows(2).any(|pair| pair == ["--model", "opus"]));
        assert!(!args.contains(&"--effort"));
        let config: Value =
            serde_json::from_str(args[args.iter().position(|a| *a == "--mcp-config").unwrap() + 1]).unwrap();
        assert_eq!(config["mcpServers"]["tools"]["command"], "x");
        assert!(args.windows(2).any(|pair| pair
            == [
                "--allowedTools",
                "mcp__tools__a,mcp__tools__b,Read(//scratch/t1/**),Edit(//scratch/t1/**),Write(//scratch/t1/**)"
            ]));
        assert!(args.windows(2).any(|pair| pair == ["--append-system-prompt", "You're in Agent Review."]));
        assert!(args.windows(2).any(|pair| pair == ["--add-dir", "/scratch/t1"]));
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
            decoded.events,
            [Event::Started {
                id: "abc".into(),
                model: Some("claude-opus-5-5".into()),
                folder: Some(PathBuf::from("/repo/.claude/worktrees/w")),
            }]
        );
    }

    #[test]
    fn streams_top_level_text_only() {
        let start = json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}});
        let delta = json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}});
        let nested = json!({"type": "stream_event", "parent_tool_use_id": "toolu_1", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "inner"}}});
        assert_eq!(decode(&start).events, [Event::TextStarted]);
        assert_eq!(decode(&delta).events, [Event::TextDelta("hi".into())]);
        assert_eq!(decode(&nested).events, []);
    }

    #[test]
    fn reports_tool_calls_and_results() {
        let call = json!({"type": "assistant", "parent_tool_use_id": null, "message": {"content": [
            {"type": "text", "text": "Running it"},
            {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "touch a\ntouch b", "description": "Make files"}}
        ]}});
        assert_eq!(
            decode(&call).events,
            [Event::ToolCall {
                id: "toolu_1".into(),
                name: "Bash".into(),
                kind: ToolKind::Run,
                summary: "touch a…".into()
            }]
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
    fn declines_control_requests_it_does_not_handle() {
        let decoded =
            decode(&json!({"type": "control_request", "request_id": "req-2", "request": {"subtype": "hook_callback"}}));
        assert_eq!(decoded.events, []);
        let reply: Value = serde_json::from_str(&decoded.replies[0]).unwrap();
        assert_eq!(reply["response"]["subtype"], "error");
        assert_eq!(reply["response"]["request_id"], "req-2");
    }
}
