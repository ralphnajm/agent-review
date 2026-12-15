//! A review's work as git has it, in the data layer: the git connector
//! (`ar_store::git_data::CONNECTOR`, on the sync engine) is the only one that
//! reads git for reviews, and the views (the review screen, its ticket's
//! Review row, hover cards) and the review tools read what it wrote.
//!
//! - **What a review shows** ([`ReviewGit`], one per review): its head and
//!   base branches with their commits, how far the branch is behind the
//!   target's newest tip, the range shown (the merge-base and the head of
//!   an open review, the merged commit of a merged one), the files it changes
//!   with their stats and versions, its commits, where its threads are now,
//!   and the commit that landed it on its base branch once there's one. The
//!   diff itself and the files' text stay out of `hub.db`: they're cached by
//!   commit and blob id (`ar_store::git_content`), and fetched when a view
//!   asks for them.
//! - **Reading it again** ([`ReviewGitRequest`]): asked when the review
//!   screen opens; the connector also reads every followed review again when
//!   a folder of its repository is read (the watcher saw its refs move) and
//!   once a minute, comparing two commit ids first.
//! - **Pinning** ([`PinAsk`]): `request_review` records the request with
//!   what to pin, numbered ([`crate::model::PinState`]), in the same action;
//!   the connector pins the branch's head ([`pin`]) and applies
//!   [`crate::Op::ReviewPinned`], or tells the agent why it couldn't, for
//!   that request alone: a result for one asked again since is dropped.
//!   Until then the review can't be approved or merged.
//! - **Merges** ([`MergeClaim`]): an agent reporting a squash merge records
//!   its claim, under an id of its own, which the connector checks against
//!   the pinned branches ([`check`]); the app follows the outcome
//!   ([`SettleClaim`], which records the merge in the same write), as it
//!   follows [`ReviewGit::landed`] (work found on its base branch, whoever
//!   merged it) with `ReviewMerged`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_data::{Action, Entity, Error, Reader, Refused, Tx};
use ar_repo::files::{FileChange, WorkspaceInfo};
use ar_repo::git::{Commit, Repo};
use ar_repo::pinned::{self, PinError};
use ar_store::git_content;
use ar_store::git_data::CONNECTOR;

use crate::hosted::reviews::RefreshReview;
use crate::model::{Actor, CommentThread, ReviewCommit, ReviewFile, ReviewSnapshot, ReviewVersion, TaskId, ThreadRef};
use crate::permissions::Role;
use crate::review::{CodeReview, ReviewId};
use crate::review_threads::{self, Texts};
use crate::tasks::{Op, Tasks};

/// The most commits a review lists.
const MAX_COMMITS: usize = 100;

/// A branch and the commit it's at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tip {
    pub branch: String,
    pub commit: String,
}

/// The commits a review compares: what's shown is from `base` to `head`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
    pub base: String,
    pub head: String,
}

/// A file the range changes: how, how much, and its version at the head
/// (`ar_repo::pinned::DELETED` for a deleted file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedPath {
    #[serde(flatten)]
    pub change: FileChange,
    pub blob: String,
}

/// Where a thread is in the work as it is now, when the branch moved since
/// the review was last asked for: its lines, or that they changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadPlace {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub old_side: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_old_side: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outdated: bool,
}

impl ThreadPlace {
    fn of(thread: &CommentThread) -> Self {
        Self {
            id: thread.id,
            line: thread.line,
            end_line: thread.end_line,
            old_side: thread.old_side,
            start_old_side: thread.start_old_side,
            outdated: thread.outdated,
        }
    }

    /// `thread` where this puts it.
    pub fn applied(&self, thread: &CommentThread) -> CommentThread {
        CommentThread {
            line: self.line,
            end_line: self.end_line,
            old_side: self.old_side,
            start_old_side: self.start_old_side,
            outdated: self.outdated,
            ..thread.clone()
        }
    }
}

/// The commit that put a review's work on its base branch, as git found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    pub commit: String,
    pub subject: String,
}

/// That a review's branch lacks commits its target has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BehindTarget {
    /// The ref the target's newest tip is read from, such as `refs/remotes/origin/main`.
    pub reference: String,
    /// The target's newest tip.
    pub tip: String,
    /// The commits of it the branch doesn't have.
    pub commits: usize,
}

impl BehindTarget {
    /// The target as a person names it (`origin/main`, `main`).
    pub fn target(&self) -> &str {
        let name = self.reference.strip_prefix("refs/").unwrap_or(&self.reference);
        name.strip_prefix("heads/").or_else(|| name.strip_prefix("remotes/")).unwrap_or(name)
    }
}

