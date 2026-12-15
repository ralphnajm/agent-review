//! The thread tools: agents and bots reach other threads directly, rather
//! than through task comments (which are for the operator). They list and
//! read the threads they may see, message one (its reply comes back by
//! itself) and watch one for what it does. The calls are read here into
//! [`Call`]s; the app carries them out and checks who may reach which thread.
//!
//! A thread working for a bot asks the bot, not the user: the app sends the
//! bot what it asks ([`forwarded`]), and the bot decides it with
//! `thread_answer` or `thread_permit`, or asks the user in its
//! own thread first. The agent that started a thread's task may decide too.

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use ar_agents::decision::{self, Asks, Decision};
use ar_agents::{AgentKind, Answer, PermissionRequest};
use ar_store::links::WatchEvent;

/// The thread tools, which every role has.
pub const TOOLS: [&str; 9] = [
    "thread_list",
    "thread_read",
    "thread_send",
    "thread_stop",
    "thread_rename",
    "thread_watch",
    "thread_answer",
    "thread_permit",
    "thread_continue_with",
];

/// The bot's tools for its side threads: handing a result back to its main thread, and the
/// lock on a repo's main branch for landing work. Bots only.
pub const SIDE_TOOLS: [&str; 3] = ["report_to_main", "repo_lock", "repo_unlock"];

/// How the message forwarding a worker's request to its bot begins.
pub const FORWARDED: &str = "A thread working for you waits on you.";

/// How many of a thread's messages (or matches) `thread_read` shows by default, and at most.
pub const READ_DEFAULT: usize = 10;
pub const READ_MOST: usize = 50;

/// A thread tool's call, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// The threads the caller may reach.
    List,
    /// What `read` asks of `thread`'s conversation, or of the caller's own
    /// when `None`.
    Read { thread: Option<String>, read: crate::conversation::Read },
    /// A message to `thread`; its reply comes back when `reply`.
    Send { thread: String, message: String, reply: bool },
    /// Stops the turn `thread`'s agent is in, as the user's Stop does;
    /// `reason` says why, on the thread's line.
    Stop { thread: String, reason: Option<String> },
    /// Renames the chat `thread` (the caller's own too) to `title`.
    Rename { thread: String, title: String },
    /// Tell the caller when `thread` does one of `events`, or stop telling it.
    Watch { thread: String, events: Vec<WatchEvent>, stop: bool },
    /// Decides `request`, which `thread`'s agent waits on, with a word for
    /// its agent (`note`: why, or what to change), if any.
    Decide { thread: String, request: String, decision: Decision, note: Option<String> },
    /// A side thread hands a result back to its bot's main thread; `needs_user` flags that the
    /// user has to decide something.
    ReportToMain { message: String, needs_user: bool },
    /// Takes (`take`) or lets go of the lock on the repo at `repo` (the caller's own repo when
    /// left out) for landing work on its main branch.
    RepoLock { repo: Option<String>, take: bool },
    /// Carries `thread` on with another agent or model, in the same thread
    /// and folder; `reason` says why, for the thread and its task's history.
    ContinueWith {
        thread: String,
        agent: AgentKind,
        model: Option<String>,
        effort: Option<String>,
        reason: Option<String>,
    },
}

/// The tool that decides what a request asks for.
pub fn tool_for(asks: Asks) -> &'static str {
    match asks {
        Asks::Answers => "thread_answer",
        Asks::Permission => "thread_permit",
    }
}

