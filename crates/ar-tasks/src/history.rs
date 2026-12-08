//! What happened to a task, entry by entry: its history, comments included.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{Actor, Party, Status, TaskId, ThreadRef, Verdict};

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
    Comment {
        text: String,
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
    /// A review was answered.
    Answered {
        verdict: Verdict,
    },
    /// A review was asked for again, after its author changed the work.
    ReviewUpdated,
    /// Something was said in thread `thread` of a review; `new` when that started it.
    ThreadComment {
        thread: u64,
        #[serde(default)]
        new: bool,
    },
    /// A review's thread was resolved, or opened again.
    ThreadResolved {
        thread: u64,
        resolved: bool,
    },
    /// A review's work was merged into its base branch as `commit`.
    ReviewMerged {
        commit: String,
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
}

/// The fields a [`Change::Set`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Title,
    Purpose,
    Project,
    Assignee,
    Agent,
    Priority,
    Parent,
    BlockedBy,
    /// Who the finished work went to, before it went to the assignee: only in older history.
    Review,
    /// Whether it started by itself once its blockers were done, which tasks
    /// no longer do: only in older history.
    StartWhenUnblocked,
    Outcome,
    BlockedReason,
    /// The kind of work it is ([`ar_routing::WorkKind`]).
    WorkKind,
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
    /// A review of it was answered.
    Reviewed { review: TaskId },
    /// Work on it was completed.
    Completed,
    /// Its agent asked for this review of its work.
    ReviewRequested { review: TaskId },
    /// A follow-up review replaced it before it was answered.
    FollowedUp { by: TaskId },
}
