//! The coding agents installed on the machine, and sessions with them.
//!
//! Each agent CLI speaks its own structured protocol over stdin/stdout, which
//! a [`Protocol`] translates to and from the agent-neutral [`Event`]s the chat
//! shows. A [`Session`] runs the agent's process and moves lines between it
//! and its protocol, so adding an agent means adding a protocol.

mod claude;

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};

/// A coding agent the app knows how to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    Claude,
}

impl AgentKind {
    pub const ALL: [Self; 1] = [Self::Claude];

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
        }
    }

    /// The name of the agent's command.
    fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
        }
    }

    /// Where the agent's installer puts the command when it may not be on `PATH`,
    /// such as for apps started from the desktop rather than a shell.
    fn usual_locations(self, home: &Path) -> Vec<PathBuf> {
        match self {
            Self::Claude => vec![home.join(".local/bin"), home.join(".claude/local")],
        }
    }

    fn protocol(self) -> Box<dyn Protocol> {
        match self {
            Self::Claude => Box::new(claude::Claude),
        }
    }
}

/// An agent found on the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedAgent {
    pub kind: AgentKind,
    pub path: PathBuf,
    pub version: Option<String>,
}

/// The agents installed on the machine, in the order of [`AgentKind::ALL`].
pub fn detect() -> Vec<DetectedAgent> {
    let path_var = std::env::var_os("PATH");
    let home = std::env::home_dir();
    AgentKind::ALL
        .into_iter()
        .filter_map(|kind| {
            let extra = home.as_deref().map_or_default(|home| kind.usual_locations(home));
            let path = find_program(kind.program(), path_var.as_ref(), &extra)?;
            let version = version(&path);
            Some(DetectedAgent { kind, path, version })
        })
        .collect()
}

