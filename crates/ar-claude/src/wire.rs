//! Claude Code's stream-json messages, as types: what the adapter reads.
//!
//! Every type ignores fields it doesn't name, and message kinds the adapter
//! doesn't know land in an `Other` variant, so newer versions of the CLI that
//! add to the protocol keep working.

use serde::Deserialize;
use serde_json::Value;

/// One line Claude Code writes.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    System(Box<System>),
    StreamEvent(StreamEvent),
    Assistant(Turn),
    User(Turn),
    Result(TurnResult),
    ControlRequest(ControlRequest),
    ControlResponse(ControlResponse),
    #[serde(other)]
    Other,
}

/// A message about the session rather than the conversation; what it holds
/// depends on its subtype.
#[derive(Debug, Deserialize)]
pub struct System {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub session_id: String,
    pub model: Option<String>,
    /// The folder the session works in.
    pub cwd: Option<String>,
    // `init`: what the session offers, by name.
    #[serde(default)]
    pub slash_commands: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
    /// `commands_changed`: the commands, described.
    #[serde(default)]
    pub commands: Vec<Command>,
    /// `compact_boundary`.
    pub compact_metadata: Option<CompactMetadata>,
    // `task_started`, `task_progress`, `task_notification`: a subagent's work.
    pub tool_use_id: Option<String>,
    pub description: Option<String>,
    pub subagent_type: Option<String>,
    pub status: Option<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct McpServer {
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Command {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub argument_hint: Option<String>,
    #[serde(default)]
    pub builtin: bool,
}

#[derive(Debug, Deserialize)]
pub struct Agent {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Deserialize)]
pub struct CompactMetadata {
    #[serde(default)]
    pub trigger: String,
    pub pre_tokens: Option<u64>,
    pub post_tokens: Option<u64>,
}

/// A piece of a message as the model streams it.
#[derive(Debug, Deserialize)]
pub struct StreamEvent {
    /// Set for the messages of a subagent: the tool call that started it.
    pub parent_tool_use_id: Option<String>,
    pub event: Streamed,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Streamed {
    ContentBlockStart {
        content_block: BlockStart,
    },
    ContentBlockDelta {
        delta: Delta,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BlockStart {
    Text,
    Thinking,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Delta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        #[serde(default)]
        thinking: String,
    },
    #[serde(other)]
    Other,
}

/// A whole message: the assistant's, or the user's (which carries tool results).
#[derive(Debug, Deserialize)]
pub struct Turn {
    pub parent_tool_use_id: Option<String>,
    pub message: TurnMessage,
    /// The message's id in the session, which `--resume-session-at` takes.
    #[serde(default)]
    pub uuid: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TurnMessage {
    /// Text, or a list of content blocks.
    #[serde(default)]
    pub content: Value,
}

impl TurnMessage {
    /// The content blocks, skipping any the adapter doesn't read.
    pub fn blocks(&self) -> Vec<Block> {
        self.content.as_array().map_or_default(|blocks| {
            blocks.iter().filter_map(|block| serde_json::from_value(block.clone()).ok()).collect()
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        /// Text, or a list of content blocks.
        #[serde(default)]
        content: Value,
        #[serde(default)]
        is_error: bool,
    },
    #[serde(other)]
    Other,
}

/// The end of a turn.
#[derive(Debug, Deserialize)]
pub struct TurnResult {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub is_error: bool,
    pub result: Option<String>,
}

/// Something Claude Code asks the app, such as whether a tool may run.
#[derive(Debug, Deserialize)]
pub struct ControlRequest {
    pub request_id: String,
    pub request: Request,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub enum Request {
    CanUseTool {
        tool_name: String,
        #[serde(default)]
        input: Value,
        tool_use_id: Option<String>,
        /// What Claude Code suggests to stop asking, such as rules to add.
        #[serde(default)]
        permission_suggestions: Vec<Suggestion>,
    },
    #[serde(other)]
    Other,
}

/// A change of permissions Claude Code suggests along with a request.
#[derive(Debug, Deserialize)]
pub struct Suggestion {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub behavior: String,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub tool_name: String,
    pub rule_content: Option<String>,
}

/// The answer to one of the app's requests.
#[derive(Debug, Deserialize)]
pub struct ControlResponse {
    pub response: Response,
}

#[derive(Debug, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub subtype: String,
    #[serde(default)]
    pub request_id: String,
    /// What was asked for; read with the request's own type.
    #[serde(default)]
    pub response: Value,
}

/// The answer to `initialize`.
#[derive(Debug, Default, Deserialize)]
pub struct Initialized {
    #[serde(default)]
    pub models: Vec<Model>,
    #[serde(default)]
    pub commands: Vec<Command>,
    #[serde(default)]
    pub agents: Vec<Agent>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub value: String,
    pub resolved_model: Option<String>,
    pub display_name: Option<String>,
    #[serde(default)]
    pub supported_effort_levels: Vec<String>,
}

/// The answer to `get_settings`: what's in effect.
#[derive(Debug, Default, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub applied: Applied,
}

#[derive(Debug, Default, Deserialize)]
pub struct Applied {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// The answer to `set_model`.
#[derive(Debug, Default, Deserialize)]
pub struct ModelSet {
    pub model: Option<String>,
}

/// The answer to `get_context_usage`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    #[serde(default)]
    pub categories: Vec<Category>,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub max_tokens: u64,
}

#[derive(Debug, Deserialize)]
pub struct Category {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub kind: String,
}

/// The answer to `claude auth status`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatus {
    #[serde(default)]
    pub logged_in: bool,
    pub auth_method: Option<String>,
}

/// A question of the `AskUserQuestion` tool's input.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskedQuestion {
    pub question: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub options: Vec<AskedOption>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Debug, Deserialize)]
pub struct AskedOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}
