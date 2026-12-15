//! What happened to a task, entry by entry: its history, comments included.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{Actor, Party, Status, TaskId, ThreadRef};
use crate::review::ReviewId;

/// One change to a task: when, by whom, and what.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Unix seconds.
    pub at: i64,
    pub actor: Actor,
    pub change: Change,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Change {
    Created,
    Deleted,
    Restored,
    /// A field changed; values as JSON, so the history reads without the task.
    Set {
        field: Field,
        #[serde(default)]
        from: Value,
        #[serde(default)]
        to: Value,
    },
    Status {
        from: Status,
        to: Status,
        /// Why it moved, when it moved because of something else.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<Cause>,
    },
    /// An older entry recording a move into the former Blocked column.
    LegacyBlocked {
        from: Status,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<Cause>,
    },
    Comment {
        text: String,
        /// Its identity on the ticket's host, once it's there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<crate::remote::RemoteId>,
        /// A bot's or agent's comment posted to the host as the operator, because
        /// the operator asked for it. Others by them stay local.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        for_operator: bool,
    },
    /// Someone started or stopped watching it: `party`, or (when none) whoever did it.
    Watching {
        watch: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        party: Option<Party>,
    },
    Linked {
        thread: ThreadRef,
        executing: bool,
    },
    Unlinked {
        thread: ThreadRef,
    },
    /// Work on it started in `thread`.
    Started {
        thread: ThreadRef,
    },
    /// A file was added on its own, not in a comment (by its id, and its name).
    FileAdded {
        file: String,
        name: String,
    },
    FileRemoved {
        file: String,
        name: String,
    },
    /// The thread working on it went on with another agent or model, which
    /// became the task's: `with` as shown ("Claude Opus 5.5"), and why.
    Continued {
        with: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Something happened to version `version` of its Plan ([`crate::plan`]).
    Plan {
        version: u32,
        event: PlanEvent,
    },
}

/// What happened to a version of a task's Plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlanEvent {
    /// Written for its assignee to approve.
    Proposed,
    /// Written by its assignee or the operator, so approved as written.
    Written,
    Approved,
    /// Sent back, with what to change.
    Rejected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

/// The fields a [`Change::Set`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Title,
    Purpose,
    /// The repo folder it belongs to.
    Repo,
    /// The project it's part of, by id (`p3`).
    Project,
    Assignee,
    /// The local party a hosted ticket is handed to: a bot, kept here only.
    Delegate,
    Agent,
    /// The agent and model that plan it.
    Planner,
    Priority,
    Parent,
    BlockedBy,
    Documents,
    /// Who the finished work went to, before it went to the assignee: only in older history.
    Review,
    /// Whether it started by itself once its blockers were done, which tasks
    /// no longer do: only in older history.
    StartWhenUnblocked,
    Outcome,
    /// The reason recorded in the former Blocked column, only in older history.
    BlockedReason,
    /// The former automatic agent choice, only in older history.
    AnyAgent,
    /// Whether it runs its agent's strongest model.
    Strongest,
}

/// Why a status moved by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Cause {
    /// A task it waited on was still open. Blockers no longer move tasks:
    /// only in older history, as is `Unblocked`.
    BlockedBy { task: TaskId },
    /// The last task it waited on was done.
    Unblocked { by: TaskId },
    /// All its subtasks are closed.
    SubtasksClosed,
    /// Its parent was cancelled.
    ParentCancelled { parent: TaskId },
    /// Its review was answered, or its work merged.
    Reviewed { review: ReviewId },
    /// Work on it was completed.
    Completed,
    /// Its agent asked for this review of its work.
    ReviewRequested { review: ReviewId },
    /// Blocked by a comment asking these parties to respond.
    WaitingOn { parties: Vec<Party> },
    /// `party`, whom it waited on, commented: back to where it was. Only in
    /// older history: an answer now leaves it blocked for its owner to move on.
    Responded { party: Party },
}
