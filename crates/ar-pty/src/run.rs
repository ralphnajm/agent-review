//! Running commands in a pseudo-terminal each, as children of the app.
//!
//! A command runs through the shell (`sh -c`, `cmd /C` on Windows) in a PTY,
//! so it colours its output and flushes it line by line as in a terminal.
//! It leads a session and process group of its own, so stopping it stops
//! what it started too: SIGTERM to the group, then SIGKILL to what's left
//! after a grace period. When it ends by itself, what it left running in its
//! group goes with it. Its output is appended to its log file as it comes.
//!
//! The running ones are kept here, by id, until they end; what happens to
//! each is told to the sink given at its start, on threads of its own.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::screen::Screen;
use crate::url::local_url;

/// What to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// The app's id for it.
    pub id: String,
    /// Which start of it this is: 1, then one more for each restart.
    pub run: u32,
    /// A shell command line.
    pub command: String,
    pub folder: PathBuf,
    /// Set for it, over the app's own environment.
    pub env: Vec<(String, String)>,
    /// Where its output goes, appended.
    pub log: PathBuf,
}

/// What happened to a process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Its output showed the local address it listens at.
    Url(String),
    /// It ended: with its exit code, or the signal that ended it.
    Exited { code: Option<i32>, signal: Option<String> },
}

/// A running process, as this module follows it.
struct Live {
    run: u32,
    pid: u32,
    exited: Arc<AtomicBool>,
    /// What's typed into its terminal, from a view attached to it.
    input: mpsc::Sender<Vec<u8>>,
    /// Its terminal, kept open until its last output is read.
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
}

static LIVE: Mutex<BTreeMap<String, Live>> = Mutex::new(BTreeMap::new());

fn live() -> std::sync::MutexGuard<'static, BTreeMap<String, Live>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How wide and tall the terminal a process writes to is.
const SIZE: PtySize = PtySize { rows: 50, cols: 200, pixel_width: 0, pixel_height: 0 };
/// How long, once a process ended, its last output has to be read.
const DRAIN: Duration = Duration::from_secs(1);

/// Starts `spec` and returns its process id (its group's). What becomes of
/// it goes to `sink`: a local address it shows, and its end. Refused while
/// a process with its id runs.
pub fn start(spec: Spec, sink: impl Fn(Event) + Send + Sync + 'static) -> Result<u32> {
    if live().contains_key(&spec.id) {
        bail!("{} is running already", spec.id);
    }
    if !spec.folder.is_dir() {
        bail!("There's no folder {}", spec.folder.display());
    }
    if let Some(dir) = spec.log.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("Couldn't make {}", dir.display()))?;
    }
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&spec.log)
        .with_context(|| format!("Couldn't open {}", spec.log.display()))?;
    if spec.run > 1 && log.metadata().is_ok_and(|meta| meta.len() > 0) {
        let _ = log.write_all(b"\r\n\x1b[2m--- Restarted ---\x1b[0m\r\n");
    }
    let pty = native_pty_system().openpty(SIZE).context("Couldn't open a terminal for it")?;
    let mut command = shell(&spec.command);
    command.cwd(&spec.folder);
    command.env("TERM", "xterm-256color");
    for (name, value) in &spec.env {
        command.env(name, value);
    }
    let mut child = pty.slave.spawn_command(command).with_context(|| format!("Couldn't start {}", spec.command))?;
    // The child has the terminal's other end; this one's copy would keep it open.
    drop(pty.slave);
    let pid = child.process_id().unwrap_or_default();
    let reader = pty.master.try_clone_reader().context("Couldn't read its terminal")?;
    let writer = pty.master.take_writer().context("Couldn't write to its terminal")?;
    let input = crate::session::writing(format!("process-{}-in", spec.id), writer);
    let master = Arc::new(Mutex::new(pty.master));
    let exited = Arc::new(AtomicBool::new(false));
    live().insert(spec.id.clone(), Live { run: spec.run, pid, exited: exited.clone(), input, master: master.clone() });
    let sink = Arc::new(sink);
    let (read_all, drained) = mpsc::channel::<()>();
    let output = sink.clone();
    let reading = std::thread::Builder::new().name(format!("process-{}-out", spec.id)).spawn(move || {
        copy_output(reader, &mut log, |url| output(Event::Url(url)));
        let _ = read_all.send(());
    });
    if let Err(err) = reading {
        tracing::error!("Couldn't read {}'s output: {err}", spec.id);
    }
    let (id, run) = (spec.id, spec.run);
    let waiting = std::thread::Builder::new().name(format!("process-{id}-wait")).spawn(move || {
        let status = child.wait();
        // What it left running in its group goes with it.
        #[cfg(unix)]
        signal_group(pid, Signal::Kill);
        let _ = drained.recv_timeout(DRAIN);
        {
            let mut live = live();
            if live.get(&id).is_some_and(|live| live.run == run) {
                live.remove(&id);
            }
        }
        // The last copy of its terminal, now that its output is read.
        drop(master);
        exited.store(true, Ordering::Release);
        let (code, signal) = match status {
            Ok(status) => match status.signal() {
                Some(signal) => (None, Some(signal.to_owned())),
                None => (Some(i32::try_from(status.exit_code()).unwrap_or(i32::MAX)), None),
            },
            Err(err) => (None, Some(err.to_string())),
        };
        sink(Event::Exited { code, signal });
    });
    if let Err(err) = waiting {
        tracing::error!("Couldn't wait for {}: {err}", spec.command);
    }
    Ok(pid)
}

