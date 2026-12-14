//! `codex app-server`'s messages, as types: what the adapter reads. They
//! follow the schema `codex app-server generate-json-schema` writes, and
//! ignore every field they don't name, so newer versions keep working.

use serde::Deserialize;
use serde_json::Value;

/// One JSON-RPC line from the server: an answer to the app's request (`id`
/// with `result` or `error`), a notification (`method`), or a request of
/// its own (`id` and `method`).
#[derive(Debug, Default, Deserialize)]
pub struct Line {
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RpcError {
    #[serde(default)]
    pub message: String,
}

/// The answer to `thread/start` and `thread/resume`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadOpened {
    #[serde(default)]
    pub thread: Thread,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Thread {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub environments: Vec<Environment>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Environment {
    pub cwd: Option<String>,
}

/// The answer to `model/list`.
#[derive(Debug, Default, Deserialize)]
pub struct Models {
    #[serde(default)]
    pub data: Vec<Model>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub model: Option<String>,
    pub display_name: Option<String>,
    #[serde(default)]
    pub supported_reasoning_efforts: Vec<Effort>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub is_default: bool,
    pub default_reasoning_effort: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Effort {
    pub reasoning_effort: String,
}

/// `turn/started` and `turn/completed`.
#[derive(Debug, Default, Deserialize)]
pub struct TurnEvent {
    #[serde(default)]
    pub turn: Turn,
}

#[derive(Debug, Default, Deserialize)]
pub struct Turn {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub status: String,
    pub error: Option<TurnError>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnError {
    #[serde(default)]
    pub message: String,
    /// What kind of error, such as `usageLimitExceeded`: a name, or an object named by its one key.
    #[serde(default)]
    pub codex_error_info: Value,
}

impl TurnError {
    /// Whether the plan's usage limit refused the turn.
    pub fn is_usage_limit(&self) -> bool {
        match &self.codex_error_info {
            Value::String(kind) => kind == "usageLimitExceeded",
            Value::Object(kinds) => kinds.contains_key("usageLimitExceeded"),
            _ => false,
        }
    }
}

/// The answer to `account/rateLimits/read`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitsRead {
    /// Whether the plan's own usage is allowed now, credits aside.
    pub ordinary_usage_allowed: Option<bool>,
    pub rate_limits: Option<RateLimits>,
    /// Each limit, such as `codex`, by its id.
    #[serde(default)]
    pub rate_limits_by_limit_id: std::collections::BTreeMap<String, RateLimits>,
    pub rate_limit_reset_credits: Option<ResetCredits>,
    pub account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetCredits {
    pub available_count: u64,
    pub credits: Option<Vec<ResetCredit>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetCredit {
    pub id: String,
    pub reset_type: String,
    pub status: String,
    pub expires_at: Option<i64>,
    pub title: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResetOutcome {
    Reset,
    AlreadyRedeemed,
    NothingToReset,
    NoCredit,
}

#[derive(Debug, Deserialize)]
pub struct ResetResponse {
    pub outcome: ResetOutcome,
}

/// `account/rateLimits/updated`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitsUpdated {
    #[serde(default)]
    pub rate_limits: RateLimits,
}

/// One of the account's limits, with its two windows.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimits {
    pub limit_id: Option<String>,
    pub limit_name: Option<String>,
    pub primary: Option<RateWindow>,
    pub secondary: Option<RateWindow>,
    pub credits: Option<CreditsSnapshot>,
    pub plan_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateWindow {
    /// 0 to 100.
    pub used_percent: f64,
    pub window_duration_mins: Option<u64>,
    /// Unix seconds.
    pub resets_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditsSnapshot {
    #[serde(default)]
    pub has_credits: bool,
    #[serde(default)]
    pub unlimited: bool,
    /// A decimal number, as text.
    pub balance: Option<String>,
}

/// `item/started` and `item/completed`.
#[derive(Debug, Default, Deserialize)]
pub struct ItemEvent {
    #[serde(default)]
    pub item: Value,
}

/// The items the adapter shows; others are left out.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Item {
    AgentMessage {
        id: String,
        #[serde(default)]
        text: String,
    },
    Reasoning {
        id: String,
    },
    #[serde(rename_all = "camelCase")]
    CommandExecution {
        id: String,
        #[serde(default)]
        command: String,
        #[serde(default)]
        status: String,
        exit_code: Option<i64>,
        aggregated_output: Option<String>,
    },
    FileChange {
        id: String,
        #[serde(default)]
        changes: Vec<Change>,
        #[serde(default)]
        status: String,
    },
    McpToolCall {
        id: String,
        #[serde(default)]
        server: String,
        #[serde(default)]
        tool: String,
        #[serde(default)]
        arguments: Value,
        #[serde(default)]
        status: String,
        #[serde(default)]
        result: Value,
        #[serde(default)]
        error: Value,
    },
    WebSearch {
        id: String,
        #[serde(default)]
        query: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct Change {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub kind: Value,
    #[serde(default)]
    pub diff: String,
}

/// `item/agentMessage/delta` and the reasoning deltas.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Delta {
    #[serde(default)]
    pub item_id: String,
    #[serde(default)]
    pub delta: String,
}

/// `turn/plan/updated`.
#[derive(Debug, Default, Deserialize)]
pub struct PlanUpdated {
    #[serde(default)]
    pub plan: Vec<PlanStep>,
}

#[derive(Debug, Deserialize)]
pub struct PlanStep {
    #[serde(default)]
    pub step: String,
    #[serde(default)]
    pub status: String,
}

/// `thread/tokenUsage/updated`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    #[serde(default)]
    pub token_usage: Usage,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    #[serde(default)]
    pub last: Tokens,
    #[serde(default)]
    pub total: Tokens,
    pub model_context_window: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    #[serde(default)]
    pub total_tokens: Option<u64>,
}

/// `item/commandExecution/requestApproval`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandApproval {
    #[serde(default)]
    pub item_id: String,
    pub command: Option<String>,
    pub reason: Option<String>,
    /// A rule for commands like this one, to allow them from now on.
    pub proposed_execpolicy_amendment: Option<Vec<String>>,
}

/// `item/fileChange/requestApproval`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileApproval {
    #[serde(default)]
    pub item_id: String,
    pub reason: Option<String>,
}

/// `mcpServer/elicitation/request`, which asks before an MCP tool runs.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Elicitation {
    #[serde(default)]
    pub server_name: String,
    #[serde(default)]
    pub message: String,
    #[serde(rename = "_meta", default)]
    pub meta: ElicitationMeta,
}

#[derive(Debug, Default, Deserialize)]
pub struct ElicitationMeta {
    #[serde(default)]
    pub codex_approval_kind: String,
    #[serde(default)]
    pub tool_name: String,
    #[serde(default)]
    pub tool_params: Value,
}

/// The answer to `skills/list`.
#[derive(Debug, Default, Deserialize)]
pub struct SkillsList {
    #[serde(default)]
    pub data: Vec<SkillsEntry>,
}

#[derive(Debug, Default, Deserialize)]
pub struct SkillsEntry {
    #[serde(default)]
    pub skills: Vec<Skill>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub short_description: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

/// The answer to `mcpServerStatus/list`.
#[derive(Debug, Default, Deserialize)]
pub struct McpStatusList {
    #[serde(default)]
    pub data: Vec<McpServerStatus>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub name: String,
    pub runtime_status: Option<String>,
    #[serde(default)]
    pub auth_status: String,
    #[serde(default)]
    pub tools: serde_json::Map<String, Value>,
    /// Why it failed to start, from its startup status.
    #[serde(default, skip)]
    pub error: Option<String>,
    /// The sign-in has run out: from its startup status.
    #[serde(default, skip)]
    pub reauthenticate: bool,
}

/// `mcpServer/startupStatus/updated`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStartup {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub failure_reason: Option<String>,
}

/// `thread/compacted`.
#[derive(Debug, Default, Deserialize)]
pub struct Compacted {}
