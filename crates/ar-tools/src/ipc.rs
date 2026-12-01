//! How the agents' tool server reaches the running app: a local socket the
//! app listens on, one JSON request and one JSON answer per connection.
//!
//! The tool server asks which folder a thread works in now, and asks the app
//! to show a file to the user. Unix sockets only; elsewhere the tool server
//! does without the app.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// What the tool server asks the app, about the thread `thread`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// The folder the thread works in now.
    Workspace { thread: String },
    /// Show `path` (relative to the thread's folder) in the thread's file viewer.
    Reveal { thread: String, path: String, line: Option<u32> },
    /// The thread's plan, whole, as the agent set it.
    Plan { thread: String, steps: Vec<ar_agents::PlanStep> },
    /// A call of a task tool (see [`crate::tasks`]), by the agent of `thread`.
    Task { thread: String, tool: String, arguments: serde_json::Value },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Workspace {
        folder: PathBuf,
    },
    Done,
    /// What a tool answers.
    Text {
        text: String,
    },
    Error {
        message: String,
    },
}

/// Where this app process listens.
pub fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(std::env::temp_dir);
    dir.join(format!("agent-hub-{}.sock", std::process::id()))
}

/// A request the app received, with where its answer goes.
pub type Incoming = (Request, async_channel::Sender<Response>);

/// Listens on `path` until dropped, removing the socket then.
pub struct Listener {
    path: PathBuf,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Starts listening on `path`; requests arrive on the returned channel.
#[cfg(unix)]
pub fn listen(path: &Path) -> Result<(Listener, async_channel::Receiver<Incoming>)> {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;

    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    let (sender, receiver) = async_channel::unbounded::<Incoming>();
    std::thread::Builder::new().name("app-socket".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let sender = sender.clone();
            std::thread::spawn(move || {
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    return;
                }
                let response = match serde_json::from_str::<Request>(&line) {
                    Ok(request) => {
                        let (answer, answered) = async_channel::bounded(1);
                        if sender.send_blocking((request, answer)).is_err() {
                            return;
                        }
                        answered.recv_blocking().unwrap_or(Response::Error { message: "The app didn't answer".into() })
                    }
                    Err(err) => Response::Error { message: format!("Bad request: {err}") },
                };
                let _ = writeln!(stream, "{}", serde_json::to_string(&response).unwrap_or_default());
            });
        }
    })?;
    Ok((Listener { path: path.to_path_buf() }, receiver))
}

#[cfg(not(unix))]
pub fn listen(_path: &Path) -> Result<(Listener, async_channel::Receiver<Incoming>)> {
    anyhow::bail!("Showing files to the user from the agent's tools needs Unix sockets")
}

/// Asks the app listening on `path`.
#[cfg(unix)]
pub fn ask(path: &Path, request: &Request) -> Result<Response> {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    writeln!(stream, "{}", serde_json::to_string(request)?)?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

#[cfg(not(unix))]
pub fn ask(_path: &Path, _request: &Request) -> Result<Response> {
    anyhow::bail!("The app can't be reached on this system")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn asks_and_answers_over_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.sock");
        let (listener, requests) = listen(&path).unwrap();
        std::thread::spawn(move || {
            while let Ok((request, answer)) = requests.recv_blocking() {
                let response = match request {
                    Request::Workspace { thread } => {
                        Response::Workspace { folder: PathBuf::from(format!("/w/{thread}")) }
                    }
                    Request::Reveal { .. } | Request::Plan { .. } => Response::Done,
                    Request::Task { tool, .. } => Response::Text { text: tool },
                };
                answer.send_blocking(response).unwrap();
            }
        });
        let workspace = ask(&path, &Request::Workspace { thread: "t1".into() }).unwrap();
        assert_eq!(workspace, Response::Workspace { folder: "/w/t1".into() });
        let reveal = Request::Reveal { thread: "t1".into(), path: "a.rs".into(), line: Some(3) };
        assert_eq!(ask(&path, &reveal).unwrap(), Response::Done);
        drop(listener);
        assert!(!path.exists());
        assert!(ask(&path, &reveal).is_err());
    }
}