/// The command line `command` run through the system's shell.
fn shell(command: &str) -> CommandBuilder {
    if cfg!(windows) {
        let mut builder = CommandBuilder::new("cmd");
        builder.args(["/C", command]);
        builder
    } else {
        let mut builder = CommandBuilder::new("sh");
        builder.args(["-c", command]);
        builder
    }
}

/// Appends what the process writes to `log` until its terminal closes,
/// telling `found` the first local address it shows.
fn copy_output(mut reader: Box<dyn std::io::Read + Send>, log: &mut std::fs::File, found: impl Fn(String)) {
    let mut buffer = [0_u8; 8192];
    // The lines read so far, to look for an address in; only until one is found.
    let mut lines = Some(Screen::new(16));
    let mut seen = 0;
    loop {
        let read = match reader.read(&mut buffer) {
            // Linux says EIO once the terminal's other end is closed.
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let bytes = &buffer[..read];
        if let Err(err) = log.write_all(bytes) {
            tracing::warn!("Couldn't write a process's log: {err}");
        }
        if let Some(screen) = lines.as_mut() {
            screen.feed(bytes);
            let total = screen.dropped() + screen.lines().len();
            let new = total - seen.max(screen.dropped());
            seen = total;
            let url = screen.lines().iter().rev().take(new).rev().find_map(|line| local_url(&line.text));
            if let Some(url) = url {
                found(url);
                lines = None;
            }
        }
    }
    let _ = log.flush();
}

/// Stops process `id`: SIGTERM to its group, and SIGKILL to what's left of it
/// after `grace`. `false` when it isn't running.
pub fn stop(id: &str, grace: Duration) -> bool {
    let Some((pid, exited)) = live().get(id).map(|live| (live.pid, live.exited.clone())) else {
        return false;
    };
    signal_group(pid, Signal::Term);
    let killing = std::thread::Builder::new().name(format!("process-{id}-stop")).spawn(move || {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline && !exited.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
        }
        if !exited.load(Ordering::Acquire) {
            signal_group(pid, Signal::Kill);
        }
    });
    if killing.is_err() {
        signal_group(pid, Signal::Kill);
    }
    true
}

/// Stops every process, as the app quits: SIGTERM to each group, then
/// SIGKILL to those still running after `grace`. How many were running.
pub fn stop_all(grace: Duration) -> usize {
    let running: Vec<(u32, Arc<AtomicBool>)> = live().values().map(|live| (live.pid, live.exited.clone())).collect();
    for (pid, _) in &running {
        signal_group(*pid, Signal::Term);
    }
    let deadline = Instant::now() + grace;
    let ended = || running.iter().all(|(_, exited)| exited.load(Ordering::Acquire));
    while Instant::now() < deadline && !ended() {
        std::thread::sleep(Duration::from_millis(50));
    }
    for (pid, exited) in &running {
        if !exited.load(Ordering::Acquire) {
            signal_group(*pid, Signal::Kill);
        }
    }
    running.len()
}

/// Types `bytes` into process `id`'s terminal, as a view attached to it
/// does (Ctrl+C there interrupts it); `false` when it isn't running.
pub fn write(id: &str, bytes: Vec<u8>) -> bool {
    live().get(id).is_some_and(|live| live.input.send(bytes).is_ok())
}

/// Makes process `id`'s terminal `columns` by `rows`, as the view attached
/// to it is; what it writes from then on fits that.
pub fn resize(id: &str, columns: u16, rows: u16) {
    let Some(master) = live().get(id).map(|live| live.master.clone()) else { return };
    let size = PtySize { rows: rows.max(1), cols: columns.max(2), pixel_width: 0, pixel_height: 0 };
    if let Err(err) = master.lock().unwrap_or_else(PoisonError::into_inner).resize(size) {
        tracing::debug!("Couldn't resize {id}'s terminal: {err}");
    }
}

/// Whether process `id` runs, and which start of it.
pub fn running(id: &str) -> Option<u32> {
    live().get(id).map(|live| live.run)
}

