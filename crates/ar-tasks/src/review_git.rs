//! A review's work as git has it, in the data layer: the git connector
//! (`ar_store::git_data::CONNECTOR`, on the sync engine) is the only one that
//! reads git for reviews, and the views (the review screen, its ticket's
//! Review row, hover cards) and the review tools read what it wrote.
//!
//! - **What a review shows** ([`ReviewGit`], one per review): its head and
//!   base branches with their commits, how far the base is behind its
//!   remote-tracking branch, the range shown (the merge-base and the head of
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
//!   what to pin, in the same action; the connector pins the branch's head
//!   ([`pin`]) and applies [`crate::Op::ReviewPinned`], or tells the agent
//!   why it couldn't.
//! - **Merges** ([`MergeClaim`]): an agent reporting a squash merge records
//!   its claim, which the connector checks ([`check`]); the app follows the
//!   outcome, as it follows [`ReviewGit::landed`] (work found on its base
//!   branch, whoever merged it) with `ReviewMerged`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_data::{Action, Entity, Error, Reader, Refused, Tx};
use ar_repo::files::{FileChange, WorkspaceInfo};
use ar_repo::git::{Commit, Repo};
use ar_repo::pinned::{self, Behind, PinError};
use ar_store::git_content;
use ar_store::git_data::CONNECTOR;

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
    /// How far `base` is behind its remote-tracking branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<Behind>,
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
        self.review.to_string()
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
            behind: None,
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
    /// The review's last thread when it was asked: those after it were
    /// started on the work as it's pinned.
    #[serde(default)]
    pub threads: u64,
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
        self.review.to_string()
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
    pub of: Claimed,
    pub commit: String,
    /// Who said so, and the thread it said so in.
    pub by: Actor,
    pub thread: ThreadRef,
    /// The folder that thread works in: where to look.
    pub folder: PathBuf,
    /// When it said so (Unix seconds).
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ClaimOutcome>,
}

impl MergeClaim {
    fn key(of: &Claimed) -> String {
        match of {
            Claimed::Review { review } => review.to_string(),
            Claimed::Work { task } => task.to_string(),
        }
    }
}

impl Entity for MergeClaim {
    const KIND: &'static str = "merge_claim";
    fn id(&self) -> String {
        Self::key(&self.of)
    }
}

/// The kinds the views of reviews follow, beside the reviews.
pub const KINDS: &[&str] = &[ReviewGit::KIND, ReviewGitRequest::KIND, MergeClaim::KIND];

/// What the connector last read of review `id`.
pub fn of(read: &Reader<'_>, id: ReviewId) -> Result<Option<ReviewGit>, Error> {
    read.get::<ReviewGit>(&id.to_string())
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
    request.merged.is_none()
        && request.branches().is_some()
        && review.project.is_some()
        && (review.is_open() || request.awaits_merge())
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
            let landed = git.landed.clone().filter(|_| follows(review) && !claimed(review.id))?;
            Some((review.id, landed))
        })
        .collect()
}

/// Asks for review `id` to be pinned as `pin` says, in the request's action.
pub(crate) fn ask_pin(tx: &mut Tx<'_>, review: &CodeReview, pin: &PinAsk) {
    let threads = review.request.threads.iter().map(|thread| thread.id).max().unwrap_or_default();
    let pin = PinAsk { threads, ..pin.clone() };
    tx.put(&ReviewGitRequest { review: review.id, at: tx.now(), pin: Some(pin) });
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
    /// The connector pinned what review `git.review` shows as asked: its
    /// snapshot (none when there's no commit to show) and its threads' files.
    Pinned { git: Box<ReviewGit>, snapshot: Option<Box<(ReviewSnapshot, ReviewVersion)>>, texts: Texts, asked_at: i64 },
    /// The connector couldn't pin review `review`, for `error`: its agent hears why.
    PinFailed { review: ReviewId, error: String, asked_at: i64 },
    /// What the connector found of the claim made at `at` about `of`.
    Checked { of: Claimed, at: i64, outcome: ClaimOutcome },
    /// The app followed the claim about `of`.
    Settled { of: Claimed },
}

