//! Keeps track of every agent process the app starts, so none outlives it.
//!
//! Each agent runs in its own process group, so stopping it also stops the
//! processes it started (its tools, its MCP servers). Sessions end gracefully
//! by closing the agent's input, then forcefully after a grace period. The
//! running agents are also recorded on disk, so the next start can stop
//! those an app crash left behind.

use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

/// A running agent, as the supervisor follows it.
struct Live {
    pid: u32,
    program: PathBuf,
    /// Set once the process has ended.
    exited: Arc<AtomicBool>,
    /// Ends the session's input, which asks the agent to finish.
    close_input: Box<dyn Fn() + Send>,
}

static LIVE: Mutex<Vec<Live>> = Mutex::new(Vec::new());
static RECORD: OnceLock<PathBuf> = OnceLock::new();
static TRACES: OnceLock<PathBuf> = OnceLock::new();

/// Writes every session's raw traffic with its agent to a file in `dir`
/// from now on, one per session, to replay sessions that went wrong.
pub fn trace_into(dir: PathBuf) {
    let _ = TRACES.set(dir);
}

/// A new file for a session's raw traffic, if traces are on.
pub(crate) fn trace_file(pid: u32) -> Option<std::fs::File> {
    let dir = TRACES.get()?;
    std::fs::create_dir_all(dir).ok()?;
    let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    std::fs::File::create(dir.join(format!("{millis}-{pid}.jsonl"))).ok()
}

/// What the record on disk holds.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    /// The app process the agents belong to.
    app: u32,
    agents: Vec<RecordedAgent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RecordedAgent {
    pid: u32,
    program: PathBuf,
}

/// Records the running agents in `path` from now on. Call it once at startup,
/// after [`reap_orphans`].
pub fn record_in(path: PathBuf) {
    let _ = RECORD.set(path);
    save();
}

/// Stops the agents a previous run of the app recorded in `path` and left
/// running, because it crashed or was killed; returns their process ids.
/// Only processes still running the recorded program are stopped, so a
/// reused process id is never touched.
pub fn reap_orphans(path: &Path) -> Vec<u32> {
    let Some(record) = std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok()) else {
        return Vec::new();
    };
    if record.app != std::process::id() && is_alive(record.app) {
        // Another instance of the app is running; its agents are its own.
        return Vec::new();
    }
    let reaped: Vec<u32> = record
        .agents
        .iter()
        .filter(|agent| runs(agent.pid, &agent.program))
        .map(|agent| {
            kill_group(agent.pid);
            agent.pid
        })
        .collect();
    let _ = std::fs::remove_file(path);
    reaped
}

/// Follows the agent `pid` started with `program`, until [`forget`].
pub(crate) fn follow(pid: u32, program: &Path, exited: Arc<AtomicBool>, close_input: Box<dyn Fn() + Send>) {
    LIVE.lock().unwrap().push(Live { pid, program: program.to_path_buf(), exited, close_input });
    save();
}

/// Stops following the agent `pid`, which ended.
pub(crate) fn forget(pid: u32) {
    LIVE.lock().unwrap().retain(|live| live.pid != pid);
    save();
}

/// Runs a one-off CLI command in its own supervised process group. Files
/// collect its output so a child holding stdout open cannot block shutdown.
pub fn run_command(command: &mut Command, timeout: Duration, stopping: impl Fn() -> bool) -> Result<Output> {
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    command.stdin(Stdio::null()).stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);

    let program = PathBuf::from(command.get_program());
    let mut child = command.spawn().with_context(|| format!("Could not start {}", program.display()))?;
    let pid = child.id();
    let exited = Arc::new(AtomicBool::new(false));
    follow(pid, &program, exited.clone(), Box::new(|| {}));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if !stopping() && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            result => {
                kill_group(pid);
                let _ = child.wait();
                break result.and_then(|_| Err(std::io::Error::other("The command timed out or was stopped")));
            }
        }
    };
    exited.store(true, Ordering::Release);
    forget(pid);
    let status = status?;
    let read = |file: &mut std::fs::File| -> std::io::Result<Vec<u8>> {
        // Keep the tail, where a failed command usually prints its reason.
        file.seek(std::io::SeekFrom::Start(file.metadata()?.len().saturating_sub(64 * 1024)))?;
        let mut bytes = Vec::new();
        file.take(64 * 1024).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    if stopping() {
        bail!("The command was stopped");
    }
    Ok(Output { status, stdout: read(&mut stdout)?, stderr: read(&mut stderr)? })
}

