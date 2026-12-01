//! A conversation as the chat shows it, built from a session's [`Event`]s.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{Capabilities, ContextUsage, Event, ModelOption, PermissionRequest, PlanStep, ToolKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    /// A message from the user, with the labels of its attachments.
    User {
        text: String,
        attachments: Vec<String>,
    },
    Agent {
        text: String,
    },
    Tool(Box<Tool>),
    /// Something that happened to the conversation, such as the user stopping a turn.
    Notice {
        text: String,
    },
    Error {
        text: String,
        /// What the user can do about it, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub kind: ToolKind,
    pub summary: String,
    pub status: ToolStatus,
    pub output: Option<String>,
    /// The tool's own name, to show; see [`Tool::label`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// The MCP server the tool is from, if it is one's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// The tool's input, as the agent sent it (JSON); empty in threads saved
    /// before it was kept.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input: String,
}

impl Tool {
    /// The tool's name to show.
    pub fn label(&self) -> &str {
        if self.label.is_empty() { &self.name } else { &self.label }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// Waiting for the user to allow or deny it.
    Asking(PermissionRequest),
    Running,
    Done,
    Failed,
    Denied,
    /// The agent stopped, or the app quit, before it finished.
    Interrupted,
}

/// What the agent is doing during a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Nothing has come back since the user's message.
    Starting,
    /// Working out what to do next, between tools and text.
    Thinking,
    /// Writing its reply.
    Writing,
    /// Using a tool of this kind.
    Tool(ToolKind),
    /// Waiting for the user to allow a tool.
    Waiting,
}

#[derive(Debug, Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    /// Whether the agent is working on a turn.
    pub busy: bool,
    pub session_id: Option<String>,
    /// The model in use, as the agent names it.
    pub model: Option<String>,
    /// The effort level in use, if the agent says.
    pub effort: Option<String>,
    /// The models the user can switch to.
    pub models: Vec<ModelOption>,
    pub context: Option<ContextUsage>,
    /// The agent's plan for its work, as last set.
    pub plan: Vec<PlanStep>,
    /// What the session offers, once the agent has said.
    pub capabilities: Option<Capabilities>,
    /// Whether the agent began a block of text that has no item yet.
    text_started: bool,
}

impl Transcript {
    /// A transcript continuing `items` from an earlier run, whose agent is no
    /// longer running: what was still going on then was interrupted.
    pub fn restore(items: Vec<Item>) -> Self {
        let mut transcript = Self { items, ..Self::default() };
        transcript.interrupt();
        transcript
    }

    /// Marks the tool calls still running or waiting as interrupted.
    fn interrupt(&mut self) {
        for item in &mut self.items {
            if let Item::Tool(tool) = item
                && matches!(tool.status, ToolStatus::Running | ToolStatus::Asking(_))
            {
                tool.status = ToolStatus::Interrupted;
            }
        }
    }

    pub fn push_user(&mut self, text: String, attachments: Vec<String>) {
        self.items.push(Item::User { text, attachments });
        self.busy = true;
    }

    /// Records `event`; returns the index of the first item it changed, if any.
    pub fn apply(&mut self, event: Event) -> Option<usize> {
        match event {
            Event::Started { id, model, .. } => {
                self.session_id = Some(id);
                self.model = model;
                None
            }
            Event::TextStarted => {
                // The block gets its item with its first text, so an empty block shows nothing.
                self.text_started = true;
                None
            }
            Event::TextDelta(text) => {
                if !std::mem::take(&mut self.text_started)
                    && let Some(Item::Agent { text: current }) = self.items.last_mut()
                {
                    current.push_str(&text);
                    Some(self.items.len() - 1)
                } else {
                    Some(self.push(Item::Agent { text }))
                }
            }
            Event::ToolCall(call) => Some(self.push(Item::Tool(Box::new(Tool {
                id: call.id,
                name: call.name,
                kind: call.kind,
                summary: call.summary,
                status: ToolStatus::Running,
                output: None,
                label: call.label,
                server: call.server,
                input: call.input,
            })))),
            Event::ToolResult { id, output, is_error } => {
                let index = self.tool_index(Some(&id), None)?;
                let Item::Tool(tool) = &mut self.items[index] else { return None };
                if tool.status != ToolStatus::Denied {
                    tool.status = if is_error { ToolStatus::Failed } else { ToolStatus::Done };
                }
                tool.output = Some(output);
                Some(index)
            }
            Event::PermissionRequest(request) => {
                if let Some(index) = self.tool_index(request.tool_call_id.as_deref(), Some(&request.tool))
                    && let Item::Tool(tool) = &mut self.items[index]
                {
                    tool.status = ToolStatus::Asking(request);
                    return Some(index);
                }
                Some(self.push(Item::Tool(Box::new(Tool {
                    id: request.tool_call_id.clone().unwrap_or_default(),
                    name: request.tool.clone(),
                    kind: request.kind,
                    summary: request.summary.clone(),
                    output: None,
                    label: String::new(),
                    server: None,
                    input: request.input.clone(),
                    status: ToolStatus::Asking(request),
                }))))
            }
            Event::TurnFinished { error } => {
                self.busy = false;
                error.map(|error| self.push(Item::Error { text: error, hint: None }))
            }
            Event::Models(models) => {
                self.models = models;
                None
            }
            Event::Settings { model, effort } => {
                self.model = model.or(self.model.take());
                self.effort = effort.or(self.effort.take());
                None
            }
            Event::ContextUsage(usage) => {
                self.context = Some(usage);
                None
            }
            // The thread follows the move; the conversation doesn't change.
            Event::Capabilities(capabilities) => {
                self.capabilities = Some(capabilities);
                None
            }
            // The thinking, compactions and subagents show once the thread view has a place for them.
            Event::WorkspaceChanged { .. }
            | Event::ThinkingStarted
            | Event::ThinkingDelta(_)
            | Event::Compacted(_)
            | Event::SubagentStarted { .. }
            | Event::SubagentProgress { .. }
            | Event::SubagentFinished { .. }
            | Event::Subagent { .. } => None,
            Event::Plan(plan) => {
                self.plan = plan;
                None
            }
            Event::Exited { error } => {
                self.busy = false;
                self.interrupt();
                let error = error.unwrap_or_else(|| "The agent has stopped.".to_owned());
                Some(self.push(Item::Error { text: error, hint: None }))
            }
        }
    }

