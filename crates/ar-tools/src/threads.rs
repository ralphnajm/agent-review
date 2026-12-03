//! The thread tools: agents and bots reach other threads directly, rather
//! than through task comments (which are for the operator). They list and
//! read the threads they may see, message one (its reply comes back by
//! itself) and watch one for what it does. The calls are read here into
//! [`Call`]s; the app carries them out and checks who may reach which thread.

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use ar_store::links::WatchEvent;

/// The thread tools, which every role has.
pub const TOOLS: [&str; 4] = ["thread_list", "thread_read", "thread_send", "thread_watch"];

/// How many of a thread's last messages `thread_read` shows by default, and at most.
pub const READ_DEFAULT: usize = 10;
pub const READ_MOST: usize = 50;

/// A thread tool's call, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// The threads the caller may reach.
    List,
    /// The last `last` messages of `thread`.
    Read { thread: String, last: usize },
    /// A message to `thread`; its reply comes back when `reply`.
    Send { thread: String, message: String, reply: bool },
    /// Tell the caller when `thread` does one of `events`, or stop telling it.
    Watch { thread: String, events: Vec<WatchEvent>, stop: bool },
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
            Call::Read { thread: thread()?, last }
        }
        "thread_send" => Call::Send {
            thread: thread()?,
            message: text("message").context("message is missing")?.to_owned(),
            reply: arguments.get("reply").and_then(Value::as_bool).unwrap_or(true),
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
        other => bail!("Unknown tool {other}"),
    })
}

/// The definitions of the thread tools, for `tools/list`.
pub fn definitions() -> Vec<Value> {
    let text = |what: &str| json!({ "type": "string", "description": what });
    let thread = text("The thread's id, from thread_list.");
    vec![
        json!({
            "name": "thread_list",
            "description": "Lists the other threads you can reach in Agent Hub, a line each: id, title, agent, state (running, idle, asking, done…), the task it works on and who it works with (the user, a bot). Use it to find the thread to message, read or watch, such as the agent working on a task you made.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "thread_read",
            "description": "Reads another thread's last messages: what its user or the app sent it, and what its agent answered. Use it to catch up on what another agent did or said before you message it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread": thread,
                    "last": { "type": "integer", "minimum": 1, "maximum": READ_MOST, "description": format!("How many of its last messages; {READ_DEFAULT} by default.") },
                },
                "required": ["thread"],
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "thread_send",
            "description": "Sends a message to another thread's agent, which it gets as its next message (after the turn it's in, if any), marked as from your thread. Its reply comes back to you by itself as a message once it finishes that turn: end your turn instead of waiting. Use it to talk to other agents (to hand over work, ask, or answer), not task comments, which are for the user.",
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
            "name": "thread_watch",
            "description": "Watches another thread: you get a message when it does one of the events, even while you're idle, until it's marked done or you stop. Events: turn_end (its agent finished a turn, with what it said), question (it asks the user something), error (its turn failed or stopped), paused (its usage limit paused it), done (marked done). Use it to follow work you handed over without checking on it.",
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
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_calls() {
        assert_eq!(parse("thread_list", &json!({})).unwrap(), Call::List);
        assert_eq!(
            parse("thread_read", &json!({"thread": "b", "last": 500})).unwrap(),
            Call::Read { thread: "b".into(), last: READ_MOST }
        );
        assert_eq!(
            parse("thread_send", &json!({"thread": "b", "message": " Take t4 "})).unwrap(),
            Call::Send { thread: "b".into(), message: "Take t4".into(), reply: true }
        );
        assert!(parse("thread_send", &json!({"thread": "b"})).is_err());
        assert!(parse("thread_read", &json!({})).unwrap_err().to_string().contains("thread_list"));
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
    fn each_tool_is_defined_and_says_when_to_use_it() {
        let names: Vec<String> = definitions().iter().map(|tool| tool["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(names, TOOLS);
        assert!(definitions().iter().all(|tool| tool["description"].as_str().unwrap().contains("Use it")));
    }
}
