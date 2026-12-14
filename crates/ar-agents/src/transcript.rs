//! A conversation as the chat shows it, built from a session's [`Event`]s.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::decision::Reply;
use crate::{
    Answer, Capabilities, ContextUsage, Event, ModelOption, PermissionRequest, PlanStep, Prompt, PromptAnswer,
    Question, ToolKind,
};

/// The current time in Unix seconds, as items keep it.
fn now() -> Option<i64> {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_secs()).ok()
}

// Serde's `skip_serializing_if` takes a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_typed(origin: &crate::delivery::Origin) -> bool {
    *origin == crate::delivery::Origin::User
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    /// A message from the user, with the labels of its attachments.
    User {
        text: String,
        attachments: Vec<String>,
        /// The images that went with it, as files kept with the thread.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<PathBuf>,
        /// Where the agent's conversation goes back to, to take this message
        /// back; `None` when that isn't known, as in older threads.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rewind: Option<Rewind>,
        /// Who it's from: the user, or the app for them (a task, a worker's report).
        #[serde(default, skip_serializing_if = "is_typed")]
        origin: crate::delivery::Origin,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cards: Vec<crate::delivery::MessageCard>,
        /// When it was sent, in Unix seconds; `None` in threads saved before
        /// it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<i64>,
    },
    Agent {
        text: String,
        /// When its first text came, in Unix seconds: when the work before
        /// it ended. `None` in threads saved before it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<i64>,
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
    /// What the agent thought before it went on. Agents may keep the text to
    /// themselves, so it can be empty.
    Thinking {
        text: String,
        /// How long it thought, once it's done.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u64>,
    },
    /// The conversation so far was summarized to free up context.
    Compacted {
        manual: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
    },
    /// The agent's session gave way to a fresh one here: a bot's full or old
    /// session to its next, or the thread's agent to another that carries it
    /// on (`continued`). What was done to hand over isn't in the
    /// conversation: only this marks it.
    FreshSession {
        /// The bot's name then.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        bot: String,
        /// What the fresh session started with as its first message: what the
        /// bot wrote for it, or what the app told the agent taking over; none
        /// when it starts from the bot's memory alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handoff: Option<String>,
        /// When the earlier session ended, in Unix seconds; `None` in threads
        /// saved before it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<i64>,
        /// Set when the fresh session is another agent's or model's, which
        /// carries the thread on: the conversation says with whom, and why.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continued: Option<Continued>,
    },
}

/// A thread going on with another agent or model, as its conversation marks it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continued {
    /// Who it goes on with, as shown: "Claude Opus 5.5".
    pub with: String,
    /// Who worked on it until then: "Codex".
    pub from: String,
    /// Why, when known: "Codex reached its usage limit".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Continued {
    /// The mark as one line: who carries on, and why.
    pub fn label(&self) -> String {
        match self.reason.as_deref().map(str::trim).filter(|reason| !reason.is_empty()) {
            Some(reason) => format!("Continued with {} · {reason}", self.with),
            None => format!("Continued with {}", self.with),
        }
    }
}

/// Where an agent's conversation goes back to, to take a message back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rewind {
    /// Its beginning: the message was the first.
    Start,
    /// Just after the agent's message with this id.
    After(String),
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
    /// The subagent the call started, and what it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<SubagentRun>,
    /// The questions the call asked the user, and how they were answered,
    /// once they no longer wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<Asked>,
}

/// Questions the agent asked through a tool call, kept with their answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub questions: Vec<Question>,
    /// The answer to each question, in order; `None` when they were skipped
    /// or the turn ended first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<Answer>>,
}

impl Asked {
    /// The questions `request` asks, unanswered; `None` when it asks none.
    fn unanswered(request: &PermissionRequest) -> Option<Self> {
        match &request.prompt {
            Some(Prompt::Questions { questions }) => Some(Self { questions: questions.clone(), answers: None }),
            _ => None,
        }
    }
}

/// A subagent's work, under the tool call that started it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRun {
    /// Which subagent, when the agent says.
    pub kind: Option<String>,
    pub description: String,
    /// What it's doing now, as it last said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    /// Its own tool calls, in order.
    #[serde(default)]
    pub calls: Vec<Tool>,
    #[serde(default)]
    pub finished: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Tool {
    /// A call that has just started.
    pub fn started(call: crate::ToolCall) -> Self {
        Self {
            id: call.id,
            name: call.name,
            kind: call.kind,
            summary: call.summary,
            status: ToolStatus::Running,
            output: None,
            label: call.label,
            server: call.server,
            input: call.input,
            subagent: None,
            asked: None,
        }
    }

    /// Records the call's result.
    fn finish(&mut self, output: String, is_error: bool) {
        if self.status != ToolStatus::Denied {
            self.status = if is_error { ToolStatus::Failed } else { ToolStatus::Done };
        }
        self.output = Some(output);
    }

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
    /// Questions asked before the app quit, which the user still answers (or
    /// skips): `asked` is `None` while they wait, and holds the decision once
    /// made. The agent gets it with its resume message, not as a live request.
    Held(PermissionRequest),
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
    /// A bot handing over to its next session, out of the conversation: the
    /// thread's runner says so, the transcript never does.
    HandingOver,
}

