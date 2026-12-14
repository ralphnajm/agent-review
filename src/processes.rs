//! The processes agents and bots start through the app, carried out: the
//! `processes` connector on the sync engine starts and stops them
//! (`ar_pty::run`) as the actions written first ask (`ar_store::processes`),
//! and records what each did; the app stops them all as it quits, and at its
//! start marks those a run that ended without quitting left, and forgets
//! the processes and logs older than a week.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ar_data::sync::{Connector, ConnectorStatus, Context, Outcome, Schedule, SyncError};
use ar_data::{Action, Actor, Effect, Hub};
use ar_store::automations;
use ar_store::processes::{self, CONNECTOR, GRACE, Process, ProcessAction, Status};

use crate::clock::now;

/// How long processes have to end as the app quits before they're killed.
const QUIT_GRACE: Duration = Duration::from_secs(3);

/// The processes, as the sync engine's connector: it carries out the starts
/// and stops queued for it, and records what happens to each process as it
/// happens, from the threads that follow it.
pub struct ProcessConnector {
    hub: Arc<Hub>,
}

impl ProcessConnector {
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }

    fn start(&self, process: &Process, ctx: &Context<'_>) -> Result<(), SyncError> {
        let (id, run) = (process.id.clone(), process.run);
        let mut env = process.env.clone();
        if let Some(script) = &process.script {
            // A bot's script: the file must really be in its scripts/, and it gets the bot's key (here,
            // as it starts, so no key is ever stored).
            let ready = automations::resolve_script(&process.folder, &script.script).and_then(|_| {
                crate::bot_keys::script_env(&script.bot).ok_or_else(|| "The bot has no key (any more)".to_owned())
            });
            match ready {
                Ok(more) => env.extend(more),
                Err(message) => {
                    tracing::warn!(process = id, "Couldn't start a script: {message}");
                    ctx.apply(&ProcessAction::Failed { id, run, message })?;
                    return Ok(());
                }
            }
        }
        let log = processes::log_file(&process.id);
        let spec = ar_pty::Spec {
            id: process.id.clone(),
            run: process.run,
            command: process.command.clone(),
            folder: process.folder.clone(),
            env,
            log: log.clone(),
        };
        let (hub, sink_id) = (self.hub.clone(), id.clone());
        let started = ar_pty::run::start(spec, move |event| {
            let id = sink_id.clone();
            let action = match event {
                ar_pty::Event::Url(url) => ProcessAction::Url { id, run, url },
                ar_pty::Event::Exited { code, signal } => {
                    tracing::info!(process = id, code, signal, "A process ended");
                    // The last lines it wrote, for a script's run to show.
                    let tail = ar_pty::log::tail(&log, SCRIPT_TAIL).map_or_default(|read| read.lines);
                    ProcessAction::Exited { id, run, code, signal, tail }
                }
            };
            record(&hub, &action);
        });
        match started {
            Ok(pid) => {
                tracing::info!(process = process.id, pid, command = process.command, "Started a process");
                ctx.apply(&ProcessAction::Started { id: process.id.clone(), run, pid })?;
                if let Some(script) = &process.script {
                    time_out(
                        self.hub.clone(),
                        process.id.clone(),
                        run,
                        Duration::from_secs(u64::from(script.timeout_minutes) * 60),
                    );
                }
            }
            Err(err) => {
                tracing::warn!(process = process.id, "Couldn't start a process: {err:#}");
                ctx.apply(&ProcessAction::Failed { id: id.clone(), run, message: format!("{err:#}") })?;
            }
        }
        Ok(())
    }
}

/// How many of its last lines a script's run keeps (it shows the last few).
const SCRIPT_TAIL: usize = 8;

