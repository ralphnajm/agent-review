//! Widgets in agents' messages: a fenced block with the language
//! [`LANGUAGE`] holding JSON, which the app draws as cards (Slack's Block Kit
//! and Adaptive Cards work alike). The message is kept as it was sent, block
//! and all; the app reads the block when it draws the message.
//!
//! A card that names a ticket or a review binds to it ([`WorkItem::bind`]):
//! its title, status and review state are read from the tasks each time it's
//! drawn, never from what the agent wrote, so it stays right after the
//! message. The agent gives only what the tasks don't know: facts (such as
//! where a version runs), a note, and actions from a fixed set ([`Action`]),
//! which the app carries out as the operator would.
//!
//! What can't draw it (an export, another client) shows its plain text
//! instead ([`Block::fallback`], [`replace_blocks`]): the block's own
//! `fallback`, or one made from it.
//!
//! One kind ships, [`WorkItems`]; another is a new [`Widget`] variant and its
//! parser in [`parse`].

use std::fmt::Write as _;
use std::ops::Range;

use serde::Deserialize;
use serde_json::Value;

use crate::model::{Status, Task, TaskId};
use crate::review::{CodeReview, ReviewRef};
use crate::tasks::Tasks;

/// The language of a widget's fenced block.
pub const LANGUAGE: &str = "agent-hub-cards";
/// The most actions an item shows; more are left out.
pub const MOST_ACTIONS: usize = 3;
/// The kinds of widget there are.
pub const KINDS: [&str; 1] = [WorkItems::KIND];

/// What a widget block holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Widget(Widget),
    /// A kind this version doesn't know, with the text to show instead, if the block has one.
    Unknown {
        kind: String,
        fallback: Option<String>,
    },
    /// Not a widget: why not.
    Malformed {
        error: String,
    },
}

/// A widget the app draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Widget {
    WorkItems(WorkItems),
}

/// A list of work items, a card each: tickets and reviews with what the
/// agent says of them, and what the operator can do next.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkItems {
    pub title: Option<String>,
    pub items: Vec<WorkItem>,
    /// Actions on the whole list, below it.
    pub actions: Vec<Action>,
    /// What shows where the widget can't, as the agent wrote it.
    pub fallback: Option<String>,
}

/// One work item: a ticket, a review, or both, or else something with a title of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkItem {
    pub ticket: Option<TaskId>,
    pub review: Option<ReviewRef>,
    /// The agent's title: shown only for an item with neither, or one that isn't there.
    pub title: Option<String>,
    pub facts: Vec<Fact>,
    pub note: Option<String>,
    pub actions: Vec<Action>,
}

/// Something the agent says of an item, with what it is. A fact with
/// nothing to say (no value, or a dash) is left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub label: String,
    pub value: String,
}

impl Fact {
    /// Whether its value is a web address, which shows as a link.
    pub fn link(&self) -> Option<&str> {
        is_web(&self.value).then_some(self.value.as_str())
    }
}

/// A button: what it says and what it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub label: String,
    pub kind: ActionKind,
}

/// What an action does: only these, never anything the agent defines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionKind {
    Open(Open),
    /// Moves a ticket into development, which starts its agent.
    Start(TaskId),
    /// Has a ticket's agent go on in the thread that works on it, or starts it.
    Continue(TaskId),
    Approve(ReviewOf),
    /// Opens the review to say what to change.
    RequestChanges(ReviewOf),
    /// Sends this message to the agent as the operator.
    Reply(String),
}

/// What an open action opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    Ticket(TaskId),
    Review(ReviewOf),
    /// A thread, by its id.
    Thread(String),
    /// A web page.
    Url(String),
}

/// The review an action is on: one named, or a ticket's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewOf {
    Named(ReviewRef),
    Ticket(TaskId),
}

impl ReviewOf {
    pub fn review(self, tasks: &Tasks) -> Option<&CodeReview> {
        match self {
            Self::Named(name) => tasks.review_named(name),
            Self::Ticket(id) => tasks.review_of(id),
        }
    }
}