/// How many processes run.
pub fn count() -> usize {
    live().len()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signal {
    /// Its terminal closed.
    Hangup,
    Term,
    Kill,
}

/// Sends `signal` to the process group `pid` leads (on Windows, ends the
/// process tree: asking first, then forcing it).
pub(crate) fn signal_group(pid: u32, signal: Signal) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    let mut command = {
        let name = match signal {
            Signal::Hangup => "-HUP",
            Signal::Term => "-TERM",
            Signal::Kill => "-KILL",
        };
        let mut command = Command::new("kill");
        command.args([name, "--", &format!("-{pid}")]);
        command
    };
    #[cfg(not(unix))]
    let mut command = {
        let mut command = Command::new("taskkill");
        if signal == Signal::Kill {
            command.arg("/F");
        }
        command.args(["/T", "/PID", &pid.to_string()]);
        command
    };
    let _ = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Started {
        pid: u32,
        events: mpsc::Receiver<Event>,
        log: PathBuf,
        dir: tempfile::TempDir,
    }

    fn run(id: &str, command: &str) -> Started {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("logs").join(format!("{id}.log"));
        let spec = Spec {
            id: id.into(),
            run: 1,
            command: command.into(),
            folder: dir.path().to_path_buf(),
            env: vec![("GREETING".into(), "hello from the env".into())],
            log: log.clone(),
        };
        let (sender, events) = mpsc::channel();
        let sender = Mutex::new(sender);
        let pid = start(spec, move |event| {
            let _ = sender.lock().unwrap().send(event);
        })
        .unwrap();
        Started { pid, events, log, dir }
    }

    fn exited(started: &Started) -> Event {
        loop {
            match started.events.recv_timeout(Duration::from_secs(10)).expect("it ends") {
                event @ Event::Exited { .. } => return event,
                Event::Url(_) => {}
            }
        }
    }

    fn group(pid: u32) -> usize {
        let found = Command::new("pgrep").args(["-g", &pid.to_string()]).output().unwrap();
        String::from_utf8_lossy(&found.stdout).lines().count()
    }

    #[test]
    fn its_output_and_exit_code_are_kept() {
        let started = run("t-exit", "printf '\\033[32mok\\033[0m %s\\n' \"$GREETING\"; pwd; exit 3");
        assert_eq!(exited(&started), Event::Exited { code: Some(3), signal: None });
        let lines = crate::log::tail(&started.log, 10).unwrap().lines;
        assert_eq!(lines[0], "ok hello from the env");
        assert!(lines[1].ends_with(started.dir.path().file_name().unwrap().to_str().unwrap()));
        assert_eq!(running("t-exit"), None);
    }

    #[test]
    fn stopping_it_stops_its_whole_group() {
        let started = run("t-stop", "sleep 30 & sleep 30 & wait");
        let deadline = Instant::now() + Duration::from_secs(5);
        while group(started.pid) < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(group(started.pid) >= 3, "the shell and its two children");
        assert_eq!(running("t-stop"), Some(1));
        assert!(stop("t-stop", Duration::from_secs(2)));
        let Event::Exited { code, signal } = exited(&started) else { unreachable!() };
        assert!(code.is_none() && signal.is_some(), "ended by a signal: {code:?} {signal:?}");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(group(started.pid), 0);
        assert!(!stop("t-stop", Duration::from_secs(1)));
    }

    #[test]
    fn what_ignores_sigterm_is_killed_after_the_grace_period() {
        let started = run("t-kill", "trap '' TERM; echo ready; while :; do sleep 0.1; done");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !crate::log::tail(&started.log, 1).unwrap().lines.contains(&"ready".to_owned()) {
            assert!(Instant::now() < deadline, "it starts");
            std::thread::sleep(Duration::from_millis(50));
        }
        let asked = Instant::now();
        assert!(stop("t-kill", Duration::from_millis(500)));
        assert!(matches!(exited(&started), Event::Exited { code: None, signal: Some(_) }));
        assert!(asked.elapsed() >= Duration::from_millis(400));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(group(started.pid), 0);
    }

    #[test]
    fn the_local_address_it_shows_is_told() {
        let started = run("t-url", "echo 'starting'; echo '  Local:   http://localhost:4321/'; sleep 0.2");
        assert_eq!(
            started.events.recv_timeout(Duration::from_secs(5)).unwrap(),
            Event::Url("http://localhost:4321/".into())
        );
        assert!(matches!(exited(&started), Event::Exited { code: Some(0), .. }));
    }

    #[test]
    fn what_is_typed_reaches_it_and_ctrl_c_interrupts_it() {
        let started = run("t-input", "read line; echo \"got $line\"; sleep 30");
        assert!(write("t-input", b"hello\r".to_vec()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !crate::log::tail(&started.log, 5).unwrap().lines.contains(&"got hello".to_owned()) {
            assert!(Instant::now() < deadline, "it reads what's typed");
            std::thread::sleep(Duration::from_millis(50));
        }
        resize("t-input", 100, 30);
        assert!(write("t-input", vec![0x03]));
        assert!(matches!(exited(&started), Event::Exited { .. }));
        assert!(!write("t-input", b"x".to_vec()), "it's gone");
    }

    #[test]
    fn a_missing_folder_is_refused() {
        let spec = Spec {
            id: "t-missing".into(),
            run: 1,
            command: "true".into(),
            folder: PathBuf::from("/no/such/folder"),
            env: Vec::new(),
            log: std::env::temp_dir().join("ar-pty-missing.log"),
        };
        assert!(start(spec, |_| {}).is_err());
    }
}