#[derive(Debug, Default)]
pub struct Transcript {
    /// The items at hand: the conversation's newest, from [`Self::offset`] on.
    /// Indices into it are the items' places less the offset.
    pub items: Vec<Item>,
    /// How many of the conversation's first items aren't at hand (a long
    /// thread opens with only its newest; earlier ones come as they're needed).
    pub offset: usize,
    /// Whether the agent is working on a turn.
    pub busy: bool,
    pub session_id: Option<String>,
    /// The agent's last message the conversation can be rewound to.
    pub checkpoint: Option<String>,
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
    /// When the thinking in progress began.
    thinking_since: Option<std::time::Instant>,
}

impl Transcript {
    /// A transcript continuing `items` from an earlier run, whose agent is no
    /// longer running: what was still going on then was interrupted.
    pub fn restore(items: Vec<Item>) -> Self {
        Self::restore_from(0, items)
    }

    /// [`Self::restore`] with only the conversation's items from place `offset` on.
    pub fn restore_from(offset: usize, items: Vec<Item>) -> Self {
        Self::restore_holding(offset, items, false)
    }

    /// [`Self::restore_from`], where the questions that waited stay for the
    /// user to answer (when `hold_questions`), to go to the agent as it resumes.
    pub fn restore_holding(offset: usize, items: Vec<Item>, hold_questions: bool) -> Self {
        let mut transcript = Self { items, offset, ..Self::default() };
        transcript.interrupt(hold_questions);
        transcript
    }

    /// Puts `earlier`, the items just before those at hand, in front of them.
    pub fn prepend(&mut self, earlier: Vec<Item>) {
        self.offset = self.offset.saturating_sub(earlier.len());
        self.items.splice(0..0, earlier);
    }

    /// The conversation's whole length.
    pub fn len(&self) -> usize {
        self.offset + self.items.len()
    }

    /// Whether the conversation has no items.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Marks the tool calls still running or waiting as interrupted, a
    /// subagent's too.
    fn interrupt(&mut self, hold_questions: bool) {
        fn stop(tool: &mut Tool) {
            if let ToolStatus::Asking(request) | ToolStatus::Held(request) = &tool.status {
                // Its questions stay on record, unanswered.
                tool.asked = Asked::unanswered(request);
            }
            if matches!(tool.status, ToolStatus::Running | ToolStatus::Asking(_) | ToolStatus::Held(_)) {
                tool.status = ToolStatus::Interrupted;
            }
            if let Some(run) = &mut tool.subagent {
                run.calls.iter_mut().for_each(stop);
            }
        }
        for item in &mut self.items {
            if let Item::Tool(tool) = item {
                match &tool.status {
                    ToolStatus::Held(_) if hold_questions => {}
                    ToolStatus::Asking(request) if hold_questions && Asked::unanswered(request).is_some() => {
                        tool.status = ToolStatus::Held(request.clone());
                        tool.asked = None;
                    }
                    _ => stop(tool),
                }
            }
        }
    }

    /// Where the agent's conversation goes back to, to take back the user's
    /// message at `index`; `None` when that isn't known, or the message is
    /// from before a fresh session, whose conversation never held it.
    pub fn rewind_point(&self, index: usize) -> Option<&Rewind> {
        let Some(Item::User { rewind: Some(rewind), .. }) = self.items.get(index) else { return None };
        let fresh_since = self.items[index..].iter().any(|item| matches!(item, Item::FreshSession { .. }));
        (!fresh_since).then_some(rewind)
    }

    /// Takes back the user's message at `index` and what followed it;
    /// returns where the agent's conversation goes back to, or `None` (and
    /// changes nothing) when it can't ([`Self::rewind_point`]).
    pub fn rewind(&mut self, index: usize) -> Option<Rewind> {
        let rewind = self.rewind_point(index)?.clone();
        self.items.truncate(index);
        self.busy = false;
        match &rewind {
            Rewind::After(id) => self.checkpoint = Some(id.clone()),
            Rewind::Start => {
                self.checkpoint = None;
                self.session_id = None;
            }
        }
        Some(rewind)
    }

    /// The last message of the user's own, which updates sent with it
    /// (shown as an item right after it) don't take the place of.
    pub fn last_message_index(&self) -> Option<usize> {
        use crate::delivery::Origin;
        let last = self.items.iter().rposition(|item| matches!(item, Item::User { .. }))?;
        let own = |index: usize| matches!(self.items.get(index), Some(Item::User { origin: Origin::User, .. }));
        Some(if !own(last) && last > 0 && own(last - 1) { last - 1 } else { last })
    }