/// Whether an action can be taken, as the tasks are now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionState {
    Ready,
    /// Done already, as it says.
    Done(&'static str),
    /// Not possible: why not.
    Unavailable(&'static str),
}

impl ActionKind {
    /// Whether it changes something, rather than only showing it.
    pub fn changes(&self) -> bool {
        !matches!(self, Self::Open(_) | Self::RequestChanges(_))
    }

    /// Whether it can't be taken back once done, so it asks first.
    pub fn asks_first(&self) -> bool {
        matches!(self, Self::Approve(_))
    }

    /// Where it stands with the tasks as they are now. A reply's is the
    /// conversation's to say, so it's always ready here.
    pub fn state(&self, tasks: &Tasks) -> ActionState {
        let open_review = |of: &ReviewOf| of.review(tasks).filter(|review| review.state().is_open());
        match self {
            Self::Open(Open::Ticket(id)) if tasks.get(*id).is_none() => ActionState::Unavailable("Not there"),
            Self::Open(Open::Review(of)) if of.review(tasks).is_none() => ActionState::Unavailable("Not there"),
            Self::Open(_) | Self::Reply(_) => ActionState::Ready,
            Self::Start(id) => match tasks.get(*id) {
                None => ActionState::Unavailable("Not there"),
                Some(task) if task.status == Status::Cancelled => ActionState::Unavailable("Cancelled"),
                Some(task) if started(task) => ActionState::Done("Started"),
                Some(_) => ActionState::Ready,
            },
            Self::Continue(id) => match tasks.get(*id) {
                None => ActionState::Unavailable("Not there"),
                Some(task) if !task.status.is_open() => ActionState::Unavailable(task.status.label()),
                Some(_) => ActionState::Ready,
            },
            Self::Approve(of) => match of.review(tasks) {
                None => ActionState::Unavailable("No review"),
                Some(review) if review.state() == crate::model::ReviewState::Approved => ActionState::Done("Approved"),
                Some(review) if review.request.merged.is_some() => ActionState::Done("Merged"),
                Some(_) if open_review(of).is_none() => ActionState::Unavailable("Review closed"),
                // Not before what it shows is pinned: until then there's no telling what approving merges.
                Some(review) if review.request.pin_error().is_some() => {
                    ActionState::Unavailable("Couldn't pin the diff")
                }
                Some(review) if review.request.unpinned() => ActionState::Unavailable("Pinning the diff…"),
                Some(_) => ActionState::Ready,
            },
            Self::RequestChanges(of) => match of.review(tasks) {
                None => ActionState::Unavailable("No review"),
                Some(review) if review.state() == crate::model::ReviewState::ChangesRequested => {
                    ActionState::Done("Changes requested")
                }
                Some(_) if open_review(of).is_none() => ActionState::Unavailable("Review closed"),
                Some(_) => ActionState::Ready,
            },
        }
    }

    /// A key telling it from the other actions of its widget, for the actions taken.
    pub fn key(&self) -> String {
        match self {
            Self::Open(Open::Ticket(id)) => format!("open:{id}"),
            Self::Open(Open::Review(of)) => format!("open:{}", review_key(*of)),
            Self::Open(Open::Thread(id)) => format!("open:thread:{id}"),
            Self::Open(Open::Url(url)) => format!("open:{url}"),
            Self::Start(id) => format!("start:{id}"),
            Self::Continue(id) => format!("continue:{id}"),
            Self::Approve(of) => format!("approve:{}", review_key(*of)),
            Self::RequestChanges(of) => format!("request_changes:{}", review_key(*of)),
            Self::Reply(message) => format!("reply:{message}"),
        }
    }
}

fn review_key(of: ReviewOf) -> String {
    match of {
        ReviewOf::Named(name) => name.to_string(),
        ReviewOf::Ticket(id) => format!("review of {id}"),
    }
}

/// Whether work on `task` has started: a thread works on it, or it moved past to do.
fn started(task: &Task) -> bool {
    task.threads.executing.is_some() || matches!(task.status, Status::InDevelopment | Status::InReview | Status::Done)
}

/// A work item as the tasks have it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound<'a> {
    /// The ticket, when it's there (not deleted).
    pub task: Option<&'a Task>,
    /// The review: the one named, or else the ticket's.
    pub review: Option<&'a CodeReview>,
    /// What it's called: the ticket's title, the review's, or the agent's.
    pub title: String,
    /// It names a ticket or review that isn't there.
    pub missing: bool,
}