/// The first executable named `name` in `path_var`'s directories, then in `extra`.
fn find_program(name: &str, path_var: Option<&OsString>, extra: &[PathBuf]) -> Option<PathBuf> {
    let dirs = path_var.map(std::env::split_paths).into_iter().flatten().chain(extra.iter().cloned());
    let names: Vec<String> = if cfg!(windows) {
        ["exe", "cmd", "bat"].iter().map(|ext| format!("{name}.{ext}")).collect()
    } else {
        vec![name.to_owned()]
    };
    dirs.flat_map(|dir| names.iter().map(move |name| dir.join(name))).find(|path| is_executable(path))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The first line `program --version` prints, if it runs.
fn version(program: &Path) -> Option<String> {
    let output = Command::new(program).arg("--version").stdin(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    (output.status.success() && !line.is_empty()).then(|| line.to_owned())
}

/// What happened in a session, in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The agent is ready; `id` resumes the conversation later.
    Started { id: String, model: Option<String> },
    /// The agent began a new block of reply text.
    TextStarted,
    /// More of the current block of reply text.
    TextDelta(String),
    /// The agent called a tool.
    ToolCall { id: String, name: String, summary: String },
    /// A tool call finished.
    ToolResult { id: String, output: String, is_error: bool },
    /// The agent asks whether it may call a tool; answer with [`Session::answer`].
    PermissionRequest(PermissionRequest),
    /// The agent finished its turn and waits for the next message.
    TurnFinished { error: Option<String> },
    /// The agent's process ended.
    Exited { error: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    /// Identifies the request in the answer.
    pub id: String,
    /// The tool call it is about, when the agent says.
    pub tool_call_id: Option<String>,
    pub tool: String,
    pub summary: String,
    /// The tool's input, as the agent sent it.
    pub input: String,
}

/// What a protocol makes of a line the agent wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Decoded {
    pub events: Vec<Event>,
    /// Lines to write back to the agent right away.
    pub replies: Vec<String>,
}

/// Translates between an agent's structured stdin/stdout protocol and [`Event`]s.
trait Protocol: Send {
    /// The arguments that start the agent in its structured mode.
    fn args(&self) -> Vec<OsString>;
    /// Lines to write as soon as the agent has started.
    fn handshake(&mut self) -> Vec<String>;
    fn user_message(&mut self, text: &str) -> Vec<String>;
    fn answer(&mut self, request: &PermissionRequest, allow: bool) -> Vec<String>;
    fn decode(&mut self, line: &str) -> Decoded;
}

/// A conversation with an agent running in `cwd`. Ends the agent's process when dropped.
pub struct Session {
    kind: AgentKind,
    child: Arc<Mutex<Child>>,
    writer: Arc<Mutex<Writer>>,
    events: async_channel::Receiver<Event>,
}

struct Writer {
    stdin: ChildStdin,
    protocol: Box<dyn Protocol>,
}

impl Writer {
    fn write(&mut self, lines: &[String]) -> std::io::Result<()> {
        for line in lines {
            writeln!(self.stdin, "{line}")?;
        }
        self.stdin.flush()
    }
}

impl Session {
    pub fn start(agent: &DetectedAgent, cwd: &Path) -> Result<Self> {
        let mut protocol = agent.kind.protocol();
        let mut command = Command::new(&agent.path);
        command
            .args(protocol.args())
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().with_context(|| format!("Could not start {}", agent.path.display()))?;
        let stdout = child.stdout.take().context("The agent has no output")?;
        let stderr = child.stderr.take().context("The agent has no error output")?;
        let stdin = child.stdin.take().context("The agent has no input")?;

        let handshake = protocol.handshake();
        let mut writer = Writer { stdin, protocol };
        writer.write(&handshake).context("Could not talk to the agent")?;

        let child = Arc::new(Mutex::new(child));
        let writer = Arc::new(Mutex::new(writer));
        let (sender, events) = async_channel::unbounded();

        // Keep the end of the error output to explain an unexpected exit.
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let tail = Arc::clone(&stderr_tail);
        std::thread::Builder::new()
            .name("agent-stderr".into())
            .spawn(move || {
                let mut buffer = [0; 4096];
                let mut stderr = stderr;
                while let Ok(read @ 1..) = stderr.read(&mut buffer) {
                    let mut tail = tail.lock().unwrap();
                    tail.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    let excess = tail.len().saturating_sub(4000);
                    if excess > 0 {
                        let cut = tail.ceil_char_boundary(excess);
                        tail.drain(..cut);
                    }
                }
            })
            .context("Could not read the agent's error output")?;

        let reader_child = Arc::clone(&child);
        let reader_writer = Arc::clone(&writer);
        std::thread::Builder::new()
            .name("agent-stdout".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let decoded = reader_writer.lock().unwrap().protocol.decode(&line);
                    if !decoded.replies.is_empty() {
                        let _ = reader_writer.lock().unwrap().write(&decoded.replies);
                    }
                    for event in decoded.events {
                        if sender.send_blocking(event).is_err() {
                            return;
                        }
                    }
                }
                let status = reader_child.lock().unwrap().wait();
                let error = match status {
                    Ok(status) if status.success() => None,
                    Ok(status) => {
                        let tail = stderr_tail.lock().unwrap();
                        let detail = tail.trim();
                        Some(if detail.is_empty() {
                            format!("The agent stopped ({status})")
                        } else {
                            detail.to_owned()
                        })
                    }
                    Err(err) => Some(format!("The agent stopped: {err}")),
                };
                let _ = sender.send_blocking(Event::Exited { error });
            })
            .context("Could not read the agent's output")?;

        Ok(Self { kind: agent.kind, child, writer, events })
    }

    /// The session's events; each is received once, by whoever asks first.
    pub fn events(&self) -> async_channel::Receiver<Event> {
        self.events.clone()
    }

    pub fn send(&self, text: &str) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        let lines = writer.protocol.user_message(text);
        writer.write(&lines).context("Could not send the message to the agent")
    }

    pub fn answer(&self, request: &PermissionRequest, allow: bool) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        let lines = writer.protocol.answer(request, allow);
        writer.write(&lines).context("Could not answer the agent")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.lock().unwrap().kill();
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("kind", &self.kind).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn finds_executables_on_path_then_in_extra_locations() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (on_path, extra, empty) = (dir.path().join("bin"), dir.path().join("extra"), dir.path().join("empty"));
        for d in [&on_path, &extra, &empty] {
            std::fs::create_dir(d).unwrap();
        }
        let make = |path: &Path, mode: u32| {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        make(&extra.join("claude"), 0o755);
        make(&empty.join("claude"), 0o644);

        let path_var = std::env::join_paths([&empty, &on_path]).unwrap();
        assert_eq!(find_program("claude", Some(&path_var), std::slice::from_ref(&extra)), Some(extra.join("claude")));

        make(&on_path.join("claude"), 0o755);
        assert_eq!(find_program("claude", Some(&path_var), std::slice::from_ref(&extra)), Some(on_path.join("claude")));
        assert_eq!(find_program("codex", Some(&path_var), &[extra]), None);
    }
}