/// Reads the call of thread tool `tool` with `arguments`.
pub fn parse(tool: &str, arguments: &Value) -> Result<Call> {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
    let thread = || text("thread").map(str::to_owned).context("thread is missing: give a thread's id from thread_list");
    Ok(match tool {
        "thread_list" => Call::List,
        "thread_read" => {
            let last = arguments
                .get("last")
                .and_then(Value::as_u64)
                .map_or(READ_DEFAULT, |last| usize::try_from(last).unwrap_or(READ_MOST).clamp(1, READ_MOST));
            let before = match arguments.get("before") {
                None | Some(Value::Null) => None,
                Some(before) => Some(
                    before
                        .as_u64()
                        .and_then(|before| usize::try_from(before).ok())
                        .context("before is a message's number, such as 120")?,
                ),
            };
            let read = crate::conversation::Read { last, before, query: text("query").map(str::to_owned) };
            Call::Read { thread: text("thread").map(str::to_owned), read }
        }
        "thread_send" => Call::Send {
            thread: thread()?,
            message: text("message").context("message is missing")?.to_owned(),
            reply: arguments.get("reply").and_then(Value::as_bool).unwrap_or(true),
        },
        "report_to_main" => Call::ReportToMain {
            message: text("message").context("message is missing: say the result, short and on its own")?.to_owned(),
            needs_user: arguments.get("needs_user").and_then(Value::as_bool).unwrap_or(false),
        },
        "repo_lock" | "repo_unlock" => {
            Call::RepoLock { repo: text("repo").map(str::to_owned), take: tool == "repo_lock" }
        }
        "thread_stop" => Call::Stop { thread: thread()?, reason: text("reason").map(str::to_owned) },
        "thread_rename" => Call::Rename {
            thread: thread()?,
            title: text("title").context("title is missing: give the chat a name of a few words")?.to_owned(),
        },
        "thread_watch" => {
            let stop = arguments.get("stop").and_then(Value::as_bool).unwrap_or(false);
            let events = match arguments.get("events") {
                Some(Value::Array(names)) => names
                    .iter()
                    .map(|name| {
                        let name = name.as_str().context("events are names, such as turn_end")?;
                        WatchEvent::parse(name).with_context(|| {
                            format!("{name} isn't an event: use {}", WatchEvent::ALL.map(WatchEvent::name).join(", "))
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
                None if stop => Vec::new(),
                None => vec![WatchEvent::TurnEnd, WatchEvent::Question, WatchEvent::Error, WatchEvent::Done],
                Some(_) => bail!("events is a list, such as [\"turn_end\", \"question\"]"),
            };
            Call::Watch { thread: thread()?, events, stop }
        }
        "thread_answer" | "thread_permit" => {
            let request = text("request").context("request is missing: give the request's id, from its message")?;
            let decision = match tool {
                "thread_answer" => Decision::Answers(answers(arguments.get("answers"))?),
                _ => match text("decision") {
                    Some("allow") => Decision::Permit { allow: true },
                    Some("deny") => Decision::Permit { allow: false },
                    _ => bail!("decision is allow or deny"),
                },
            };
            let note = text("reason").or_else(|| text("note")).map(str::to_owned);
            Call::Decide { thread: thread()?, request: request.to_owned(), decision, note }
        }
        "thread_continue_with" => Call::ContinueWith {
            thread: thread()?,
            agent: crate::tasks::agent_kind(text("agent").context("agent is missing: claude or codex")?)?,
            model: text("model").map(str::to_owned),
            effort: text("effort").map(str::to_owned),
            reason: text("reason").map(str::to_owned),
        },
        other => bail!("Unknown tool {other}"),
    })
}

/// The answers of a `thread_answer` call: for each question in order, the
/// labels picked (a list, or one label), or an answer in words (an object
/// with `text`, and the `labels` picked besides, if any).
fn answers(answers: Option<&Value>) -> Result<Vec<Answer>> {
    let Some(Value::Array(answers)) = answers else {
        bail!("answers is missing: a list with an answer for each question, in order, such as [[\"Blue\"]]")
    };
    let labels = |labels: &Vec<Value>| -> Result<Vec<String>> {
        labels.iter().map(|label| label.as_str().map(str::to_owned).context("an answer's labels are text")).collect()
    };
    answers
        .iter()
        .map(|answer| match answer {
            Value::String(label) => Ok(Answer::picked([label.clone()])),
            Value::Array(picked) => Ok(Answer::picked(labels(picked)?)),
            Value::Object(own) => {
                let picked = match own.get("labels") {
                    Some(Value::Array(picked)) => labels(picked)?,
                    None => Vec::new(),
                    Some(_) => bail!("an answer's labels are a list, such as [\"Blue\"]"),
                };
                let typed = match own.get("text") {
                    Some(Value::String(text)) => text.clone(),
                    None => String::new(),
                    Some(_) => bail!("an answer's text is text"),
                };
                Ok(Answer { picked, typed })
            }
            _ => bail!("each answer is the labels picked, such as [\"Blue\"], or {{\"text\": \"your own answer\"}}"),
        })
        .collect()
}

/// What the bot of thread `worker` (its id and `title`) gets to decide its
/// `request`: what the thread works on (`task`, if a task), what it asks,
/// and how to decide it or bring it to the user.
pub fn forwarded(worker: &str, title: &str, task: Option<&str>, request: &PermissionRequest) -> String {
    let asks = Asks::of(request);
    let title = title.trim();
    let named = if title.is_empty() { format!("Thread {worker}") } else { format!("Thread {worker} ({title})") };
    let on = task.map_or_default(|task| format!(", working on task {task},"));
    let (what, how) = match asks {
        Asks::Answers => (
            "asks you",
            "answers: for each, in order, the labels you pick, or {\"text\": …} to answer in your own words",
        ),
        Asks::Permission => ("asks you to let it run a tool", "decision allow or deny (a reason tells it why)"),
    };
    let (id, tool) = (&request.id, tool_for(asks));
    format!(
        "{FORWARDED} {named}{on} {what} (request {id}):\n\n{described}\n\nDecide it with {tool}, giving thread \
         \"{worker}\", request \"{id}\" and {how}. It waits until you do. Decide what you can yourself. If it's a \
         real decision for the user, ask them here with your own question tool, giving them the context they need, \
         then pass on their answer with {tool}.",
        described = decision::describe(request),
    )
}

/// How to decide what another thread asks, in each deciding tool's description.
const DECIDING: &str = "Decide what you can yourself, from the task and what you know. Bring the user only real \
                        decisions (theirs to make, or ones you can't make well): ask them in your own conversation, \
                        with your own question tool and the context they need, then pass on their answer with this \
                        tool.";

/// The definitions of the bot-only side thread tools, for `tools/list`.
pub fn side_definitions() -> Vec<Value> {
    let text = |what: &str| json!({ "type": "string", "description": what });
    let repo = text("The repo's folder; your ticket's repo when left out.");
    vec![
        json!({
            "name": "report_to_main",
            "description": "From a side thread: hands a short result back to your main thread, which gets it as a message from this ticket's side thread. Use it when the ticket reaches a result (landed, failed, waiting on a decision) or when something needs the user: a side thread never asks the user itself. Say it so it stands alone, since the main thread doesn't read this one; it can answer you with thread_send. Only side threads have it; your main thread is the one the user talks to.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": text("The result, in a few lines: what happened, what's left, what you need."),
                    "needs_user": { "type": "boolean", "description": "Whether the user has to decide something: the main thread then puts it to them." },
                },
                "required": ["message"],
            },
        }),
        json!({
            "name": "repo_lock",
            "description": "Takes the lock on a repo's main branch, so that only one of your side threads lands work there at a time. Use it before you merge into the repo's main branch. If another thread holds it, the answer says so: wait a little and try again. Asking again while you hold it renews it; a lock nobody renews is let go of after 30 minutes. Release it with repo_unlock once the work has landed. Nothing in git enforces it: it works because every side thread follows it.",
            "inputSchema": { "type": "object", "properties": { "repo": repo } },
        }),
        json!({
            "name": "repo_unlock",
            "description": "Lets go of the lock you took on a repo's main branch with repo_lock. Use it as soon as the work has landed (or the landing is given up), so the next side thread can go ahead.",
            "inputSchema": { "type": "object", "properties": { "repo": repo } },
        }),
    ]
}

/// The definitions of the thread tools, for `tools/list`.
pub fn definitions() -> Vec<Value> {
    let text = |what: &str| json!({ "type": "string", "description": what });
    let thread =
        text("The thread's id, from thread_list; or a bot, as bot:<id> or its name, for the bot's own thread.");
    let request = text("The request's id, from the message that brought it to you.");
    let deciding = |what: &str, brings: &str| {
        format!(
            "{what}, for a thread working for you (you're its bot) or one whose task you started. Agent Hub sends you \
             each such request as a message, with the thread, the request's id and {brings}. {DECIDING} Use it only \
             for a request sent to you that still waits; the user may also answer it in that thread."
        )
    };
    vec![
        json!({
            "name": "thread_list",
            "description": "Lists the other threads you can reach in Agent Hub, a line each: id, title, agent, state (running, idle, asking, done…), the task it works on and who it works with (the user, a bot). Use it to find the thread to message, read or watch, such as the agent working on a task you made.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "thread_read",
            "description": "Reads a thread's conversation: what its user, other threads or the app sent it, and what its agent answered, each message numbered from the first and with its time. Without thread it reads your own, all of it, from before your session started fresh or your context was summarized too (marked where that happened). Gives the newest messages; before pages back, and query finds the messages holding each of its words. Use it to catch up on what another agent did or said before you message it, or to look up something from earlier in your own conversation that you no longer have.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": text("The thread's id, from thread_list; your own conversation when left out."),
                    "last": { "type": "integer", "minimum": 1, "maximum": READ_MOST, "description": format!("How many messages (or matches), the newest; {READ_DEFAULT} by default.") },
                    "before": { "type": "integer", "minimum": 1, "description": "Only messages numbered below this, to page back or to read around a match." },
                    "query": text("Words to find, in any case: gives the messages holding all of them, with their numbers, instead of a page."),
                },
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "thread_send",
            "description": "Sends a message to another thread's agent, which it gets as its next message (after the turn it's in, if any), marked as from your thread. Bots take it with their next batch of updates. Its reply comes back to you by itself as a message once it finishes that turn: end your turn instead of waiting. A thread its usage limit paused goes on with it once the agent's usage says the limit is gone; until then the answer says when it resets. Use it to talk to other agents (to hand over work, ask, or answer), not task comments, which are for the user; to stop or pause another thread's work, use thread_stop or task_pause, since a message waits for its turn to end.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": thread,
                    "message": text("What to tell it: everything it needs, since it doesn't see your conversation."),
                    "reply": { "type": "boolean", "description": "Whether its reply comes back to you; true by default." },
                },
                "required": ["thread", "message"],
            },
        }),
        json!({
            "name": "thread_stop",
            "description": "Stops another thread's agent now, in the middle of its turn, as the user's Stop does: its turn ends and the tools it's running (commands, tests, builds) are killed. The thread shows \"Stopped by <you>: <reason>\". Nothing is lost: its folder, worktree, commits and conversation stay, and a message (thread_send) has it go on. Use it when the user asks you to stop work, rather than a message, which only reaches a thread after its turn ends. To keep a ticket's work stopped until it's resumed, use task_pause instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": thread,
                    "reason": text("Why, in a few words, for the thread's line and its user, such as \"pausing all work\"."),
                },
                "required": ["thread"],
            },
        }),
        json!({
            "name": "thread_rename",
            "description": "Renames a chat, yours or another thread's, as the user's Rename does: the name shows in the user's list of conversations and in history search, and stays, so Agent Hub doesn't name the chat again. Use it when the user asks you to name or rename a chat, or when a chat's name no longer says what it's about. Give a short title, about 3 to 6 words, plain, in the chat's language.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": text("The chat's id, from thread_list; or your own thread's id to rename this chat."),
                    "title": text("The new name, on one line."),
                },
                "required": ["thread", "title"],
            },
        }),
        json!({
            "name": "thread_watch",
            "description": "Watches another thread: you get a message when it does one of the events, even while you're idle, until it's marked done or you stop. Events: turn_end (its agent finished a turn, with what it said), question (it asks the user something), error (its turn failed or stopped), paused (its usage limit paused it), done (marked done). A bot gets batched updates and only hears routine turn endings for tickets it waits on. Use it to follow work you handed over without checking on it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": thread,
                    "events": { "type": "array", "items": { "type": "string", "enum": WatchEvent::ALL.map(WatchEvent::name) }, "description": "What to be told about; turn_end, question, error and done by default." },
                    "stop": { "type": "boolean", "description": "Stops watching it instead." },
                },
                "required": ["thread"],
            },
        }),
        json!({
            "name": "thread_answer",
            "description": deciding("Answers the questions another thread's agent waits on", "the options"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": thread,
                    "request": request,
                    "answers": {
                        "type": "array",
                        "items": {
                            "anyOf": [
                                { "type": "array", "items": { "type": "string" } },
                                {
                                    "type": "object",
                                    "properties": {
                                        "text": { "type": "string", "description": "Your own answer, in words, when no option fits." },
                                        "labels": { "type": "array", "items": { "type": "string" }, "description": "Options picked besides, where the question takes any." },
                                    },
                                    "required": ["text"],
                                },
                            ],
                        },
                        "description": "For each question, in order, the labels of the options you pick (one, or several where it takes any), or {\"text\": \"…\"} to answer it in your own words.",
                    },
                },
                "required": ["thread", "request", "answers"],
            },
        }),
        json!({
            "name": "thread_permit",
            "description": deciding("Allows or denies a tool another thread's agent asks to run", "the tool and its input"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": thread,
                    "request": request,
                    "decision": { "type": "string", "enum": ["allow", "deny"] },
                    "reason": text("Why, for its agent, which gets it as a message: what to do instead, say."),
                },
                "required": ["thread", "request", "decision"],
            },
        }),
        json!({
            "name": "thread_continue_with",
            "description": "Carries another thread on with another agent or model, in place: the same thread, the same folder and branch (uncommitted work stays where it is, nothing to apply), in a new session that Agent Hub hands the task, the conversation so far, the plan and the folder's state. Its old session ends and stops waiting for its usage limit, and the task it works on gets the new agent. Use it when a thread working for you (you're its bot) or one whose task you started is paused by its agent's usage limit, failed or stalled, and another agent has room (usage_status says which; a usage limit's notice names it); not while it's in a turn. Agent Hub never moves a thread to another agent by itself: a paused thread waits for its limit to reset unless someone asks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": thread,
                    "agent": { "type": "string", "enum": ["claude", "codex"], "description": "The agent that carries it on; the same one, with another model, works too." },
                    "model": text("One of that agent's models, by id or name; its default when left out."),
                    "effort": text("The effort to work with (low, medium, high…), where the model takes one; its default when left out."),
                    "reason": text("Why, in a few words, for the thread and its task's history; by default what stopped it, such as its usage limit."),
                },
                "required": ["thread", "agent"],
            },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_thread_tools_are_read_and_only_a_bot_has_them() {
        assert_eq!(
            parse("report_to_main", &json!({"message": " AH-1 landed ", "needs_user": true})).unwrap(),
            Call::ReportToMain { message: "AH-1 landed".into(), needs_user: true }
        );
        assert!(parse("report_to_main", &json!({})).is_err());
        assert_eq!(
            parse("repo_lock", &json!({"repo": "/work/app"})).unwrap(),
            Call::RepoLock { repo: Some("/work/app".into()), take: true }
        );
        assert_eq!(parse("repo_unlock", &json!({})).unwrap(), Call::RepoLock { repo: None, take: false });
        for tool in SIDE_TOOLS {
            assert!(crate::tasks::ToolRole::Bot.tools().contains(&tool));
            assert!(!crate::tasks::ToolRole::Agent.tools().contains(&tool));
            assert!(!crate::tasks::ToolRole::Worker.tools().contains(&tool));
        }
    }

    #[test]
    fn reads_calls() {
        assert_eq!(parse("thread_list", &json!({})).unwrap(), Call::List);
        assert_eq!(
            parse("thread_read", &json!({"thread": "b", "last": 500})).unwrap(),
            Call::Read {
                thread: Some("b".into()),
                read: crate::conversation::Read { last: READ_MOST, before: None, query: None }
            }
        );
        // Without a thread, one's own conversation: back from a message, or what holds some words.
        assert_eq!(
            parse("thread_read", &json!({"before": 40, "query": " blue theme "})).unwrap(),
            Call::Read {
                thread: None,
                read: crate::conversation::Read {
                    last: READ_DEFAULT,
                    before: Some(40),
                    query: Some("blue theme".into())
                }
            }
        );
        assert!(parse("thread_read", &json!({"before": "soon"})).unwrap_err().to_string().starts_with("before is"));
        assert_eq!(
            parse("thread_send", &json!({"thread": "b", "message": " Take t4 "})).unwrap(),
            Call::Send { thread: "b".into(), message: "Take t4".into(), reply: true }
        );
        assert!(parse("thread_send", &json!({"thread": "b"})).is_err());
        assert!(parse("thread_send", &json!({})).unwrap_err().to_string().contains("thread_list"));
        assert_eq!(
            parse("thread_stop", &json!({"thread": "b", "reason": " pausing all work "})).unwrap(),
            Call::Stop { thread: "b".into(), reason: Some("pausing all work".into()) }
        );
        assert_eq!(
            parse("thread_stop", &json!({"thread": "b"})).unwrap(),
            Call::Stop { thread: "b".into(), reason: None }
        );
        assert!(parse("thread_stop", &json!({})).is_err());
        assert_eq!(
            parse("thread_rename", &json!({"thread": "b", "title": "  Fixing the login bug "})).unwrap(),
            Call::Rename { thread: "b".into(), title: "Fixing the login bug".into() }
        );
        assert!(parse("thread_rename", &json!({"thread": "b", "title": "  "})).is_err());
        assert!(parse("thread_rename", &json!({"title": "x"})).is_err());
        let Call::Watch { events, stop, .. } = parse("thread_watch", &json!({"thread": "b"})).unwrap() else {
            panic!("a watch")
        };
        assert_eq!((events.len(), stop), (4, false));
        assert_eq!(
            parse("thread_watch", &json!({"thread": "b", "events": ["paused"]})).unwrap(),
            Call::Watch { thread: "b".into(), events: vec![WatchEvent::Paused], stop: false }
        );
        assert!(parse("thread_watch", &json!({"thread": "b", "events": ["soon"]})).is_err());
    }

    #[test]
    fn reads_a_thread_going_on_with_another_agent() {
        assert_eq!(
            parse("thread_continue_with", &json!({"thread": "w", "agent": "claude"})).unwrap(),
            Call::ContinueWith {
                thread: "w".into(),
                agent: AgentKind::Claude,
                model: None,
                effort: None,
                reason: None
            }
        );
        let full = json!({
            "thread": "w", "agent": "codex", "model": " gpt-6.2-sol ", "effort": "high", "reason": "It stalled",
        });
        assert_eq!(
            parse("thread_continue_with", &full).unwrap(),
            Call::ContinueWith {
                thread: "w".into(),
                agent: AgentKind::Codex,
                model: Some("gpt-6.2-sol".into()),
                effort: Some("high".into()),
                reason: Some("It stalled".into()),
            }
        );
        let refused = |arguments: Value| parse("thread_continue_with", &arguments).unwrap_err().to_string();
        assert!(refused(json!({"agent": "claude"})).starts_with("thread is missing"));
        assert_eq!(refused(json!({"thread": "w"})), "agent is missing: claude or codex");
        assert_eq!(refused(json!({"thread": "w", "agent": "gemini"})), "gemini isn't an agent: use claude or codex");
    }

    #[test]
    fn reads_decisions() {
        assert_eq!(
            parse("thread_answer", &json!({"thread": "w", "request": "r1", "answers": [["Blue"], "Linux"]})).unwrap(),
            Call::Decide {
                thread: "w".into(),
                request: "r1".into(),
                decision: Decision::Answers(vec![Answer::picked(["Blue"]), Answer::picked(["Linux"])]),
                note: None,
            }
        );
        // Answers in one's own words, with or without options picked.
        let Call::Decide { decision, .. } = parse(
            "thread_answer",
            &json!({"thread": "w", "request": "r1", "answers": [{"text": "Teal"}, {"labels": ["Linux"], "text": "BSD"}]}),
        )
        .unwrap() else {
            panic!("a decision")
        };
        assert_eq!(
            decision,
            Decision::Answers(vec![
                Answer::typed("Teal"),
                Answer { picked: vec!["Linux".into()], typed: "BSD".into() }
            ])
        );
        assert_eq!(
            parse(
                "thread_permit",
                &json!({"thread": "w", "request": "r2", "decision": "deny", "reason": "Not on main"})
            )
            .unwrap(),
            Call::Decide {
                thread: "w".into(),
                request: "r2".into(),
                decision: Decision::Permit { allow: false },
                note: Some("Not on main".into()),
            }
        );
        let refused = |tool: &str, arguments: Value| parse(tool, &arguments).unwrap_err().to_string();
        assert!(refused("thread_answer", json!({"thread": "w", "answers": []})).starts_with("request is missing"));
        assert!(refused("thread_answer", json!({"thread": "w", "request": "r"})).starts_with("answers is missing"));
        assert_eq!(
            refused("thread_answer", json!({"thread": "w", "request": "r", "answers": [{"text": 3}]})),
            "an answer's text is text"
        );
        assert_eq!(
            refused("thread_permit", json!({"thread": "w", "request": "r", "decision": "yes"})),
            "decision is allow or deny"
        );
        // A plan is decided on its ticket (task_plan), not as a thread's request.
        assert!(parse("thread_plan", &json!({"thread": "w", "request": "r", "decision": "approve"})).is_err());
    }

    #[test]
    fn a_forwarded_request_says_what_it_asks_and_how_to_decide_it() {
        let request = PermissionRequest {
            id: "r9".into(),
            tool_call_id: None,
            tool: "Bash".into(),
            kind: ar_agents::ToolKind::Run,
            summary: "git push".into(),
            input: r#"{"command":"git push"}"#.into(),
            always: None,
            prompt: None,
        };
        let text = forwarded("w1", "Task t4: Ship it", Some("t4 (Ship it)"), &request);
        assert!(text.starts_with(FORWARDED), "{text}");
        assert!(text.contains("Thread w1 (Task t4: Ship it), working on task t4 (Ship it), asks you to let it run a tool (request r9):\n\nRun Bash: git push\nInput: {\"command\":\"git push\"}"), "{text}");
        assert!(
            text.contains(
                "Decide it with thread_permit, giving thread \"w1\", request \"r9\" and decision allow or deny"
            ),
            "{text}"
        );
        assert!(text.contains("ask them here with your own question tool"), "{text}");
    }

    #[test]
    fn each_tool_is_defined_and_says_when_to_use_it() {
        let names: Vec<String> = definitions().iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(names, TOOLS);
        assert!(definitions().iter().all(|tool| tool["description"].as_str().unwrap().contains("Use it")));
    }
}