impl WorkItem {
    /// The item as the tasks have it now, read again each time it's drawn.
    pub fn bind<'a>(&self, tasks: &'a Tasks) -> Bound<'a> {
        let task = self.ticket.and_then(|id| tasks.get(id));
        let review = match self.review {
            Some(name) => tasks.review_named(name),
            None => self.ticket.and_then(|id| tasks.review_of(id)),
        };
        let missing = (self.ticket.is_some() && task.is_none()) || (self.review.is_some() && review.is_none());
        let title = task
            .map(|task| task.title.clone())
            .or_else(|| self.title.clone())
            .or_else(|| review.map(|review| review.title.clone()))
            .or_else(|| self.ticket.map(|id| id.to_string()))
            .or_else(|| self.review.map(|name| name.to_string()))
            .unwrap_or_default();
        Bound { task, review, title, missing }
    }
}

impl Block {
    /// The text that shows where the block can't: the widget's own
    /// fallback, or one made from it, with titles and states from `tasks`
    /// when they're at hand; a block that isn't a widget, as it was written.
    pub fn fallback(&self, source: &str, tasks: Option<&Tasks>) -> String {
        match self {
            Self::Widget(Widget::WorkItems(list)) => list.fallback_text(tasks),
            Self::Unknown { fallback: Some(fallback), .. } => fallback.trim().to_owned(),
            Self::Unknown { fallback: None, .. } | Self::Malformed { .. } => {
                format!("```{LANGUAGE}\n{}\n```", source.trim_end())
            }
        }
    }
}

impl WorkItems {
    pub const KIND: &'static str = "work-items";

    /// The list as Markdown: the agent's fallback, or a line an item.
    pub fn fallback_text(&self, tasks: Option<&Tasks>) -> String {
        if let Some(fallback) = self.fallback.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
            return fallback.to_owned();
        }
        let mut out = String::new();
        if let Some(title) = &self.title {
            let _ = writeln!(out, "**{title}**\n");
        }
        for item in &self.items {
            let bound = tasks.map(|tasks| item.bind(tasks));
            let mut parts = Vec::new();
            let mut head = String::new();
            if let Some(id) = item.ticket {
                let _ = write!(head, "{id} ");
            }
            // The ticket's title when it's there, else the agent's.
            match bound.as_ref().and_then(|bound| bound.task) {
                Some(task) => head.push_str(&task.title),
                None => head.push_str(item.title.as_deref().unwrap_or_default()),
            }
            if let Some(task) = bound.as_ref().and_then(|bound| bound.task) {
                let _ = write!(head, " ({})", task.status.label());
            }
            parts.push(head.trim().to_owned());
            match (bound.as_ref().and_then(|bound| bound.review), item.review) {
                (Some(review), _) => parts.push(format!("{} {}", review.id, review.state().label())),
                (None, Some(name)) => parts.push(name.to_string()),
                (None, None) => {}
            }
            for fact in &item.facts {
                parts.push(format!("{}: {}", fact.label, fact.value));
            }
            parts.extend(item.note.clone());
            parts.retain(|part| !part.is_empty());
            let _ = writeln!(out, "- {}", parts.join(" · "));
        }
        let replies: Vec<&str> = self
            .actions
            .iter()
            .chain(self.items.iter().flat_map(|item| &item.actions))
            .filter_map(|action| match &action.kind {
                ActionKind::Reply(message) => Some(message.as_str()),
                _ => None,
            })
            .collect();
        if !replies.is_empty() {
            let _ = write!(
                out,
                "\nReply: {}",
                replies.iter().map(|reply| format!("“{reply}”")).collect::<Vec<_>>().join(" or ")
            );
        }
        out.trim_end().to_owned()
    }
}