    pub fn push_user(
        &mut self,
        text: String,
        attachments: Vec<String>,
        images: Vec<PathBuf>,
        origin: crate::delivery::Origin,
        cards: Vec<crate::delivery::MessageCard>,
    ) {
        let replied = self.offset > 0 || self.items.iter().any(|item| !matches!(item, Item::User { .. }));
        let rewind = match &self.checkpoint {
            Some(id) => Some(Rewind::After(id.clone())),
            // Nothing from the agent yet: taking the message back starts over.
            None if !replied && self.session_id.is_none() => Some(Rewind::Start),
            None => None,
        };
        self.items.push(Item::User { text, attachments, images, rewind, origin, cards, at: now() });
        self.busy = true;
    }

    /// Adds a message the agent took into its turn ([`crate::Event::Steered`]).
    /// The conversation can't go back to just before it: that would cut
    /// the turn in the middle.
    pub fn push_steered(
        &mut self,
        text: String,
        attachments: Vec<String>,
        images: Vec<PathBuf>,
        origin: crate::delivery::Origin,
        cards: Vec<crate::delivery::MessageCard>,
    ) {
        self.end_thinking();
        self.items.push(Item::User { text, attachments, images, rewind: None, origin, cards, at: now() });
        self.busy = true;
    }

    /// Records `event`; returns the index of the first item it changed, if any.
    pub fn apply(&mut self, event: Event) -> Option<usize> {
        // What the agent does after thinking ends the thinking.
        let thought = match &event {
            Event::TextStarted
            | Event::TextDelta(_)
            | Event::ToolCall(_)
            | Event::PermissionRequest(_)
            | Event::TurnFinished { .. }
            | Event::Exited { .. }
            | Event::ThinkingStarted => self.end_thinking(),
            _ => None,
        };
        // The agent at work with no message that started it went on by itself,
        // as when work it left running in the background ended: it's busy again.
        if matches!(
            event,
            Event::TextStarted
                | Event::TextDelta(_)
                | Event::ThinkingStarted
                | Event::ThinkingDelta(_)
                | Event::ToolCall(_)
        ) {
            self.busy = true;
        }
        let changed = self.apply_event(event);
        match (thought, changed) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Times the thinking in progress, if there is one; returns its index.
    fn end_thinking(&mut self) -> Option<usize> {
        let since = self.thinking_since.take()?;
        let index = self.items.iter().rposition(|item| matches!(item, Item::Thinking { seconds: None, .. }))?;
        if let Item::Thinking { seconds, .. } = &mut self.items[index] {
            *seconds = Some(since.elapsed().as_secs());
        }
        Some(index)
    }

    /// Changes the subagent run of the call `id`; returns the call's index.
    fn subagent(&mut self, id: &str, change: impl FnOnce(&mut SubagentRun)) -> Option<usize> {
        let index = self.tool_index(Some(id), None)?;
        let Item::Tool(tool) = &mut self.items[index] else { return None };
        change(tool.subagent.get_or_insert_with(SubagentRun::default));
        Some(index)
    }

    /// Records what a subagent did under the call `id` that started it.
    fn subagent_event(&mut self, id: &str, event: Event) -> Option<usize> {
        match event {
            Event::ToolCall(call) => self.subagent(id, |run| run.calls.push(Tool::started(call))),
            Event::ToolResult { id: call, output, is_error } => {
                // A subagent's call the user was asked about also has a card of its own.
                let asked = self.tool_index(Some(&call), None);
                if let Some(asked) = asked
                    && let Item::Tool(tool) = &mut self.items[asked]
                {
                    tool.finish(output.clone(), is_error);
                }
                let changed = self.subagent(id, |run| {
                    if let Some(tool) = run.calls.iter_mut().rev().find(|tool| tool.id == call) {
                        tool.finish(output, is_error);
                    }
                });
                match (asked, changed) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            }
            _ => None,
        }
    }

    /// Records `event`, after the thinking it ends.
    fn apply_event(&mut self, event: Event) -> Option<usize> {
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
                    && let Some(Item::Agent { text: current, .. }) = self.items.last_mut()
                {
                    current.push_str(&text);
                    Some(self.items.len() - 1)
                } else {
                    Some(self.push(Item::Agent { text, at: now() }))
                }
            }
            Event::ToolCall(call) => Some(self.push(Item::Tool(Box::new(Tool::started(call))))),
            Event::ToolResult { id, output, is_error } => {
                let index = self.tool_index(Some(&id), None)?;
                let Item::Tool(tool) = &mut self.items[index] else { return None };
                tool.finish(output, is_error);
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
                    subagent: None,
                    asked: None,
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
            // The app keeps the usage and the thread its mode, and the delivery follows a message sent
            // into the turn (which joins the conversation as it's taken in): the conversation doesn't change.
            Event::WorkspaceChanged { .. }
            | Event::WorkUsage(_)
            | Event::ModelsUsed(_)
            | Event::Usage(_)
            | Event::LimitResetApplied(_)
            | Event::PermissionMode(_)
            | Event::Steered { .. }
            | Event::BackgroundWork { .. } => None,
            Event::ThinkingStarted => {
                self.thinking_since = Some(std::time::Instant::now());
                Some(self.push(Item::Thinking { text: String::new(), seconds: None }))
            }
            Event::ThinkingDelta(more) => match self.items.last_mut() {
                Some(Item::Thinking { text, seconds: None }) => {
                    text.push_str(&more);
                    Some(self.items.len() - 1)
                }
                _ => None,
            },
            Event::Compacted(compaction) => Some(self.push(Item::Compacted {
                manual: compaction.manual,
                tokens_before: compaction.tokens_before,
                tokens_after: compaction.tokens_after,
            })),
            Event::SubagentStarted { tool_call_id, subagent, description } => self.subagent(&tool_call_id, |run| {
                run.kind = subagent;
                run.description = description;
            }),
            Event::SubagentProgress { tool_call_id, description } => {
                self.subagent(&tool_call_id, |run| run.progress = Some(description))
            }
            Event::SubagentFinished { tool_call_id, error } => self.subagent(&tool_call_id, |run| {
                run.finished = true;
                run.error = error;
            }),
            Event::Subagent { tool_call_id, event } => self.subagent_event(&tool_call_id, *event),
            Event::Plan(plan) => {
                self.plan = plan;
                None
            }
            Event::Checkpoint { id } => {
                self.checkpoint = Some(id);
                None
            }
            Event::Exited { error } => {
                self.busy = false;
                self.interrupt(false);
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
            // Nothing has come back yet for the message, or for a fresh session's handoff.
            Some(Item::User { .. } | Item::FreshSession { .. }) | None => Activity::Starting,
            Some(Item::Agent { .. }) => Activity::Writing,
            Some(
                Item::Tool(_)
                | Item::Error { .. }
                | Item::Notice { .. }
                | Item::Thinking { .. }
                | Item::Compacted { .. },
            ) => Activity::Thinking,
        })
    }