/// What the git connector last read of review `review`'s work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewGit {
    pub review: ReviewId,
    /// The repository's top folder; none outside one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    /// The work's branch, while the review follows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<Tip>,
    /// The local branch the work merges into, while the review follows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<Tip>,
    /// How far `head` is behind the target's newest tip, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_target: Option<BehindTarget>,
    /// The target tip the review's author was last told the branch is behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind_notified: Option<String>,
    /// The files merging `head` into `base` would conflict on, when it would.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<Vec<String>>,
    /// What the review shows; none when it shows no commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
    /// The files `range` changes, by path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ChangedPath>,
    /// The commits of `range`, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<ReviewCommit>,
    /// Where its threads on lines are in `range`, when that isn't what the
    /// review was last asked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<ThreadPlace>,
    /// The commit that put the work on its base branch, once there's one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<Landed>,
    /// Why git couldn't be read, when it couldn't (what's above is from before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When it was read (Unix seconds).
    pub at: i64,
}

impl Entity for ReviewGit {
    const KIND: &'static str = "review_git";
    fn id(&self) -> String {
        self.review.key()
    }
}

impl ReviewGit {
    /// Nothing read of review `review` yet.
    pub fn new(review: ReviewId, at: i64) -> Self {
        Self {
            review,
            root: None,
            head: None,
            base: None,
            behind_target: None,
            behind_notified: None,
            conflicts: None,
            range: None,
            files: Vec::new(),
            commits: Vec::new(),
            threads: Vec::new(),
            landed: None,
            error: None,
            at,
        }
    }

    /// The files it changes, as the views list them.
    pub fn changes(&self) -> Vec<FileChange> {
        self.files.iter().map(|file| file.change.clone()).collect()
    }

    /// Each file's version at the head, by path.
    pub fn versions(&self) -> BTreeMap<String, String> {
        self.files.iter().map(|file| (file.change.path.clone(), file.blob.clone())).collect()
    }

    /// Whether it says the same as `other`, whenever each was read.
    fn same(&self, other: &Self) -> bool {
        Self { at: 0, ..self.clone() } == Self { at: 0, ..other.clone() }
    }
}

/// What to pin for a review: the committed work of the branch checked out
/// in `folder`, compared with `target` (or the repository's default).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinAsk {
    pub folder: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The head branch the request named: then `folder` is the repository and
    /// the head is that branch's ref, whatever is checked out. None follows
    /// the branch checked out in `folder`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The review's last thread when it was asked: those after it were
    /// started on the work as it's pinned.
    #[serde(default)]
    pub threads: u64,
    /// Which of the review's requests it is ([`crate::model::PinState::ask`]):
    /// what's pinned for it answers that request alone.
    #[serde(default)]
    pub ask: u64,
}

/// A review to read again (or pin), until the connector has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewGitRequest {
    pub review: ReviewId,
    /// When it was asked (Unix seconds); a read started before it doesn't count.
    pub at: i64,
    /// What to pin, when it was asked for again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<PinAsk>,
}

impl Entity for ReviewGitRequest {
    const KIND: &'static str = "review_git_request";
    fn id(&self) -> String {
        self.review.key()
    }
}

/// What a merge claim is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Claimed {
    /// The work of a review.
    Review { review: ReviewId },
    /// A ticket's work, merged without a review from the worktree its thread works in.
    Work { task: TaskId },
}

/// What the connector found of a merge claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClaimOutcome {
    /// The commit is on the base branch and squash-merges the work: `short`
    /// is its id as git abbreviates it, and `base` the branch.
    Verified { commit: String, short: String, subject: String, base: String },
    /// It isn't, and why, for the agent.
    Rejected { message: String },
}

/// An agent's word that it squash-merged work as `commit`, until the app
/// has followed what the connector found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeClaim {
    /// Tells it from every other claim, about the same work too: its check,
    /// and the tool call waiting on it, follow it alone.
    pub id: String,
    pub of: Claimed,
    pub commit: String,
    /// Who said so, and the thread it said so in.
    pub by: Actor,
    pub thread: ThreadRef,
    /// The folder that thread works in, used to check merges without a review.
    pub folder: PathBuf,
    /// When it said so (Unix seconds).
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ClaimOutcome>,
}

impl Entity for MergeClaim {
    const KIND: &'static str = "merge_claim";
    fn id(&self) -> String {
        self.id.clone()
    }
}

/// The kinds the views of reviews follow, beside the reviews.
pub const KINDS: &[&str] = &[ReviewGit::KIND, ReviewGitRequest::KIND, MergeClaim::KIND];

/// What the connector last read of review `id`.
pub fn of(read: &Reader<'_>, id: ReviewId) -> Result<Option<ReviewGit>, Error> {
    read.get::<ReviewGit>(&id.key())
}

/// What the connector last read of every review.
pub fn all(read: &Reader<'_>) -> Result<Vec<ReviewGit>, Error> {
    read.all::<ReviewGit>()
}

/// The reviews waiting to be read or pinned.
pub fn requests(read: &Reader<'_>) -> Result<Vec<ReviewGitRequest>, Error> {
    read.all::<ReviewGitRequest>()
}

/// The merge claims the app hasn't followed.
pub fn claims(read: &Reader<'_>) -> Result<Vec<MergeClaim>, Error> {
    read.all::<MergeClaim>()
}

