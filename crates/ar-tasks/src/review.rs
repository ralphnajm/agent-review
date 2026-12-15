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
//!
//! Whom it waits on is its [`Reviewer`]s. The first comes from where the
//! work came from, never from its author: the assignee of the ticket, so a
//! bot's worker's review waits on the bot; for a thread without a ticket,
//! whoever started the thread. Anyone but its author can add another, as on
//! a pull request; that only says whom it waits on and who hears of it:
//! anyone may still comment on it and answer it.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::model::{
    Actor, HOSTED, Party, ReviewRequest, ReviewState, TaskId, ThreadRef, Verdict, WaitingOn, number, strip_key,
};
use crate::remote::Remote;

/// A review's id: `CR-3` (code review) as people and agents see and write
/// it. The store keys it as [`Self::key`], `r3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReviewId(pub u64);

impl ReviewId {
    /// What comes before the number where it's shown: `CR-3`.
    pub const PREFIX: &str = "CR-";

    /// The id of the `n`th hosted review (a pull request), stored `q3`.
    pub fn hosted(n: u64) -> Self {
        Self(HOSTED | n)
    }

    /// Whether it's in the hosted namespace.
    pub fn is_hosted(self) -> bool {
        self.0 & HOSTED != 0
    }

    /// Its number within its namespace.
    pub fn number(self) -> u64 {
        self.0 & !HOSTED
    }

    /// How the store keys it, in rows, what other rows say of it and the
    /// ref that keeps what it shows: `r3`, or `q3` when hosted.
    pub fn key(self) -> String {
        format!("{}{}", if self.is_hosted() { 'q' } else { 'r' }, self.number())
    }
}

/// `CR-3`; a hosted id shows as its stored key. Callers holding the review
/// show [`CodeReview::key`] instead.
impl fmt::Display for ReviewId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_hosted() { f.write_str(&self.key()) } else { write!(f, "{}{}", Self::PREFIX, self.0) }
    }
}

/// Reads `CR-3` in any case, and `r3`, as reviews were named before keys.
impl FromStr for ReviewId {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if let Some(n) = text.strip_prefix(['q', 'Q']).and_then(number) {
            return Ok(Self::hosted(n));
        }
        strip_key(text, Self::PREFIX)
            .or_else(|| text.strip_prefix(['r', 'R']))
            .and_then(number)
            .map(Self)
            .ok_or_else(|| format!("{text} isn't a review id, such as CR-3"))
    }
}

impl Serialize for ReviewId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.key())
    }
}

impl<'de> Deserialize<'de> for ReviewId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// What names a review: its id (`CR-3`), or the task id it had when reviews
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
            // A name from before reviews had their own, as it was written.
            Self::Task(id) => f.write_str(&id.key()),
        }
    }
}

impl FromStr for ReviewRef {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let trimmed = text.trim();
        if let Some(digits) = trimmed.strip_prefix(['t', 'T']) {
            return number(digits)
                .map(|n| Self::Task(TaskId(n)))
                .ok_or_else(|| format!("{trimmed} isn't a review id, such as CR-3"));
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
    /// A hosted review without a ticket.
    Unlinked,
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

/// The rolled-up status of the checks on a hosted review's head.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewChecks {
    #[default]
    None,
    Passing,
    Failing,
    Running,
}

/// Details the host supplies for a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedReview {
    pub number: u64,
    pub draft: bool,
    pub checks: ReviewChecks,
    /// Whether this open review belongs to the connection's chosen scope.
    pub in_scope: bool,
}

/// A code review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReview {
    pub id: ReviewId,
    /// What it reviews, in a few words.
    pub title: String,
    #[serde(default)]
    pub repo: Option<PathBuf>,
    pub on: ReviewOn,
    /// Whom it waits on: the one its work is for first, then those added.
    #[serde(default)]
    pub reviewers: Vec<Reviewer>,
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
    /// Where it lives when it's a pull request on a host; none for a local review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<Remote>,
}

impl CodeReview {
    /// What shows as its key: its key on its host (`agent-review#123`), else `CR-9`.
    pub fn key(&self) -> String {
        match &self.remote {
            // Created here and not yet on its host: no key to show until the host answers.
            Some(remote) => remote.key.clone().unwrap_or_else(|| remote.host.label().to_owned()),
            None => self.id.to_string(),
        }
    }

    /// The ticket it reviews the work of, if it's on one.
    pub fn ticket(&self) -> Option<TaskId> {
        match &self.on {
            ReviewOn::Ticket { ticket } => Some(*ticket),
            ReviewOn::Thread { .. } | ReviewOn::Unlinked => None,
        }
    }

