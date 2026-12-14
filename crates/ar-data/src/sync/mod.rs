//! Background sync over the Hub's action log and durable outbox.

mod engine;
mod field;
mod store;

use std::hash::{BuildHasher as _, RandomState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Action, Effect, Error, Hub, Reader};

pub use engine::Engine;
pub use field::{FieldEdit, OverrideNote, RemoteField};
pub use store::Unsent;

/// An integration runs on its own worker. Remote writes must be idempotent by
/// effect ID. Pull actions must be replayable if the app stops before saving
/// their cursor. Connectors must use bounded I/O and check for shutdown in long
/// operations so the engine can join their workers.
pub trait Connector: Send + 'static {
    fn name(&self) -> &str;
    fn pull(&self, ctx: &mut Context<'_>) -> Result<Vec<Box<dyn Action>>, SyncError>;
    fn push(&self, effect: &Effect, ctx: &Context<'_>) -> Result<Outcome, SyncError>;
    fn schedule(&self) -> Schedule;
    /// The deadline for the next scheduled pull, for a connector whose
    /// pulls follow its data (such as a limit's reset) rather than a fixed
    /// interval; `None` keeps [`Schedule::interval`]. Asked at the start,
    /// after each pull and after each batch of commits, so keep it to local
    /// reads. Keep the same deadline while its underlying data is unchanged.
    /// Triggers and retries after failures still apply.
    fn next_pull(&self, ctx: &Context<'_>) -> Option<Instant> {
        let _ = ctx;
        None
    }
    /// A fast availability check. Report `Offline` or `NeedsSignIn` to pause
    /// network work. The runtime persists these and tracks operation results.
    fn status(&self) -> ConnectorStatus;
}

/// Input to one connector call. A cursor can be advanced by a pull and is
/// persisted only after all of that pull's actions succeed.
pub struct Context<'a> {
    hub: &'a Hub,
    actor: &'a crate::Actor,
    stopping: &'a AtomicBool,
    cursor: Option<Value>,
}

impl Context<'_> {
    pub fn cursor(&self) -> Option<&Value> {
        self.cursor.as_ref()
    }

    pub fn set_cursor(&mut self, cursor: Option<Value>) {
        self.cursor = cursor;
    }

    pub fn read<T>(&self, read: impl FnOnce(&Reader<'_>) -> Result<T, Error>) -> Result<T, Error> {
        self.hub.read(read)
    }

    /// Applies `action` as the connector, such as to record what a push did
    /// (its result, for the views); a pull returns its actions instead.
    pub fn apply(&self, action: &dyn Action) -> Result<crate::Applied, Error> {
        self.hub.apply(self.actor, action)
    }

    /// Commits a local push result and acknowledges the outbox effect in one transaction.
    pub fn apply_effect(&self, effect: &Effect, action: &dyn Action) -> Result<(), Error> {
        self.apply(&store::OutboxAction::Apply { effect, action }).map(|_| ())
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ConnectorStatus {
    Synced {
        /// Unix seconds.
        at: i64,
    },
    Syncing,
    Offline,
    Error {
        message: String,
    },
    NeedsSignIn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorState {
    pub name: String,
    pub status: ConnectorStatus,
    pub cursor: Option<Value>,
    /// Unix seconds.
    pub last_synced_at: Option<i64>,
    pub last_error: Option<String>,
}

impl ConnectorState {
    /// Kind published in Hub changes when this state changes.
    pub const KIND: &str = "connector_state";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    Offline,
    NeedsSignIn,
    Failed(String),
    /// A remote failure with a server-specified minimum delay.
    RetryAfter {
        delay: Duration,
        message: String,
    },
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline => f.write_str("Offline"),
            Self::NeedsSignIn => f.write_str("Needs sign-in"),
            Self::Failed(message) | Self::RetryAfter { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<Error> for SyncError {
    fn from(error: Error) -> Self {
        Self::Failed(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    AlreadyApplied,
    /// The service asked for a minimum delay before retrying.
    RetryAfter {
        delay: Duration,
        message: String,
    },
    /// A permanent failure, such as a remote validation error.
    Rejected {
        message: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Schedule {
    /// An interval starts with an immediate pull. `None` enables triggered
    /// pulls only.
    pub interval: Option<Duration>,
    pub triggers: Vec<Trigger>,
    pub backoff: Backoff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Action(&'static str),
    Change(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub initial: Duration,
    pub max_delay: Duration,
    /// Total failed attempts allowed for a push, including the first attempt.
    pub max_attempts: u32,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { initial: Duration::from_secs(2), max_delay: Duration::from_secs(300), max_attempts: 6 }
    }
}

impl Backoff {
    fn delay(self, attempt: u32) -> Duration {
        let factor = 1 << attempt.saturating_sub(1).min(31);
        let base = self.initial.max(Duration::from_millis(1)).saturating_mul(factor);
        let max = self.max_delay.max(Duration::from_millis(1));
        // Add up to 25% jitter, leaving room below the cap even after many retries.
        let base = base.min(max.saturating_sub(max / 5));
        let sample = u32::try_from(RandomState::new().hash_one(attempt) % 251).unwrap_or_default();
        base.saturating_add(base.saturating_mul(sample) / 1000).min(max)
    }
}

#[cfg(test)]
mod tests;