/// What the views read of reviews' git: each review's, and those being read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Book {
    pub reviews: BTreeMap<ReviewId, ReviewGit>,
    /// The reviews the connector is reading or pinning now.
    pub updating: BTreeSet<ReviewId>,
    pub claims: Vec<MergeClaim>,
}

impl Book {
    pub fn get(&self, id: ReviewId) -> Option<&ReviewGit> {
        self.reviews.get(&id)
    }

    pub fn is_updating(&self, id: ReviewId) -> bool {
        self.updating.contains(&id)
    }
}

/// Reads [`Book`].
pub fn book(read: &Reader<'_>) -> Result<Book, Error> {
    Ok(Book {
        reviews: all(read)?.into_iter().map(|git| (git.review, git)).collect(),
        updating: requests(read)?.into_iter().map(|request| request.review).collect(),
        claims: claims(read)?,
    })
}

/// Whether the connector follows `review`'s branches as they move: it has
/// them, isn't merged, and is open or approved and waiting to be merged.
pub fn follows(review: &CodeReview) -> bool {
    let request = &review.request;
    (request.merged.is_none() || request.hosted.is_some())
        && request.branches().is_some()
        && review.repo.is_some()
        && (review.is_open() || request.awaits_merge() || request.hosted.is_some())
}

/// The reviews the connector follows.
pub fn followed(tasks: &Tasks) -> Vec<&CodeReview> {
    tasks.reviews().filter(|review| follows(review)).collect()
}

/// The reviews whose work git found on their base branch and that aren't
/// merged yet, with the commit: the app applies `ReviewMerged` for each, as
/// the data says (not while an agent's claim about one waits).
pub fn found_merges(tasks: &Tasks, book: &Book) -> Vec<(ReviewId, Landed)> {
    let claimed = |id: ReviewId| book.claims.iter().any(|claim| claim.of == Claimed::Review { review: id });
    book.reviews
        .values()
        .filter_map(|git| {
            let review = tasks.review(git.review)?;
            // Not while it waits on a pin: then it's merged as the pinned branches say.
            let landed =
                git.landed.clone().filter(|_| follows(review) && !review.request.unpinned() && !claimed(review.id))?;
            Some((review.id, landed))
        })
        .collect()
}

/// Asks for review `id` to be pinned as `pin` says, in the request's action,
/// for the request it recorded last.
pub(crate) fn ask_pin(tx: &mut Tx<'_>, review: &CodeReview, pin: &PinAsk) {
    let threads = review.request.threads.iter().map(|thread| thread.id).max().unwrap_or_default();
    let ask = review.request.pin.as_ref().map_or(0, |pin| pin.ask);
    let pin = PinAsk { threads, ask, ..pin.clone() };
    tx.put(&ReviewGitRequest { review: review.id, at: tx.now(), pin: Some(pin) });
}

/// Whether a pin result for request `ask` of review `id` is still wanted:
/// it's that review's last request, and isn't pinned yet.
fn pin_wanted(tx: &Tx<'_>, id: ReviewId, ask: u64) -> Result<bool, Refused> {
    let review = crate::data::review(&tx.read(), id).map_err(invalid)?;
    Ok(review.and_then(|review| review.request.pin).is_some_and(|pin| pin.ask == ask && !pin.pinned))
}

/// The changes to what's read of reviews' git.
#[derive(Debug, Clone)]
pub enum ReviewGitAction {
    /// Asks for review `review` to be read again (its screen opened).
    Ask { review: ReviewId },
    /// An agent says it squash-merged the work: the connector checks.
    Claim(MergeClaim),
    /// What the connector read of a review, for a read started at `asked_at`.
    Read { git: Box<ReviewGit>, asked_at: i64 },
    /// A hosted read, valid only for the comparison it was fetched for.
    ReadHosted { git: Box<ReviewGit>, snapshot: Box<ReviewSnapshot>, asked_at: i64 },
    /// The connector pinned what review `git.review` shows as its request
    /// `ask` asked: its snapshot and its threads' files. Stale, for a
    /// request asked again since, it's dropped.
    Pinned { git: Box<ReviewGit>, snapshot: Box<(ReviewSnapshot, ReviewVersion)>, texts: Texts, ask: u64 },
    /// The connector couldn't pin review `review` as its request `ask` asked,
    /// for `error`: its agent hears why, unless it's asked again since.
    PinFailed { review: ReviewId, error: String, ask: u64 },
    /// What the connector found of claim `claim`.
    Checked { claim: String, outcome: ClaimOutcome },
}

impl ReviewGitAction {
    pub fn read(review: &CodeReview, git: ReviewGit, asked_at: i64) -> Self {
        let git = Box::new(git);
        if review.remote.is_some()
            && let Some(snapshot) = &review.request.snapshot
        {
            return Self::ReadHosted { git, snapshot: Box::new(snapshot.clone()), asked_at };
        }
        Self::Read { git, asked_at }
    }
}

