use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use async_channel::Receiver;

use crate::hub::now_ms;
use crate::{Actor, Changes, Error, Hub};

use super::store::{OutboxAction, Queued, SaveState};
use super::{Connector, ConnectorState, ConnectorStatus, Context, Outcome, Schedule, SyncError};

/// How often a worker with nothing due asks its connector whether it's
/// available; commits wake it at once.
const POLL: Duration = Duration::from_secs(1);
const OFFLINE_RECHECK: Duration = Duration::from_secs(1);

/// Owns the background workers for a Hub. Dropping it signals shutdown and
/// joins every worker before releasing the database's sync lock.
pub struct Engine {
    stopping: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
    _lease: SyncLock,
}

impl Engine {
    /// Starts one worker per connector. Connector names must be nonempty and
    /// unique. Only one engine may run against a database at a time.
    pub fn start(hub: &Arc<Hub>, connectors: Vec<Box<dyn Connector>>) -> io::Result<Self> {
        let mut names = BTreeSet::new();
        for connector in &connectors {
            let name = connector.name();
            if name.trim().is_empty() || !names.insert(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid or duplicate connector: {name}"),
                ));
            }
        }
        let mut engine =
            Self { stopping: Arc::new(AtomicBool::new(false)), workers: Vec::new(), _lease: SyncLock::acquire(hub)? };
        // Subscribe them all before any worker can publish its first pull;
        // each commit wakes its worker's thread, once it's there.
        let subscriptions: Vec<_> = connectors
            .into_iter()
            .map(|connector| {
                let thread = Arc::new(OnceLock::<thread::Thread>::new());
                let wake = Arc::clone(&thread);
                let changes = hub.subscribe_waking(Some(Box::new(move || {
                    if let Some(thread) = wake.get() {
                        thread.unpark();
                    }
                })));
                (connector, changes, thread)
            })
            .collect();
        for (connector, changes, thread) in subscriptions {
            let name = connector.name().to_owned();
            let hub = Arc::clone(hub);
            let stopping = Arc::clone(&engine.stopping);
            let worker = thread::Builder::new().name(format!("sync-{name}")).spawn(move || {
                let actor = Actor::Connector { name: name.clone() };
                if let Err(error) = Worker::run(&hub, &*connector, &stopping, &changes, &actor, &name) {
                    tracing::error!(connector = name, %error, "Sync worker stopped");
                }
            })?;
            // Commits sent before this are in its channel, which it reads before it waits.
            let _ = thread.set(worker.thread().clone());
            engine.workers.push(worker);
        }
        Ok(engine)
    }

    /// Signals shutdown and waits for every connector worker.
    pub fn shutdown(self) {
        drop(self);
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        for worker in &self.workers {
            worker.thread().unpark();
        }
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                tracing::error!("Sync worker panicked");
            }
        }
    }
}

enum SyncLock {
    Memory(Arc<Hub>),
    Disk { _file: File },
}

impl SyncLock {
    fn acquire(hub: &Arc<Hub>) -> io::Result<Self> {
        if let Some(path) = hub.path() {
            let mut lock_path = path.canonicalize()?.into_os_string();
            lock_path.push(".sync.lock");
            // Keep the sidecar inode so all instances always lock the same file.
            let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path)?;
            file.try_lock().map_err(io::Error::from)?;
            Ok(Self::Disk { _file: file })
        } else if hub.sync_active.swap(true, Ordering::AcqRel) {
            Err(io::Error::new(io::ErrorKind::WouldBlock, "sync engine already running"))
        } else {
            Ok(Self::Memory(Arc::clone(hub)))
        }
    }
}

impl Drop for SyncLock {
    fn drop(&mut self) {
        if let Self::Memory(hub) = self {
            hub.sync_active.store(false, Ordering::Release);
        }
    }
}

struct Worker<'a> {
    hub: &'a Hub,
    connector: &'a dyn Connector,
    stopping: &'a AtomicBool,
    actor: &'a Actor,
    schedule: Schedule,
    state: ConnectorState,
    next_pull: Option<Instant>,
    pull_retry: Option<Instant>,
    pull_failures: u32,
    triggered: bool,
    next_push: Option<i64>,
    network_recheck: Option<Instant>,
}

