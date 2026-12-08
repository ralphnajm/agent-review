//! The adapter against real Claude Code output, recorded from the version
//! each fixture folder is named after (personal data removed).

use std::path::PathBuf;

use ar_agents::usage::{UsageStatus, UsageUpdate};
use ar_agents::{
    Answer, Capabilities, ContextKind, Event, McpStatus, Prompt, PromptAnswer, Protocol as _, Source, ToolKind,
};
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
    let recorded = ["reply", "tool", "error", "thinking", "subagent", "compact", "mcp-edit", "question", "usage"];
    for name in recorded.into_iter().chain(["limit", "spend-limit"]) {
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
        Event::ToolCall(call) if call.name == "Bash" => Some((call.id.clone(), call.kind, call.summary.clone())),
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
    // "Always allow" offers Claude Code's own suggestion: this command.
    let always = asked.and_then(|r| r.always.as_deref());
    assert_eq!(always.map(|rule| (rule.tool.as_str(), rule.content.as_deref())), Some(("Bash", Some("echo hi *"))));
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

/// What the session offered, as it last said.
fn capabilities(events: &[Event]) -> Capabilities {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            Event::Capabilities(capabilities) => Some(capabilities.clone()),
            _ => None,
        })
        .expect("the session says what it offers")
}

#[test]
fn a_session_says_what_it_offers() {
    let (events, _) = decode("reply");
    let offers = capabilities(&events);
    let command = |name: &str| offers.commands.iter().find(|command| command.name == name).cloned();
    let greet = command("greet").expect("the project's command");
    assert_eq!((greet.description.as_str(), greet.argument_hint.as_deref()), ("Greets someone", Some("<name>")));
    assert_eq!((greet.source, greet.skill), (Source::Project, false));
    let tidy = command("tidy").expect("the project's skill");
    assert_eq!((tidy.source, tidy.skill), (Source::Project, true));
    assert_eq!(tidy.description, "Tidies a text file's whitespace.");
    assert_eq!(command("compact").map(|command| command.source), Some(Source::Builtin));
    assert!(offers.subagents.iter().any(|agent| agent.name == "reviewer" && agent.description == "Reviews a change."));
    let demo = offers.mcp_servers.iter().find(|server| server.name == "demo").expect("the project's MCP server");
    assert_eq!(
        (demo.status, demo.source, demo.tools.as_slice()),
        (McpStatus::Connected, Source::Project, &["echo".to_owned()][..])
    );
    assert!(
        offers
            .mcp_servers
            .iter()
            .any(|server| server.status == McpStatus::NeedsSignIn && server.source == Source::Account)
    );
}

#[test]
fn thinking_comes_before_the_reply() {
    let (events, _) = decode("thinking");
    let thinking = events.iter().position(|event| *event == Event::ThinkingStarted).expect("thinking");
    let text = events.iter().position(|event| *event == Event::TextStarted).expect("a reply");
    assert!(thinking < text);
    assert!(events.iter().any(|event| matches!(event, Event::ThinkingDelta(_))));
}

#[test]
fn a_subagents_work_is_under_its_call() {
    let (events, _) = decode("subagent");
    let call = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCall(call) if call.name == "Agent" => Some(call.id.clone()),
            _ => None,
        })
        .expect("the call that starts the subagent");
    assert!(events.iter().any(|event| matches!(event,
        Event::SubagentStarted { tool_call_id, subagent: Some(subagent), .. } if *tool_call_id == call && subagent == "general-purpose")));
    let inner: Vec<&Event> = events
        .iter()
        .filter_map(|event| match event {
            Event::Subagent { tool_call_id, event } if *tool_call_id == call => Some(event.as_ref()),
            _ => None,
        })
        .collect();
    assert!(inner.iter().any(|event| matches!(event, Event::ToolCall(call) if call.name == "Bash")), "{inner:?}");
    assert!(inner.iter().any(|event| matches!(event, Event::ToolResult { .. })));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::SubagentProgress { tool_call_id, .. } if *tool_call_id == call))
    );
    assert!(events.contains(&Event::SubagentFinished { tool_call_id: call, error: None }));
    // Only the session's own tool calls are top-level.
    assert!(!events.iter().any(|event| matches!(event, Event::ToolCall(call) if call.name == "Bash")));
}

