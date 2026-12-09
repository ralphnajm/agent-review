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
        let spec = ar_pty::Spec {
            id: process.id.clone(),
            run: process.run,
            command: process.command.clone(),
            folder: process.folder.clone(),
            env: process.env.clone(),
            log: processes::log_file(&process.id),
        };
        let (hub, id, run) = (self.hub.clone(), process.id.clone(), process.run);
        let started = ar_pty::run::start(spec, move |event| {
            let action = match event {
                ar_pty::Event::Url(url) => ProcessAction::Url { id: id.clone(), run, url },
                ar_pty::Event::Exited { code, signal } => {
                    tracing::info!(process = id, code, signal, "A process ended");
                    ProcessAction::Exited { id: id.clone(), run, code, signal }
                }
            };
            record(&hub, &action);
        });
        match started {
            Ok(pid) => {
                tracing::info!(process = process.id, pid, command = process.command, "Started a process");
                ctx.apply(&ProcessAction::Started { id: process.id.clone(), run, pid })?;
            }
            Err(err) => {
                tracing::warn!(process = process.id, "Couldn't start a process: {err:#}");
                ctx.apply(&ProcessAction::Failed { id: process.id.clone(), run, message: format!("{err:#}") })?;
            }
        }
        Ok(())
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
                    let exited = ProcessAction::Exited { id: process.id, run: process.run, code: None, signal: None };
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
