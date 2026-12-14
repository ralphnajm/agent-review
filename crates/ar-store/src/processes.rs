//! The long-running processes agents and bots start through the app (dev
//! servers, watchers, a local stack), in the data layer.
//!
//! A process is a [`Process`] entity (`p1`, `p2`… from the
//! `process_counter`) belonging to the thread that started it. Starting,
//! restarting and stopping one are actions written here first
//! ([`ProcessAction`]), each queuing an effect for the `processes` connector,
//! which carries it out (`ar_pty`) and records what happened as it happens:
//! running, the local address it shows, how it ended. The views follow the
//! entities; the output stays in a log file per process
//! ([`log_file`]), never in the database.
//!
//! A thread done or deleted has its processes stopped in the same action
//! ([`stop_thread`]). The app stops every process as it quits, and none
//! outlives it: one still running at a start was stopped when the app quit
//! ([`ProcessAction::AppQuit`]).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use ar_data::{Action, Actor, Entity, Error, Reader, Refused, Tx};

/// The connector's name.
pub const CONNECTOR: &str = "processes";
/// The effect that starts a process (`{id, run}`).
pub const START: &str = "process_start";
/// The effect that stops a process (`{id, run}`).
pub const STOP: &str = "process_stop";
/// What the views follow.
pub const KINDS: &[&str] = &[Process::KIND];
/// How long an ended process and its log are kept.
pub const KEEP: Duration = Duration::from_hours(24 * 7);
/// How long a stopped process has between SIGTERM and SIGKILL.
pub const GRACE: Duration = Duration::from_secs(5);

/// Where a process stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Asked for; the connector hasn't started it yet.
    Starting,
    Running,
    /// Asked to stop; it hasn't ended yet.
    Stopping,
    /// It ended (`exit_code`, or `signal`).
    Exited,
    /// It couldn't be started (`error`).
    Failed,
}

impl Status {
    /// Whether it runs, or is about to, or is still ending.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Stopping)
    }
}

/// Why a process was stopped, when something stopped it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Stopped {
    /// Someone asked: the user, an agent or a bot (as `who`).
    Asked { who: String },
    /// Its thread was marked done.
    ThreadDone,
    /// Its thread was deleted.
    ThreadDeleted,
    /// The app quit (or stopped without quitting) while it ran.
    AppQuit,
    /// A script that ran longer than its timeout (in minutes).
    TimedOut { minutes: u32 },
    /// Its bot was paused: its scripts stop, and their automations wait for it to resume.
    BotPaused,
    /// Its bot was deleted.
    BotDeleted,
}

/// At most this many runs of one bot's script at once.
pub const RUNS_AT_ONCE: usize = 5;

/// The automation run a process is, when it runs a bot's script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRun {
    pub bot: String,
    /// The automation's id within the bot.
    pub automation: String,
    /// The script's path within the bot's `scripts/`.
    pub script: String,
    /// Stopped, and failed, after this many minutes.
    pub timeout_minutes: u32,
}

/// What [`start_in`] starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartSpec {
    pub thread: String,
    pub command: String,
    pub folder: PathBuf,
    pub name: Option<String>,
    pub env: Vec<(String, String)>,
    pub by: String,
    pub script: Option<ScriptRun>,
}

/// A process, as the views and tools see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    /// `p1`, `p2`…
    pub id: String,
    /// The thread that started it, whose it is.
    pub thread: String,
    /// What to call it, if the starter said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The shell command it runs.
    pub command: String,
    pub folder: PathBuf,
    /// Set for it, over the app's environment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
    pub status: Status,
    /// Its process (group) id while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The signal that ended it, as the system names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    /// Why it couldn't be started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<Stopped>,
    /// When it (last) started and ended (Unix seconds).
    pub started: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<i64>,
    /// The local address its output showed, such as `http://localhost:3000`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Which start of it this is: 1, then one more for each restart.
    pub run: u32,
    /// Who started it: `operator`, `bot:<id>` or `agent:<thread>`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by: String,
    /// The automation run it is, for a bot's script.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<ScriptRun>,
}