/// Reads a widget block's text (what's between its fences). Never fails:
/// what isn't a widget is [`Block::Malformed`], to show as it was written.
pub fn parse(body: &str) -> Block {
    let value: Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(err) => return Block::Malformed { error: format!("Not JSON: {err}") },
    };
    let Some(object) = value.as_object() else {
        return Block::Malformed { error: "Not a JSON object".to_owned() };
    };
    let Some(kind) = object.get("kind").and_then(Value::as_str) else {
        return Block::Malformed { error: "No kind".to_owned() };
    };
    match kind {
        WorkItems::KIND => match work_items(value.clone()) {
            Ok(list) => Block::Widget(Widget::WorkItems(list)),
            Err(error) => Block::Malformed { error },
        },
        _ => Block::Unknown {
            kind: kind.to_owned(),
            fallback: object.get("fallback").and_then(Value::as_str).map(str::to_owned),
        },
    }
}

#[derive(Deserialize)]
struct RawList {
    title: Option<String>,
    #[serde(default)]
    items: Vec<RawItem>,
    #[serde(default)]
    actions: Vec<RawAction>,
    fallback: Option<String>,
}

#[derive(Deserialize)]
struct RawItem {
    ticket: Option<String>,
    review: Option<String>,
    title: Option<String>,
    #[serde(default)]
    facts: Vec<RawFact>,
    note: Option<String>,
    #[serde(default)]
    actions: Vec<RawAction>,
}

#[derive(Deserialize)]
struct RawFact {
    label: String,
    value: Option<String>,
}

#[derive(Deserialize)]
struct RawAction {
    #[serde(rename = "do")]
    action: String,
    label: Option<String>,
    ticket: Option<String>,
    review: Option<String>,
    thread: Option<String>,
    url: Option<String>,
    message: Option<String>,
}

fn work_items(value: Value) -> Result<WorkItems, String> {
    let raw: RawList = serde_json::from_value(value).map_err(|err| err.to_string())?;
    if raw.items.is_empty() {
        return Err("No items".to_owned());
    }
    let items = raw
        .items
        .into_iter()
        .enumerate()
        .map(|(number, item)| work_item(item).map_err(|err| format!("Item {}: {err}", number + 1)))
        .collect::<Result<Vec<_>, _>>()?;
    let actions = raw.actions.into_iter().map(|action| action_of(action, None, None)).collect::<Result<_, _>>()?;
    Ok(WorkItems { title: text(raw.title), items, actions, fallback: text(raw.fallback) })
}

fn work_item(raw: RawItem) -> Result<WorkItem, String> {
    let ticket = raw.ticket.as_deref().map(ticket_id).transpose()?;
    let review = raw.review.as_deref().map(review_name).transpose()?;
    let title = text(raw.title);
    if ticket.is_none() && review.is_none() && title.is_none() {
        return Err("needs a ticket, a review or a title".to_owned());
    }
    let facts = raw
        .facts
        .into_iter()
        .filter_map(|fact| {
            let value = fact.value.map(|value| value.trim().to_owned()).filter(|value| !is_dash(value))?;
            let label = fact.label.trim().to_owned();
            (!label.is_empty()).then_some(Fact { label, value })
        })
        .collect();
    let actions = raw
        .actions
        .into_iter()
        .take(MOST_ACTIONS)
        .map(|action| action_of(action, ticket, review))
        .collect::<Result<_, _>>()?;
    Ok(WorkItem { ticket, review, title, facts, note: text(raw.note), actions })
}

