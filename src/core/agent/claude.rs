//! Claude Code's stream-json protocol: `claude -p` reads user messages and
//! control responses as JSON lines on stdin, and writes the conversation
//! (with partial messages for streaming text) and control requests, such as
//! asking to use a tool, as JSON lines on stdout.

use std::ffi::OsString;

use serde_json::{Value, json};

use super::{Decoded, Event, PermissionRequest, Protocol};

#[derive(Debug, Default)]
pub struct Claude;

impl Protocol for Claude {
    fn args(&self) -> Vec<OsString> {
        [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            // Ask on stdin/stdout, as a control request, whether a tool may run.
            "--permission-prompt-tool",
            "stdio",
        ]
        .into_iter()
        .map(OsString::from)
        .collect()
    }

    fn handshake(&mut self) -> Vec<String> {
        vec![
            json!({"type": "control_request", "request_id": "initialize", "request": {"subtype": "initialize"}})
                .to_string(),
        ]
    }

    fn user_message(&mut self, text: &str) -> Vec<String> {
        vec![json!({"type": "user", "message": {"role": "user", "content": text}}).to_string()]
    }

    fn answer(&mut self, request: &PermissionRequest, allow: bool) -> Vec<String> {
        let input: Value = serde_json::from_str(&request.input).unwrap_or_else(|_| json!({}));
        let decision = if allow {
            json!({"behavior": "allow", "updatedInput": input})
        } else {
            json!({"behavior": "deny", "message": "The user declined this tool call."})
        };
        vec![control_response(&request.id, &decision)]
    }

    fn decode(&mut self, line: &str) -> Decoded {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return Decoded::default();
        };
        let mut decoded = Decoded::default();
        // Messages of subagents the agent started carry the tool call that started them.
        let top_level = message.get("parent_tool_use_id").is_none_or(Value::is_null);
        match str_at(&message, "type") {
            "system" if str_at(&message, "subtype") == "init" => decoded.events.push(Event::Started {
                id: str_at(&message, "session_id").to_owned(),
                model: message.get("model").and_then(Value::as_str).map(str::to_owned),
            }),
            "stream_event" if top_level => {
                let event = &message["event"];
                match str_at(event, "type") {
                    "content_block_start" if str_at(&event["content_block"], "type") == "text" => {
                        decoded.events.push(Event::TextStarted);
                    }
                    "content_block_delta" if str_at(&event["delta"], "type") == "text_delta" => {
                        decoded.events.push(Event::TextDelta(str_at(&event["delta"], "text").to_owned()));
                    }
                    _ => {}
                }
            }
            "assistant" if top_level => {
                for block in blocks(&message) {
                    if str_at(block, "type") == "tool_use" {
                        let name = str_at(block, "name");
                        decoded.events.push(Event::ToolCall {
                            id: str_at(block, "id").to_owned(),
                            name: name.to_owned(),
                            summary: summary(name, &block["input"]),
                        });
                    }
                }
            }
            "user" if top_level => {
                for block in blocks(&message) {
                    if str_at(block, "type") == "tool_result" {
                        decoded.events.push(Event::ToolResult {
                            id: str_at(block, "tool_use_id").to_owned(),
                            output: result_text(&block["content"]),
                            is_error: block["is_error"].as_bool().unwrap_or(false),
                        });
                    }
                }
            }
            "result" => {
                let error = message["is_error"].as_bool().unwrap_or(false).then(|| {
                    let text = message.get("result").and_then(Value::as_str).unwrap_or_default();
                    if text.is_empty() { str_at(&message, "subtype").replace('_', " ") } else { text.to_owned() }
                });
                decoded.events.push(Event::TurnFinished { error });
            }
            "control_request" => {
                let id = str_at(&message, "request_id");
                let request = &message["request"];
                if str_at(request, "subtype") == "can_use_tool" {
                    let tool = str_at(request, "tool_name");
                    decoded.events.push(Event::PermissionRequest(PermissionRequest {
                        id: id.to_owned(),
                        tool_call_id: request.get("tool_use_id").and_then(Value::as_str).map(str::to_owned),
                        tool: tool.to_owned(),
                        summary: summary(tool, &request["input"]),
                        input: request["input"].to_string(),
                    }));
                } else {
                    // Answer what the app doesn't handle, so the agent doesn't wait forever.
                    decoded.replies.push(
                        json!({"type": "control_response", "response": {"subtype": "error", "request_id": id, "error": "Not supported"}})
                            .to_string(),
                    );
                }
            }
            _ => {}
        }
        decoded
    }
}

