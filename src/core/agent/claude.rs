//! Claude Code's stream-json protocol: `claude -p` reads user messages and
//! control responses as JSON lines on stdin, and writes the conversation
//! (with partial messages for streaming text) and control requests, such as
//! asking to use a tool, as JSON lines on stdout.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use base64::Engine as _;

use super::{
    Attachment, ContextCategory, ContextKind, ContextUsage, Decoded, Event, ModelOption, PermissionRequest, Protocol,
    StartOptions, ToolKind,
};

#[derive(Debug, Default)]
pub struct Claude {
    /// The calls of the worktree tools waiting for their results, by id:
    /// whether each enters a worktree or leaves it.
    worktree_calls: HashMap<String, bool>,
}

impl Protocol for Claude {
    fn args(&self, options: &StartOptions) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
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
        .collect();
        let flags = [("--resume", &options.resume), ("--model", &options.model), ("--effort", &options.effort)];
        for (flag, value) in flags {
            if let Some(value) = value {
                args.extend([OsString::from(flag), OsString::from(value)]);
            }
        }
        // Added to the user's own MCP servers, which stay.
        if !options.mcp_servers.is_empty() {
            let servers: serde_json::Map<String, Value> = options.mcp_servers.iter().cloned().collect();
            args.extend([OsString::from("--mcp-config"), OsString::from(json!({"mcpServers": servers}).to_string())]);
        }
        if !options.allowed_tools.is_empty() {
            args.extend([OsString::from("--allowedTools"), OsString::from(options.allowed_tools.join(","))]);
        }
        args
    }

    fn handshake(&mut self) -> Vec<String> {
        vec![
            control_request(INITIALIZE, &json!({"subtype": "initialize"})),
            control_request(SETTINGS, &json!({"subtype": "get_settings"})),
        ]
    }

    fn user_message(&mut self, text: &str, attachments: &[Attachment]) -> Vec<String> {
        let content = if attachments.is_empty() { json!(text) } else { content_blocks(text, attachments) };
        vec![json!({"type": "user", "message": {"role": "user", "content": content}}).to_string()]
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

    fn set_model(&mut self, id: &str) -> Vec<String> {
        vec![control_request(SET_MODEL, &json!({"subtype": "set_model", "model": id}))]
    }

    fn set_effort(&mut self, effort: &str) -> Vec<String> {
        vec![
            control_request(
                SET_EFFORT,
                &json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": effort}}),
            ),
            control_request(SETTINGS, &json!({"subtype": "get_settings"})),
        ]
    }

    fn request_context_usage(&mut self) -> Vec<String> {
        // `summary` answers from the last response and local estimates, without counting tokens again.
        vec![control_request(CONTEXT, &json!({"subtype": "get_context_usage", "detail": "summary"}))]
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
                        if let Some(enters) = match name {
                            "EnterWorktree" => Some(true),
                            "ExitWorktree" => Some(false),
                            _ => None,
                        } {
                            self.worktree_calls.insert(str_at(block, "id").to_owned(), enters);
                        }
                        decoded.events.push(Event::ToolCall {
                            id: str_at(block, "id").to_owned(),
                            name: name.to_owned(),
                            kind: kind(name),
                            summary: summary(name, &block["input"]),
                        });
                    }
                }
            }
            "user" if top_level => {
                for block in blocks(&message) {
                    if str_at(block, "type") == "tool_result" {
                        let id = str_at(block, "tool_use_id").to_owned();
                        let output = result_text(&block["content"]);
                        let is_error = block["is_error"].as_bool().unwrap_or(false);
                        if let Some(enters) = self.worktree_calls.remove(&id)
                            && !is_error
                        {
                            match (enters, worktree_path(&output)) {
                                (true, Some(folder)) => {
                                    decoded.events.push(Event::WorkspaceChanged { folder: Some(folder) });
                                }
                                (false, _) => decoded.events.push(Event::WorkspaceChanged { folder: None }),
                                (true, None) => {}
                            }
                        }
                        decoded.events.push(Event::ToolResult { id, output, is_error });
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
            "control_response" => decoded.events.extend(decode_response(&message["response"])),
            "control_request" => {
                let id = str_at(&message, "request_id");
                let request = &message["request"];
                if str_at(request, "subtype") == "can_use_tool" {
                    let tool = str_at(request, "tool_name");
                    decoded.events.push(Event::PermissionRequest(PermissionRequest {
                        id: id.to_owned(),
                        tool_call_id: request.get("tool_use_id").and_then(Value::as_str).map(str::to_owned),
                        tool: tool.to_owned(),
                        kind: kind(tool),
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

/// The folders Claude Code was used in, with when it was last used there
/// (Unix seconds, 0 when unknown): those it keeps settings for in
/// `~/.claude.json`, and those of the sessions in `~/.claude/projects`.
pub fn used_folders(home: &Path) -> Vec<(PathBuf, u64)> {
    let mut folders: HashMap<PathBuf, u64> = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(home.join(".claude.json"))
        && let Ok(config) = serde_json::from_str::<Value>(&text)
        && let Some(projects) = config["projects"].as_object()
    {
        for path in projects.keys() {
            folders.entry(PathBuf::from(path)).or_default();
        }
    }
    let sessions = std::fs::read_dir(home.join(".claude/projects")).into_iter().flatten().flatten();
    for file in sessions.flat_map(|dir| std::fs::read_dir(dir.path()).into_iter().flatten().flatten()) {
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Some(cwd) = session_folder(&path) else { continue };
        let modified = file
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_secs());
        let last = folders.entry(cwd).or_default();
        *last = (*last).max(modified);
    }
    folders.into_iter().collect()
}

/// The folder a session ran in: the `cwd` of one of its first entries.
fn session_folder(path: &Path) -> Option<PathBuf> {
    let file = std::fs::File::open(path).ok()?;
    BufReader::new(file).lines().take(20).map_while(Result::ok).find_map(|line| {
        let entry = serde_json::from_str::<Value>(&line).ok()?;
        entry.get("cwd").and_then(Value::as_str).map(PathBuf::from)
    })
}

/// The message as content blocks: the text, naming the attached files for the
/// agent to read, then the images.
fn content_blocks(text: &str, attachments: &[Attachment]) -> Value {
    let mut text = text.to_owned();
    let paths: Vec<_> = attachments
        .iter()
        .filter_map(|attachment| match attachment {
            Attachment::Path(path) => Some(format!("- {}", path.display())),
            Attachment::Image(_) => None,
        })
        .collect();
    if !paths.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("Attached files:\n");
        text.push_str(&paths.join("\n"));
    }
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for attachment in attachments {
        if let Attachment::Image(image) = attachment {
            let data = base64::engine::general_purpose::STANDARD.encode(&image.data);
            blocks.push(
                json!({"type": "image", "source": {"type": "base64", "media_type": image.media_type, "data": data}}),
            );
        }
    }
    Value::Array(blocks)
}

/// The folder a worktree tool's result names: the first absolute path in it
/// that is a folder.
fn worktree_path(output: &str) -> Option<PathBuf> {
    output
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']'))
        .map(|word| word.trim_end_matches(['.', ',', ':', ';']))
        .filter(|word| Path::new(word).is_absolute())
        .map(PathBuf::from)
        .find(|path| path.is_dir())
}

/// The ids of the requests the app sends, which their answers carry.
const INITIALIZE: &str = "initialize";
const SETTINGS: &str = "settings";
const SET_MODEL: &str = "set-model";
const SET_EFFORT: &str = "set-effort";
const CONTEXT: &str = "context";

fn control_request(id: &str, request: &Value) -> String {
    json!({"type": "control_request", "request_id": id, "request": request}).to_string()
}

/// The events in the answer to one of the app's requests.
fn decode_response(response: &Value) -> Option<Event> {
    if str_at(response, "subtype") != "success" {
        return None;
    }
    let body = &response["response"];
    let text = |value: &Value| value.as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    match str_at(response, "request_id") {
        INITIALIZE => {
            let models = body["models"].as_array()?;
            Some(Event::Models(
                models
                    .iter()
                    .filter(|model| str_at(model, "value") != "default")
                    .map(|model| ModelOption {
                        id: str_at(model, "value").to_owned(),
                        model: text(&model["resolvedModel"]),
                        name: text(&model["displayName"]).unwrap_or_else(|| str_at(model, "value").to_owned()),
                        efforts: model["supportedEffortLevels"]
                            .as_array()
                            .map_or_default(|levels| levels.iter().filter_map(text).collect()),
                    })
                    .collect(),
            ))
        }
        SETTINGS => {
            let applied = &body["applied"];
            Some(Event::Settings { model: text(&applied["model"]), effort: text(&applied["effort"]) })
        }
        SET_MODEL => Some(Event::Settings { model: text(&body["model"]), effort: None }),
        CONTEXT => {
            let categories = body["categories"].as_array()?;
            Some(Event::ContextUsage(ContextUsage {
                used: body["totalTokens"].as_u64().unwrap_or_default(),
                max: body["maxTokens"].as_u64().unwrap_or_default(),
                categories: categories
                    .iter()
                    .map(|category| ContextCategory {
                        name: str_at(category, "name").to_owned(),
                        tokens: category["tokens"].as_u64().unwrap_or_default(),
                        kind: match str_at(category, "kind") {
                            "free" => ContextKind::Free,
                            "buffer" => ContextKind::Buffer,
                            "deferred" => ContextKind::Deferred,
                            _ => ContextKind::Used,
                        },
                    })
                    .collect(),
            }))
        }
        _ => None,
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
/// What Claude Code's tool `name` does.
fn kind(name: &str) -> ToolKind {
    match name {
        "Read" | "WebFetch" => ToolKind::Read,
        "Grep" | "Glob" | "WebSearch" | "ToolSearch" => ToolKind::Search,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ToolKind::Edit,
        "Bash" | "BashOutput" | "KillShell" => ToolKind::Run,
        "Task" | "Agent" => ToolKind::Delegate,
        _ => ToolKind::Other,
    }
}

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
        Claude::default().decode(&line.to_string())
    }

    #[test]
    fn follows_the_agent_into_a_worktree_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let mut claude = Claude::default();
        let call = |id: &str, name: &str| {
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": {}}]}})
                .to_string()
        };
        let result = |id: &str, text: &str| {
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": text}]}})
                .to_string()
        };
        claude.decode(&call("w1", "EnterWorktree"));
        let entered = claude.decode(&result("w1", &format!("Created worktree at {} on branch fix.", folder.display())));
        assert_eq!(entered.events[0], Event::WorkspaceChanged { folder: Some(folder.clone()) });
        claude.decode(&call("w2", "ExitWorktree"));
        let left = claude.decode(&result("w2", "Back in the original directory"));
        assert_eq!(left.events[0], Event::WorkspaceChanged { folder: None });
        // Other tools' results don't move the workspace.
        claude.decode(&call("b1", "Bash"));
        let other = claude.decode(&result("b1", &folder.display().to_string()));
        assert!(matches!(other.events.as_slice(), [Event::ToolResult { .. }]));
    }

    #[test]
    fn resumes_with_the_model_and_effort() {
        let args = Claude::default().args(&StartOptions {
            resume: Some("abc".into()),
            model: Some("opus".into()),
            effort: None,
            mcp_servers: vec![("tools".into(), json!({"type": "stdio", "command": "x"}))],
            allowed_tools: vec!["mcp__tools__a".into(), "mcp__tools__b".into()],
        });
        let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        assert!(args.windows(2).any(|pair| pair == ["--resume", "abc"]));
        assert!(args.windows(2).any(|pair| pair == ["--model", "opus"]));
        assert!(!args.contains(&"--effort"));
        let config: Value =
            serde_json::from_str(args[args.iter().position(|a| *a == "--mcp-config").unwrap() + 1]).unwrap();
        assert_eq!(config["mcpServers"]["tools"]["command"], "x");
        assert!(args.windows(2).any(|pair| pair == ["--allowedTools", "mcp__tools__a,mcp__tools__b"]));
    }

    #[test]
    fn reads_models_settings_and_context_usage() {
        let response = |id: &str, body: Value| {
            decode(&json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": body}}))
                .events
        };
        let models = response(
            "initialize",
            json!({"models": [
                {"value": "default", "displayName": "Default"},
                {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5", "supportedEffortLevels": ["low", "high"]},
                {"value": "claude-haiku-4-5", "displayName": "Haiku 4.5"}
            ]}),
        );
        assert_eq!(
            models,
            [Event::Models(vec![
                ModelOption {
                    id: "opus".into(),
                    model: Some("claude-opus-5-5".into()),
                    name: "Opus 5.5".into(),
                    efforts: vec!["low".into(), "high".into()],
                },
                ModelOption { id: "claude-haiku-4-5".into(), model: None, name: "Haiku 4.5".into(), efforts: vec![] },
            ])]
        );
        assert_eq!(
            response("settings", json!({"applied": {"model": "claude-opus-5-5", "effort": "high"}})),
            [Event::Settings { model: Some("claude-opus-5-5".into()), effort: Some("high".into()) }]
        );
        assert_eq!(
            response("set-model", json!({"model": "claude-sonnet-5-5"})),
            [Event::Settings { model: Some("claude-sonnet-5-5".into()), effort: None }]
        );
        let usage = response(
            "context",
            json!({"totalTokens": 26000, "maxTokens": 1_000_000, "categories": [
                {"name": "System prompt", "tokens": 3000, "kind": "used"},
                {"name": "System tools (deferred)", "tokens": 25000, "kind": "deferred"},
                {"name": "Free space", "tokens": 941_000, "kind": "free"}
            ]}),
        );
        let [Event::ContextUsage(usage)] = usage.as_slice() else { panic!("{usage:?}") };
        assert_eq!((usage.used, usage.max), (26000, 1_000_000));
        assert_eq!(
            usage.categories.iter().map(|c| c.kind).collect::<Vec<_>>(),
            [ContextKind::Used, ContextKind::Deferred, ContextKind::Free]
        );
        assert_eq!(
            decode(&json!({"type": "control_response", "response": {"subtype": "error", "request_id": "context"}}))
                .events,
            []
        );
    }

    #[test]
    fn finds_the_folders_it_was_used_in() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        std::fs::write(home.join(".claude.json"), r#"{"projects": {"/a": {}, "/b": {}}}"#).unwrap();
        let sessions = home.join(".claude/projects/-b");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("1.jsonl"), "{\"type\":\"summary\"}\n{\"cwd\":\"/b\"}\n").unwrap();
        let other = home.join(".claude/projects/-c");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("2.jsonl"), "{\"cwd\":\"/c\"}\n").unwrap();
        std::fs::write(other.join("notes.txt"), "{\"cwd\":\"/d\"}\n").unwrap();

        let mut folders = used_folders(home);
        folders.sort();
        let paths: Vec<_> = folders.iter().map(|(path, _)| path.to_str().unwrap()).collect();
        assert_eq!(paths, ["/a", "/b", "/c"]);
        assert_eq!(folders[0].1, 0);
        assert!(folders[1].1 > 0);
    }

    #[test]
    fn sends_plain_text_or_blocks_with_attachments() {
        let plain: Value = serde_json::from_str(&Claude::default().user_message("hi", &[])[0]).unwrap();
        assert_eq!(plain["message"]["content"], json!("hi"));

        let attachments = [
            Attachment::Path("/tmp/notes.md".into()),
            Attachment::Image(super::super::Image { media_type: "image/png", data: vec![1, 2, 3] }),
        ];
        let line: Value = serde_json::from_str(&Claude::default().user_message("Look", &attachments)[0]).unwrap();
        assert_eq!(
            line["message"]["content"],
            json!([
                {"type": "text", "text": "Look\n\nAttached files:\n- /tmp/notes.md"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AQID"}},
            ])
        );

        let image_only = [Attachment::Image(super::super::Image { media_type: "image/png", data: vec![1] })];
        let line: Value = serde_json::from_str(&Claude::default().user_message("", &image_only)[0]).unwrap();
        assert_eq!(line["message"]["content"].as_array().unwrap().len(), 1);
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
            [Event::ToolCall {
                id: "toolu_1".into(),
                name: "Bash".into(),
                kind: ToolKind::Run,
                summary: "touch a…".into()
            }]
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

        let allow: Value = serde_json::from_str(&Claude::default().answer(request, true)[0]).unwrap();
        assert_eq!(allow["response"]["request_id"], "req-1");
        assert_eq!(allow["response"]["response"], json!({"behavior": "allow", "updatedInput": {"command": "ls"}}));
        let deny: Value = serde_json::from_str(&Claude::default().answer(request, false)[0]).unwrap();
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