impl Worker<'_> {
    fn run(
        hub: &Hub,
        connector: &dyn Connector,
        stopping: &AtomicBool,
        changes: &Receiver<Changes>,
        actor: &Actor,
        name: &str,
    ) -> Result<(), Error> {
        let saved = hub.read(|read| read.connector_state(name))?;
        let schedule = connector.schedule();
        let mut worker = Worker {
            hub,
            connector,
            stopping,
            actor,
            next_pull: schedule.interval.map(|_| Instant::now()),
            schedule,
            state: saved.clone().unwrap_or_else(|| ConnectorState {
                name: name.to_owned(),
                status: connector.status(),
                cursor: None,
                last_synced_at: None,
                last_error: None,
            }),
            pull_retry: None,
            pull_failures: 0,
            triggered: false,
            next_push: Some(0),
            network_recheck: None,
        };
        worker.plan_pull(false);
        hub.apply(actor, &OutboxAction::Recover(name))?;
        if saved.is_none() {
            hub.apply(actor, &SaveState(&worker.state))?;
        }
        while !stopping.load(Ordering::Acquire) {
            if let Err(error) = worker.tick(changes) {
                tracing::warn!(connector = name, %error, "Could not update sync state");
                // A failed bookkeeping commit can leave an in-flight effect.
                thread::park_timeout(OFFLINE_RECHECK);
                if !stopping.load(Ordering::Acquire) {
                    hub.apply(actor, &OutboxAction::Recover(name))?;
                    worker.state = hub.read(|read| read.connector_state(name))?.unwrap_or(worker.state);
                    worker.next_push = Some(0);
                }
            }
        }
        Ok(())
    }

    fn tick(&mut self, changes: &Receiver<Changes>) -> Result<(), Error> {
        // Bound each drain so continuous commits can't starve network work or shutdown.
        let batch: Vec<_> = std::iter::from_fn(|| changes.try_recv().ok()).take(256).collect();
        if !batch.is_empty() {
            self.next_push = Some(0);
            // What changed may move the connector's next pull, such as a new reset time.
            self.plan_pull(false);
            if !self.triggered && !self.schedule.triggers.is_empty() {
                self.triggered = self.hub.read(|read| {
                    for commit in &batch {
                        if read.matches_trigger(commit, &self.schedule, self.actor)? {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })?;
            }
        }
        if self.network_recheck.is_some_and(|until| until <= Instant::now()) {
            self.network_recheck = None;
        }
        let availability = self.connector.status();
        if matches!(availability, ConnectorStatus::Offline | ConnectorStatus::NeedsSignIn) {
            self.set_status(availability)?;
        } else if self.network_recheck.is_none() {
            if matches!(
                self.state.status,
                ConnectorStatus::Offline | ConnectorStatus::NeedsSignIn | ConnectorStatus::Syncing
            ) {
                let idle = self.state.last_synced_at.map_or(availability, |at| ConnectorStatus::Synced { at });
                self.set_status(idle)?;
            }
            if self.pull_due() && !self.stopping.load(Ordering::Acquire) {
                self.pull()?;
            }
            if self.network_recheck.is_none() && !self.stopping.load(Ordering::Acquire) && self.push_due()? {
                return Ok(());
            }
        }
        // Wait for a commit (which unparks this thread), the next availability
        // check, or a due operation. Shutdown unparks this wait immediately.
        let mut wait = POLL;
        if let Some(until) = self.network_recheck {
            wait = wait.min(until.saturating_duration_since(Instant::now()));
        } else if !matches!(self.state.status, ConnectorStatus::Offline | ConnectorStatus::NeedsSignIn) {
            if let Some(until) = self.pull_retry.or(self.next_pull) {
                wait = wait.min(until.saturating_duration_since(Instant::now()));
            }
            if let Some(until) = self.next_push {
                wait = wait.min(Duration::from_millis(u64::try_from(until.saturating_sub(now_ms())).unwrap_or(0)));
            }
        }
        if changes.is_empty() {
            thread::park_timeout(wait);
        }
        Ok(())
    }

    /// Sets when the next scheduled pull is due: when the connector says, or
    /// else (after a pull) an interval later.
    fn plan_pull(&mut self, pulled: bool) {
        if let Some(deadline) = self.connector.next_pull(&self.context()) {
            self.next_pull = Some(deadline);
        } else if pulled {
            self.next_pull = self.schedule.interval.map(|interval| after(interval.max(Duration::from_millis(1))));
        }
    }

    fn pull_due(&self) -> bool {
        let now = Instant::now();
        self.pull_retry.map_or_else(|| self.triggered || self.next_pull.is_some_and(|at| at <= now), |at| at <= now)
    }

    fn context(&self) -> Context<'_> {
        Context { hub: self.hub, actor: self.actor, stopping: self.stopping, cursor: self.state.cursor.clone() }
    }

    fn pull(&mut self) -> Result<(), Error> {
        let previous = self.state.status.clone();
        self.set_status(ConnectorStatus::Syncing)?;
        let mut context = self.context();
        let result = self.connector.pull(&mut context).and_then(|actions| {
            for action in actions {
                if context.is_stopping() {
                    break;
                }
                self.hub.apply(self.actor, &*action)?;
            }
            Ok(context.cursor)
        });
        if self.stopping.load(Ordering::Acquire) {
            // An interrupted batch must replay from the original cursor.
            return self.set_status(previous);
        }
        match result {
            Ok(cursor) => {
                self.save(self.synced_state(cursor))?;
                self.triggered = false;
                self.pull_retry = None;
                self.pull_failures = 0;
                self.plan_pull(true);
            }
            Err(SyncError::RetryAfter { delay, message }) => {
                self.pull_retry = Some(after(delay.max(Duration::from_secs(1))));
                self.set_status(ConnectorStatus::Error { message })?;
            }
            Err(SyncError::Failed(message)) => {
                self.pull_failures = self.pull_failures.saturating_add(1);
                self.pull_retry = Some(after(self.schedule.backoff.delay(self.pull_failures)));
                self.set_status(ConnectorStatus::Error { message })?;
            }
            Err(error) => {
                let status = self.pause(error);
                self.set_status(status)?;
            }
        }
        Ok(())
    }

    /// Runs at most one effect so a full outbox cannot starve pulls.
    fn push_due(&mut self) -> Result<bool, Error> {
        if self.next_push.is_none_or(|at| at > now_ms()) {
            return Ok(false);
        }
        let head = self.hub.read(|read| read.outbox_head(&self.state.name))?;
        self.next_push = head.as_ref().map(|queued| queued.next_at);
        if let Some(queued) = head.filter(|queued| queued.next_at <= now_ms()) {
            self.push(&queued)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn push(&mut self, queued: &Queued) -> Result<(), Error> {
        let id = &queued.effect.id;
        let taken = Cell::new(false);
        self.hub.apply(self.actor, &OutboxAction::Take { id, taken: &taken })?;
        if !taken.get() {
            return Ok(());
        }
        self.set_status(ConnectorStatus::Syncing)?;
        let attempts = queued.attempts.saturating_add(1);
        let result = self.connector.push(&queued.effect, &self.context());
        match result {
            Ok(Outcome::Done | Outcome::AlreadyApplied) => {
                self.finish(id, "done", attempts, 0, self.synced_state(self.state.cursor.clone()))
            }
            Ok(Outcome::RetryAfter { delay, message }) | Err(SyncError::RetryAfter { delay, message }) => {
                self.retry(id, attempts, delay, message)
            }
            Ok(Outcome::Rejected { message }) => self.reject(id, attempts, message),
            Err(SyncError::Failed(message)) => self.retry(id, attempts, Duration::ZERO, message),
            Err(error) => {
                let status = self.pause(error);
                self.finish(id, "pending", queued.attempts, queued.next_at, self.state_with_status(status))
            }
        }
    }

    fn retry(&mut self, id: &str, attempts: u32, minimum_delay: Duration, message: String) -> Result<(), Error> {
        if attempts >= self.schedule.backoff.max_attempts {
            return self.reject(id, attempts, message);
        }
        let delay = self.schedule.backoff.delay(attempts).max(minimum_delay);
        let next_at = now_ms().saturating_add(i64::try_from(delay.as_millis()).unwrap_or(i64::MAX));
        self.finish(id, "pending", attempts, next_at, self.state_with_status(ConnectorStatus::Error { message }))
    }

    fn reject(&mut self, id: &str, attempts: u32, message: String) -> Result<(), Error> {
        self.finish(id, "failed", attempts, 0, self.state_with_status(ConnectorStatus::Error { message }))
    }

    fn finish(
        &mut self,
        id: &str,
        state: &'static str,
        attempts: u32,
        next_at: i64,
        connector: ConnectorState,
    ) -> Result<(), Error> {
        self.hub.apply(self.actor, &OutboxAction::Finish { id, state, attempts, next_at, connector: &connector })?;
        self.state = connector;
        self.next_push = Some(next_at);
        Ok(())
    }

    fn pause(&mut self, error: SyncError) -> ConnectorStatus {
        self.network_recheck = Some(after(OFFLINE_RECHECK));
        match error {
            SyncError::Offline => ConnectorStatus::Offline,
            SyncError::NeedsSignIn => ConnectorStatus::NeedsSignIn,
            SyncError::Failed(message) | SyncError::RetryAfter { message, .. } => ConnectorStatus::Error { message },
        }
    }

    fn synced_state(&self, cursor: Option<serde_json::Value>) -> ConnectorState {
        let at = now_ms() / 1000;
        ConnectorState {
            status: ConnectorStatus::Synced { at },
            cursor,
            last_synced_at: Some(at),
            last_error: None,
            ..self.state.clone()
        }
    }

    fn state_with_status(&self, status: ConnectorStatus) -> ConnectorState {
        let mut state = ConnectorState { status, ..self.state.clone() };
        if let ConnectorStatus::Error { message } = &state.status {
            state.last_error = Some(message.clone());
        }
        state
    }

    fn set_status(&mut self, status: ConnectorStatus) -> Result<(), Error> {
        self.save(self.state_with_status(status))
    }

    fn save(&mut self, state: ConnectorState) -> Result<(), Error> {
        if self.state != state {
            self.hub.apply(self.actor, &SaveState(&state))?;
            self.state = state;
        }
        Ok(())
    }
}

fn after(delay: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(delay).unwrap_or_else(|| now + Duration::from_secs(u64::from(u32::MAX)))
}
