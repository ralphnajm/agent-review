//! Sweeping the agents' worktrees: at the start, once a day and when the
//! user asks (Clean up now), the `worktrees` connector looks at every
//! worktree under a repo's agent folders ([`ar_repo::worktree::AGENT_FOLDERS`])
//! and removes those whose threads are done or gone, if nothing in them
//! would be lost ([`verdict`]); an idle thread whose ticket is done or
//! cancelled is done with its worktree too. It never touches one a thread still works in
//! (running, paused or waiting), one an agent holds, or, with no thread, one
//! used in the last day.
//!
//! What it decides lands as one [`SweepAction::Swept`]: the removals go out
//! through the outbox to the git connector, as a thread's own removal does
//! ([`crate::git_data`]); the worktrees a done thread keeps are recorded for
//! it to say why; and what's left, with its disk use, is the repo's
//! [`WorktreeSummary`], which Settings shows.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use ar_data::{Action, Actor, Entity, Error, Reader, Refused, Tx};
use ar_repo::worktree::{self, Check, Kept, Listed, Rule};

use crate::git_data::{self, RemovalStatus, RemoveWorktree, WorktreeRemoval};
use crate::threads::ThreadState;

/// The connector's name.
pub const CONNECTOR: &str = "worktrees";

/// How long a worktree no thread owns must have gone unused before a sweep removes it.
pub const ORPHAN_IDLE: Duration = Duration::from_hours(24);

/// A repo the user asked to clean up now, until the connector has swept it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepRequest {
    pub repo: PathBuf,
    /// When it was asked (Unix seconds); a sweep started before it doesn't count.
    pub at: i64,
}

impl Entity for SweepRequest {
    const KIND: &'static str = "worktree_sweep";
    fn id(&self) -> String {
        self.repo.display().to_string()
    }
}

/// The agents' worktrees of a repo the last sweep left, with their disk use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSummary {
    pub repo: PathBuf,
    pub worktrees: Vec<WorktreeUse>,
    /// When it was swept (Unix seconds).
    pub at: i64,
}

/// A worktree and how much disk it takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeUse {
    pub folder: PathBuf,
    pub bytes: u64,
}

impl WorktreeSummary {
    /// The disk its worktrees take together, in bytes.
    pub fn bytes(&self) -> u64 {
        self.worktrees.iter().map(|worktree| worktree.bytes).sum()
    }
}

impl Entity for WorktreeSummary {
    const KIND: &'static str = "worktree_summary";
    fn id(&self) -> String {
        self.repo.display().to_string()
    }
}

/// What the last sweep of `repo` left.
pub fn summary(read: &Reader<'_>, repo: &Path) -> Result<Option<WorktreeSummary>, Error> {
    read.get::<WorktreeSummary>(&repo.display().to_string())
}

/// Whether the user's Clean up now for `repo` waits for the connector.
pub fn asked(read: &Reader<'_>, repo: &Path) -> Result<bool, Error> {
    Ok(read.get::<SweepRequest>(&repo.display().to_string())?.is_some())
}

/// The repos waiting to be swept.
pub fn requests(read: &Reader<'_>) -> Result<Vec<SweepRequest>, Error> {
    read.all::<SweepRequest>()
}

/// A thread that works in a worktree, as a sweep sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub thread: String,
    pub state: ThreadState,
    /// Its ticket is done or cancelled.
    pub settled: bool,
}

/// What a sweep does with a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Removes it, for this thread if one owns it.
    Remove { thread: Option<String>, rule: Rule },
    /// Leaves it.
    Keep(Reason),
}

/// Why a sweep leaves a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// A thread works in it: running, paused or waiting.
    Working,
    /// No thread owns it, and an agent still holds it (its lock).
    Held,
    /// No thread owns it, and it was used in the last day.
    Recent,
    /// Removing it would lose work.
    Kept(Kept),
    /// It isn't a git worktree any more.
    NotWorktree,
}