    /// The model in use among the ones the user can pick.
    pub fn current_model(&self) -> Option<&ModelOption> {
        let model = self.model.as_deref()?;
        self.models.iter().find(|option| option.model.as_deref() == Some(model) || option.id == model)
    }

    /// What the agent is doing now; `None` when it isn't working.
    pub fn activity(&self) -> Option<Activity> {
        if !self.busy {
            return None;
        }
        let tools = self.items.iter().rev().take_while(|item| !matches!(item, Item::User { .. }));
        let mut running = None;
        for item in tools {
            if let Item::Tool(tool) = item {
                match tool.status {
                    ToolStatus::Asking(_) => return Some(Activity::Waiting),
                    ToolStatus::Running if running.is_none() => running = Some(tool.kind),
                    _ => {}
                }
            }
        }
        if let Some(kind) = running {
            return Some(Activity::Tool(kind));
        }
        Some(match self.items.last() {
            Some(Item::User { .. }) | None => Activity::Starting,
            Some(Item::Agent { .. }) => Activity::Writing,
            Some(Item::Tool(_) | Item::Error { .. } | Item::Notice { .. }) => Activity::Thinking,
        })
    }

    /// Ends the turn the user stopped: whatever the agent reports for it is
    /// replaced by a notice, and what was still running is interrupted.
    pub fn stopped(&mut self) -> usize {
        self.busy = false;
        self.interrupt();
        self.push(Item::Notice { text: "Stopped".into() })
    }

    /// Records the user's answer to the permission request of the tool at `index`,
    /// returning the request to pass on to the agent.
    pub fn answer(&mut self, index: usize, allow: bool) -> Option<PermissionRequest> {
        let Some(Item::Tool(tool)) = self.items.get_mut(index) else { return None };
        let ToolStatus::Asking(request) = &tool.status else { return None };
        let request = request.clone();
        tool.status = if allow { ToolStatus::Running } else { ToolStatus::Denied };
        Some(request)
    }

    fn push(&mut self, item: Item) -> usize {
        self.items.push(item);
        self.items.len() - 1
    }

    /// The latest tool call with `id`; or without one, the latest running call of `name`.
    fn tool_index(&self, id: Option<&str>, name: Option<&str>) -> Option<usize> {
        self.items.iter().rposition(|item| match (item, id) {
            (Item::Tool(tool), Some(id)) => tool.id == id,
            (Item::Tool(tool), None) => Some(tool.name.as_str()) == name && tool.status == ToolStatus::Running,
            _ => false,
        })
    }
}

/// `text` with the paths in `folder` relative to it, for showing tool calls in a project.
pub fn relative_paths(text: &str, folder: &std::path::Path) -> String {
    let mut prefix = folder.to_string_lossy().into_owned();
    if prefix.is_empty() {
        return text.to_owned();
    }
    prefix.push(std::path::MAIN_SEPARATOR);
    text.replace(&prefix, "")
}

