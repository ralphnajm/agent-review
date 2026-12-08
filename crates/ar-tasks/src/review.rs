//! A code review, as a pull request: an entity of its own with its own ids
//! (`r3`), never a task. It's attached to the ticket whose work it reviews,
//! or, when there's no ticket, to the thread that asked for it (an agent
//! asking for a look in a plain chat). A ticket has one open review at a
//! time, and the review drives it ([`crate::tasks`]): asking for it moves
//! the ticket into review, requesting changes back into development, and
//! its work landing on the base branch finishes it.
//!
//! What it shows and what was said on it is its [`ReviewRequest`]; reviews
//! from when they were tasks keep their task ids as aliases, which still
//! name them ([`ReviewRef`]).

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::model::{Actor, Party, ReviewRequest, ReviewState, TaskId, ThreadRef, Verdict, WaitingOn};

/// A review's id, `r3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReviewId(pub u64);

impl fmt::Display for ReviewId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "r{}", self.0)
    }
}

impl FromStr for ReviewId {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let digits = text.strip_prefix('r').or_else(|| text.strip_prefix('R'));
        digits
            .and_then(|digits| digits.parse().ok())
            .map(Self)
            .ok_or_else(|| format!("{text} isn't a review id, such as r3"))
    }
}

impl Serialize for ReviewId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ReviewId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// What names a review: its id (`r3`), or the task id it had when reviews
/// were tasks (`t71`), which still names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewRef {
    Id(ReviewId),
    Task(TaskId),
}

impl fmt::Display for ReviewRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => id.fmt(f),
            Self::Task(id) => id.fmt(f),
        }
    }
}

impl FromStr for ReviewRef {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let trimmed = text.trim();
        if trimmed.starts_with(['t', 'T']) {
            return trimmed.parse().map(Self::Task).map_err(|_| format!("{trimmed} isn't a review id, such as r3"));
        }
        trimmed.parse().map(Self::Id)
    }
}

impl From<ReviewId> for ReviewRef {
    fn from(id: ReviewId) -> Self {
        Self::Id(id)
    }
}

/// What a review is attached to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReviewOn {
    /// The ticket whose work it reviews.
    Ticket { ticket: TaskId },
    /// The thread that asked for it, which works on no ticket.
    Thread { thread: ThreadRef },
}

/// Where a review stands in its life: open, or ended (answered or merged),
/// or cancelled with its ticket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStatus {
    #[default]
    Open,
    Closed,
    Cancelled,
}

/// A code review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReview {
    pub id: ReviewId,
    /// What it reviews, in a few words.
    pub title: String,
    #[serde(default)]
    pub project: Option<PathBuf>,
    pub on: ReviewOn,
    /// Who answers it: the operator, or a bot.
    #[serde(default = "Party::operator")]
    pub reviewer: Party,
    /// The thread whose agent asked for it, which hears its answer; none
    /// when it was asked for outside a thread (then the ticket's thread does).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<ThreadRef>,
    pub created_by: Actor,
    #[serde(default)]
    pub status: ReviewStatus,
    /// What it shows, the conversation on it and how it ended.
    #[serde(default)]
    pub request: ReviewRequest,
    /// When it was asked for and last changed, in Unix seconds.
    pub created: i64,
    pub updated: i64,
}

impl CodeReview {
    /// The ticket it reviews the work of, if it's on one.
    pub fn ticket(&self) -> Option<TaskId> {
        match &self.on {
            ReviewOn::Ticket { ticket } => Some(*ticket),
            ReviewOn::Thread { .. } => None,
        }
    }

    /// Whether it still takes comments and an answer.
    pub fn is_open(&self) -> bool {
        self.status == ReviewStatus::Open
    }

    /// Whether `name` names it: its id, or the task id it had.
    pub fn is_named(&self, name: ReviewRef) -> bool {
        match name {
            ReviewRef::Id(id) => id == self.id,
            ReviewRef::Task(id) => self.request.aliases.contains(&id),
        }
    }

    /// Where it stands.
    pub fn state(&self) -> ReviewState {
        let verdict = self.request.answer.as_ref().map(|answer| &answer.verdict);
        match (self.status, verdict) {
            (ReviewStatus::Cancelled, _) => ReviewState::Cancelled,
            (ReviewStatus::Closed, Some(Verdict::Approved)) => ReviewState::Approved,
            (ReviewStatus::Closed, Some(Verdict::Merge)) => ReviewState::Merged,
            (ReviewStatus::Closed, Some(Verdict::Chose(choice))) => ReviewState::Chose(choice.clone()),
            (ReviewStatus::Closed, _) => ReviewState::Closed,
            (ReviewStatus::Open, _) if self.request.waiting_on == WaitingOn::Author => ReviewState::ChangesRequested,
            (ReviewStatus::Open, _) => ReviewState::WaitingOnReviewer,
        }
    }

    /// Whether it's open and waits on its reviewer.
    pub fn awaits_reviewer(&self) -> bool {
        self.state() == ReviewState::WaitingOnReviewer
    }

    /// Whether it waits on the operator: open, their turn, theirs to answer.
    pub fn awaits_operator(&self) -> bool {
        self.awaits_reviewer() && self.reviewer.is_operator()
    }

    /// Who answers it, as an actor.
    pub fn reviewer_actor(&self) -> Actor {
        self.reviewer.actor().unwrap_or(Actor::Operator)
    }
}

/// A review, as an agent (or the app on its behalf) asks for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewReview {
    pub title: String,
    pub project: Option<PathBuf>,
    /// The ticket whose work it reviews; none for the asking thread's own
    /// ticket, or, when it works on none, for the thread itself.
    pub ticket: Option<TaskId>,
    /// The thread that asks for it.
    pub thread: Option<ThreadRef>,
    /// Who to ask: the operator when none is named for a new review; an
    /// update names one to change it.
    pub reviewer: Option<Party>,
    /// What it shows: summary, items, choices and the snapshot of the work.
    pub request: ReviewRequest,
}

/// What happened to a review in an op, for what follows on threads (what's
/// kept is its timeline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewNews {
    Opened,
    /// Its author asked again after changing the work.
    Updated,
    Answered {
        verdict: Verdict,
    },
    /// Something was said in thread `thread`; `new` when that started it.
    Said {
        thread: u64,
        new: bool,
    },
    Resolved {
        thread: u64,
        resolved: bool,
    },
    Merged {
        commit: String,
    },
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_read_as_r_and_a_number_and_old_task_ids_still_name_a_review() {
        assert_eq!(ReviewId(3).to_string(), "r3");
        assert_eq!("r3".parse::<ReviewId>(), Ok(ReviewId(3)));
        assert_eq!(" R12 ".parse::<ReviewId>(), Ok(ReviewId(12)));
        assert!("t3".parse::<ReviewId>().is_err());
        assert!("3".parse::<ReviewId>().is_err());
        assert_eq!(serde_json::to_string(&ReviewId(3)).unwrap(), "\"r3\"");
        assert_eq!("r3".parse::<ReviewRef>(), Ok(ReviewRef::Id(ReviewId(3))));
        assert_eq!("t71".parse::<ReviewRef>(), Ok(ReviewRef::Task(TaskId(71))));
        assert_eq!(ReviewRef::Task(TaskId(71)).to_string(), "t71");
        assert!("x1".parse::<ReviewRef>().is_err());
    }
}