/// What a sweep does with `worktree`, whose threads are `owners`, at `now`.
pub fn verdict(worktree: &Listed, owners: &[Owner], now: SystemTime) -> Verdict {
    if owners.iter().any(|owner| !git_data::done_with(owner.state, owner.settled)) {
        return Verdict::Keep(Reason::Working);
    }
    if owners.is_empty() {
        if worktree.lock.as_deref().is_some_and(worktree::lock_held) {
            return Verdict::Keep(Reason::Held);
        }
        let used = worktree::last_used(&worktree.folder);
        if used.is_some_and(|used| now.duration_since(used).unwrap_or_default() < ORPHAN_IDLE) {
            return Verdict::Keep(Reason::Recent);
        }
    }
    let rule = if owners.iter().any(|owner| owner.settled) { Rule::Settled } else { Rule::Landed };
    match worktree::check(&worktree.folder, rule) {
        Check::Removable => Verdict::Remove { thread: owners.first().map(|owner| owner.thread.clone()), rule },
        Check::Kept(kept) => Verdict::Keep(Reason::Kept(kept)),
        Check::NotWorktree => Verdict::Keep(Reason::NotWorktree),
    }
}

/// A worktree and what a sweep does with it.
#[derive(Debug, Clone)]
pub struct Planned {
    pub worktree: Listed,
    pub owners: Vec<Owner>,
    pub verdict: Verdict,
}

/// What a sweep of the repository whose main checkout is `main` does with
/// each of the agents' worktrees, given the threads that work in a folder.
pub fn plan(main: &Path, owners: impl Fn(&Path) -> Vec<Owner>, now: SystemTime) -> Vec<Planned> {
    worktree::agent_worktrees(main)
        .into_iter()
        .map(|worktree| {
            let owners = owners(&worktree.folder);
            let verdict = verdict(&worktree, &owners, now);
            Planned { worktree, owners, verdict }
        })
        .collect()
}

/// The threads working in `folder` among `threads`, given whether each one's
/// ticket is settled.
pub fn owners_among(
    threads: &[crate::thread_data::StoredThread],
    settled: impl Fn(&str) -> bool,
    folder: &Path,
) -> Vec<Owner> {
    threads
        .iter()
        .filter(|thread| {
            [&thread.meta.workspace, &thread.meta.session_folder]
                .into_iter()
                .flatten()
                .any(|path| git_data::same_path(path, folder))
        })
        .map(|thread| Owner {
            thread: thread.meta.id.clone(),
            state: thread.meta.state,
            settled: settled(&thread.meta.id),
        })
        .collect()
}

/// A worktree a sweep removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removing {
    pub folder: PathBuf,
    pub thread: Option<String>,
    pub branch: Option<String>,
    pub rule: Rule,
}

/// A worktree a sweep keeps for a done thread, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptFor {
    pub thread: String,
    pub folder: PathBuf,
    pub branch: Option<String>,
    pub kept: Kept,
}

/// The changes to sweeps.
#[derive(Debug, Clone)]
pub enum SweepAction {
    /// Asks the connector to sweep `repo` now.
    Ask { repo: PathBuf },
    /// What a sweep of `repo` started at `asked_at` found: the worktrees it
    /// removes, those it keeps for done threads, and what's left.
    Swept { repo: PathBuf, asked_at: i64, remove: Vec<Removing>, kept: Vec<KeptFor>, summary: WorktreeSummary },
}