impl Action for ReviewGitAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "review_git.ask",
            Self::Claim(_) => "review_git.claim",
            Self::Read { .. } | Self::ReadHosted { .. } => "review_git.read",
            Self::Pinned { .. } => "review_git.pinned",
            Self::PinFailed { .. } => "review_git.pin_failed",
            Self::Checked { .. } => "review_git.checked",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let connector = matches!(tx.actor(), ar_data::Actor::Connector { name } if name == CONNECTOR);
        let app = matches!(tx.actor(), ar_data::Actor::App | ar_data::Actor::Operator);
        match self {
            Self::Ask { review } => {
                if !app {
                    return Err(Refused::NotAllowed("Only the app asks for a review to be read".into()));
                }
                let id = review.key();
                let pin = tx.read().get::<ReviewGitRequest>(&id).map_err(invalid)?.and_then(|asked| asked.pin);
                tx.put(&ReviewGitRequest { review: *review, at: tx.now(), pin });
                if crate::data::review(&tx.read(), *review)
                    .map_err(invalid)?
                    .is_some_and(|r| r.request.hosted.is_some())
                {
                    tx.put(&RefreshReview { review: *review, at: tx.now() });
                }
            }
            Self::Claim(claim) => {
                if connector {
                    return Err(Refused::NotAllowed("The git connector checks claims, it doesn't make them".into()));
                }
                if claim.id.trim().is_empty() || tx.read().get::<MergeClaim>(&claim.id).map_err(invalid)?.is_some() {
                    return Err(Refused::Invalid("A merge claim needs an id of its own".into()));
                }
                tx.put(&MergeClaim { at: tx.now(), outcome: None, ..claim.clone() });
            }
            Self::Read { git, asked_at } => {
                if !connector {
                    return Err(only_git());
                }
                if crate::data::review(&tx.read(), git.review).map_err(invalid)?.is_none_or(|r| r.remote.is_none()) {
                    keep_and_tell(tx, git)?;
                    retire(tx, git.review, *asked_at)?;
                }
            }
            Self::ReadHosted { git, snapshot, asked_at } => {
                if !connector {
                    return Err(only_git());
                }
                if crate::data::review(&tx.read(), git.review)
                    .map_err(invalid)?
                    .is_some_and(|r| r.remote.is_some() && r.request.snapshot.as_ref() == Some(snapshot.as_ref()))
                {
                    keep(tx, git)?;
                    retire(tx, git.review, *asked_at)?;
                }
            }
            Self::Pinned { git, snapshot, texts, ask } => {
                if !connector {
                    return Err(only_git());
                }
                let id = git.review;
                // A result for a request asked again since is stale: the newer one's pin follows.
                if !pin_wanted(tx, id, *ask)? {
                    return retire_pin(tx, id, *ask);
                }
                keep_and_tell(tx, git)?;
                let asked = tx.read().get::<ReviewGitRequest>(&id.key()).map_err(invalid)?;
                let threads = asked.and_then(|asked| asked.pin).map_or(u64::MAX, |pin| pin.threads);
                let (snapshot, version) = snapshot.as_ref().clone();
                let pinned = Op::ReviewPinned { id, ask: *ask, snapshot, version, texts: texts.clone(), threads };
                crate::data::run_as(tx, &Role::App, &pinned, None)?;
                retire_pin(tx, id, *ask)?;
            }
            Self::PinFailed { review, error, ask } => {
                if !connector {
                    return Err(only_git());
                }
                if !pin_wanted(tx, *review, *ask)? {
                    return retire_pin(tx, *review, *ask);
                }
                let mut git = of(&tx.read(), *review).map_err(invalid)?.unwrap_or_else(|| ReviewGit::new(*review, 0));
                git.error = Some(error.clone());
                git.at = tx.now();
                tx.put(&git);
                let failed = Op::ReviewPinFailed { id: *review, ask: *ask, error: error.clone() };
                crate::data::run_as(tx, &Role::App, &failed, None)?;
                retire_pin(tx, *review, *ask)?;
                let tasks = crate::data::load(&tx.read()).map_err(invalid)?;
                if let Some(thread) = tasks.requester(*review) {
                    let text = format!(
                        "Agent Hub couldn't pin what review {review} shows: {error}\n\nFix that, then call \
                         request_review again."
                    );
                    crate::review_delivery::deliver(tx, *review, thread, text)?;
                }
            }
            Self::Checked { claim, outcome } => {
                if !connector {
                    return Err(only_git());
                }
                let claim = tx.read().get::<MergeClaim>(claim).map_err(invalid)?;
                if let Some(claim) = claim.filter(|claim| claim.outcome.is_none()) {
                    tx.put(&MergeClaim { outcome: Some(outcome.clone()), ..claim });
                }
            }
        }
        Ok(())
    }
}

/// What following a checked claim came to: the claim, and what was done
/// (the merge recorded, with the tasks after it) or why not.
#[derive(Debug)]
pub struct Settlement {
    pub claim: MergeClaim,
    pub result: Result<(crate::Applied, Tasks), String>,
}

/// The app follows checked claim `id`: a verified merge is recorded (the
/// review merged, or the ticket's work), in the same write that settles the
/// claim, so a merge verified is never lost between the two; a rejected one
/// is settled with its message, for its agent. Only one pass carries a claim
/// out: it's refused once settled.
#[derive(Debug)]
pub struct SettleClaim {
    pub id: String,
    done: std::sync::Mutex<Option<Settlement>>,
}