impl Action for ReviewGitAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "review_git.ask",
            Self::Claim(_) => "review_git.claim",
            Self::Read { .. } => "review_git.read",
            Self::Pinned { .. } => "review_git.pinned",
            Self::PinFailed { .. } => "review_git.pin_failed",
            Self::Checked { .. } => "review_git.checked",
            Self::Settled { .. } => "review_git.settled",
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
                let id = review.to_string();
                let pin = tx.read().get::<ReviewGitRequest>(&id).map_err(invalid)?.and_then(|asked| asked.pin);
                tx.put(&ReviewGitRequest { review: *review, at: tx.now(), pin });
            }
            Self::Claim(claim) => {
                if connector {
                    return Err(Refused::NotAllowed("The git connector checks claims, it doesn't make them".into()));
                }
                tx.put(&MergeClaim { at: tx.now(), outcome: None, ..claim.clone() });
            }
            Self::Read { git, asked_at } => {
                if !connector {
                    return Err(only_git());
                }
                keep(tx, git)?;
                retire(tx, git.review, *asked_at, false)?;
            }
            Self::Pinned { git, snapshot, texts, asked_at } => {
                if !connector {
                    return Err(only_git());
                }
                let id = git.review;
                if crate::data::review(&tx.read(), id).map_err(invalid)?.is_some() {
                    keep(tx, git)?;
                    if let Some(snapshot) = snapshot {
                        let asked = tx.read().get::<ReviewGitRequest>(&id.to_string()).map_err(invalid)?;
                        let threads = asked.and_then(|asked| asked.pin).map_or(u64::MAX, |pin| pin.threads);
                        let (snapshot, version) = snapshot.as_ref().clone();
                        let op = Op::ReviewPinned { id, snapshot, version, texts: texts.clone(), threads };
                        crate::data::run_as(tx, &Role::App, &op, None)?;
                    }
                }
                retire(tx, id, *asked_at, true)?;
            }
            Self::PinFailed { review, error, asked_at } => {
                if !connector {
                    return Err(only_git());
                }
                let mut git = of(&tx.read(), *review).map_err(invalid)?.unwrap_or_else(|| ReviewGit::new(*review, 0));
                git.error = Some(error.clone());
                git.at = tx.now();
                tx.put(&git);
                retire(tx, *review, *asked_at, true)?;
                let tasks = crate::data::load(&tx.read()).map_err(invalid)?;
                if let Some(thread) = tasks.requester(*review) {
                    let text = format!(
                        "Agent Hub couldn't pin what review {review} shows: {error}\n\nFix that, then call \
                         request_review again."
                    );
                    crate::review_delivery::deliver(tx, *review, thread, text)?;
                }
            }
            Self::Checked { of, at, outcome } => {
                if !connector {
                    return Err(only_git());
                }
                let key = MergeClaim::key(of);
                let claim = tx.read().get::<MergeClaim>(&key).map_err(invalid)?;
                // A claim made again since is checked again.
                if let Some(claim) = claim.filter(|claim| claim.at == *at) {
                    tx.put(&MergeClaim { outcome: Some(outcome.clone()), ..claim });
                }
            }
            Self::Settled { of } => {
                if !matches!(tx.actor(), ar_data::Actor::App) {
                    return Err(Refused::NotAllowed("Only the app follows merge claims".into()));
                }
                tx.delete::<MergeClaim>(&MergeClaim::key(of));
            }
        }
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

/// Retires review `id`'s request once a read started at `asked_at` answered
/// it: not one asked again since, nor one asking for a pin unless this was it.
fn retire(tx: &mut Tx<'_>, id: ReviewId, asked_at: i64, pinned: bool) -> Result<(), Refused> {
    let key = id.to_string();
    let request = tx.read().get::<ReviewGitRequest>(&key).map_err(invalid)?;
    if request.is_some_and(|request| request.at <= asked_at && (pinned || request.pin.is_none())) {
        tx.delete::<ReviewGitRequest>(&key);
    }
    Ok(())
}

// What follows reads git: the git connector's alone.

/// The two commits whose moving makes `review`'s read stale: its branch's
/// head and its base branch's; none when it isn't followed or they can't be
/// read. Cheap: two lookups.
pub fn tips(review: &CodeReview) -> Option<(String, String)> {
    let (branch, target) = review.request.branches()?;
    let repo = Repo::discover(review.project.as_deref()?).ok()?;
    let base = repo.review_base_branch(Some(target)).ok()?;
    Some((repo.resolve(&format!("refs/heads/{branch}")).ok()?, repo.resolve(&format!("refs/heads/{base}")).ok()?))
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
    let Some(project) = review.project.as_deref() else { return git };
    let read = Repo::discover(project).and_then(|repo| {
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
    let range = match (request.branches(), &request.merged) {
        (Some((branch, target)), None) => {
            let base = repo.review_base_branch(Some(target)).unwrap_or_else(|_| target.to_owned());
            let (merge_base, head) = repo.review_range(branch, target)?;
            let base_tip = repo.resolve(&format!("refs/heads/{base}"))?;
            git.conflicts = repo.merge_conflicts(&base_tip, &head).unwrap_or_else(|err| {
                tracing::debug!("Couldn't check whether {branch} conflicts with {base}: {err:#}");
                None
            });
            git.base = Some(Tip { commit: base_tip, branch: base.clone() });
            git.head = Some(Tip { branch: branch.to_owned(), commit: head.clone() });
            git.behind = repo.behind(&base);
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
    if range != requested && request.merged.is_none() {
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
    let pinned = pinned::pin(&info, &target).map_err(|err| err.to_string())?;
    let texts = texts(&root, &pinned.head, review.request.threads.iter());
    if let Err(err) = pinned::keep(&root, &pinned::head_ref(&review.id.to_string()), &pinned.head) {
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

/// Checks `claim`: the commit is in the repository, one commit (not a
/// merge), on the branch the work merges into, and squash-merges the work's
/// branch there. `review` is the review it's about, if it's about one.
pub fn check(claim: &MergeClaim, review: Option<&CodeReview>) -> ClaimOutcome {
    match verify(claim, review) {
        Ok(outcome) => outcome,
        Err(message) => ClaimOutcome::Rejected { message },
    }
}

fn verify(claim: &MergeClaim, review: Option<&CodeReview>) -> Result<ClaimOutcome, String> {
    let repo = Repo::discover(&claim.folder).map_err(|err| format!("{err:#}"))?;
    let commit = claim.commit.as_str();
    match &claim.of {
        Claimed::Review { review: id } => {
            let review = review.ok_or_else(|| format!("There's no review {id}"))?;
            let branches = review.request.branches();
            let found = verified_merge(&repo, commit, branches.map(|(_, target)| target))?;
            if let Some((branch, target)) = branches {
                let head = repo.resolve(&format!("refs/heads/{branch}")).map_err(|err| err.to_string())?;
                if !repo.matches_squash(&found.id, &head) {
                    return Err(format!("{} doesn't squash-merge {branch} into {target}", found.short_id()));
                }
            }
            let base = branches.map_or_else(String::new, |(_, target)| target.to_owned());
            let short = found.short_id().to_owned();
            Ok(ClaimOutcome::Verified { commit: found.id, short, subject: found.subject, base })
        }
        Claimed::Work { task } => {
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