/// Says a script's run is over its time once `limit` has passed while it still runs: on a thread of
/// its own, which ends as the run does. Only that run: one that ended early, or was started again
/// since, is left alone.
fn time_out(hub: Arc<Hub>, id: String, run: u32, limit: Duration) {
    let watching = std::thread::Builder::new().name(format!("process-{id}-timeout")).spawn(move || {
        let deadline = std::time::Instant::now() + limit;
        while ar_pty::run::running(&id) == Some(run) {
            if std::time::Instant::now() >= deadline {
                tracing::warn!(process = id, "A script ran past its timeout");
                record(&hub, &ProcessAction::TimedOut { id, run });
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    if let Err(err) = watching {
        tracing::error!("Couldn't watch a script's time: {err}");
    }
}

/// Records `action` as the connector, from a process's own threads.
fn record(hub: &Hub, action: &ProcessAction) {
    if let Err(err) = hub.apply(&Actor::Connector { name: CONNECTOR.into() }, action) {
        tracing::error!("Could not record {}: {err}", action.name());
    }
}

/// What a start or stop effect names.
#[derive(serde::Deserialize)]
struct Asked {
    id: String,
    run: u32,
}

impl Connector for ProcessConnector {
    fn name(&self) -> &str {
        CONNECTOR
    }

    /// It only carries out what's queued for it.
    fn schedule(&self) -> Schedule {
        Schedule::default()
    }

    /// The processes are the app's own: always there.
    fn status(&self) -> ConnectorStatus {
        ConnectorStatus::Synced { at: 0 }
    }

    fn pull(&self, _ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError> {
        Ok(Vec::new())
    }

    /// Starts or stops a process, if it's still asked: a start only while
    /// that run of it is starting, a stop only of the run that runs.
    fn push(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError> {
        let asked: Asked = serde_json::from_value(effect.payload.clone())
            .map_err(|err| SyncError::Failed(format!("Unreadable process request: {err}")))?;
        let process = ctx.read(|read| processes::get(read, &asked.id))?.filter(|process| process.run == asked.run);
        let Some(process) = process else { return Ok(Outcome::Done) };
        match effect.kind.as_str() {
            processes::START => {
                if process.status == Status::Starting && ar_pty::run::running(&process.id).is_none() {
                    self.start(&process, ctx)?;
                }
            }
            processes::STOP => {
                if ar_pty::run::running(&process.id) == Some(process.run) {
                    ar_pty::run::stop(&process.id, GRACE);
                } else if process.status.is_live() {
                    // Not running here (the app started again since): it ended already.
                    let exited = ProcessAction::Exited {
                        id: process.id,
                        run: process.run,
                        code: None,
                        signal: None,
                        tail: Vec::new(),
                    };
                    ctx.apply(&exited)?;
                }
            }
            other => return Ok(Outcome::Rejected { message: format!("The processes connector doesn't do {other}") }),
        }
        Ok(Outcome::Done)
    }
}

/// As the app starts: what a run that ended without quitting left running is
/// stopped by that, and the processes ended over a week ago go, with the
/// logs not written to for a week.
pub fn recover(hub: &Hub) {
    if let Err(err) = hub.apply(&Actor::App, &ProcessAction::AppQuit) {
        tracing::error!("Could not mark the processes an earlier run left: {err}");
    }
    let week = i64::try_from(processes::KEEP.as_secs()).unwrap_or(i64::MAX);
    if let Err(err) = hub.apply(&Actor::App, &ProcessAction::Prune { before: now() - week }) {
        tracing::error!("Could not forget the old processes: {err}");
    }
    let kept: Vec<String> =
        hub.read(processes::all).unwrap_or_default().into_iter().map(|process| process.id).collect();
    let removed = processes::prune_logs(&processes::logs_dir(), SystemTime::now(), &kept);
    if removed > 0 {
        tracing::info!(removed, "Removed processes' logs older than a week");
    }
}

/// As the app quits: every process is stopped, recorded as stopped by the
/// quit first, and the user is told how many.
pub fn quit(hub: &Hub) {
    let running = ar_pty::run::count();
    if let Err(err) = hub.apply(&Actor::App, &ProcessAction::AppQuit) {
        tracing::error!("Could not record the processes stopped as the app quits: {err}");
    }
    if running == 0 {
        return;
    }
    let processes = if running == 1 { "process" } else { "processes" };
    tracing::info!("Stopping {running} {processes} as Agent Hub quits");
    tell(format!("Stopped {running} {processes}"));
    ar_pty::run::stop_all(QUIT_GRACE);
}

/// Says `title` in a desktop notification, without holding up the quit
/// for long.
fn tell(title: String) {
    let (sent, shown) = std::sync::mpsc::channel();
    let telling = std::thread::Builder::new().name("quit-notification".into()).spawn(move || {
        let body = "Agent Hub quit: restart them from their threads' Processes.";
        if let Err(err) = notify_rust::Notification::new().appname("Agent Hub").summary(&title).body(body).show() {
            tracing::debug!("Couldn't say how many processes were stopped: {err}");
        }
        let _ = sent.send(());
    });
    if telling.is_ok() {
        let _ = shown.recv_timeout(Duration::from_secs(1));
    }
}