impl SettleClaim {
    pub fn new(id: String) -> Self {
        Self { id, done: std::sync::Mutex::default() }
    }

    /// What it came to, once it applied.
    pub fn take(&self) -> Option<Settlement> {
        self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }
}

impl Action for SettleClaim {
    fn name(&self) -> &'static str {
        "review_git.settled"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), ar_data::Actor::App) {
            return Err(Refused::NotAllowed("Only the app follows merge claims".into()));
        }
        let claim = tx.read().get::<MergeClaim>(&self.id).map_err(invalid)?;
        let Some(claim) = claim.filter(|claim| claim.outcome.is_some()) else {
            return Err(Refused::Invalid(format!("Merge claim {} isn't checked, or is settled", self.id)));
        };
        tx.delete::<MergeClaim>(&self.id);
        let (role, op) = match (claim.outcome.clone(), &claim.of) {
            // Agent Hub saw this merge on the base branch first and closed the review as merged:
            // the claim, verified, went through.
            (Some(ClaimOutcome::Verified { commit, .. }), Claimed::Review { review })
                if crate::data::review(&tx.read(), *review)
                    .map_err(invalid)?
                    .and_then(|review| review.request.merged)
                    .is_some_and(|merged| merged.commit == commit) =>
            {
                let tasks = crate::data::load(&tx.read()).map_err(invalid)?;
                *self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(Settlement { claim, result: Ok((crate::Applied::default(), tasks)) });
                return Ok(());
            }
            (Some(ClaimOutcome::Verified { commit, subject, .. }), Claimed::Review { review }) => {
                (Role::of(&claim.by), Op::ReviewMerged { id: *review, commit, subject })
            }
            (Some(ClaimOutcome::Verified { short, base, .. }), Claimed::Work { task }) => {
                (Role::App, Op::WorkMerged { id: *task, outcome: format!("Merged into {base} as {short}") })
            }
            (Some(ClaimOutcome::Rejected { message }), _) => {
                *self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(Settlement { claim, result: Err(message) });
                return Ok(());
            }
            (None, _) => unreachable!("checked above"),
        };
        let result = crate::data::try_run_as(tx, &role, &op)?.map_err(|refused| refused.to_string());
        *self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Settlement { claim, result });
        Ok(())
    }
}

fn only_git() -> Refused {
    Refused::NotAllowed("Only the git connector says what git read".into())
}

#[allow(clippy::needless_pass_by_value)] // For `map_err`.
fn invalid(err: Error) -> Refused {
    Refused::Invalid(err.to_string())
}

/// Writes `git` unless what's kept says the same: no change for the views
/// to read again.
fn keep(tx: &mut Tx<'_>, git: &ReviewGit) -> Result<(), Refused> {
    let kept = of(&tx.read(), git.review).map_err(invalid)?;
    if !kept.is_some_and(|kept| kept.same(git)) {
        tx.put(git);
    }
    Ok(())
}

/// [`keep`]s `git`, and tells the review's author once each time the target
/// moves past where its branch is: a read at a target tip the author wasn't
/// told about yet sends one message, and what's kept says it was. Nothing
/// is sent for a review that's no longer open, and being up to date again
/// forgets what was told, so the next move tells again.
fn keep_and_tell(tx: &mut Tx<'_>, git: &ReviewGit) -> Result<(), Refused> {
    let kept = of(&tx.read(), git.review).map_err(invalid)?;
    let told = kept.as_ref().and_then(|kept| kept.behind_notified.clone());
    let mut git = git.clone();
    git.behind_notified = told.clone();
    let behind = git.behind_target.clone();
    match &behind {
        None => git.behind_notified = None,
        Some(behind) if told.as_deref() != Some(behind.tip.as_str()) => {
            let review = crate::data::review(&tx.read(), git.review).map_err(invalid)?;
            if let Some(review) = review.filter(|review| review.is_open()) {
                git.behind_notified = Some(behind.tip.clone());
                let tasks = crate::data::load(&tx.read()).map_err(invalid)?;
                if let Some(thread) = tasks.requester(git.review) {
                    let branch = git.head.as_ref().map_or("The branch", |head| head.branch.as_str());
                    let (commits, target) = (behind.commits, behind.target());
                    let short = &behind.tip[..behind.tip.len().min(8)];
                    let plural = if commits == 1 { "" } else { "s" };
                    let text = format!(
                        "Review {}: {branch} is {commits} commit{plural} behind {target} ({short}). Rebase it onto \
                         {target} and the review will update by itself. Agent Hub doesn't rebase for you.",
                        review.id
                    );
                    crate::review_delivery::deliver(tx, git.review, thread, text)?;
                }
            }
        }
        Some(_) => {}
    }
    keep(tx, &git)
}