impl Entity for Process {
    const KIND: &'static str = "process";
    fn id(&self) -> String {
        self.id.clone()
    }
}

impl Process {
    /// What to call it: its name, or its command shortened.
    pub fn label(&self) -> String {
        const SHORT: usize = 40;
        if let Some(name) = self.name.as_deref().map(str::trim).filter(|name| !name.is_empty()) {
            return name.to_owned();
        }
        let command = self.command.split_whitespace().collect::<Vec<_>>().join(" ");
        if command.chars().count() <= SHORT {
            command
        } else {
            format!("{}…", command.chars().take(SHORT - 1).collect::<String>().trim_end())
        }
    }

    /// Its place among the processes, for ordering them as they were made.
    pub fn number(&self) -> u64 {
        self.id.trim_start_matches('p').parse().unwrap_or(u64::MAX)
    }

    /// How it ended, in a few words; `None` while it's live.
    pub fn outcome(&self) -> Option<String> {
        match self.status {
            Status::Starting | Status::Running | Status::Stopping => None,
            Status::Failed => Some(format!("Failed: {}", self.error.as_deref().unwrap_or("it couldn't start"))),
            Status::Exited => Some(match (&self.stopped, self.exit_code) {
                (Some(Stopped::AppQuit), _) => "Stopped when Agent Hub quit".to_owned(),
                (Some(Stopped::TimedOut { minutes }), _) => format!("Timed out after {minutes}m"),
                (Some(Stopped::BotPaused), _) => "Stopped when its bot was paused".to_owned(),
                (Some(Stopped::BotDeleted), _) => "Stopped when its bot was deleted".to_owned(),
                (Some(Stopped::ThreadDone), _) => "Stopped when its thread was done".to_owned(),
                (Some(Stopped::ThreadDeleted), _) => "Stopped when its thread was deleted".to_owned(),
                (Some(Stopped::Asked { .. }), _) => "Stopped".to_owned(),
                (None, Some(code)) => format!("Exited ({code})"),
                (None, None) => {
                    format!("Ended by {}", self.signal.as_deref().unwrap_or("a signal").to_lowercase())
                }
            }),
        }
    }
}

impl Process {
    /// How long it has run, or ran (seconds), at `now`.
    pub fn uptime(&self, now: i64) -> i64 {
        (self.ended.unwrap_or(now) - self.started).max(0)
    }

    /// Where it stands at `now`, in a few words: `running for 4m`, `Exited (1)`…
    pub fn state(&self, now: i64) -> String {
        match self.status {
            Status::Starting => "starting".to_owned(),
            Status::Running => format!("running for {}", short_duration(self.uptime(now))),
            Status::Stopping => "stopping".to_owned(),
            Status::Exited | Status::Failed => self.outcome().unwrap_or_default(),
        }
    }
}

/// `seconds` in a few characters: `45s`, `12m`, `3h 4m`, `2d 5h`.
pub fn short_duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (minutes, hours, days) = (seconds / 60, seconds / 3600, seconds / 86_400);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, minutes) => format!("{minutes}m"),
        (0, hours, _) => format!("{hours}h {}m", minutes % 60),
        (days, hours, _) => format!("{days}d {}h", hours % 24),
    }
}

/// The next process id.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Counter {
    next: u64,
}

impl Entity for Counter {
    const KIND: &'static str = "process_counter";
    fn id(&self) -> String {
        "next".into()
    }
}

/// What a start or stop effect carries: the process, and which start of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run<'a> {
    pub id: &'a str,
    pub run: u32,
}

/// Process `id`, if there is one.
pub fn get(read: &Reader<'_>, id: &str) -> Result<Option<Process>, Error> {
    read.get::<Process>(id)
}

/// Every process, in the order they were made.
pub fn all(read: &Reader<'_>) -> Result<Vec<Process>, Error> {
    let mut all = read.all::<Process>()?;
    all.sort_by_key(Process::number);
    Ok(all)
}