    /// The agent's last reply among the items at hand.
    pub fn last_reply(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Agent { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
    }

    /// Whether the agent's session started with what it wrote for itself at
    /// the end of the one before ([`Item::FreshSession`]), as far as the
    /// items at hand say.
    pub fn began_with_handoff(&self) -> bool {
        self.items.iter().rev().find_map(|item| match item {
            Item::FreshSession { handoff, .. } => Some(handoff.is_some()),
            _ => None,
        }) == Some(true)
    }

    /// Forgets the agent's session, for a thread that goes on with another
    /// agent or model: its id, where it could be rewound to, and what it
    /// said of itself (its model, effort, models, context and what it offers).
    /// The conversation and the plan stay.
    pub fn forget_session(&mut self) {
        self.busy = false;
        self.interrupt(false);
        self.session_id = None;
        self.checkpoint = None;
        self.model = None;
        self.effort = None;
        self.models.clear();
        self.context = None;
        self.capabilities = None;
        self.text_started = false;
        self.thinking_since = None;
    }

    /// Ends the turn the user stopped: whatever the agent reports for it is
    /// replaced by a notice, and what was still running is interrupted.
    pub fn stopped(&mut self) -> usize {
        self.stopped_with("Stopped".into())
    }

    /// Ends a stopped turn as [`Self::stopped`] does, with `notice` saying
    /// who stopped it, such as "Stopped by Hubie: pausing all work".
    pub fn stopped_with(&mut self, notice: String) -> usize {
        self.busy = false;
        self.interrupt(false);
        self.push(Item::Notice { text: notice })
    }

    /// Where the tool call waiting on request `id` is, and the request, if one still waits on it.
    pub fn asking(&self, id: &str) -> Option<(usize, &PermissionRequest)> {
        self.items.iter().enumerate().rev().find_map(|(index, item)| match item {
            Item::Tool(tool) => match &tool.status {
                ToolStatus::Asking(request) if request.id == id => Some((index, request)),
                _ => None,
            },
            _ => None,
        })
    }

    /// Where the questions that wait for the user's answer, from before the
    /// app restarted, are; and their requests.
    pub fn held_questions(&self) -> impl Iterator<Item = (usize, &PermissionRequest)> {
        self.items.iter().enumerate().filter_map(|(index, item)| match item {
            Item::Tool(tool) => match (&tool.status, &tool.asked) {
                (ToolStatus::Held(request), None) => Some((index, request)),
                _ => None,
            },
            _ => None,
        })
    }

    /// Whether questions from before the restart still wait for the user.
    pub fn holds_questions(&self) -> bool {
        self.held_questions().next().is_some()
    }

    /// Where held request `id` is, while it waits.
    pub fn held_at(&self, id: &str) -> Option<(usize, &PermissionRequest)> {
        self.held_questions().find(|(_, request)| request.id == id)
    }

    /// Records the user's `reply` to the held questions at `index`; the
    /// request, when they were waiting.
    pub fn decide_held(&mut self, index: usize, reply: &Reply) -> Option<PermissionRequest> {
        let Some(Item::Tool(tool)) = self.items.get_mut(index) else { return None };
        let ToolStatus::Held(request) = &tool.status else { return None };
        if tool.asked.is_some() {
            return None;
        }
        let request = request.clone();
        let answers = match reply {
            Reply::Prompt(PromptAnswer::Answers(answers)) => Some(answers.clone()),
            _ => None,
        };
        tool.asked = Asked::unanswered(&request).map(|asked| Asked { answers, ..asked });
        Some(request)
    }

    /// Takes the decisions made on held questions, to send them to the
    /// agent: those answered are done, those skipped denied.
    pub fn take_held_decisions(&mut self) -> Vec<Asked> {
        let mut taken = Vec::new();
        for item in &mut self.items {
            let Item::Tool(tool) = item else { continue };
            let (ToolStatus::Held(_), Some(asked)) = (&tool.status, &tool.asked) else { continue };
            tool.status = if asked.answers.is_some() { ToolStatus::Done } else { ToolStatus::Denied };
            taken.push(asked.clone());
        }
        taken
    }

    /// Gives up on the held questions, answered or not: they're cut short.
    pub fn drop_held(&mut self) {
        for item in &mut self.items {
            let Item::Tool(tool) = item else { continue };
            if let ToolStatus::Held(request) = &tool.status {
                tool.asked = Asked::unanswered(request);
                tool.status = ToolStatus::Interrupted;
            }
        }
    }

    /// The requests the agent waits on, oldest first.
    pub fn requests(&self) -> impl Iterator<Item = &PermissionRequest> {
        self.items.iter().filter_map(|item| match item {
            Item::Tool(tool) => match &tool.status {
                ToolStatus::Asking(request) => Some(request),
                _ => None,
            },
            _ => None,
        })
    }

    /// Records `reply` to the request of the tool at `index`, returning the
    /// request to pass on to the agent. Questions are kept with their answers.
    pub fn answer(&mut self, index: usize, reply: &Reply) -> Option<PermissionRequest> {
        let Some(Item::Tool(tool)) = self.items.get_mut(index) else { return None };
        let ToolStatus::Asking(request) = &tool.status else { return None };
        let request = request.clone();
        tool.asked = Asked::unanswered(&request).map(|asked| Asked {
            answers: match reply {
                Reply::Prompt(PromptAnswer::Answers(answers)) => Some(answers.clone()),
                _ => None,
            },
            ..asked
        });
        tool.status = if reply.allows() { ToolStatus::Running } else { ToolStatus::Denied };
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

/// `text` with the paths in `folder` relative to it, for showing tool calls in a repo.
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
            prompt: None,
        }
    }

