//! Interactive shells, each in a pseudo-terminal of its own, for the
//! terminals the user opens: the user's shell started in a folder, what it
//! writes handed on as it comes, and what's typed and the terminal's size
//! passed to it. A shell leads a session and process group of its own and
//! is hung up (SIGHUP to its group) when its terminal closes, as a terminal
//! window closing would, and when the app quits.
//!
//! Unlike processes (`run`), shells keep no log and no record: they're the
//! app's UI state, gone with it.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use anyhow::{Context as _, Result, bail};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::run::{Signal, signal_group};

/// What to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSpec {
    /// The shell; the user's (`$SHELL`, `%COMSPEC%`) when left out.
    pub program: Option<PathBuf>,
    pub folder: PathBuf,
    pub columns: u16,
    pub rows: u16,
    /// Set for it, over the app's own environment.
    pub env: Vec<(String, String)>,
}

/// What a shell does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// It wrote this.
    Bytes(Vec<u8>),
    /// It ended, with its exit code if it has one.
    Exited(Option<i32>),
}

/// The shells running, by their number, with their process ids: for
/// hanging them all up as the app quits.
static RUNNING: Mutex<BTreeMap<u64, u32>> = Mutex::new(BTreeMap::new());
static NUMBERS: AtomicU64 = AtomicU64::new(1);

fn running() -> std::sync::MutexGuard<'static, BTreeMap<u64, u32>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A running shell; dropping it hangs it up.
pub struct Session {
    number: u64,
    pid: u32,
    program: String,
    input: mpsc::Sender<Vec<u8>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("pid", &self.pid).field("program", &self.program).finish_non_exhaustive()
    }
}

impl Session {
    /// Starts `spec`'s shell. What it writes, and its end, go to `sink`, on
    /// a thread of its own.
    pub fn start(spec: &ShellSpec, sink: impl Fn(Output) + Send + Sync + 'static) -> Result<Self> {
        if !spec.folder.is_dir() {
            bail!("There's no folder {}", spec.folder.display());
        }
        let program = spec.program.clone().unwrap_or_else(user_shell);
        let size = PtySize { rows: spec.rows.max(1), cols: spec.columns.max(2), pixel_width: 0, pixel_height: 0 };
        let pty = native_pty_system().openpty(size).context("Couldn't open a terminal")?;
        let mut command = CommandBuilder::new(&program);
        command.cwd(&spec.folder);
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "agent-hub");
        for (name, value) in &spec.env {
            command.env(name, value);
        }
        let mut child =
            pty.slave.spawn_command(command).with_context(|| format!("Couldn't start {}", program.display()))?;
        drop(pty.slave);
        let pid = child.process_id().unwrap_or_default();
        let streams = pty
            .master
            .try_clone_reader()
            .context("Couldn't read its terminal")
            .and_then(|reader| Ok((reader, pty.master.take_writer().context("Couldn't write to its terminal")?)));
        let (mut reader, writer) = match streams {
            Ok(streams) => streams,
            Err(err) => {
                abandon(child.as_mut());
                return Err(err);
            }
        };
        let number = NUMBERS.fetch_add(1, Ordering::Relaxed);
        running().insert(number, pid);
        let input = writing(format!("shell-{number}-in"), writer);
        let sink = Arc::new(sink);
        let output = Arc::clone(&sink);
        let reading = std::thread::Builder::new().name(format!("shell-{number}-out")).spawn(move || {
            let mut buffer = [0_u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    // Linux says EIO once the terminal's other end is closed.
                    Ok(0) | Err(_) => break,
                    Ok(read) => output(Output::Bytes(buffer[..read].to_vec())),
                }
            }
        });
        // The shell is waited on apart from its output: it can end while a job
        // of its still holds the terminal open.
        let waiting = std::thread::Builder::new().name(format!("shell-{number}-wait")).spawn(move || {
            let code = child.wait().ok().and_then(|status| i32::try_from(status.exit_code()).ok());
            running().remove(&number);
            sink(Output::Exited(code));
        });
        if let Err(err) = reading.map_err(|err| err.to_string()).and(waiting.map_err(|err| err.to_string())) {
            signal_group(pid, Signal::Kill);
            running().remove(&number);
            bail!("Couldn't read the shell's output: {err}");
        }
        let program = program.file_name().map_or_else(
            || program.display().to_string(),
            |name| name.to_string_lossy().trim_end_matches(".exe").to_owned(),
        );
        Ok(Self { number, pid, program, input, master: Mutex::new(pty.master) })
    }

    /// Its process id (its group's).
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The shell's name, such as `bash`.
    pub fn program(&self) -> &str {
        &self.program
    }

    /// Types `bytes` into it.
    pub fn write(&self, bytes: Vec<u8>) {
        let _ = self.input.send(bytes);
    }

    /// Tells it its terminal is `columns` by `rows` now.
    pub fn resize(&self, columns: u16, rows: u16) {
        let size = PtySize { rows: rows.max(1), cols: columns.max(2), pixel_width: 0, pixel_height: 0 };
        if let Err(err) = self.master.lock().unwrap_or_else(PoisonError::into_inner).resize(size) {
            tracing::debug!("Couldn't resize a shell's terminal: {err}");
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if running().remove(&self.number).is_some() {
            signal_group(self.pid, Signal::Hangup);
        }
    }
}

