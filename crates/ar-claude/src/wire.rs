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
    RateLimitEvent(RateLimitEvent),
    CommandLifecycle(CommandLifecycle),
    #[serde(other)]
    Other,
}

/// Where a message sent with a `uuid` is: `queued`, `started` (taken in),
/// `cancelled` (given back, as asked) or `completed`.
#[derive(Debug, Deserialize)]
pub struct CommandLifecycle {
    #[serde(default)]
    pub command_uuid: String,
    #[serde(default)]
    pub state: String,
}

/// The answer to `cancel_async_message`.
#[derive(Debug, Default, Deserialize)]
pub struct Cancelled {
    #[serde(default)]
    pub cancelled: bool,
}

/// The plan's rate limits changed, as the API's answers said.
#[derive(Debug, Deserialize)]
pub struct RateLimitEvent {
    pub rate_limit_info: RateLimitInfo,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitInfo {
    /// `allowed`, `allowed_warning`, or `rejected` while requests are refused.
    #[serde(default)]
    pub status: String,
    /// When the window that limits now resets, in Unix seconds.
    pub resets_at: Option<i64>,
    pub rate_limit_type: Option<String>,
    /// Whether usage credits pay for requests past the limit: `allowed` or
    /// `allowed_warning` while they do.
    pub overage_status: Option<String>,
    /// Whether requests run on usage credits now, past the plan's limit.
    #[serde(default)]
    pub is_using_overage: bool,
    /// Each window, by name (`five_hour`, `seven_day`).
    #[serde(default)]
    pub unified_windows: std::collections::BTreeMap<String, UnifiedWindow>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedWindow {
    /// The share used, as a fraction: 1 is all of it.
    pub utilization: f64,
    pub resets_at: Option<i64>,
}

/// The answer to `get_usage`: the plan's rate limits, as claude.ai counts them.
#[derive(Debug, Default, Deserialize)]
pub struct Usage {
    pub subscription_type: Option<String>,
    #[serde(default)]
    pub rate_limits_available: bool,
    pub rate_limits: Option<RateLimits>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RateLimits {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    pub seven_day_opus: Option<UsageWindow>,
    pub seven_day_sonnet: Option<UsageWindow>,
    pub seven_day_oauth_apps: Option<UsageWindow>,
    /// Weekly windows of single models.
    #[serde(default)]
    pub model_scoped: Vec<ModelWindow>,
    pub extra_usage: Option<ExtraUsage>,
    /// Banked resets when the CLI's OAuth usage response includes them.
    pub cedar_ember: Option<ResetStatus>,
}

#[derive(Debug, Deserialize)]
pub struct ResetStatus {
    pub eligible: bool,
    pub grants: Option<Vec<ResetGrant>>,
}

#[derive(Debug, Deserialize)]
pub struct ResetGrant {
    pub id: Option<String>,
    pub label: Option<String>,
    pub resets_left: u64,
    pub ends_at: Option<String>,
    #[serde(default)]
    pub clears: Vec<String>,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Debug, Deserialize)]
pub struct UsageWindow {
    /// Percent used, 0 to 100.
    pub utilization: Option<f64>,
    /// ISO 8601.
    pub resets_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ModelWindow {
    pub display_name: String,
    pub utilization: Option<f64>,
    pub resets_at: Option<String>,
}

/// Usage credits past the plan's limits, in minor units of `currency`.
#[derive(Debug, Deserialize)]
pub struct ExtraUsage {
    #[serde(default)]
    pub is_enabled: bool,
    pub monthly_limit: Option<f64>,
    pub used_credits: Option<f64>,
    pub utilization: Option<f64>,
    pub currency: Option<String>,
    pub decimal_places: Option<i32>,
    #[serde(default)]
    pub spend_limit_reached: bool,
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
    /// `init`, `status`: the permission mode the session works in, by Claude Code's name.
    #[serde(rename = "permissionMode")]
    pub permission_mode: Option<String>,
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
    // `task_started`, `task_progress`, `task_updated`, `task_notification`: work
    // the agent started, a subagent's or a command's in the background.
    pub task_id: Option<String>,
    /// `task_updated`: what changed, its `status` included when it ended.
    pub patch: Option<TaskPatch>,
    pub tool_use_id: Option<String>,
    pub description: Option<String>,
    pub subagent_type: Option<String>,
    pub status: Option<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TaskPatch {
    pub status: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct McpServer {
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// The answer to `mcp_status`: how each of the session's servers is doing now.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatus {
    #[serde(default)]
    pub mcp_servers: Vec<McpServerStatus>,
}

#[derive(Debug, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub tools: Vec<McpTool>,
    /// Why it failed.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct McpTool {
    pub name: String,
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
    /// The kind of API error the message stands for, such as `usage_limit_reached`.
    pub api_error: Option<String>,
    pub api_error_params: Option<ApiErrorParams>,
}

#[derive(Debug, Deserialize)]
pub struct ApiErrorParams {
    /// With `usage_limit_reached`: which limit, and when it resets.
    pub rate_limit_info: Option<RateLimitInfo>,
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
    pub total_cost_usd: Option<f64>,
    pub usage: Option<TurnUsage>,
    /// The usage by model, keyed by the model's name: the models the session ran on.
    #[serde(default, rename = "modelUsage")]
    pub model_usage: serde_json::Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub output_tokens: u64,
}

impl TurnUsage {
    pub fn tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
            .saturating_add(self.output_tokens)
    }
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