/// Ends every agent: asks each to finish, waits up to `grace` for them all,
/// then stops the rest with their process groups. For when the app quits.
pub fn shutdown_all(grace: Duration) {
    let live: Vec<(u32, Arc<AtomicBool>)> = {
        let live = LIVE.lock().unwrap();
        for agent in live.iter() {
            (agent.close_input)();
        }
        live.iter().map(|agent| (agent.pid, Arc::clone(&agent.exited))).collect()
    };
    let deadline = Instant::now() + grace;
    let all_ended = || live.iter().all(|(_, exited)| exited.load(Ordering::Relaxed));
    while Instant::now() < deadline && !all_ended() {
        std::thread::sleep(Duration::from_millis(50));
    }
    for (pid, exited) in &live {
        if !exited.load(Ordering::Relaxed) {
            kill_group(*pid);
        }
    }
    LIVE.lock().unwrap().clear();
    save();
}

/// Stops the process group the agent `pid` leads, and with it what it started.
pub(crate) fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Whether process `pid` is running.
fn is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Whether process `pid` still runs `program`. Only known where the system
/// says (Linux); elsewhere it's not assumed.
fn runs(pid: u32, program: &Path) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| {
        let program = program.to_string_lossy();
        cmdline.split(|b| *b == 0).any(|arg| String::from_utf8_lossy(arg).ends_with(program.as_ref()))
    })
}

/// Writes the running agents to the record, if there is one.
fn save() {
    let Some(path) = RECORD.get() else { return };
    let agents: Vec<RecordedAgent> = LIVE
        .lock()
        .unwrap()
        .iter()
        .map(|live| RecordedAgent { pid: live.pid, program: live.program.clone() })
        .collect();
    let record = Record { app: std::process::id(), agents };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let temporary = path.with_extension("json.tmp");
    if let Ok(json) = serde_json::to_vec(&record)
        && std::fs::write(&temporary, json).is_ok()
    {
        let _ = std::fs::rename(&temporary, path);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use std::process::Child;

    fn sleeper(seconds: u32) -> Child {
        use std::os::unix::process::CommandExt as _;
        // A shell that starts a child of its own, in a group of its own.
        Command::new("sh")
            .args(["-c", &format!("sleep {seconds} & wait")])
            .process_group(0)
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn stopping_an_agent_stops_what_it_started() {
        let mut child = sleeper(30);
        let pid = child.id();
        std::thread::sleep(Duration::from_millis(200));
        let started = Command::new("pgrep").args(["-g", &pid.to_string()]).output().unwrap();
        assert!(String::from_utf8_lossy(&started.stdout).lines().count() >= 2);
        kill_group(pid);
        assert!(child.wait().is_ok());
        std::thread::sleep(Duration::from_millis(200));
        let left = Command::new("pgrep").args(["-g", &pid.to_string()]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&left.stdout).trim(), "");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reaps_only_what_a_dead_app_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.json");
        let mut orphan = sleeper(30);
        // A record from an app that's gone, naming a live agent and a reused id.
        let record = Record {
            app: u32::MAX - 1,
            agents: vec![
                RecordedAgent { pid: orphan.id(), program: PathBuf::from("sh") },
                RecordedAgent { pid: std::process::id(), program: PathBuf::from("/not/the/test") },
            ],
        };
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let reaped = reap_orphans(&path);
        assert_eq!(reaped, [orphan.id()]);
        assert!(orphan.wait().is_ok());
        assert!(!path.exists());
        assert_eq!(reap_orphans(&path), Vec::<u32>::new());
    }
}
