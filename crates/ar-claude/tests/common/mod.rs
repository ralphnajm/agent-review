use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ar_agents::{Adapter as _, AgentKind, DetectedAgent, Event, Session, StartOptions};
use ar_claude::ClaudeAdapter;
use serde_json::{Value, json};

pub const TIMEOUT: Duration = Duration::from_secs(5);

pub struct FakeAgent {
    pub dir: tempfile::TempDir,
}

impl FakeAgent {
    pub fn new(steps: &[Value]) -> Self {
        let agent = Self { dir: tempfile::tempdir().unwrap() };
        agent.write_script(steps);
        agent
    }

    pub fn write_script(&self, steps: &[Value]) {
        let mut file = std::fs::File::create(self.dir.path().join("fake-agent.jsonl")).unwrap();
        let handshake = [
            wait(&json!({"type": "control_request", "request_id": "initialize", "request": {"subtype": "initialize"}})),
            wait(&json!({"type": "control_request", "request_id": "settings", "request": {"subtype": "get_settings"}})),
        ];
        for step in handshake.iter().chain(steps) {
            writeln!(file, "{step}").unwrap();
        }
    }

    pub fn start(&self, resume: Option<String>) -> Session {
        let agent = DetectedAgent {
            kind: AgentKind::Claude,
            path: PathBuf::from(env!("CARGO_BIN_EXE_ar-fake-agent")),
            version: None,
        };
        ClaudeAdapter.launch(&agent, self.dir.path(), &StartOptions { resume, ..StartOptions::default() }).unwrap()
    }
}

pub fn wait(matching: &Value) -> Value {
    json!({"step": "wait", "matching": matching})
}

pub fn prompt(text: &str) -> Value {
    wait(&json!({"type": "user", "message": {"role": "user", "content": text}}))
}

pub fn emit(line: &Value) -> Value {
    json!({"step": "emit", "line": line})
}

pub fn text(text: &str) -> Value {
    emit(&json!({"type": "stream_event", "event": {"type": "content_block_delta", "delta": {
        "type": "text_delta", "text": text
    }}}))
}

pub fn finished(error: Option<&str>) -> Value {
    let subtype = if error.is_some() { "error_during_execution" } else { "success" };
    emit(&json!({"type": "result", "subtype": subtype, "is_error": error.is_some(), "result": error}))
}

#[track_caller]
pub fn next(session: &Session) -> Event {
    let events = session.events();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match events.try_recv() {
            Ok(event) => return event,
            Err(error) => {
                assert!(error.is_empty() && Instant::now() < deadline, "waiting for a session event: {error}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
