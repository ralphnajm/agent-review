//! The adapter against real Claude Code output, recorded from the version
//! each fixture folder is named after (personal data removed).

use std::path::PathBuf;

use ar_agents::{ContextKind, Event, Protocol as _, ToolKind};
use ar_claude::Claude;
use ar_claude::wire::Message;

const VERSION: &str = "2.1.332";

fn lines(name: &str) -> Vec<String> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(VERSION).join(format!("{name}.jsonl"));
    std::fs::read_to_string(&path).unwrap().lines().map(str::to_owned).collect()
}

/// The events a session's lines decode to, and the replies the adapter wrote back.
fn decode(name: &str) -> (Vec<Event>, Vec<String>) {
    let mut claude = Claude::default();
    let (mut events, mut replies) = (Vec::new(), Vec::new());
    for line in lines(name) {
        let decoded = claude.decode(&line);
        events.extend(decoded.events);
        replies.extend(decoded.replies);
    }
    (events, replies)
}

#[test]
fn every_recorded_line_is_a_message() {
    for name in ["reply", "tool", "error", "thinking", "subagent", "compact", "mcp-edit"] {
        for (number, line) in lines(name).iter().enumerate() {
            let parsed = serde_json::from_str::<Message>(line);
            assert!(parsed.is_ok(), "{name}.jsonl:{}: {}", number + 1, parsed.unwrap_err());
        }
    }
}

#[test]
fn a_reply_streams_its_text_and_reports_the_session() {
    let (events, replies) = decode("reply");
    assert!(replies.is_empty(), "{replies:?}");
    let models = events.iter().find_map(|event| match event {
        Event::Models(models) => Some(models),
        _ => None,
    });
    assert!(models.is_some_and(|models| models.iter().any(|m| m.id == "opus" && !m.efforts.is_empty())));
    assert!(events.iter().any(|e| matches!(e, Event::Settings { model: Some(_), .. })));
    assert!(
        events.iter().any(|e| matches!(e, Event::Started { id, model: Some(_), folder: Some(_) } if !id.is_empty()))
    );
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            Event::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text.trim(), "OK");
    assert!(events.contains(&Event::TurnFinished { error: None }));
    let usage = events.iter().find_map(|e| match e {
        Event::ContextUsage(usage) => Some(usage),
        _ => None,
    });
    assert!(usage.is_some_and(|u| u.max > 0 && u.categories.iter().any(|c| c.kind == ContextKind::Free)));
}

#[test]
fn a_tool_asks_runs_and_returns() {
    let (events, _) = decode("tool");
    let call = events.iter().find_map(|e| match e {
        Event::ToolCall { id, name, kind, summary } if name == "Bash" => Some((id.clone(), *kind, summary.clone())),
        _ => None,
    });
    let (id, kind, summary) = call.expect("a Bash call");
    assert_eq!(kind, ToolKind::Run);
    assert!(summary.contains("echo hi"), "{summary}");
    let asked = events.iter().find_map(|e| match e {
        Event::PermissionRequest(request) => Some(request),
        _ => None,
    });
    assert!(asked.is_some_and(|r| r.tool == "Bash" && r.tool_call_id.as_deref() == Some(id.as_str())));
    assert!(events.iter().any(|e| matches!(e, Event::ToolResult { id: result, is_error: false, .. } if *result == id)));
    assert!(events.contains(&Event::TurnFinished { error: None }));
}

#[test]
fn an_unknown_model_ends_the_turn_with_its_error() {
    let (events, _) = decode("error");
    let error = events.iter().find_map(|e| match e {
        Event::TurnFinished { error } => error.clone(),
        _ => None,
    });
    assert!(error.is_some_and(|error| error.contains("issue with the selected model")));
}