/// An action, on the item's ticket or review unless it names its own.
fn action_of(raw: RawAction, ticket: Option<TaskId>, review: Option<ReviewRef>) -> Result<Action, String> {
    let own_ticket = raw.ticket.as_deref().map(ticket_id).transpose()?;
    let own_review = raw.review.as_deref().map(review_name).transpose()?;
    let ticket_of = |what: &str| own_ticket.or(ticket).ok_or_else(|| format!("{what} needs a ticket"));
    let review_of = |what: &str| {
        own_review
            .map(ReviewOf::Named)
            .or_else(|| own_ticket.map(ReviewOf::Ticket))
            .or_else(|| review.map(ReviewOf::Named))
            .or_else(|| ticket.map(ReviewOf::Ticket))
            .ok_or_else(|| format!("{what} needs a review"))
    };
    let kind = match raw.action.trim() {
        "open" => {
            if let Some(url) = text(raw.url) {
                if !is_web(&url) {
                    return Err(format!("{url} isn't a web address"));
                }
                ActionKind::Open(Open::Url(url))
            } else if let Some(thread) = text(raw.thread) {
                ActionKind::Open(Open::Thread(thread))
            } else if let Some(name) = own_review {
                ActionKind::Open(Open::Review(ReviewOf::Named(name)))
            } else if let Some(id) = own_ticket.or(ticket) {
                ActionKind::Open(Open::Ticket(id))
            } else if let Some(name) = review {
                ActionKind::Open(Open::Review(ReviewOf::Named(name)))
            } else {
                return Err("open needs a ticket, review, thread or url".to_owned());
            }
        }
        "start" => ActionKind::Start(ticket_of("start")?),
        "continue" => ActionKind::Continue(ticket_of("continue")?),
        "approve" => ActionKind::Approve(review_of("approve")?),
        "request_changes" | "request-changes" => ActionKind::RequestChanges(review_of("request_changes")?),
        "reply" => ActionKind::Reply(text(raw.message).ok_or("reply needs a message")?),
        other => {
            return Err(format!("{other} isn't an action (open, start, continue, approve, request_changes or reply)"));
        }
    };
    let label = text(raw.label).unwrap_or_else(|| match &kind {
        ActionKind::Open(_) => "Open".to_owned(),
        ActionKind::Start(_) => "Start".to_owned(),
        ActionKind::Continue(_) => "Continue".to_owned(),
        ActionKind::Approve(_) => "Approve".to_owned(),
        ActionKind::RequestChanges(_) => "Request changes".to_owned(),
        ActionKind::Reply(message) => message.clone(),
    });
    Ok(Action { label, kind })
}

fn ticket_id(text: &str) -> Result<TaskId, String> {
    let text = text.trim();
    TaskId::named(text).ok_or_else(|| format!("{text} isn't a ticket id, such as AH-42"))
}

fn review_name(text: &str) -> Result<ReviewRef, String> {
    text.parse()
}

/// `text` trimmed, unless that leaves nothing.
fn text(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty())
}

/// Whether a fact's value says there's nothing: empty, or a dash.
fn is_dash(value: &str) -> bool {
    matches!(value.trim(), "" | "-" | "—" | "–" | "n/a" | "N/A")
}

fn is_web(value: &str) -> bool {
    (value.starts_with("https://") || value.starts_with("http://")) && !value.contains(char::is_whitespace)
}

/// The widget blocks in `markdown`: where each is, fences included, and its text.
pub fn blocks(markdown: &str) -> Vec<(Range<usize>, &str)> {
    let mut found = Vec::new();
    let mut at = 0;
    // The open fence: its marker, where it starts, whether it's a widget's, and where its text starts.
    let mut open: Option<(&str, usize, bool, usize)> = None;
    for line in markdown.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let trimmed = line.trim_start();
        let Some(marker) = ["```", "~~~"].into_iter().find(|marker| trimmed.starts_with(marker)) else { continue };
        match open {
            None => {
                let info = trimmed[marker.len()..].trim();
                let language = info.split_whitespace().next().unwrap_or_default();
                open = Some((marker, start, language == LANGUAGE, at));
            }
            Some((fence, from, widget, body)) if fence == marker && trimmed[marker.len()..].trim().is_empty() => {
                if widget {
                    found.push((from..at, &markdown[body..start]));
                }
                open = None;
            }
            Some(_) => {}
        }
    }
    found
}