/// A token count the short way: 950, 26k, 386.9k, 1M.
#[allow(clippy::cast_precision_loss)]
pub fn tokens_label(tokens: u64) -> String {
    // Counts stay far below where f64 loses precision.
    let (value, unit) = match tokens {
        0..1_000 => return tokens.to_string(),
        1_000..1_000_000 => (tokens as f64 / 1_000., "k"),
        _ => (tokens as f64 / 1_000_000., "M"),
    };
    format!("{}{unit}", one_decimal(value))
}

/// `part` out of `whole` as a percentage: 58%, 35.1%, 0%.
#[allow(clippy::cast_precision_loss)]
pub fn percent_label(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "0%".to_owned();
    }
    format!("{}%", one_decimal(part as f64 * 100. / whole as f64))
}

/// `value` with one decimal, without a trailing `.0`.
fn one_decimal(value: f64) -> String {
    let text = format!("{:.1}", (value * 10.).round() / 10.);
    text.strip_suffix(".0").map_or_else(|| text.clone(), str::to_owned)
}

/// The files in pasted text, when it is only `file://` URIs, one per line, as
/// file managers copy files; `None` for any other text.
pub fn pasted_paths(text: &str) -> Option<Vec<PathBuf>> {
    let lines: Vec<&str> =
        text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
    if lines.is_empty() {
        return None;
    }
    lines
        .into_iter()
        .map(|line| {
            let path = line.strip_prefix("file://")?;
            // Only local files: `file:///path` or `file://localhost/path`.
            let path = path.strip_prefix("localhost").unwrap_or(path);
            path.starts_with('/').then(|| PathBuf::from(percent_decode(path)))
        })
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) =
                (bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex))
        {
            decoded.push(u8::try_from(high * 16 + low).unwrap_or(b'?'));
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_tokens_and_percentages() {
        assert_eq!(tokens_label(950), "950");
        assert_eq!(tokens_label(26_000), "26k");
        assert_eq!(tokens_label(386_912), "386.9k");
        assert_eq!(tokens_label(1_000_000), "1M");
        assert_eq!(percent_label(580_000, 1_000_000), "58%");
        assert_eq!(percent_label(351_000, 1_000_000), "35.1%");
        assert_eq!(percent_label(212, 1_000_000), "0%");
        assert_eq!(percent_label(1, 0), "0%");
    }

    #[test]
    fn pasted_file_uris_become_paths() {
        assert_eq!(
            pasted_paths("file:///home/me/My%20Notes.md\r\nfile://localhost/tmp/a.png\n"),
            Some(vec![PathBuf::from("/home/me/My Notes.md"), PathBuf::from("/tmp/a.png")])
        );
        assert_eq!(pasted_paths("copy\nfile:///tmp/a"), None);
        assert_eq!(pasted_paths("file://server/share/a"), None);
        assert_eq!(pasted_paths("   "), None);
    }

    fn request(tool_call_id: Option<&str>) -> PermissionRequest {
        PermissionRequest {
            id: "req".into(),
            tool_call_id: tool_call_id.map(str::to_owned),
            tool: "Bash".into(),
            kind: ToolKind::Run,
            summary: "ls".into(),
            input: "{}".into(),
            always: None,
        }
    }

    #[test]
    fn tools_saved_before_their_input_was_kept_still_load() {
        let saved =
            r#"{"type":"tool","id":"t","name":"Bash","kind":"run","summary":"ls","status":"done","output":"a"}"#;
        let Item::Tool(tool) = serde_json::from_str::<Item>(saved).unwrap() else { panic!() };
        assert_eq!((tool.label(), tool.input.as_str(), tool.server.as_deref()), ("Bash", "", None));
    }

    fn tool_call() -> Event {
        Event::ToolCall(crate::ToolCall {
            id: "t1".into(),
            name: "Bash".into(),
            label: "Bash".into(),
            server: None,
            kind: ToolKind::Run,
            summary: "ls".into(),
            input: r#"{"command":"ls"}"#.into(),
        })
    }

    #[test]
    fn a_stopped_turn_ends_with_a_notice() {
        let mut chat = Transcript::default();
        chat.push_user("hi".into(), Vec::new());
        chat.apply(tool_call());
        let notice = chat.stopped();
        assert!(!chat.busy);
        assert_eq!(chat.items[notice], Item::Notice { text: "Stopped".into() });
        assert!(matches!(&chat.items[1], Item::Tool(tool) if tool.status == ToolStatus::Interrupted));
        assert_eq!(chat.activity(), None);
    }

    #[test]
    fn restored_and_exited_turns_interrupt_running_tools() {
        let mut chat = Transcript::default();
        chat.push_user("hi".into(), Vec::new());
        chat.apply(tool_call());
        let restored = Transcript::restore(chat.items.clone());
        assert!(!restored.busy);
        assert!(matches!(&restored.items[1], Item::Tool(tool) if tool.status == ToolStatus::Interrupted));
        chat.apply(Event::Exited { error: None });
        assert!(matches!(&chat.items[1], Item::Tool(tool) if tool.status == ToolStatus::Interrupted));
    }

    #[test]
    fn keeps_the_model_effort_and_context() {
        let mut chat = Transcript::default();
        let opus = ModelOption {
            id: "opus".into(),
            model: Some("claude-opus-5-5".into()),
            name: "Opus 5.5".into(),
            efforts: vec![],
        };
        chat.apply(Event::Models(vec![opus.clone()]));
        chat.apply(Event::Started { id: "s".into(), model: Some("claude-opus-5-5".into()), folder: None });
        assert_eq!(chat.current_model(), Some(&opus));
        chat.apply(Event::Settings { model: None, effort: Some("high".into()) });
        assert_eq!((chat.model.as_deref(), chat.effort.as_deref()), (Some("claude-opus-5-5"), Some("high")));
        chat.apply(Event::Settings { model: Some("claude-sonnet-5-5".into()), effort: None });
        assert_eq!(chat.current_model(), None);
        assert_eq!(chat.effort.as_deref(), Some("high"));
        assert_eq!(chat.items, []);
    }

    #[test]
    fn follows_what_the_agent_is_doing() {
        let mut chat = Transcript::default();
        assert_eq!(chat.activity(), None);
        chat.push_user("hi".into(), Vec::new());
        assert_eq!(chat.activity(), Some(Activity::Starting));
        chat.apply(tool_call());
        assert_eq!(chat.activity(), Some(Activity::Tool(ToolKind::Run)));
        chat.apply(Event::PermissionRequest(request(Some("t1"))));
        assert_eq!(chat.activity(), Some(Activity::Waiting));
        chat.answer(1, true);
        chat.apply(Event::ToolResult { id: "t1".into(), output: String::new(), is_error: false });
        assert_eq!(chat.activity(), Some(Activity::Thinking));
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Done".into()));
        assert_eq!(chat.activity(), Some(Activity::Writing));
        chat.apply(Event::TurnFinished { error: None });
        assert_eq!(chat.activity(), None);
    }

    #[test]
    fn streams_text_into_one_reply_per_block() {
        let mut chat = Transcript::default();
        chat.push_user("hi".into(), Vec::new());
        assert!(chat.busy);
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Hel".into()));
        assert_eq!(chat.apply(Event::TextDelta("lo".into())), Some(1));
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Again".into()));
        chat.apply(Event::TurnFinished { error: None });
        assert!(!chat.busy);
        assert_eq!(
            chat.items,
            [
                Item::User { text: "hi".into(), attachments: Vec::new() },
                Item::Agent { text: "Hello".into() },
                Item::Agent { text: "Again".into() }
            ]
        );
    }

    #[test]
    fn shows_nothing_for_empty_text_blocks() {
        let mut chat = Transcript::default();
        assert_eq!(chat.apply(Event::TextStarted), None);
        chat.apply(tool_call());
        assert_eq!(chat.items.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn makes_paths_relative_to_the_project() {
        let folder = std::path::Path::new("/home/me/app");
        assert_eq!(relative_paths("/home/me/app/src/main.rs", folder), "src/main.rs");
        assert_eq!(relative_paths("cat /home/me/app/a /home/me/apple", folder), "cat a /home/me/apple");
    }

    #[test]
    fn asks_permission_on_the_tool_call_and_records_the_answer() {
        for id in [Some("t1"), None] {
            let mut chat = Transcript::default();
            chat.apply(tool_call());
            assert_eq!(chat.apply(Event::PermissionRequest(request(id))), Some(0));
            assert_eq!(chat.answer(0, false), Some(request(id)));
            assert_eq!(chat.answer(0, false), None);
            chat.apply(Event::ToolResult { id: "t1".into(), output: "denied".into(), is_error: true });
            let Item::Tool(tool) = &chat.items[0] else { panic!() };
            assert_eq!(tool.status, ToolStatus::Denied);
            assert_eq!(tool.output.as_deref(), Some("denied"));
        }
    }

    #[test]
    fn shows_permission_requests_without_a_tool_call() {
        let mut chat = Transcript::default();
        assert_eq!(chat.apply(Event::PermissionRequest(request(Some("t9")))), Some(0));
        assert!(matches!(&chat.items[0], Item::Tool(tool) if matches!(tool.status, ToolStatus::Asking(_))));
    }

    #[test]
    fn ends_with_the_reason_the_agent_stopped() {
        let mut chat = Transcript::default();
        chat.push_user("hi".into(), Vec::new());
        chat.apply(Event::Exited { error: Some("Not logged in".into()) });
        assert!(!chat.busy);
        assert_eq!(chat.items.last(), Some(&Item::Error { text: "Not logged in".into(), hint: None }));
    }
}