/// Retires review `id`'s request once a read started at `asked_at` answered
/// it: not one asked again since, nor one asking for a pin.
fn retire(tx: &mut Tx<'_>, id: ReviewId, asked_at: i64) -> Result<(), Refused> {
    let key = id.key();
    let request = tx.read().get::<ReviewGitRequest>(&key).map_err(invalid)?;
    if request.is_some_and(|request| request.at <= asked_at && request.pin.is_none()) {
        tx.delete::<ReviewGitRequest>(&key);
    }
    Ok(())
}

/// Retires review `id`'s request once the pin of its request `ask` is
/// done with: not a newer request's.
fn retire_pin(tx: &mut Tx<'_>, id: ReviewId, ask: u64) -> Result<(), Refused> {
    let key = id.key();
    let request = tx.read().get::<ReviewGitRequest>(&key).map_err(invalid)?;
    if request.is_some_and(|request| request.pin.is_some_and(|pin| pin.ask == ask)) {
        tx.delete::<ReviewGitRequest>(&key);
    }
    Ok(())
}

// What follows reads git: the git connector's alone.

/// The two commits whose moving makes `review`'s read stale: its branch's
/// head and the newest tip of its base branch ([`Repo::review_target`]); none when it isn't followed or they can't be
/// read. Cheap: two lookups.
pub fn tips(review: &CodeReview) -> Option<(String, String)> {
    if review.request.hosted.is_some() {
        let snapshot = review.request.snapshot.as_ref()?;
        return Some((snapshot.head.clone(), snapshot.base.clone()));
    }
    let (branch, target) = review.request.branches()?;
    let repo = Repo::discover(review.repo.as_deref()?).ok()?;
    let base = repo.review_base_branch(Some(target)).ok()?;
    Some((repo.resolve(&format!("refs/heads/{branch}")).ok()?, repo.review_target(&base).ok()?.0))
}

/// Whether `kept` was read at `tips`: then reading `review` again would say the same.
pub fn current(kept: &ReviewGit, tips: Option<&(String, String)>) -> bool {
    let read = kept.head.as_ref().zip(kept.base.as_ref()).map(|(head, base)| (&head.commit, &base.commit));
    kept.error.is_none() && tips.is_some_and(|(head, base)| read == Some((head, base)))
}

/// Reads `review`'s work as git has it now, caching its diff in `cache`;
/// `kept` is what was read before, which stays (with the error) when git
/// can't be read.
pub fn read(review: &CodeReview, kept: Option<&ReviewGit>, cache: &Path, now: i64) -> ReviewGit {
    let mut git = ReviewGit::new(review.id, now);
    let Some(snapshot) = review.request.snapshot.as_ref() else { return git };
    let Some(repo) = review.repo.as_deref() else { return git };
    let read = Repo::discover(repo).and_then(|repo| {
        git.root = Some(repo.root.clone());
        read_into(&repo, review, snapshot, cache, &mut git)
    });
    match read {
        Ok(()) => git,
        Err(err) => {
            let mut kept = kept.cloned().unwrap_or(git);
            kept.error = Some(format!("{err:#}"));
            kept.at = now;
            kept
        }
    }
}

fn read_into(
    repo: &Repo,
    review: &CodeReview,
    snapshot: &ReviewSnapshot,
    cache: &Path,
    git: &mut ReviewGit,
) -> anyhow::Result<()> {
    let request = &review.request;
    let requested = Range { base: snapshot.base.clone(), head: snapshot.head.clone() };
    let range = if request.hosted.is_some() {
        let (head_branch, base_branch) =
            request.branches().ok_or_else(|| anyhow::anyhow!("Pull request has no branches"))?;
        pinned::fetch_review(repo, &review.id.key(), &snapshot.head, &snapshot.base)?;
        git.head = Some(Tip { branch: head_branch.to_owned(), commit: snapshot.head.clone() });
        git.base = Some(Tip { branch: base_branch.to_owned(), commit: snapshot.base.clone() });
        git.conflicts = repo.merge_conflicts(&snapshot.base, &snapshot.head).unwrap_or(None);
        Range { base: repo.merge_base(&snapshot.base, &snapshot.head)?, head: snapshot.head.clone() }
    } else {
        match (request.branches(), &request.merged) {
            (Some((branch, target)), None) => {
                let base = repo.review_base_branch(Some(target)).unwrap_or_else(|_| target.to_owned());
                let (merge_base, head) = repo.review_range(branch, target)?;
                let (base_tip, reference) = repo.review_target(&base)?;
                git.conflicts = repo.merge_conflicts(&base_tip, &head).unwrap_or_else(|err| {
                    tracing::debug!("Couldn't check whether {branch} conflicts with {base}: {err:#}");
                    None
                });
                git.base = Some(Tip { commit: base_tip.clone(), branch: base.clone() });
                git.head = Some(Tip { branch: branch.to_owned(), commit: head.clone() });
                git.behind_target = repo.behind_target(&head, &base_tip).map(|commits| BehindTarget {
                    reference,
                    tip: base_tip.clone(),
                    commits,
                });
                if request.merges().is_some() && (review.is_open() || request.awaits_merge()) {
                    git.landed = pinned::branch_landed(&repo.root, branch, target, &snapshot.base)
                        .map(|commit| Landed { commit: commit.id, subject: commit.subject });
                }
                Range { base: merge_base, head }
            }
            // Merged: what landed, of the work asked for, or the commit alone.
            (_, Some(merged)) if repo.is_ancestor(&snapshot.head, &merged.commit) => {
                Range { base: snapshot.base.clone(), head: merged.commit.clone() }
            }
            (_, Some(merged)) => Range { base: repo.parent_or_empty(&merged.commit), head: merged.commit.clone() },
            (None, None) => requested.clone(),
        }
    };
    let diff = git_content::range(cache, &repo.root, &range.base, &range.head)?;
    let blobs: BTreeMap<&str, &str> = diff.blobs.iter().map(|(path, blob)| (path.as_str(), blob.as_str())).collect();
    git.files = diff
        .files()
        .into_iter()
        .map(|change| {
            let blob = blobs.get(change.path.as_str()).map_or_else(String::new, |blob| (*blob).to_owned());
            ChangedPath { change, blob }
        })
        .collect();
    git.commits = repo.commits_between(&range.base, &range.head, MAX_COMMITS)?.into_iter().map(commit).collect();
    // The work moved since it was asked for: where its threads are now.
    if range != requested && request.merged.is_none() && request.hosted.is_none() {
        let files: Vec<ReviewFile> =
            diff.blobs.iter().map(|(path, blob)| ReviewFile { path: path.clone(), blob: blob.clone() }).collect();
        let changed = review_threads::changed_paths(&snapshot.files, &files);
        let texts = texts(&repo.root, &range.head, request.threads.iter());
        git.threads = request
            .threads
            .iter()
            .filter(|thread| thread.path.is_some())
            .map(|thread| {
                let mut thread = thread.clone();
                review_threads::follow(&mut thread, &files, &texts, &changed);
                ThreadPlace::of(&thread)
            })
            .collect();
    }
    git.range = Some(range);
    Ok(())
}