/// Hangs up every shell, as the app quits; how many there were.
pub fn hang_up_all() -> usize {
    let pids: Vec<u32> = std::mem::take(&mut *running()).into_values().collect();
    for pid in &pids {
        signal_group(*pid, Signal::Hangup);
    }
    pids.len()
}

/// Kills a shell that started but can't be used, and reaps it.
fn abandon(child: &mut dyn portable_pty::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The user's shell.
fn user_shell() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("COMSPEC").map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from)
    } else {
        std::env::var_os("SHELL")
            .filter(|shell| !shell.is_empty())
            .map_or_else(|| PathBuf::from("/bin/sh"), PathBuf::from)
    }
}

/// Writes what's sent to `writer` on a thread of its own (so a full terminal
/// never holds up the sender), until the sender goes.
pub(crate) fn writing(name: String, mut writer: Box<dyn std::io::Write + Send>) -> mpsc::Sender<Vec<u8>> {
    let (sender, received) = mpsc::channel::<Vec<u8>>();
    let started = std::thread::Builder::new().name(name).spawn(move || {
        for bytes in received {
            if writer.write_all(&bytes).and_then(|()| writer.flush()).is_err() {
                break;
            }
        }
    });
    if let Err(err) = started {
        tracing::error!("Couldn't start writing to a terminal: {err}");
    }
    sender
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    struct Started {
        session: Session,
        output: mpsc::Receiver<Output>,
        seen: String,
    }

    impl Started {
        fn new(program: &str) -> Self {
            let dir = std::env::temp_dir();
            let spec = ShellSpec {
                program: Some(program.into()),
                folder: dir,
                columns: 80,
                rows: 24,
                env: vec![("PS1".into(), "$ ".into()), ("GREETING".into(), "hi there".into())],
            };
            let (sender, output) = mpsc::channel();
            let sender = Mutex::new(sender);
            let session = Session::start(&spec, move |output| {
                let _ = sender.lock().unwrap().send(output);
            })
            .unwrap();
            Self { session, output, seen: String::new() }
        }

        /// Waits until its output shows `text`, or it ends.
        fn until(&mut self, text: &str) -> Seen {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.seen.contains(text) {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.output.recv_timeout(left).unwrap_or_else(|_| panic!("no {text:?} in {:?}", self.seen)) {
                    Output::Bytes(bytes) => self.seen.push_str(&String::from_utf8_lossy(&bytes)),
                    Output::Exited(code) => return Seen::Ended(code),
                }
            }
            Seen::Shown
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Shown,
        Ended(Option<i32>),
    }

    #[test]
    fn runs_what_is_typed_and_ends_with_exit() {
        let mut shell = Started::new("/bin/sh");
        assert_eq!(shell.session.program(), "sh");
        // Bash's Readline can write back a stale size while preparing a prompt.
        // Resize between the echo and the probe in one command, using a plain
        // read to hold the probe until resize returns.
        shell.session.write(b"echo \"[$GREETING]\" $TERM; read -r resized && stty size\r".to_vec());
        assert_eq!(shell.until("[hi there] xterm-256color"), Seen::Shown);
        shell.session.resize(100, 30);
        shell.session.write(b"resized\r".to_vec());
        assert_eq!(shell.until("\r\n30 100\r\n"), Seen::Shown);
        shell.session.write(b"exit 4\r".to_vec());
        assert_eq!(shell.until("never shown"), Seen::Ended(Some(4)));
    }

    #[test]
    fn ctrl_c_interrupts_what_runs_and_dropping_hangs_up() {
        let mut shell = Started::new("/bin/sh");
        shell.session.write(b"sleep 30; echo after\r".to_vec());
        std::thread::sleep(Duration::from_millis(300));
        shell.session.write(vec![0x03]);
        // Quoted apart, so only its output, not the command's echo, says "interrupted"
        // (bash starts that line with \r, dash right after the prompt).
        shell.session.write(b"echo inter''rupted\r".to_vec());
        assert_eq!(shell.until("interrupted\r\n"), Seen::Shown);
        assert!(!shell.seen.contains("\rafter"));
        let pid = shell.session.pid();
        drop(shell.session);
        let deadline = Instant::now() + Duration::from_secs(5);
        let alive = || std::path::Path::new(&format!("/proc/{pid}")).exists() && !zombie(pid);
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "the shell is hung up");
    }

    #[test]
    fn a_shell_that_exits_with_a_job_running_ends_at_once() {
        let mut shell = Started::new("/bin/sh");
        let pid = shell.session.pid();
        shell.session.write(b"sleep 30 & echo \"bg=$!\"; exit 3\r".to_vec());
        let started = Instant::now();
        assert_eq!(shell.until("never shown"), Seen::Ended(Some(3)));
        assert!(started.elapsed() < Duration::from_secs(10));
        // The typed command echoes `bg=$!`; the shell's answer has the number.
        let job = shell
            .seen
            .split("bg=")
            .map(|rest| rest.chars().take_while(char::is_ascii_digit).collect::<String>())
            .find(|digits| !digits.is_empty());
        let deadline = Instant::now() + Duration::from_secs(5);
        let there = || std::path::Path::new(&format!("/proc/{pid}")).exists();
        while there() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!there(), "the shell is reaped");
        if let Some(job) = job {
            let _ = std::process::Command::new("kill").arg(job).status();
        }
    }

    fn zombie(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| stat.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z')))
    }
}