impl Action for SweepAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => "worktrees.ask",
            Self::Swept { .. } => "worktrees.swept",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        match self {
            Self::Ask { repo } => {
                if !matches!(tx.actor(), Actor::Operator | Actor::App) {
                    return Err(Refused::NotAllowed("Only the app asks for a sweep".into()));
                }
                tx.put(&SweepRequest { repo: repo.clone(), at: tx.now() });
            }
            Self::Swept { repo, asked_at, remove, kept, summary } => {
                if !matches!(tx.actor(), Actor::Connector { name } if name == CONNECTOR) {
                    return Err(Refused::NotAllowed("Only the worktrees connector says what a sweep found".into()));
                }
                let at = tx.now();
                for removing in remove {
                    let request = RemoveWorktree {
                        settled: removing.rule == Rule::Settled,
                        auto: true,
                        ..RemoveWorktree::new(removing.thread.as_deref().unwrap_or_default(), &removing.folder)
                    };
                    if let Some(thread) = &removing.thread {
                        let asked = tx.read().get::<WorktreeRemoval>(thread).map_err(invalid)?;
                        // Already on its way out.
                        if asked.is_some_and(|asked| {
                            asked.folder == removing.folder && asked.status == RemovalStatus::Pending
                        }) {
                            continue;
                        }
                        tx.put(&WorktreeRemoval {
                            thread: thread.clone(),
                            folder: removing.folder.clone(),
                            status: RemovalStatus::Pending,
                            at,
                            branch: removing.branch.clone(),
                            auto: true,
                        });
                    }
                    git_data::queue_removal(tx, &request)?;
                }
                for keeping in kept {
                    let status = RemovalStatus::Kept { kept: keeping.kept };
                    let said = tx.read().get::<WorktreeRemoval>(&keeping.thread).map_err(invalid)?;
                    if said.is_some_and(|said| said.folder == keeping.folder && said.status == status) {
                        continue;
                    }
                    tx.put(&WorktreeRemoval {
                        thread: keeping.thread.clone(),
                        folder: keeping.folder.clone(),
                        status,
                        at,
                        branch: keeping.branch.clone(),
                        auto: true,
                    });
                }
                tx.put(summary);
                let id = repo.display().to_string();
                let request = tx.read().get::<SweepRequest>(&id).map_err(invalid)?;
                // Asked again while it swept: it sweeps again.
                if request.is_some_and(|request| request.at <= *asked_at) {
                    tx.delete::<SweepRequest>(&id);
                }
            }
        }
        Ok(())
    }
}

/// A worktree removed: the summaries that counted it don't any more.
pub(crate) fn forget(tx: &mut Tx<'_>, folder: &Path) -> Result<(), Refused> {
    let summaries = tx.read().all::<WorktreeSummary>().map_err(|err| Refused::Invalid(err.to_string()))?;
    for mut summary in summaries {
        let before = summary.worktrees.len();
        summary
            .worktrees
            .retain(|worktree| !git_data::same_path(&worktree.folder, folder) && worktree.folder != folder);
        if summary.worktrees.len() != before {
            tx.put(&summary);
        }
    }
    Ok(())
}

/// What a sweep of `main` lands as: the removals, what's kept for done
/// threads and the summary of what's left, each worktree left measured.
pub fn swept(main: &Path, planned: Vec<Planned>, asked_at: i64) -> SweepAction {
    let mut remove = Vec::new();
    let mut kept = Vec::new();
    let mut left = Vec::new();
    for Planned { worktree, owners, verdict } in planned {
        match verdict {
            Verdict::Remove { thread, rule } => {
                tracing::info!(folder = %worktree.folder.display(), thread = ?thread, "Removing a worktree no thread needs");
                remove.push(Removing { folder: worktree.folder, thread, branch: worktree.branch, rule });
            }
            Verdict::Keep(reason) => {
                if let Reason::Kept(why) = reason
                    && let Some(owner) = owners.first()
                {
                    kept.push(KeptFor {
                        thread: owner.thread.clone(),
                        folder: worktree.folder.clone(),
                        branch: worktree.branch.clone(),
                        kept: why,
                    });
                }
                if reason != Reason::NotWorktree {
                    let bytes = worktree::disk_use(&worktree.folder);
                    left.push(WorktreeUse { folder: worktree.folder, bytes });
                }
            }
        }
    }
    tracing::info!(
        repo = %main.display(),
        removing = remove.len(),
        left = left.len(),
        "Swept the agents' worktrees"
    );
    let summary = WorktreeSummary { repo: main.to_path_buf(), worktrees: left, at: asked_at };
    SweepAction::Swept { repo: main.to_path_buf(), asked_at, remove, kept, summary }
}

#[cfg(test)]
mod tests;