/// The text at `head` of the files `threads` are on, with new lines.
fn texts<'a>(root: &Path, head: &str, threads: impl Iterator<Item = &'a CommentThread>) -> Texts {
    let mut texts = Texts::new();
    let paths = threads
        .filter(|thread| thread.lines().is_some_and(crate::model::LineRange::has_new_side))
        .filter_map(|thread| thread.path.as_ref());
    for path in paths {
        if !texts.contains_key(path)
            && let Some(text) = pinned::text(root, head, path)
        {
            texts.insert(path.clone(), text);
        }
    }
    texts
}

fn commit(commit: Commit) -> ReviewCommit {
    ReviewCommit {
        id: commit.id,
        subject: commit.subject,
        time: commit.time,
        author: commit.author,
        email: commit.email,
    }
}

/// What the connector pinned for a review.
pub struct Pinned {
    pub git: ReviewGit,
    /// What the review shows from now on, and what its request compared.
    pub snapshot: (ReviewSnapshot, ReviewVersion),
    pub texts: Texts,
}

/// Pins review `review`'s work as `pin` asks: the head of the branch
/// checked out in its folder against where it left the branch it merges
/// into, kept alive at `refs/agent-hub/reviews/<id>/head`, with its threads'
/// files as they are there. With no target (a review from before they were
/// asked for), the repository's default branch. Why it can't, otherwise.
pub fn pin(review: &CodeReview, pin: &PinAsk, cache: &Path, now: i64) -> Result<Pinned, String> {
    let info = WorkspaceInfo::of(&pin.folder);
    let root = info.root.clone().ok_or_else(|| PinError::NoCommits.to_string())?;
    let target = match &pin.target {
        Some(target) => target.clone(),
        None => Repo::discover(&root)
            .ok()
            .and_then(|repo| repo.main_branch())
            .ok_or("There's no default branch to merge into: call request_review with a target")?,
    };
    let pinned = match &pin.branch {
        Some(branch) => pinned::pin_branch(&root, branch, &target),
        None => pinned::pin(&info, &target),
    }
    .map_err(|err| err.to_string())?;
    let texts = texts(&root, &pinned.head, review.request.threads.iter());
    if let Err(err) = pinned::keep(&root, &pinned::head_ref(&review.id.key()), &pinned.head) {
        tracing::warn!("Couldn't keep the head of review {}: {err:#}", review.id);
    }
    let version =
        ReviewVersion { target_tip: pinned.target_tip, merge_base: pinned.base.clone(), head: pinned.head.clone() };
    let snapshot = ReviewSnapshot {
        base: pinned.base,
        head: pinned.head,
        branch: pinned.branch,
        base_branch: pinned.base_branch,
        files: pinned.files.into_iter().map(|(path, blob)| ReviewFile { path, blob }).collect(),
        commits: pinned.commits.into_iter().map(commit).collect(),
        at: now,
    };
    // What the review shows from now on, read as the views will read it.
    let mut pinned_review = review.clone();
    pinned_review.request.snapshot = Some(snapshot.clone());
    pinned_review.request.merged = None;
    let git = read(&pinned_review, None, cache, now);
    Ok(Pinned { git, snapshot: (snapshot, version), texts })
}