#[test]
fn compacting_reports_the_context_before_and_after() {
    let (events, _) = decode("compact");
    let compaction = events
        .iter()
        .find_map(|event| match event {
            Event::Compacted(compaction) => Some(compaction.clone()),
            _ => None,
        })
        .expect("a compaction");
    assert!(compaction.manual);
    assert!(compaction.tokens_before.zip(compaction.tokens_after).is_some_and(|(before, after)| before > after));
}

#[test]
fn mcp_tools_and_edits_are_tool_calls() {
    let (events, _) = decode("mcp-edit");
    let calls: Vec<&ar_agents::ToolCall> = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect();
    let echo = calls.iter().find(|call| call.name == "mcp__demo__echo").expect("the MCP tool's call");
    assert_eq!((echo.label.as_str(), echo.server.as_deref()), ("echo", Some("demo")));
    assert_eq!(echo.input, r#"{"text":"hi"}"#);
    let edit = calls.iter().find(|call| call.name == "Edit").expect("an Edit");
    let input: serde_json::Value = serde_json::from_str(&edit.input).unwrap();
    assert_eq!((input["old_string"].as_str(), input["new_string"].as_str()), (Some("world"), Some("there")));
}

#[test]
fn a_question_is_asked_and_answered_the_way_claude_code_takes_it() {
    let (events, _) = decode("question");
    let request = events
        .iter()
        .find_map(|e| match e {
            Event::PermissionRequest(request) if request.prompt.is_some() => Some(request),
            _ => None,
        })
        .expect("an AskUserQuestion request");
    let Some(Prompt::Questions { questions }) = &request.prompt else { panic!("{request:?}") };
    let first = &questions[0];
    assert!(first.options.len() >= 2, "{first:?}");
    // The adapter answers as the recording did: the picked label in the tool's input, by question.
    let label = first.options[0].label.clone();
    let answered_with = |answer: Answer| {
        let reply = Claude::default().answer_prompt(request, &PromptAnswer::Answers(vec![answer]));
        let reply: serde_json::Value = serde_json::from_str(&reply[0]).unwrap();
        assert_eq!(reply["response"]["response"]["behavior"], "allow");
        let input = &reply["response"]["response"]["updatedInput"];
        assert_eq!(input["questions"][0]["question"], first.question.as_str(), "the questions go back as asked");
        input["answers"][first.question.as_str()].clone()
    };
    assert_eq!(answered_with(Answer::picked([label.clone()])), label.as_str());
    // An answer in the user's own words goes as that question's answer, as Claude Code's own "Other" does.
    assert_eq!(answered_with(Answer::typed("Teal, please")), "Teal, please");
    // ...which Claude Code took: its tool result names the question and the answer.
    let answered = format!("\"{}\"=\"{label}\"", first.question);
    let result = events.iter().find_map(|e| match e {
        Event::ToolResult { id, output, .. } if request.tool_call_id.as_deref() == Some(id.as_str()) => Some(output),
        _ => None,
    });
    assert!(result.is_some_and(|output| output.contains(&answered)), "{result:?}");
}

/// The usage updates among `events`.
fn usage_updates(events: &[Event]) -> Vec<UsageUpdate> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Usage(update) => Some(update.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_turn_reports_the_plans_windows() {
    let (events, _) = decode("reply");
    let update = usage_updates(&events).pop().expect("a rate_limit_event");
    assert!(!update.complete);
    assert_eq!(update.limited, Some(false));
    let used: Vec<(&str, &str, String)> = update
        .windows
        .iter()
        .map(|window| (window.id.as_str(), window.label.as_str(), format!("{:.0}", window.used_percent)))
        .collect();
    assert_eq!(used, [("five_hour", "5-hour", "41".to_owned()), ("seven_day", "Weekly", "29".to_owned())]);
    assert_eq!(update.windows[0].resets_at, Some(1_796_127_000));
}

#[test]
fn get_usage_answers_every_window_and_the_credits() {
    let mut probe = ar_claude::usage::UsageProbe;
    let handshake = probe.handshake();
    assert!(handshake[0].contains(r#""subtype":"get_usage""#) && handshake[0].contains(r#""skip_behaviors":true"#));
    let events: Vec<Event> = lines("usage").iter().flat_map(|line| probe.decode(line).events).collect();
    let [update] = usage_updates(&events).try_into().unwrap();
    assert!(update.complete);
    assert_eq!(update.plan.as_deref(), Some("team"));
    let used: Vec<(&str, &str, f64)> =
        update.windows.iter().map(|window| (window.id.as_str(), window.label.as_str(), window.used_percent)).collect();
    assert_eq!(
        used,
        [("five_hour", "5-hour", 34.0), ("seven_day", "Weekly", 45.0), ("model:Fable", "Weekly Fable", 22.0)]
    );
    // 2026-12-01T17:20:00.018610+00:00
    assert_eq!(update.windows[0].resets_at, Some(1_796_145_600));
    let credits = update.credits.unwrap();
    assert!(credits.enabled);
    assert_eq!((credits.used, credits.limit, credits.currency.as_deref()), (Some(10.97), Some(20.0), Some("USD")));
    assert_eq!(update.limited, Some(false));
}

#[test]
fn a_turn_the_limit_refused_says_until_when() {
    let (events, _) = decode("limit");
    let updates = usage_updates(&events);
    let refused = updates.iter().find(|update| update.reason.is_some()).expect("the API error's update");
    assert_eq!(refused.limited, Some(true));
    assert_eq!(refused.limited_until, Some(1_796_144_400));
    assert_eq!(refused.reason.as_deref(), Some("You've hit your session limit · resets 5pm (UTC)"));
    // The turn still ends with the error, after the limit is known.
    let at = |pred: &dyn Fn(&Event) -> bool| events.iter().position(pred).unwrap();
    assert!(
        at(&|e| matches!(e, Event::Usage(u) if u.reason.is_some()))
            < at(&|e| matches!(e, Event::TurnFinished { error: Some(_) }))
    );
    let mut status = UsageStatus::new(ar_agents::AgentKind::Claude);
    for update in updates {
        status.apply(update, 1_796_130_000);
    }
    assert!(status.is_limited(1_796_130_000));
    assert_eq!(status.limited_until(1_796_130_000), Some(1_796_144_400));
    assert_eq!(status.used_percent(1_796_130_000), Some(100.0));
}

#[test]
fn a_turn_a_members_spend_limit_refused_is_limited_until_its_window_resets() {
    let (events, _) = decode("spend-limit");
    let updates = usage_updates(&events);
    // Usage credits ran out with the 5-hour window: the turn is refused, not paid for.
    assert!(updates.iter().all(|update| update.limited == Some(true)), "{updates:#?}");
    let refused = updates.iter().find(|update| update.reason.is_some()).expect("the API error's update");
    // 2026-12-07 14:10 in Europe/Berlin, as the message says.
    assert_eq!(refused.limited_until, Some(1_796_649_000));
    assert!(refused.reason.as_deref().is_some_and(|reason| reason.contains("individual spend limit")));
    let error = events.iter().find_map(|event| match event {
        Event::TurnFinished { error: Some(error) } => Some(error.clone()),
        _ => None,
    });
    let hint = error.and_then(|error| ar_agents::Adapter::hint(&ar_claude::ClaudeAdapter, &error));
    assert!(hint.is_some_and(|hint| hint.contains("limit is reached")));
    let mut status = UsageStatus::new(ar_agents::AgentKind::Claude);
    for update in updates {
        status.apply(update, 1_796_635_000);
    }
    assert_eq!(status.limited_until(1_796_635_000), Some(1_796_649_000));
}

/// A reset as the test compares it: its id, windows, expiry and count.
type Listed<'a> = (Option<&'a str>, Vec<&'a str>, Option<i64>, u64);

#[test]
fn get_usage_lists_the_limit_resets_left() {
    let mut probe = ar_claude::usage::UsageProbe;
    let events: Vec<Event> = lines("usage-resets").iter().flat_map(|line| probe.decode(line).events).collect();
    let [update] = usage_updates(&events).try_into().unwrap();
    let resets = update.limit_resets.expect("the resets");
    // The grant with none left isn't listed.
    assert_eq!(resets.available_count, 3);
    let listed: Vec<Listed<'_>> = resets
        .resets
        .iter()
        .map(|reset| {
            (reset.id.as_deref(), reset.windows.iter().map(String::as_str).collect(), reset.expires_at, reset.count)
        })
        .collect();
    assert_eq!(
        listed,
        [
            // 2026-12-03T12:00:00Z
            (Some("grant_0001"), vec!["5-hour"], Some(1_796_299_200), 2),
            // 2026-12-20T00:00:00Z
            (Some("grant_0002"), vec!["5-hour", "Weekly"], Some(1_797_724_800), 1),
        ]
    );
    // Claude Code redeems them only in its own settings.
    assert!(resets.resets.iter().all(|reset| !reset.can_apply));
    assert!(!resets.can_apply(None, 1_796_000_000));
    // The rest of the answer still reads.
    assert_eq!(update.windows.len(), 3);
}