/// Thread `thread`'s processes, in the order they were made.
pub fn of_thread(read: &Reader<'_>, thread: &str) -> Result<Vec<Process>, Error> {
    let mut found = read.filter::<Process>("json_extract(body, '$.thread') = ?2", &[&thread])?;
    found.sort_by_key(Process::number);
    Ok(found)
}

/// The processes that run (or are starting, or ending) in `folder` or a
/// folder within it, which keep it in use.
pub fn live_in(read: &Reader<'_>, folder: &Path) -> Result<Vec<Process>, Error> {
    let live = read.filter::<Process>("json_extract(body, '$.status') IN ('starting', 'running', 'stopping')", &[])?;
    Ok(live.into_iter().filter(|process| process.folder.starts_with(folder)).collect())
}

/// The folder the processes' logs are kept in.
pub fn logs_dir() -> PathBuf {
    crate::settings::data_dir().join("processes")
}

/// Process `id`'s log: its raw output, appended as it comes.
pub fn log_file(id: &str) -> PathBuf {
    logs_dir().join(format!("{id}.log"))
}

/// The changes to processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessAction {
    /// Starts `command` in `folder` for thread `thread`: a new process, `p<n>`.
    Start { thread: String, command: String, folder: PathBuf, name: Option<String>, env: Vec<(String, String)> },
    /// Starts an ended process again, as it was.
    Restart { id: String },
    /// Stops a process: SIGTERM to its group, SIGKILL after a grace period.
    Stop { id: String },
    /// The connector started run `run` of process `id`, as process `pid`.
    Started { id: String, run: u32, pid: u32 },
    /// The connector couldn't start it.
    Failed { id: String, run: u32, message: String },
    /// Its output showed the local address it listens at.
    Url { id: String, run: u32, url: String },
    /// It ended; `tail` is the last lines of its output, kept for a script's run.
    Exited { id: String, run: u32, code: Option<i32>, signal: Option<String>, tail: Vec<String> },
    /// A script ran past its timeout (said by the connector): it's stopped.
    TimedOut { id: String, run: u32 },
    /// Stops thread `thread`'s processes, for `why`.
    StopThread { thread: String, why: Stopped },
    /// Stops the running scripts of bot `bot` (not its other processes), for `why`.
    StopScripts { bot: String, why: Stopped },
    /// The app quits (or a start finds what a run that stopped without
    /// quitting left): every live process is stopped by that.
    AppQuit,
    /// Forgets the processes that ended before `before` (Unix seconds).
    Prune { before: i64 },
}