    /// Whether it's a pull request on GitHub.
    pub fn on_github(&self) -> bool {
        self.remote.as_ref().is_some_and(|remote| remote.host == crate::remote::Host::Github)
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

    /// The host can mark an open review as a draft while its author works on it.
    pub fn state_label(&self) -> String {
        if self.is_open() && self.request.hosted.as_ref().is_some_and(|pr| pr.draft) {
            "Draft".to_owned()
        } else {
            self.state().label()
        }
    }

    /// Whether it's open and waits on its reviewer.
    pub fn awaits_reviewer(&self) -> bool {
        self.state() == ReviewState::WaitingOnReviewer
    }

    /// Whether it waits on the operator: open, the reviewers' turn, and
    /// they're one.
    pub fn awaits_operator(&self) -> bool {
        self.awaits(&Party::operator())
    }

    /// Whether it waits on `party`: open, the reviewers' turn, and they're one.
    pub fn awaits(&self, party: &Party) -> bool {
        if self.request.hosted.is_some() && self.is_open() && self.request.waiting_on == WaitingOn::Author {
            return !self.request.hosted.as_ref().is_some_and(|pr| pr.draft)
                && self.created_by.party().as_ref() == Some(party);
        }
        self.awaits_reviewer() && self.has_reviewer(party)
    }

    /// Whether `party` is one of its reviewers.
    pub fn has_reviewer(&self, party: &Party) -> bool {
        self.reviewers.iter().any(|reviewer| reviewer.party == *party)
    }

    /// Its reviewer `party`, if they're one.
    pub fn reviewer(&self, party: &Party) -> Option<&Reviewer> {
        self.reviewers.iter().find(|reviewer| reviewer.party == *party)
    }

    /// Its reviewers who act in the app, as actors (people from elsewhere don't).
    pub fn reviewer_actors(&self) -> Vec<Actor> {
        self.reviewers.iter().filter_map(|reviewer| reviewer.party.actor()).collect()
    }

    /// Whether `actor` is its author: who asked for it, or the agent of the
    /// thread that asked for it or works on its ticket (`working`).
    pub fn is_author(&self, actor: &Actor, working: Option<&ThreadRef>) -> bool {
        if *actor == self.created_by {
            return true;
        }
        let Actor::Agent { thread } = actor else { return false };
        let on = match &self.on {
            ReviewOn::Thread { thread } => Some(thread),
            ReviewOn::Ticket { .. } | ReviewOn::Unlinked => None,
        };
        [self.requester.as_ref(), on, working].into_iter().flatten().any(|author| author == thread)
    }
}

/// Someone a review waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviewer {
    pub party: Party,
    /// Who added them; none for the one the work is for, who it waited on from the start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_by: Option<Actor>,
    /// What whoever added them said to them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Reviewer {
    /// The one the work is for, whom a review waits on from the start.
    pub fn first(party: Party) -> Self {
        Self { party, added_by: None, note: None }
    }
}

/// A review, as an agent (or the app on its behalf) asks for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewReview {
    pub title: String,
    pub repo: Option<PathBuf>,
    /// The ticket whose work it reviews; none for the asking thread's own
    /// ticket, or, when it works on none, for the thread itself.
    pub ticket: Option<TaskId>,
    /// The thread that asks for it.
    pub thread: Option<ThreadRef>,
    /// What the git connector pins for it once it's recorded: the committed
    /// work of the branch checked out in a folder. None for a review that
    /// keeps the snapshot it comes with (in `request`), or shows none.
    pub pin: Option<crate::review_git::PinAsk>,
    /// What it shows: summary, items, choices and the snapshot of the work.
    pub request: ReviewRequest,
    /// The comparison recorded for this request, supplied by the app.
    pub version: Option<crate::model::ReviewVersion>,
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
    /// Something was said on its conversation: the last comment in its timeline.
    Commented,
    /// `party` was asked to review it too.
    ReviewerAdded {
        party: Party,
        note: Option<String>,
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
    fn ids_show_as_keys_read_old_forms_too_and_old_task_ids_still_name_a_review() {
        assert_eq!(ReviewId(3).to_string(), "CR-3");
        assert_eq!(ReviewId(3).key(), "r3");
        assert_eq!("CR-3".parse::<ReviewId>(), Ok(ReviewId(3)));
        assert_eq!(" cr-12 ".parse::<ReviewId>(), Ok(ReviewId(12)));
        assert_eq!("r3".parse::<ReviewId>(), Ok(ReviewId(3)));
        assert_eq!(" R12 ".parse::<ReviewId>(), Ok(ReviewId(12)));
        for wrong in ["t3", "3", "AH-3", "CR-", "CR-x", "WW-9512"] {
            assert!(wrong.parse::<ReviewId>().is_err(), "{wrong}");
        }
        assert_eq!(serde_json::to_string(&ReviewId(3)).unwrap(), "\"r3\"");
        assert_eq!(serde_json::from_str::<ReviewId>("\"r3\"").unwrap(), ReviewId(3));
        assert_eq!("CR-3".parse::<ReviewRef>(), Ok(ReviewRef::Id(ReviewId(3))));
        assert_eq!("r3".parse::<ReviewRef>(), Ok(ReviewRef::Id(ReviewId(3))));
        assert_eq!("t71".parse::<ReviewRef>(), Ok(ReviewRef::Task(TaskId(71))));
        assert_eq!(ReviewRef::Id(ReviewId(3)).to_string(), "CR-3");
        assert_eq!(ReviewRef::Task(TaskId(71)).to_string(), "t71");
        for wrong in ["x1", "t", "tx", "AH-71"] {
            assert!(wrong.parse::<ReviewRef>().is_err(), "{wrong}");
        }
    }
}