fn control_response(id: &str, response: &Value) -> String {
    json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": response}})
        .to_string()
}

fn str_at<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn blocks(message: &Value) -> &[Value] {
    message["message"]["content"].as_array().map_or_default(Vec::as_slice)
}

/// A tool result's text: a string, or the text of its blocks.
fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

/// One line saying what a tool call does, from the input that matters most for the tool.
fn summary(tool: &str, input: &Value) -> String {
    let key = match tool {
        "Bash" => "command",
        "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => "file_path",
        "Grep" | "Glob" => "pattern",
        "WebFetch" => "url",
        "WebSearch" => "query",
        "Task" | "Agent" => "description",
        _ => "",
    };
    let text = input.get(key).and_then(Value::as_str).map_or_else(|| compact(input), str::to_owned);
    let line = text.lines().next().unwrap_or_default();
    if line.chars().count() > 200 || text.lines().nth(1).is_some() {
        format!("{}…", line.chars().take(200).collect::<String>())
    } else {
        line.to_owned()
    }
}

fn compact(input: &Value) -> String {
    match input {
        Value::Object(map) if map.is_empty() => String::new(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(line: &Value) -> Decoded {
        Claude.decode(&line.to_string())
    }

    #[test]
    fn starts_with_the_session_id_and_model() {
        let decoded =
            decode(&json!({"type": "system", "subtype": "init", "session_id": "abc", "model": "claude-opus-5-5"}));
        assert_eq!(decoded.events, [Event::Started { id: "abc".into(), model: Some("claude-opus-5-5".into()) }]);
    }

    #[test]
    fn streams_top_level_text_only() {
        let start = json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}});
        let delta = json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}});
        let nested = json!({"type": "stream_event", "parent_tool_use_id": "toolu_1", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "inner"}}});
        assert_eq!(decode(&start).events, [Event::TextStarted]);
        assert_eq!(decode(&delta).events, [Event::TextDelta("hi".into())]);
        assert_eq!(decode(&nested).events, []);
    }

    #[test]
    fn reports_tool_calls_and_results() {
        let call = json!({"type": "assistant", "parent_tool_use_id": null, "message": {"content": [
            {"type": "text", "text": "Running it"},
            {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "touch a\ntouch b", "description": "Make files"}}
        ]}});
        assert_eq!(
            decode(&call).events,
            [Event::ToolCall { id: "toolu_1".into(), name: "Bash".into(), summary: "touch a…".into() }]
        );
        let result = json!({"type": "user", "parent_tool_use_id": null, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "done"}], "is_error": true}
        ]}});
        assert_eq!(
            decode(&result).events,
            [Event::ToolResult { id: "toolu_1".into(), output: "done".into(), is_error: true }]
        );
    }

    #[test]
    fn finishes_turns_with_their_error() {
        assert_eq!(
            decode(&json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok"})).events,
            [Event::TurnFinished { error: None }]
        );
        assert_eq!(
            decode(&json!({"type": "result", "subtype": "error_max_turns", "is_error": true})).events,
            [Event::TurnFinished { error: Some("error max turns".into()) }]
        );
    }

    #[test]
    fn asks_permission_and_answers_with_the_input() {
        let line = json!({"type": "control_request", "request_id": "req-1", "request": {
            "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "toolu_1", "input": {"command": "ls"}
        }});
        let decoded = decode(&line);
        let [Event::PermissionRequest(request)] = decoded.events.as_slice() else { panic!("{decoded:?}") };
        assert_eq!(request.tool_call_id.as_deref(), Some("toolu_1"));
        assert_eq!(request.summary, "ls");

        let allow: Value = serde_json::from_str(&Claude.answer(request, true)[0]).unwrap();
        assert_eq!(allow["response"]["request_id"], "req-1");
        assert_eq!(allow["response"]["response"], json!({"behavior": "allow", "updatedInput": {"command": "ls"}}));
        let deny: Value = serde_json::from_str(&Claude.answer(request, false)[0]).unwrap();
        assert_eq!(deny["response"]["response"]["behavior"], "deny");
    }

    #[test]
    fn declines_control_requests_it_does_not_handle() {
        let decoded =
            decode(&json!({"type": "control_request", "request_id": "req-2", "request": {"subtype": "hook_callback"}}));
        assert_eq!(decoded.events, []);
        let reply: Value = serde_json::from_str(&decoded.replies[0]).unwrap();
        assert_eq!(reply["response"]["subtype"], "error");
        assert_eq!(reply["response"]["request_id"], "req-2");
    }
}