/// `review` as it is once the pin of its request `ask` shows `snapshot`;
/// none when that result is stale (it was asked for again since).
pub fn pinned_as(review: &CodeReview, ask: u64, snapshot: &ReviewSnapshot) -> Option<CodeReview> {
    let pin = review.request.pin.as_ref().filter(|pin| pin.ask == ask && !pin.pinned)?;
    let mut pinned = review.clone();
    pinned.request.pin = Some(crate::model::PinState { pinned: true, error: None, ..pin.clone() });
    if pinned.request.merged.is_none() {
        pinned.request.snapshot = Some(snapshot.clone());
    }
    Some(pinned)
}

/// Checks `claim`: the commit is in the repository, one commit (not a
/// merge), on the branch the work merges into, and squash-merges the work's
/// branch there. `review` is the review it's about, if it's about one. None
/// while that review's last request is being pinned: the claim waits too, to
/// be checked against the branches pinned. A pin that failed rejects it.
pub fn check(claim: &MergeClaim, review: Option<&CodeReview>) -> Option<ClaimOutcome> {
    let pinning = |review: &CodeReview| review.request.unpinned() && review.request.pin_error().is_none();
    if matches!(claim.of, Claimed::Review { .. }) && review.is_some_and(pinning) {
        return None;
    }
    Some(match verify(claim, review) {
        Ok(outcome) => outcome,
        Err(message) => ClaimOutcome::Rejected { message },
    })
}

fn verify(claim: &MergeClaim, review: Option<&CodeReview>) -> Result<ClaimOutcome, String> {
    let commit = claim.commit.as_str();
    match &claim.of {
        Claimed::Review { review: id } => {
            let review = review.ok_or_else(|| format!("There's no review {id}"))?;
            // Its pin failed (one still running waits, in `check`): no branches to check against.
            if let Some(reason) = review.request.unpinned_merge_reason(id) {
                return Err(reason);
            }
            let (branch, target) = review
                .request
                .merges()
                .ok_or_else(|| format!("Review {id} has no branch of its own to merge into another"))?;
            let folder = review.repo.as_deref().ok_or_else(|| format!("Review {id} has no repository"))?;
            let repo = Repo::discover(folder).map_err(|err| format!("{err:#}"))?;
            let found = verified_merge(&repo, commit, Some(target))?;
            let head = repo.resolve(&format!("refs/heads/{branch}")).map_err(|err| err.to_string())?;
            if !repo.matches_squash(&found.id, &head) {
                return Err(format!("{} doesn't squash-merge {branch} into {target}", found.short_id()));
            }
            let short = found.short_id().to_owned();
            Ok(ClaimOutcome::Verified { commit: found.id, short, subject: found.subject, base: target.to_owned() })
        }
        Claimed::Work { task } => {
            let repo = Repo::discover(&claim.folder).map_err(|err| format!("{err:#}"))?;
            let info = WorkspaceInfo::of(&claim.folder);
            let base = info
                .base_branch
                .as_deref()
                .filter(|base| {
                    info.worktree_of.is_some() && info.branch.as_deref().is_some_and(|branch| branch != *base)
                })
                .ok_or(format!(
                    "This conversation has no worktree branch for Agent Hub to verify: complete {task} with an \
                     outcome saying where the work landed"
                ))?;
            let found = verified_merge(&repo, commit, Some(base))?;
            let short = repo.abbreviate(&found.id).map_err(|err| format!("{err:#}"))?;
            if !repo.head().is_some_and(|head| repo.matches_squash(&found.id, &head)) {
                return Err(format!(
                    "{short} doesn't squash-merge the worktree branch into {base}: if you merged it another way \
                     or elsewhere, complete {task} with an outcome saying where it landed"
                ));
            }
            Ok(ClaimOutcome::Verified { commit: found.id, short, subject: found.subject, base: base.to_owned() })
        }
    }
}

/// Commit `commit` of `repo`, if it's one commit (not a merge) and, given
/// `base`, on the local branch a review of it merges into.
fn verified_merge(repo: &Repo, commit: &str, base: Option<&str>) -> Result<Commit, String> {
    let found = repo.resolve(commit).and_then(|id| repo.commit(&id));
    let found = found.map_err(|_| format!("There's no commit {commit} here: give the merged commit's id"))?;
    if repo.resolve(&format!("{}^2", found.id)).is_ok() {
        return Err(format!(
            "{} is a merge commit. Merge the work as one commit with `git merge --squash`, then commit.",
            found.short_id()
        ));
    }
    if let Some(base) = base {
        let local = repo.review_base_branch(Some(base)).map_err(|err| err.to_string())?;
        if !repo.is_ancestor(&found.id, &format!("refs/heads/{local}")) {
            return Err(format!("{} isn't on {local}. Squash-merge the work into {local}.", found.short_id()));
        }
    }
    Ok(found)
}

#[cfg(test)]
#[path = "review_git_tests.rs"]
mod tests;