/// `markdown` with each widget block in its fallback text, for where widgets can't show.
pub fn replace_blocks(markdown: &str, tasks: Option<&Tasks>) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut from = 0;
    for (range, body) in blocks(markdown) {
        out.push_str(&markdown[from..range.start]);
        out.push_str(&parse(body).fallback(body, tasks));
        out.push('\n');
        from = range.end;
    }
    out.push_str(&markdown[from..]);
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::{AgentSpec, ThreadRef};
    use crate::permissions::Role;
    use crate::tasks::{Edit, NewTask, Op};

    fn ticket(tasks: &mut Tasks, title: &str) -> TaskId {
        let new = NewTask {
            title: title.into(),
            project: Some(PathBuf::from("/work/app")),
            agent: Some(AgentSpec { kind: ar_agents::AgentKind::Claude, model: None, effort: None }),
            ready: true,
            ..NewTask::default()
        };
        tasks.apply(&Role::Operator, Op::Create(new), 1).unwrap().created.unwrap()
    }

    fn list(block: Block) -> WorkItems {
        match block {
            Block::Widget(Widget::WorkItems(list)) => list,
            other => panic!("not a list: {other:?}"),
        }
    }

    const STATUS: &str = r#"{
        "kind": "work-items",
        "title": "Where things stand",
        "items": [
            {"ticket": "AH-1", "review": "CR-12",
             "facts": [{"label": "Preview", "value": "https://t1.example.com"}],
             "actions": [{"do": "approve"}, {"do": "open", "url": "https://t1.example.com", "label": "Try it"}]},
            {"ticket": "t2", "facts": [{"label": "Preview", "value": "—"}, {"label": "Env", "value": "vault"}],
             "note": "not deployed",
             "actions": [{"do": "start"}, {"do": "continue"}, {"do": "request_changes"}, {"do": "open"}]},
            {"title": "Nightly report"}
        ],
        "actions": [{"do": "reply", "label": "Start the next three", "message": "Start t160, t157 and t159"}]
    }"#;

    #[test]
    fn parses_a_work_item_list() {
        let list = list(parse(STATUS));
        assert_eq!(list.title.as_deref(), Some("Where things stand"));
        assert_eq!(list.items.len(), 3);
        let first = &list.items[0];
        assert_eq!(first.ticket, Some(TaskId(1)));
        assert_eq!(first.review, Some(ReviewRef::Id(crate::ReviewId(12))));
        assert_eq!(first.facts[0].link(), Some("https://t1.example.com"));
        // An item's actions are on its ticket and review unless they name their own.
        assert_eq!(first.actions[0].kind, ActionKind::Approve(ReviewOf::Named(ReviewRef::Id(crate::ReviewId(12)))));
        assert_eq!(first.actions[0].label, "Approve");
        assert_eq!(first.actions[1].kind, ActionKind::Open(Open::Url("https://t1.example.com".into())));
        let second = &list.items[1];
        // A fact with nothing to say (a dash) is left out.
        assert_eq!(second.facts, vec![Fact { label: "Env".into(), value: "vault".into() }]);
        assert_eq!(second.note.as_deref(), Some("not deployed"));
        // Three actions at most.
        assert_eq!(
            second.actions.iter().map(|action| action.kind.clone()).collect::<Vec<_>>(),
            vec![
                ActionKind::Start(TaskId(2)),
                ActionKind::Continue(TaskId(2)),
                ActionKind::RequestChanges(ReviewOf::Ticket(TaskId(2)))
            ]
        );
        assert_eq!(list.items[2].title.as_deref(), Some("Nightly report"));
        assert_eq!(list.actions[0].kind, ActionKind::Reply("Start t160, t157 and t159".into()));
        assert_eq!(list.actions[0].label, "Start the next three");
    }

    #[test]
    fn malformed_blocks_say_why() {
        let malformed = |body: &str| match parse(body) {
            Block::Malformed { error } => error,
            other => panic!("{body} parsed as {other:?}"),
        };
        assert!(malformed("{\"kind\": \"work-items\", \"items\": [").starts_with("Not JSON"));
        assert_eq!(malformed("[1, 2]"), "Not a JSON object");
        assert_eq!(malformed("{\"items\": []}"), "No kind");
        assert_eq!(malformed(r#"{"kind": "work-items", "items": []}"#), "No items");
        assert_eq!(
            malformed(r#"{"kind": "work-items", "items": [{}]}"#),
            "Item 1: needs a ticket, a review or a title"
        );
        assert!(malformed(r#"{"kind": "work-items", "items": [{"ticket": "154"}]}"#).contains("isn't a ticket id"));
        assert!(
            malformed(r#"{"kind": "work-items", "items": [{"ticket": "t1", "actions": [{"do": "deploy"}]}]}"#)
                .contains("deploy isn't an action")
        );
        // Only web pages open.
        assert!(
            malformed(r#"{"kind": "work-items", "items": [{"title": "x", "actions": [{"do": "open", "url": "file:///etc/passwd"}]}]}"#)
                .contains("isn't a web address")
        );
        assert!(
            malformed(r#"{"kind": "work-items", "items": [{"title": "x"}], "actions": [{"do": "reply"}]}"#)
                .contains("needs a message")
        );
        assert!(
            malformed(r#"{"kind": "work-items", "items": [{"title": "x", "actions": [{"do": "approve"}]}]}"#)
                .contains("needs a review")
        );
    }

    #[test]
    fn unknown_kinds_keep_their_fallback() {
        let unknown = r#"{"kind": "progress", "steps": [], "fallback": "3 of 5 done"}"#;
        assert_eq!(parse(unknown), Block::Unknown { kind: "progress".into(), fallback: Some("3 of 5 done".into()) });
        assert_eq!(parse(unknown).fallback(unknown, None), "3 of 5 done");
        let bare = r#"{"kind": "progress"}"#;
        assert_eq!(parse(bare).fallback(bare, None), format!("```{LANGUAGE}\n{bare}\n```"));
    }

    #[test]
    fn falls_back_to_text() {
        // The agent's own fallback wins.
        let own = r#"{"kind": "work-items", "items": [{"ticket": "t1"}], "fallback": "t1 is ready"}"#;
        assert_eq!(parse(own).fallback(own, None), "t1 is ready");
        // Else one is made from the block, with the tasks' titles and states when at hand.
        assert_eq!(
            parse(STATUS).fallback(STATUS, None),
            "**Where things stand**\n\n\
             - AH-1 · CR-12 · Preview: https://t1.example.com\n\
             - AH-2 · Env: vault · not deployed\n\
             - Nightly report\n\n\
             Reply: “Start t160, t157 and t159”"
        );
        let mut tasks = Tasks::default();
        ticket(&mut tasks, "Fix login");
        let text = parse(STATUS).fallback(STATUS, Some(&tasks));
        assert!(text.contains("- AH-1 Fix login (To do) · CR-12 · Preview"), "{text}");
        // A message's blocks, in its text.
        let message = format!("Here's where we are:\n\n```{LANGUAGE}\n{own}\n```\n\nMore soon.\n");
        assert_eq!(replace_blocks(&message, None), "Here's where we are:\n\nt1 is ready\n\nMore soon.\n");
        // Other code blocks stay, and an unclosed one isn't a block yet.
        let other = format!("```json\n{own}\n```\n```{LANGUAGE}\n{own}\n");
        assert_eq!(replace_blocks(&other, None), other);
    }

    #[test]
    fn finds_blocks_in_a_message() {
        let message =
            format!("Intro\n```{LANGUAGE}\n{{}}\n```\n~~~ {LANGUAGE} extra\n[]\n~~~\n```rust\nfn x() {{}}\n```\n");
        let found = blocks(&message);
        assert_eq!(found.iter().map(|(_, body)| *body).collect::<Vec<_>>(), vec!["{}\n", "[]\n"]);
        assert!(message[found[0].0.clone()].starts_with("```agent-hub-cards"));
    }

    #[test]
    fn binds_items_to_the_tasks_live() {
        let mut tasks = Tasks::default();
        let id = ticket(&mut tasks, "Fix login");
        let item = WorkItem { ticket: Some(id), title: Some("What the agent called it".into()), ..WorkItem::default() };
        let bound = item.bind(&tasks);
        assert_eq!(bound.title, "Fix login");
        assert_eq!(bound.task.map(|task| task.status), Some(Status::ToDo));
        assert!(!bound.missing);
        // It reads the ticket again each time: its status and title as they are now.
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::InDevelopment, comment: None }, 2).unwrap();
        let edit = Edit { title: Some("Fix the login form".into()), ..Edit::default() };
        tasks.apply(&Role::Operator, Op::Edit { id, edit }, 3).unwrap();
        let bound = item.bind(&tasks);
        assert_eq!(bound.task.map(|task| task.status), Some(Status::InDevelopment));
        assert_eq!(bound.title, "Fix the login form");
        // A ticket that isn't there shows the agent's title, as missing.
        let gone = WorkItem { ticket: Some(TaskId(99)), title: Some("Old work".into()), ..WorkItem::default() };
        let bound = gone.bind(&tasks);
        assert!(bound.missing && bound.task.is_none());
        assert_eq!(bound.title, "Old work");
    }

    #[test]
    fn actions_follow_the_tasks() {
        let mut tasks = Tasks::default();
        let id = ticket(&mut tasks, "Fix login");
        let start = ActionKind::Start(id);
        assert_eq!(start.state(&tasks), ActionState::Ready);
        assert!(start.changes() && !start.asks_first());
        let thread = ThreadRef { project: PathBuf::from("/work/app"), id: "a".into() };
        tasks.apply(&Role::Operator, Op::Start { id, thread }, 2).unwrap();
        // Started since, by anyone: it says so.
        assert_eq!(start.state(&tasks), ActionState::Done("Started"));
        assert_eq!(ActionKind::Continue(id).state(&tasks), ActionState::Ready);
        assert_eq!(ActionKind::Start(TaskId(9)).state(&tasks), ActionState::Unavailable("Not there"));
        let approve = ActionKind::Approve(ReviewOf::Ticket(id));
        assert_eq!(approve.state(&tasks), ActionState::Unavailable("No review"));
        assert!(approve.asks_first());
        assert!(!ActionKind::Open(Open::Ticket(id)).changes());
        assert_eq!(ActionKind::Open(Open::Ticket(id)).state(&tasks), ActionState::Ready);
        tasks.apply(&Role::Operator, Op::SetStatus { id, status: Status::Done, comment: None }, 3).unwrap();
        assert_eq!(ActionKind::Continue(id).state(&tasks), ActionState::Unavailable("Done"));
    }

    #[test]
    fn approve_waits_for_the_pin() {
        let mut tasks = Tasks::default();
        let id = ticket(&mut tasks, "Fix login");
        let thread = ThreadRef { project: PathBuf::from("/work/app"), id: "a".into() };
        tasks.apply(&Role::Operator, Op::Start { id, thread: thread.clone() }, 2).unwrap();
        let ask = |tasks: &mut Tasks| {
            let pin = crate::review_git::PinAsk {
                folder: thread.project.clone(),
                target: Some("main".into()),
                threads: 0,
                ask: 0,
            };
            let review = crate::NewReview { title: "Fix login".into(), pin: Some(pin), ..crate::NewReview::default() };
            let op = Op::RequestReview { review, texts: crate::review_threads::Texts::new() };
            tasks.apply(&Role::Agent { thread: thread.clone() }, op, 3).unwrap().review.unwrap()
        };
        let review = ask(&mut tasks);
        let approve = ActionKind::Approve(ReviewOf::Ticket(id));
        assert_eq!(approve.state(&tasks), ActionState::Unavailable("Pinning the diff…"));
        let failed = Op::ReviewPinFailed { id: review, ask: 1, error: "No branch named main".into() };
        tasks.apply(&Role::App, failed, 4).unwrap();
        assert_eq!(approve.state(&tasks), ActionState::Unavailable("Couldn't pin the diff"));
        ask(&mut tasks);
        let snapshot = crate::model::ReviewSnapshot {
            branch: Some("work".into()),
            base_branch: Some("main".into()),
            ..crate::model::ReviewSnapshot::default()
        };
        let version = crate::model::ReviewVersion { target_tip: "t".into(), merge_base: "b".into(), head: "h".into() };
        let texts = crate::review_threads::Texts::new();
        let pinned = Op::ReviewPinned { id: review, ask: 2, snapshot, version, texts, threads: 0 };
        tasks.apply(&Role::App, pinned, 5).unwrap();
        assert_eq!(approve.state(&tasks), ActionState::Ready);
    }
}
