//! A conversation as the chat shows it, built from a session's [`Event`]s.

use crate::core::agent::{Event, PermissionRequest};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    User(String),
    Agent(String),
    Tool(Tool),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub status: ToolStatus,
    pub output: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    /// Waiting for the user to allow or deny it.
    Asking(PermissionRequest),
    Running,
    Done,
    Failed,
    Denied,
}

#[derive(Debug, Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    /// Whether the agent is working on a turn.
    pub busy: bool,
    /// Whether the agent's process has ended; nothing more can be sent.
    pub ended: bool,
    pub session_id: Option<String>,
    pub model: Option<String>,
    /// Whether the agent began a block of text that has no item yet.
    text_started: bool,
}

impl Transcript {
    pub fn push_user(&mut self, text: String) {
        self.items.push(Item::User(text));
        self.busy = true;
    }

    /// Records `event`; returns the index of the first item it changed, if any.
    pub fn apply(&mut self, event: Event) -> Option<usize> {
        match event {
            Event::Started { id, model } => {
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
                    && let Some(Item::Agent(current)) = self.items.last_mut()
                {
                    current.push_str(&text);
                    Some(self.items.len() - 1)
                } else {
                    Some(self.push(Item::Agent(text)))
                }
            }
            Event::ToolCall { id, name, summary } => {
                Some(self.push(Item::Tool(Tool { id, name, summary, status: ToolStatus::Running, output: None })))
            }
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
                Some(self.push(Item::Tool(Tool {
                    id: request.tool_call_id.clone().unwrap_or_default(),
                    name: request.tool.clone(),
                    summary: request.summary.clone(),
                    status: ToolStatus::Asking(request),
                    output: None,
                })))
            }
            Event::TurnFinished { error } => {
                self.busy = false;
                error.map(|error| self.push(Item::Error(error)))
            }
            Event::Exited { error } => {
                self.busy = false;
                self.ended = true;
                let error = error.unwrap_or_else(|| "The agent has stopped.".to_owned());
                Some(self.push(Item::Error(error)))
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tool_call_id: Option<&str>) -> PermissionRequest {
        PermissionRequest {
            id: "req".into(),
            tool_call_id: tool_call_id.map(str::to_owned),
            tool: "Bash".into(),
            summary: "ls".into(),
            input: "{}".into(),
        }
    }

    fn tool_call() -> Event {
        Event::ToolCall { id: "t1".into(), name: "Bash".into(), summary: "ls".into() }
    }

    #[test]
    fn streams_text_into_one_reply_per_block() {
        let mut chat = Transcript::default();
        chat.push_user("hi".into());
        assert!(chat.busy);
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Hel".into()));
        assert_eq!(chat.apply(Event::TextDelta("lo".into())), Some(1));
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Again".into()));
        chat.apply(Event::TurnFinished { error: None });
        assert!(!chat.busy);
        assert_eq!(chat.items, [Item::User("hi".into()), Item::Agent("Hello".into()), Item::Agent("Again".into())]);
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
        assert!(matches!(&chat.items[0], Item::Tool(Tool { status: ToolStatus::Asking(_), .. })));
    }

    #[test]
    fn ends_with_the_reason_the_agent_stopped() {
        let mut chat = Transcript::default();
        chat.push_user("hi".into());
        chat.apply(Event::Exited { error: Some("Not logged in".into()) });
        assert!(chat.ended && !chat.busy);
        assert_eq!(chat.items.last(), Some(&Item::Error("Not logged in".into())));
    }
}