    #[test]
    fn tools_saved_before_their_input_was_kept_still_load() {
        let saved =
            r#"{"type":"tool","id":"t","name":"Bash","kind":"run","summary":"ls","status":"done","output":"a"}"#;
        let Item::Tool(tool) = serde_json::from_str::<Item>(saved).unwrap() else { panic!() };
        assert_eq!((tool.label(), tool.input.as_str(), tool.server.as_deref()), ("Bash", "", None));
    }

    #[test]
    fn thinking_is_timed_and_ends_with_what_comes_next() {
        let mut chat = Transcript::default();
        chat.push_user("hi".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        assert_eq!(chat.apply(Event::ThinkingStarted), Some(1));
        assert_eq!(chat.apply(Event::ThinkingDelta("Let me see".into())), Some(1));
        assert_eq!(chat.activity(), Some(Activity::Thinking));
        assert_eq!(chat.apply(Event::TextStarted), Some(1));
        chat.apply(Event::TextDelta("Hello".into()));
        assert!(matches!(&chat.items[1], Item::Thinking { text, seconds: Some(_) } if text == "Let me see"));
        assert!(matches!(&chat.items[2], Item::Agent { text, .. } if text == "Hello"));
        chat.apply(Event::Compacted(crate::Compaction { manual: true, tokens_before: Some(9), tokens_after: Some(2) }));
        assert!(matches!(
            chat.items[3],
            Item::Compacted { manual: true, tokens_before: Some(9), tokens_after: Some(2) }
        ));
    }

    #[test]
    fn a_subagents_calls_go_under_the_call_that_started_it() {
        let mut chat = Transcript::default();
        chat.push_user("count".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        let call = |id: &str, name: &str| crate::ToolCall {
            id: id.into(),
            name: name.into(),
            label: name.into(),
            server: None,
            kind: ToolKind::Delegate,
            summary: String::new(),
            input: "{}".into(),
        };
        let under = |event: Event| Event::Subagent { tool_call_id: "task".into(), event: Box::new(event) };
        chat.apply(Event::ToolCall(call("task", "Agent")));
        chat.apply(Event::SubagentStarted {
            tool_call_id: "task".into(),
            subagent: Some("general-purpose".into()),
            description: "Count lines".into(),
        });
        assert_eq!(chat.apply(under(Event::ToolCall(call("inner", "Bash")))), Some(1));
        chat.apply(Event::SubagentProgress { tool_call_id: "task".into(), description: "Counting".into() });
        assert_eq!(
            chat.apply(under(Event::ToolResult { id: "inner".into(), output: "2".into(), is_error: false })),
            Some(1)
        );
        chat.apply(Event::SubagentFinished { tool_call_id: "task".into(), error: None });
        assert_eq!(chat.items.len(), 2, "the subagent's call isn't a card of its own");
        let Item::Tool(task) = &chat.items[1] else { panic!() };
        let run = task.subagent.as_ref().unwrap();
        assert_eq!(
            (run.kind.as_deref(), run.description.as_str(), run.progress.as_deref()),
            (Some("general-purpose"), "Count lines", Some("Counting"))
        );
        assert_eq!((run.calls.len(), run.calls[0].status.clone(), run.finished), (1, ToolStatus::Done, true));
        // Saved and read back as it was.
        let saved = serde_json::to_string(&chat.items[1]).unwrap();
        assert_eq!(serde_json::from_str::<Item>(&saved).unwrap(), chat.items[1]);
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
        chat.push_user("hi".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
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
        chat.push_user("hi".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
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
        chat.push_user("hi".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        assert_eq!(chat.activity(), Some(Activity::Starting));
        chat.apply(tool_call());
        assert_eq!(chat.activity(), Some(Activity::Tool(ToolKind::Run)));
        chat.apply(Event::PermissionRequest(request(Some("t1"))));
        assert_eq!(chat.activity(), Some(Activity::Waiting));
        chat.answer(1, &Reply::Permission(true));
        chat.apply(Event::ToolResult { id: "t1".into(), output: String::new(), is_error: false });
        assert_eq!(chat.activity(), Some(Activity::Thinking));
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Done".into()));
        assert_eq!(chat.activity(), Some(Activity::Writing));
        chat.apply(Event::TurnFinished { error: None });
        assert_eq!(chat.activity(), None);
    }

    #[test]
    fn a_window_of_the_newest_items_grows_earlier_ones_in_front() {
        let agent = |text: &str| Item::Agent { text: text.into(), at: None };
        let mut transcript = Transcript::restore_from(3, vec![agent("d"), agent("e")]);
        assert_eq!((transcript.len(), transcript.offset), (5, 3));
        transcript.prepend(vec![agent("b"), agent("c")]);
        assert_eq!((transcript.offset, transcript.items[0].clone()), (1, agent("b")));
        // Earlier items mean the agent has replied: a new message can't start over.
        transcript.push_user("more".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        assert!(matches!(transcript.items.last(), Some(Item::User { rewind: None, .. })));
    }

    #[test]
    fn takes_a_message_back_to_the_agents_reply_before_it() {
        let mut chat = Transcript::default();
        chat.push_user("first".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        chat.apply(Event::Started { id: "s1".into(), model: None, folder: None });
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("OK".into()));
        chat.apply(Event::Checkpoint { id: "a1".into() });
        chat.apply(Event::TurnFinished { error: None });
        chat.push_user("second".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        chat.apply(Event::Checkpoint { id: "a2".into() });
        assert_eq!(chat.rewind(2), Some(Rewind::After("a1".into())));
        assert_eq!(chat.items.len(), 2);
        assert_eq!(chat.checkpoint.as_deref(), Some("a1"));
        // The first message goes back to the start, without a session.
        assert_eq!(chat.rewind(0), Some(Rewind::Start));
        assert!(chat.items.is_empty() && chat.session_id.is_none() && chat.checkpoint.is_none());
        // Not to a message that isn't the user's.
        let mut chat = Transcript::restore(vec![Item::Agent { text: "hi".into(), at: None }]);
        assert_eq!(chat.rewind(0), None);
    }

    #[test]
    fn a_message_from_before_a_fresh_session_stays() {
        let mut chat = Transcript::default();
        chat.push_user("first".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        chat.apply(Event::TextDelta("OK".into()));
        chat.apply(Event::TurnFinished { error: None });
        assert_eq!(chat.last_reply(), Some("OK"));
        assert!(!chat.began_with_handoff());
        chat.items.push(Item::FreshSession {
            bot: "Hubie".into(),
            handoff: Some("Carry on.".into()),
            at: None,
            continued: None,
        });
        assert!(chat.began_with_handoff());
        // The fresh session never saw it: there's nowhere to go back to.
        assert_eq!(chat.rewind(0), None);
        assert_eq!(chat.items.len(), 3);
        // A session that started from memory alone didn't begin with a handoff.
        chat.items.push(Item::FreshSession { bot: String::new(), handoff: None, at: None, continued: None });
        assert!(!chat.began_with_handoff());
        // Saved with only what it has.
        assert_eq!(serde_json::to_string(&chat.items[3]).unwrap(), r#"{"type":"fresh_session"}"#);
        let saved = r#"{"type":"fresh_session","bot":"Hubie","handoff":"Carry on."}"#;
        assert_eq!(serde_json::to_string(&chat.items[2]).unwrap(), saved);
        assert_eq!(serde_json::from_str::<Item>(saved).unwrap(), chat.items[2]);
        // Another agent taking the thread over marks it the same way, saying who and why.
        let continued = Continued {
            with: "Claude Opus 5.5".into(),
            from: "Codex".into(),
            reason: Some("Codex reached its usage limit".into()),
        };
        assert_eq!(continued.label(), "Continued with Claude Opus 5.5 · Codex reached its usage limit");
        assert_eq!(Continued { reason: None, ..continued.clone() }.label(), "Continued with Claude Opus 5.5");
        chat.session_id = Some("old".into());
        chat.model = Some("gpt".into());
        chat.forget_session();
        assert!(chat.session_id.is_none() && chat.model.is_none() && chat.models.is_empty());
        chat.items.push(Item::FreshSession {
            bot: String::new(),
            handoff: Some("Go on.".into()),
            at: None,
            continued: Some(continued),
        });
        assert!(chat.began_with_handoff());
        let saved = serde_json::to_string(&chat.items[4]).unwrap();
        assert!(saved.contains(
            r#""continued":{"with":"Claude Opus 5.5","from":"Codex","reason":"Codex reached its usage limit"}"#
        ));
        assert_eq!(serde_json::from_str::<Item>(&saved).unwrap(), chat.items[4]);
    }

    #[test]
    fn an_agent_that_goes_on_by_itself_is_busy_until_its_turn_ends() {
        let mut chat = Transcript::default();
        chat.push_user("check it".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        chat.apply(Event::BackgroundWork { running: 1 });
        chat.apply(Event::TurnFinished { error: None });
        assert!(!chat.busy);
        // What it left running ended: it takes up its work again, with no message.
        chat.apply(Event::BackgroundWork { running: 0 });
        assert!(!chat.busy, "nothing from the agent yet");
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("The check passed".into()));
        assert!(chat.busy);
        chat.apply(Event::TurnFinished { error: None });
        assert!(!chat.busy);
        // A subagent's progress alone isn't the agent at work.
        chat.apply(Event::SubagentProgress { tool_call_id: "call".into(), description: "Counting".into() });
        assert!(!chat.busy);
    }

    #[test]
    fn streams_text_into_one_reply_per_block() {
        let mut chat = Transcript::default();
        chat.push_user("hi".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        assert!(chat.busy);
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Hel".into()));
        assert_eq!(chat.apply(Event::TextDelta("lo".into())), Some(1));
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Again".into()));
        chat.apply(Event::TurnFinished { error: None });
        assert!(!chat.busy);
        // The message keeps when it was sent.
        let Some(Item::User { at: Some(at), .. }) = chat.items.first() else { panic!("a message with its time") };
        assert!(*at > 1_700_000_000, "{at}");
        // And the agent's messages when they came, which ends the work before them.
        let replied = |index: usize| match &chat.items[index] {
            Item::Agent { at: Some(replied), .. } => *replied,
            item => panic!("a message with its time, not {item:?}"),
        };
        assert!(replied(1) >= *at && replied(2) >= replied(1));
        assert_eq!(
            chat.items,
            [
                Item::User {
                    text: "hi".into(),
                    attachments: Vec::new(),
                    images: Vec::new(),
                    rewind: Some(Rewind::Start),
                    origin: crate::delivery::Origin::User,
                    cards: Vec::new(),
                    at: Some(*at),
                },
                Item::Agent { text: "Hello".into(), at: Some(replied(1)) },
                Item::Agent { text: "Again".into(), at: Some(replied(2)) }
            ]
        );
    }

    #[test]
    fn the_last_message_is_the_users_even_with_updates_sent_along() {
        use crate::delivery::Origin;
        let mut chat = Transcript::default();
        assert_eq!(chat.last_message_index(), None);
        chat.push_user("hello".into(), Vec::new(), Vec::new(), Origin::User, Vec::new());
        assert_eq!(chat.last_message_index(), Some(0));
        chat.push_steered("Updates".into(), Vec::new(), Vec::new(), Origin::Task, Vec::new());
        assert_eq!(chat.last_message_index(), Some(0));
        // Updates that came after the agent replied are not part of the message.
        chat.apply(Event::TextStarted);
        chat.apply(Event::TextDelta("Hi".into()));
        chat.push_steered("Updates".into(), Vec::new(), Vec::new(), Origin::Task, Vec::new());
        assert_eq!(chat.last_message_index(), Some(3));
        chat.push_user("again".into(), Vec::new(), Vec::new(), Origin::User, Vec::new());
        assert_eq!(chat.last_message_index(), Some(4));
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
    fn makes_paths_relative_to_the_repo() {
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
            assert_eq!(chat.answer(0, &Reply::Permission(false)), Some(request(id)));
            assert_eq!(chat.answer(0, &Reply::Permission(false)), None);
            chat.apply(Event::ToolResult { id: "t1".into(), output: "denied".into(), is_error: true });
            let Item::Tool(tool) = &chat.items[0] else { panic!() };
            assert_eq!(tool.status, ToolStatus::Denied);
            assert_eq!(tool.output.as_deref(), Some("denied"));
            assert_eq!(tool.asked, None);
        }
    }

    #[test]
    fn questions_stay_on_record_with_their_answers() {
        let question = Question {
            question: "Which color?".into(),
            header: "Color".into(),
            options: vec![crate::Choice { label: "Red".into(), description: String::new() }],
            multiple: false,
        };
        let asking = PermissionRequest {
            tool: "AskUserQuestion".into(),
            prompt: Some(Prompt::Questions { questions: vec![question.clone()] }),
            ..request(Some("t1"))
        };
        let asked = |reply: &Reply| {
            let mut chat = Transcript::default();
            chat.apply(tool_call());
            chat.apply(Event::PermissionRequest(asking.clone()));
            chat.answer(0, reply);
            let Item::Tool(tool) = &chat.items[0] else { panic!() };
            tool.asked.clone()
        };
        let teal = vec![Answer::typed("Teal")];
        assert_eq!(
            asked(&Reply::Prompt(PromptAnswer::Answers(teal.clone()))),
            Some(Asked { questions: vec![question.clone()], answers: Some(teal) })
        );
        // Skipped, or cut short by the turn's end: the questions alone.
        assert_eq!(asked(&Reply::Permission(false)), Some(Asked { questions: vec![question.clone()], answers: None }));
        let mut chat = Transcript::default();
        chat.apply(tool_call());
        chat.apply(Event::PermissionRequest(asking));
        chat.interrupt(false);
        let Item::Tool(tool) = &chat.items[0] else { panic!() };
        assert_eq!(tool.asked, Some(Asked { questions: vec![question], answers: None }));
    }

    #[test]
    fn questions_held_through_a_restart_wait_for_the_user_and_are_decided_for_the_resume() {
        let question = Question {
            question: "Which color?".into(),
            header: "Color".into(),
            options: vec![crate::Choice { label: "Red".into(), description: String::new() }],
            multiple: false,
        };
        let asking = PermissionRequest {
            id: "ask".into(),
            tool: "AskUserQuestion".into(),
            prompt: Some(Prompt::Questions { questions: vec![question.clone()] }),
            ..request(Some("t1"))
        };
        let mut chat = Transcript::default();
        chat.apply(tool_call());
        chat.apply(Event::PermissionRequest(asking));
        chat.apply(Event::PermissionRequest(request(Some("t2"))));
        let saved = chat.items.clone();
        let statuses = |items: &[Item]| {
            items
                .iter()
                .filter_map(|item| match item {
                    Item::Tool(tool) => Some(tool.status.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        // Not held: both are cut short.
        let plain = Transcript::restore_holding(0, saved.clone(), false);
        assert_eq!(statuses(&plain.items), [ToolStatus::Interrupted, ToolStatus::Interrupted]);
        // Held: the question waits, and no live request does; the approval is cut short.
        let mut held = Transcript::restore_holding(0, saved, true);
        assert!(matches!(statuses(&held.items)[0], ToolStatus::Held(_)));
        assert_eq!(statuses(&held.items)[1], ToolStatus::Interrupted);
        assert_eq!((held.requests().count(), held.asking("ask").is_none()), (0, true));
        assert!(held.holds_questions() && held.held_at("ask").is_some());
        // It stays held through another restart.
        let again = Transcript::restore_holding(0, held.items.clone(), true);
        assert!(again.holds_questions());
        // The live path can't answer it; decided, nothing waits, and the decision is taken once.
        assert_eq!(held.answer(0, &Reply::Permission(true)), None);
        let teal = vec![Answer::typed("Teal")];
        assert!(held.decide_held(0, &Reply::Prompt(PromptAnswer::Answers(teal.clone()))).is_some());
        assert!(!held.holds_questions());
        assert!(held.decide_held(0, &Reply::Permission(false)).is_none());
        assert_eq!(held.take_held_decisions(), [Asked { questions: vec![question.clone()], answers: Some(teal) }]);
        assert_eq!(statuses(&held.items)[0], ToolStatus::Done);
        // Skipped: denied. Given up: cut short, unanswered.
        let mut skipped = Transcript::restore_holding(0, again.items.clone(), true);
        skipped.decide_held(0, &Reply::Permission(false));
        skipped.take_held_decisions();
        assert_eq!(statuses(&skipped.items)[0], ToolStatus::Denied);
        let mut dropped = again;
        dropped.drop_held();
        assert_eq!(statuses(&dropped.items)[0], ToolStatus::Interrupted);
        let Item::Tool(tool) = &dropped.items[0] else { panic!() };
        assert_eq!(tool.asked, Some(Asked { questions: vec![question], answers: None }));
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
        chat.push_user("hi".into(), Vec::new(), Vec::new(), crate::delivery::Origin::User, Vec::new());
        chat.apply(Event::Exited { error: Some("Not logged in".into()) });
        assert!(!chat.busy);
        assert_eq!(chat.items.last(), Some(&Item::Error { text: "Not logged in".into(), hint: None }));
    }
}