impl Action for ProcessAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Start { .. } => "process.start",
            Self::Restart { .. } => "process.restart",
            Self::Stop { .. } => "process.stop",
            Self::Started { .. } => "process.started",
            Self::Failed { .. } => "process.failed",
            Self::Url { .. } => "process.url",
            Self::Exited { .. } => "process.exited",
            Self::TimedOut { .. } => "process.timed_out",
            Self::StopThread { .. } => "process.stop_thread",
            Self::StopScripts { .. } => "process.stop_scripts",
            Self::AppQuit => "process.app_quit",
            Self::Prune { .. } => "process.prune",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let actor = tx.actor().clone();
        let by_connector = matches!(&actor, Actor::Connector { name } if name == CONNECTOR);
        let by_app = matches!(actor, Actor::Operator | Actor::App);
        match self {
            Self::Start { thread, command, folder, name, env } => {
                let allowed = match &actor {
                    Actor::Agent { thread: caller } => caller == thread,
                    Actor::Bot { .. } | Actor::Operator | Actor::App => true,
                    Actor::Connector { .. } => false,
                };
                if !allowed {
                    return Err(Refused::NotAllowed("A process belongs to the thread that starts it".into()));
                }
                let spec = StartSpec {
                    thread: thread.clone(),
                    command: command.clone(),
                    folder: folder.clone(),
                    name: name.clone(),
                    env: env.clone(),
                    by: who(&actor),
                    script: None,
                };
                start_in(tx, spec)?;
            }
            Self::Restart { id } => {
                let mut process = found(tx, id)?;
                may_change(&actor, &process)?;
                if process.status.is_live() {
                    return Err(Refused::Invalid(format!("{id} is still running: stop it first")));
                }
                if let Some(script) = &process.script {
                    check_script_room(tx, script, Some(&process.id))?;
                }
                process.status = Status::Starting;
                process.run += 1;
                process.started = tx.now();
                (process.pid, process.exit_code, process.signal, process.error) = (None, None, None, None);
                (process.stopped, process.ended, process.url) = (None, None, None);
                queue(tx, START, &process)?;
                tx.put(&process);
                crate::automations::script_restarted(tx, &process)?;
            }
            Self::Stop { id } => {
                let process = found(tx, id)?;
                may_change(&actor, &process)?;
                if !process.status.is_live() {
                    return Ok(());
                }
                stop(tx, process, Stopped::Asked { who: who(&actor) })?;
            }
            Self::Started { id, run, pid } => {
                connector_only(by_connector)?;
                if let Some(mut process) = this_run(tx, id, *run)?
                    && process.status == Status::Starting
                {
                    process.status = Status::Running;
                    process.pid = Some(*pid);
                    tx.put(&process);
                }
            }
            Self::Failed { id, run, message } => {
                connector_only(by_connector)?;
                if let Some(mut process) = this_run(tx, id, *run)? {
                    process.status = Status::Failed;
                    process.error = Some(message.clone());
                    process.ended = Some(tx.now());
                    process.pid = None;
                    tx.put(&process);
                    crate::automations::script_ended(tx, &process, &[])?;
                }
            }
            Self::Url { id, run, url } => {
                connector_only(by_connector)?;
                if let Some(mut process) = this_run(tx, id, *run)?
                    && process.url.as_ref() != Some(url)
                {
                    process.url = Some(url.clone());
                    tx.put(&process);
                }
            }
            Self::Exited { id, run, code, signal, tail } => {
                connector_only(by_connector)?;
                if let Some(mut process) = this_run(tx, id, *run)?
                    && process.status != Status::Failed
                {
                    process.status = Status::Exited;
                    (process.exit_code, process.signal) = (*code, signal.clone());
                    process.pid = None;
                    process.ended = process.ended.or(Some(tx.now()));
                    tx.put(&process);
                    crate::automations::script_ended(tx, &process, tail)?;
                }
            }
            Self::TimedOut { id, run } => {
                connector_only(by_connector)?;
                // Only the run that's running: a run that ended early never stops a later one.
                if let Some(process) = this_run(tx, id, *run)?
                    && process.status == Status::Running
                    && let Some(script) = process.script.clone()
                {
                    stop(tx, process, Stopped::TimedOut { minutes: script.timeout_minutes })?;
                }
            }
            Self::StopThread { thread, why } => {
                if !by_app {
                    return Err(Refused::NotAllowed("Only the app stops a thread's processes".into()));
                }
                stop_thread(tx, thread, why)?;
            }
            Self::StopScripts { bot, why } => {
                if !by_app {
                    return Err(Refused::NotAllowed("Only the app stops a bot's scripts".into()));
                }
                let live = all(&tx.read()).map_err(invalid)?;
                for process in live.into_iter().filter(|process| {
                    process.status.is_live() && process.script.as_ref().is_some_and(|script| script.bot == *bot)
                }) {
                    stop(tx, process, why.clone())?;
                }
            }
            Self::AppQuit => {
                if !by_app {
                    return Err(Refused::NotAllowed("Only the app stops every process".into()));
                }
                let live = tx
                    .read()
                    .filter::<Process>("json_extract(body, '$.status') IN ('starting', 'running', 'stopping')", &[])
                    .map_err(invalid)?;
                let now = tx.now();
                for mut process in live {
                    process.status = Status::Exited;
                    process.stopped = Some(Stopped::AppQuit);
                    process.ended = Some(now);
                    process.pid = None;
                    tx.put(&process);
                    crate::automations::script_ended(tx, &process, &[])?;
                }
            }
            Self::Prune { before } => {
                if !by_app {
                    return Err(Refused::NotAllowed("Only the app forgets processes".into()));
                }
                for process in tx.read().all::<Process>().map_err(invalid)? {
                    if !process.status.is_live() && process.ended.unwrap_or(process.started) < *before {
                        tx.delete::<Process>(&process.id);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Stops thread `thread`'s live processes for `why`, in the action that
/// marks it done or deletes it.
pub fn stop_thread(tx: &mut Tx<'_>, thread: &str, why: &Stopped) -> Result<(), Refused> {
    let processes = of_thread(&tx.read(), thread).map_err(invalid)?;
    for process in processes.into_iter().filter(|process| process.status.is_live()) {
        stop(tx, process, why.clone())?;
    }
    Ok(())
}

/// Stops `process`, which is live: one not started yet ends at once; one
/// running is stopping until the connector has stopped it.
fn stop(tx: &mut Tx<'_>, mut process: Process, why: Stopped) -> Result<(), Refused> {
    process.stopped = Some(why);
    if process.status == Status::Starting {
        // The connector skips a start that's no longer asked for.
        process.status = Status::Exited;
        process.ended = Some(tx.now());
        tx.put(&process);
        return crate::automations::script_ended(tx, &process, &[]);
    } else if process.status == Status::Running {
        process.status = Status::Stopping;
        queue(tx, STOP, &process)?;
    }
    tx.put(&process);
    Ok(())
}

/// Starts a process by `spec`, in an action's transaction: it's written first and queued for the
/// connector, which carries it out; the process.
///
/// # Errors
/// When the command is empty, the folder isn't absolute or a variable isn't one.
pub fn start_in(tx: &mut Tx<'_>, spec: StartSpec) -> Result<Process, Refused> {
    let command = spec.command.trim();
    if command.is_empty() {
        return Err(Refused::Invalid("command is missing".into()));
    }
    if !spec.folder.is_absolute() {
        return Err(Refused::Invalid(format!("{} isn't an absolute folder", spec.folder.display())));
    }
    if let Some((bad, _)) = spec.env.iter().find(|(name, _)| !valid_variable(name)) {
        return Err(Refused::Invalid(format!("{bad} isn't a variable name")));
    }
    if let Some(script) = &spec.script {
        check_script_room(tx, script, None)?;
    }
    let next = tx.read().get::<Counter>("next").map_err(invalid)?.map_or(1, |counter| counter.next);
    tx.put(&Counter { next: next + 1 });
    let process = Process {
        id: format!("p{next}"),
        thread: spec.thread,
        name: spec.name.as_deref().map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned),
        command: command.to_owned(),
        folder: spec.folder,
        env: spec.env,
        status: Status::Starting,
        pid: None,
        exit_code: None,
        signal: None,
        error: None,
        stopped: None,
        started: tx.now(),
        ended: None,
        url: None,
        run: 1,
        by: spec.by,
        script: spec.script,
    };
    queue(tx, START, &process)?;
    tx.put(&process);
    Ok(process)
}

/// Refuses a run of `script` while [`RUNS_AT_ONCE`] of the same script (not `except`) are live.
fn check_script_room(tx: &Tx<'_>, script: &ScriptRun, except: Option<&str>) -> Result<(), Refused> {
    let running = all(&tx.read())
        .map_err(invalid)?
        .into_iter()
        .filter(|other| {
            other.status.is_live()
                && except != Some(other.id.as_str())
                && other.script.as_ref().is_some_and(|mine| mine.bot == script.bot && mine.script == script.script)
        })
        .count();
    if running >= RUNS_AT_ONCE {
        return Err(Refused::Invalid(format!(
            "scripts/{} already runs {RUNS_AT_ONCE} times at once, the limit: this run was skipped",
            script.script
        )));
    }
    Ok(())
}

fn queue(tx: &mut Tx<'_>, kind: &str, process: &Process) -> Result<(), Refused> {
    let payload = serde_json::to_value(Run { id: &process.id, run: process.run })
        .map_err(|err| Refused::Invalid(err.to_string()))?;
    tx.effect(CONNECTOR, kind, payload);
    Ok(())
}

fn found(tx: &Tx<'_>, id: &str) -> Result<Process, Refused> {
    tx.read().get::<Process>(id).map_err(invalid)?.ok_or_else(|| Refused::NotFound(format!("There's no process {id}")))
}

/// Process `id` while run `run` of it is the latest: what the connector says
/// of an earlier run is past.
fn this_run(tx: &Tx<'_>, id: &str, run: u32) -> Result<Option<Process>, Refused> {
    Ok(tx.read().get::<Process>(id).map_err(invalid)?.filter(|process| process.run == run))
}

/// Whether `actor` may stop or restart `process`: the user and the app, any
/// bot, and the agent of the thread it belongs to.
fn may_change(actor: &Actor, process: &Process) -> Result<(), Refused> {
    let allowed = match actor {
        Actor::Operator | Actor::App | Actor::Bot { .. } => true,
        Actor::Agent { thread } => *thread == process.thread,
        Actor::Connector { .. } => false,
    };
    if allowed { Ok(()) } else { Err(Refused::NotAllowed(format!("{} belongs to another thread", process.id))) }
}

fn connector_only(by_connector: bool) -> Result<(), Refused> {
    if by_connector {
        Ok(())
    } else {
        Err(Refused::NotAllowed("Only the processes connector says what a process did".into()))
    }
}

/// Who `actor` is, as a process records who started or stopped it.
fn who(actor: &Actor) -> String {
    match actor {
        Actor::Operator => "operator".into(),
        Actor::Agent { thread } => format!("agent:{thread}"),
        Actor::Bot { id } => format!("bot:{id}"),
        Actor::App => "app".into(),
        Actor::Connector { name } => name.clone(),
    }
}

fn valid_variable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[allow(clippy::needless_pass_by_value)] // For `map_err`.
fn invalid(err: Error) -> Refused {
    Refused::Invalid(err.to_string())
}

/// Removes the logs in `dir` not written to since `KEEP` before `now`, but
/// those of `keep` (the processes still kept); how many it removed.
pub fn prune_logs(dir: &Path, now: SystemTime, keep: &[String]) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let id = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
        if path.extension().is_none_or(|extension| extension != "log") || keep.iter().any(|kept| kept == id) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| now.duration_since(modified).is_ok_and(|age| age > KEEP));
        if old && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use ar_data::Hub;

    use super::*;

    fn connector() -> Actor {
        Actor::Connector { name: CONNECTOR.into() }
    }

    fn start(hub: &Hub, actor: &Actor, thread: &str) -> Result<String, Error> {
        let action = ProcessAction::Start {
            thread: thread.into(),
            command: "npm run dev".into(),
            folder: PathBuf::from("/work/app"),
            name: None,
            env: vec![("PORT".into(), "3000".into())],
        };
        let applied = hub.apply(actor, &action)?;
        let id = applied.changes.changes.iter().find(|change| change.kind == Process::KIND).unwrap().id.clone();
        Ok(id)
    }

    fn process(hub: &Hub, id: &str) -> Process {
        hub.read(|read| get(read, id)).unwrap().unwrap()
    }

    #[test]
    fn a_start_is_written_first_then_carried_out_by_the_connector() {
        let hub = Hub::in_memory().unwrap();
        let agent = Actor::Agent { thread: "a".into() };
        let id = start(&hub, &agent, "a").unwrap();
        assert_eq!(id, "p1");
        let effects = hub.pending_effects(CONNECTOR).unwrap();
        assert_eq!(
            (effects[0].kind.as_str(), &effects[0].payload),
            (START, &serde_json::json!({"id": "p1", "run": 1}))
        );
        let started = process(&hub, "p1");
        assert_eq!(
            (started.status, started.by.as_str(), started.label()),
            (Status::Starting, "agent:a", "npm run dev".into())
        );
        // Another thread's agent can't start one for thread a, nor say what it did.
        assert!(start(&hub, &Actor::Agent { thread: "b".into() }, "a").is_err());
        let running = ProcessAction::Started { id: id.clone(), run: 1, pid: 42 };
        assert!(hub.apply(&agent, &running).is_err());
        hub.apply(&connector(), &running).unwrap();
        let url = ProcessAction::Url { id: id.clone(), run: 1, url: "http://localhost:3000".into() };
        hub.apply(&connector(), &url).unwrap();
        let process = process(&hub, "p1");
        assert_eq!(
            (process.status, process.pid, process.url.as_deref()),
            (Status::Running, Some(42), Some("http://localhost:3000"))
        );
        assert_eq!(start(&hub, &Actor::Bot { id: "hubie".into() }, "bot-thread").unwrap(), "p2");
        assert_eq!(hub.read(|read| of_thread(read, "a")).unwrap().len(), 1);
    }

    #[test]
    fn stopping_queues_the_stop_and_the_exit_records_how_it_ended() {
        let hub = Hub::in_memory().unwrap();
        let id = start(&hub, &Actor::Operator, "a").unwrap();
        hub.apply(&connector(), &ProcessAction::Started { id: id.clone(), run: 1, pid: 42 }).unwrap();
        // The agent of another thread can't stop it.
        assert!(hub.apply(&Actor::Agent { thread: "b".into() }, &ProcessAction::Stop { id: id.clone() }).is_err());
        hub.apply(&Actor::Agent { thread: "a".into() }, &ProcessAction::Stop { id: id.clone() }).unwrap();
        assert_eq!(process(&hub, &id).status, Status::Stopping);
        assert_eq!(hub.pending_effects(CONNECTOR).unwrap().last().unwrap().kind, STOP);
        let exited = ProcessAction::Exited {
            id: id.clone(),
            run: 1,
            code: None,
            signal: Some("Terminated".into()),
            tail: Vec::new(),
        };
        hub.apply(&connector(), &exited).unwrap();
        let ended = process(&hub, &id);
        assert_eq!((ended.status, ended.outcome().as_deref()), (Status::Exited, Some("Stopped")));
        // Restarted, as it was: a new run, whose exit code shows.
        hub.apply(&Actor::Operator, &ProcessAction::Restart { id: id.clone() }).unwrap();
        let restarted = process(&hub, &id);
        assert_eq!((restarted.status, restarted.run, restarted.stopped.clone()), (Status::Starting, 2, None));
        assert!(hub.apply(&Actor::Operator, &ProcessAction::Restart { id: id.clone() }).is_err());
        // What the connector says of the run before is past.
        hub.apply(&connector(), &ProcessAction::Started { id: id.clone(), run: 1, pid: 7 }).unwrap();
        assert_eq!(process(&hub, &id).status, Status::Starting);
        hub.apply(&connector(), &ProcessAction::Started { id: id.clone(), run: 2, pid: 43 }).unwrap();
        hub.apply(
            &connector(),
            &ProcessAction::Exited { id: id.clone(), run: 2, code: Some(1), signal: None, tail: Vec::new() },
        )
        .unwrap();
        assert_eq!(process(&hub, &id).outcome().as_deref(), Some("Exited (1)"));
        let failed = ProcessAction::Failed { id: id.clone(), run: 2, message: "no such folder".into() };
        hub.apply(&connector(), &failed).unwrap();
        assert_eq!(process(&hub, &id).outcome().as_deref(), Some("Failed: no such folder"));
    }

    #[test]
    fn a_thread_done_or_deleted_stops_its_processes() {
        use crate::thread_data::ThreadAction;
        use crate::threads::ThreadMeta;

        let hub = Hub::in_memory().unwrap();
        for id in ["a", "b"] {
            let meta: ThreadMeta = serde_json::from_value(serde_json::json!({
                "id": id, "agent": "claude", "title": "Serve", "created": 1, "updated": 1
            }))
            .unwrap();
            hub.apply(&Actor::App, &ThreadAction::Create { repo: "/p".into(), meta }).unwrap();
        }
        let running = start(&hub, &Actor::Operator, "a").unwrap();
        hub.apply(&connector(), &ProcessAction::Started { id: running.clone(), run: 1, pid: 42 }).unwrap();
        let not_started = start(&hub, &Actor::Operator, "a").unwrap();
        let other = start(&hub, &Actor::Operator, "b").unwrap();
        hub.apply(&Actor::App, &ThreadAction::MarkDone { id: "a".into(), at: 5 }).unwrap();
        let stopped = process(&hub, &running);
        assert_eq!((stopped.status, stopped.stopped), (Status::Stopping, Some(Stopped::ThreadDone)));
        let effects = hub.pending_effects(CONNECTOR).unwrap();
        assert_eq!(effects.last().unwrap().payload, serde_json::json!({"id": running, "run": 1}));
        // One the connector hadn't started yet ends at once.
        assert_eq!(process(&hub, &not_started).status, Status::Exited);
        assert_eq!(process(&hub, &other).status, Status::Starting);
        let delete = ThreadAction::Delete { repo: "/p".into(), id: "b".into(), worktree: None };
        hub.apply(&Actor::App, &delete).unwrap();
        assert_eq!(process(&hub, &other).stopped, Some(Stopped::ThreadDeleted));
    }

    #[test]
    fn what_ran_when_the_app_quit_is_stopped_by_that_and_old_ones_go() {
        let hub = Hub::in_memory().unwrap();
        let id = start(&hub, &Actor::Operator, "a").unwrap();
        hub.apply(&connector(), &ProcessAction::Started { id: id.clone(), run: 1, pid: 42 }).unwrap();
        assert!(hub.apply(&Actor::Bot { id: "x".into() }, &ProcessAction::AppQuit).is_err());
        hub.apply(&Actor::App, &ProcessAction::AppQuit).unwrap();
        let quit = process(&hub, &id);
        assert_eq!(quit.outcome().as_deref(), Some("Stopped when Agent Hub quit"));
        assert_eq!(hub.read(|read| live_in(read, Path::new("/work"))).unwrap(), Vec::new());
        // Its exit, heard as the app stops it, keeps why.
        hub.apply(
            &connector(),
            &ProcessAction::Exited { id: id.clone(), run: 1, code: None, signal: None, tail: Vec::new() },
        )
        .unwrap();
        assert_eq!(process(&hub, &id).stopped, Some(Stopped::AppQuit));
        let ended = quit.ended.unwrap();
        hub.apply(&Actor::App, &ProcessAction::Prune { before: ended }).unwrap();
        assert_eq!(hub.read(all).unwrap().len(), 1);
        hub.apply(&Actor::App, &ProcessAction::Prune { before: ended + 1 }).unwrap();
        assert_eq!(hub.read(all).unwrap().len(), 0);
    }

    #[test]
    fn a_running_process_keeps_its_folder_in_use() {
        let hub = Hub::in_memory().unwrap();
        let id = start(&hub, &Actor::Operator, "a").unwrap();
        hub.apply(&connector(), &ProcessAction::Started { id, run: 1, pid: 42 }).unwrap();
        let in_use = |folder: &str| hub.read(|read| live_in(read, Path::new(folder))).unwrap().len();
        assert_eq!((in_use("/work/app"), in_use("/work"), in_use("/work/other")), (1, 1, 0));
    }

    #[test]
    fn durations_are_short() {
        let cases =
            [(0, "0s"), (45, "45s"), (60, "1m"), (725, "12m"), (3600 + 240, "1h 4m"), (2 * 86_400 + 5 * 3600, "2d 5h")];
        for (seconds, shown) in cases {
            assert_eq!(short_duration(seconds), shown);
        }
    }

    #[test]
    fn old_logs_go_and_those_of_processes_kept_stay() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["p1", "p2"] {
            std::fs::write(dir.path().join(format!("{id}.log")), "out").unwrap();
        }
        let later = SystemTime::now() + KEEP + Duration::from_secs(60);
        assert_eq!(prune_logs(dir.path(), SystemTime::now(), &[]), 0);
        assert_eq!(prune_logs(dir.path(), later, &["p2".into()]), 1);
        assert!(!dir.path().join("p1.log").exists() && dir.path().join("p2.log").exists());
    }
}
