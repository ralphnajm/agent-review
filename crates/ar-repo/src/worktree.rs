//! Removing a linked worktree once its work has landed: only when nothing
//! in it would be lost, its changes all committed and its commits in the
//! base (merged, cherry-picked or squashed) or pushed. [`clean_up`] is the
//! one way to take a finished worktree away with its branch; [`remove`]
//! leaves the branch.
//!
//! Also what a sweep of the agents' worktrees needs: listing them, whether
//! an agent still holds one, when one was last used and its disk use.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use anyhow::{Context as _, Result, bail};

use crate::git::{Repo, main_checkout};

/// The folders of a repository the agents make their worktrees in: Claude
/// Code's (`--worktree`) and the one the app makes Codex's in.
pub const AGENT_FOLDERS: [&str; 2] = [".claude/worktrees", ".codex/worktrees"];

/// Whether a worktree can go, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Removal {
    /// Nothing would be lost.
    Safe(Landed),
    /// It has changes not committed yet.
    Uncommitted,
    /// Its commits are neither in the base nor pushed.
    NotLanded,
    /// It isn't a linked worktree (it's the main checkout, or no repository).
    NotWorktree,
}

/// Where a worktree's commits are.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Landed {
    /// In this branch: merged, cherry-picked or squashed into it.
    Merged(String),
    /// On a remote branch.
    Pushed,
}

/// What a worktree's commits must be for it to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    /// Landed: in the base (merged, cherry-picked or squashed) or pushed.
    Landed,
    /// Settled (its thread deleted, or its ticket done or cancelled): kept on
    /// a branch is enough, since the branch stays.
    Settled,
}

/// Why a worktree stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kept {
    /// This many files changed and not committed, untracked ones included
    /// (ignored ones, such as build output, don't count).
    Uncommitted(usize),
    /// This many commits in neither the base nor pushed.
    NotLanded(usize),
    /// Its commits are on no branch: removing it would lose them.
    Detached,
}

impl Kept {
    /// What it says in the thread, after "Worktree kept: ".
    pub fn describe(self) -> String {
        let plural = |count: usize, one: &str, many: &str| format!("{count} {}", if count == 1 { one } else { many });
        match self {
            Self::Uncommitted(count) => plural(count, "uncommitted change", "uncommitted changes"),
            Self::NotLanded(count) => plural(count, "commit not merged", "commits not merged"),
            Self::Detached => "commits on no branch".to_owned(),
        }
    }
}

/// Whether a worktree can go under a [`Rule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Removable,
    Kept(Kept),
    /// It isn't a linked worktree.
    NotWorktree,
}

/// Why a worktree wasn't removed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotRemoved {
    /// It would lose work.
    Kept(Kept),
    /// Git refused, or it isn't a worktree.
    Failed(String),
    /// The agent that locked it still runs: not for now.
    Held,
}

impl std::fmt::Display for NotRemoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Kept(kept) => write!(f, "The worktree has {}", kept.describe()),
            Self::Failed(message) => f.write_str(message),
            Self::Held => f.write_str("An agent still runs in the worktree"),
        }
    }
}

/// Whether the worktree at `folder` can be removed without losing anything.
pub fn removal(folder: &Path) -> Removal {
    removal_in(folder, &[])
}

/// [`removal`], with `also` (commits, such as the one a review's work became)
/// counting as bases too.
fn removal_in(folder: &Path, also: &[String]) -> Removal {
    let Some(main) = main_checkout(folder) else { return Removal::NotWorktree };
    let same = |a: &Path, b: &Path| a.canonicalize().ok() == b.canonicalize().ok();
    if same(&main, folder) {
        return Removal::NotWorktree;
    }
    let Ok(repo) = Repo::discover(folder) else { return Removal::NotWorktree };
    match repo.has_uncommitted_changes() {
        Ok(false) => {}
        _ => return Removal::Uncommitted,
    }
    let mut bases = bases(folder, &main);
    // A merged review's recorded commit, once it's in a base, is trusted as a merged pull
    // request is: the pick may have been amended or its conflicts resolved, which no content
    // check would recognize.
    let trusted = also
        .iter()
        .filter(|commit| is_commit(folder, commit))
        .find_map(|commit| bases.iter().find(|base| git_ok(folder, &["merge-base", "--is-ancestor", commit, base])));
    if let Some(base) = trusted {
        return Removal::Safe(Landed::Merged(base.strip_prefix("origin/").unwrap_or(base).to_owned()));
    }
    bases.extend(also.iter().filter(|commit| is_commit(folder, commit)).cloned());
    if let Some(base) = bases.into_iter().find(|base| landed_in(folder, base)) {
        return Removal::Safe(Landed::Merged(base.strip_prefix("origin/").unwrap_or(&base).to_owned()));
    }
    let pushed =
        git_out(folder, &["branch", "--remotes", "--contains", "HEAD"]).is_some_and(|out| !out.trim().is_empty());
    if pushed { Removal::Safe(Landed::Pushed) } else { Removal::NotLanded }
}

/// Whether the worktree at `folder` can go under `rule`, and if not, why.
pub fn check(folder: &Path, rule: Rule) -> Check {
    check_in(folder, rule, &removal(folder))
}

fn check_in(folder: &Path, rule: Rule, removal: &Removal) -> Check {
    match removal {
        Removal::NotWorktree => Check::NotWorktree,
        Removal::Safe(_) => Check::Removable,
        Removal::Uncommitted => Check::Kept(Kept::Uncommitted(uncommitted(folder))),
        Removal::NotLanded => match rule {
            Rule::Settled if on_a_branch(folder) => Check::Removable,
            Rule::Settled => Check::Kept(Kept::Detached),
            Rule::Landed => Check::Kept(Kept::NotLanded(unlanded(folder))),
        },
    }
}

fn is_commit(folder: &Path, name: &str) -> bool {
    git_ok(folder, &["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])
}

/// The branches a worktree's work lands in: the repository's main branch,
/// the branch its main checkout is on (the one worktrees are made from), and
/// their remote copies, those that exist.
fn bases(folder: &Path, main: &Path) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(repo) = Repo::discover(main) {
        names.extend(repo.main_branch());
        names.extend(repo.branch());
    }
    let mut bases = Vec::new();
    for name in names {
        for base in [name.clone(), format!("origin/{name}")] {
            if !bases.contains(&base)
                && git_ok(folder, &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")])
            {
                bases.push(base);
            }
        }
    }
    bases
}

/// Whether `HEAD`'s work is all in `base`: merged (an ancestor), every
/// commit cherry-picked or rebased (patch equivalence, `git cherry`), or
/// squashed (the branch adds nothing to the base, or its whole change is
/// one of the base's commits).
fn landed_in(folder: &Path, base: &str) -> bool {
    if git_ok(folder, &["merge-base", "--is-ancestor", "HEAD", base]) {
        return true;
    }
    if git_out(folder, &["cherry", base, "HEAD"]).is_some_and(|out| !out.lines().any(|line| line.starts_with('+'))) {
        return true;
    }
    // Merging it into the base changes nothing: its changes are there already.
    let base_tree = git_out(folder, &["rev-parse", &format!("{base}^{{tree}}")]);
    let merged = git_out(folder, &["merge-tree", "--write-tree", base, "HEAD"]);
    if let (Some(base_tree), Some(merged)) = (base_tree, merged)
        && merged.lines().next() == Some(base_tree.trim())
    {
        return true;
    }
    squashed_into(folder, base)
}

/// The most of the base's commits since the fork compared to a squashed branch.
const SQUASH_SEARCH: &str = "--max-count=2000";

/// Whether the branch's whole change since it forked from `base` is one of
/// the base's commits since: squashed, with the base changed since over the
/// same lines (so merging it again would conflict).
fn squashed_into(folder: &Path, base: &str) -> bool {
    let Some(fork) = git_out(folder, &["merge-base", base, "HEAD"]) else { return false };
    let fork = fork.trim();
    let Some(change) = patch_ids(folder, &["diff", "--no-color", "--no-ext-diff", fork, "HEAD"]) else { return false };
    let [change] = change.as_slice() else { return false };
    let range = format!("{fork}..{base}");
    let args = ["log", "--no-merges", "--no-color", "--no-ext-diff", "-p", SQUASH_SEARCH, "--format=commit %H", &range];
    patch_ids(folder, &args).is_some_and(|ids| ids.contains(change))
}

/// The stable patch ids of what `git <args>` writes.
fn patch_ids(folder: &Path, args: &[&str]) -> Option<Vec<String>> {
    let mut source = command(folder, args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let stdout = source.stdout.take()?;
    let output = command(folder, &["patch-id", "--stable"]).stdin(stdout).stderr(Stdio::null()).output();
    let _ = source.wait();
    let output = output.ok().filter(|output| output.status.success())?;
    let text = String::from_utf8_lossy(&output.stdout);
    Some(text.lines().filter_map(|line| line.split_whitespace().next()).map(str::to_owned).collect())
}

/// How many files have changes not committed in `folder`, untracked ones included.
fn uncommitted(folder: &Path) -> usize {
    git_out(folder, &["status", "--porcelain", "--untracked-files=normal"]).map_or(0, |out| out.lines().count())
}

/// How many of `HEAD`'s commits aren't in the base, or on a remote.
fn unlanded(folder: &Path) -> usize {
    let main = main_checkout(folder);
    let base = main.as_deref().and_then(|main| bases(folder, main).into_iter().next());
    let out = match base {
        Some(base) => git_out(folder, &["cherry", &base, "HEAD"])
            .map(|out| out.lines().filter(|line| line.starts_with('+')).count().to_string()),
        None => git_out(folder, &["rev-list", "--count", "HEAD", "--not", "--remotes"]),
    };
    out.and_then(|count| count.trim().parse().ok()).unwrap_or(0)
}

/// Whether `HEAD` is on a branch, so removing the worktree loses no commit.
fn on_a_branch(folder: &Path) -> bool {
    git_out(folder, &["for-each-ref", "--contains", "HEAD", "--format=%(refname)", "refs/heads"])
        .is_some_and(|out| !out.trim().is_empty())
}

/// Removes the worktree at `folder` if [`check`] finds it can go under
/// `rule`; git refuses itself if it has changes. Its branch stays. The main
/// checkout.
pub fn remove(folder: &Path, rule: Rule) -> Result<PathBuf, NotRemoved> {
    match check(folder, rule) {
        Check::Removable => remove_checkout(folder, false).map_err(|err| NotRemoved::Failed(format!("{err:#}"))),
        Check::Kept(kept) => Err(NotRemoved::Kept(kept)),
        Check::NotWorktree => Err(NotRemoved::Failed(format!("{} isn't a git worktree", folder.display()))),
    }
}

/// What [`clean_up`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanedUp {
    /// The repository's main checkout.
    pub main: PathBuf,
    /// The branch it deleted, when its work had landed in a base.
    pub branch: Option<String>,
}

/// Takes a finished worktree away: the folder, its lock and, once its work
/// is in a base, its branch `branch` (the folder's own when `None`). The one
/// place that does it, for tickets and planners alike.
///
/// Only when it's safe: nothing uncommitted or untracked, and its commits
/// landed under `rule` (in a base as merged, cherry-picked or squashed, or
/// `also_landed_in`: commits a merged review recorded, trusted without a
/// content check once they're in a base, as a merged pull request is). The
/// branch goes only for work that landed in a base, never one merely kept or
/// pushed. A lock whose agent still runs holds it ([`NotRemoved::Held`]); any
/// other is lifted first.
pub fn clean_up(
    folder: &Path,
    branch: Option<&str>,
    rule: Rule,
    also_landed_in: &[String],
) -> Result<CleanedUp, NotRemoved> {
    let state = removal_in(folder, also_landed_in);
    match check_in(folder, rule, &state) {
        Check::Removable => {}
        Check::Kept(kept) => return Err(NotRemoved::Kept(kept)),
        Check::NotWorktree => return Err(NotRemoved::Failed(format!("{} isn't a git worktree", folder.display()))),
    }
    let main = main_checkout(folder).ok_or_else(|| NotRemoved::Failed("It isn't in a git repository".into()))?;
    if agent_holds(&main, folder) {
        return Err(NotRemoved::Held);
    }
    // Its branch is read before the folder goes.
    let branch = branch
        .map(str::to_owned)
        .or_else(|| git_out(folder, &["branch", "--show-current"]))
        .map(|name| name.trim().to_owned());
    remove_checkout(folder, false).map_err(|err| NotRemoved::Failed(format!("{err:#}")))?;
    let _ = git(&main, &["worktree", "prune"], None);
    let landed = matches!(state, Removal::Safe(Landed::Merged(_)));
    let branch = branch.filter(|name| landed && !name.is_empty() && delete_branch(&main, name));
    Ok(CleanedUp { main, branch })
}

/// Whether the agent that locked the worktree at `folder` still runs.
fn agent_holds(main: &Path, folder: &Path) -> bool {
    let same = |a: &Path, b: &Path| a == b || a.canonicalize().is_ok_and(|a| b.canonicalize().is_ok_and(|b| a == b));
    all_worktrees(main)
        .iter()
        .find(|listed| same(&listed.folder, folder))
        .and_then(|listed| listed.lock.as_deref())
        // A lock that names no process, such as the app's own, isn't an agent's.
        .is_some_and(|reason| reason.contains("pid ") && lock_held(reason))
}

/// Deletes a branch whose work is in a base: a squash isn't an ancestor, so
/// it needs `-D`. Git itself refuses one that's checked out elsewhere.
fn delete_branch(main: &Path, branch: &str) -> bool {
    git_ok(main, &["branch", "-D", "--", branch])
}

/// Removes the worktree at `folder` whatever it has, as the user confirmed:
/// what isn't committed is lost; its branch, and the commits on it, stay.
pub fn force_remove(folder: &Path) -> Result<PathBuf> {
    if matches!(removal(folder), Removal::NotWorktree) {
        bail!("{} isn't a git worktree", folder.display());
    }
    remove_checkout(folder, true)
}

/// A chat's clean worktree can also go if all its commits stay on its local branch.
pub fn can_remove_for_deleted_chat(folder: &Path) -> bool {
    check(folder, Rule::Settled) == Check::Removable
}

fn remove_checkout(folder: &Path, force: bool) -> Result<PathBuf> {
    let main = main_checkout(folder).context("It isn't in a git repository")?;
    // An agent locks the worktrees it makes while it might use them.
    let _ = git(&main, &["worktree", "unlock"], Some(folder));
    let args: &[&str] = if force { &["worktree", "remove", "--force"] } else { &["worktree", "remove"] };
    let output = git(&main, args, Some(folder)).context("Could not run git")?;
    if !output.status.success() {
        bail!("git worktree remove failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(main)
}

/// Makes the worktree at `folder` again, on `branch`, for a thread whose
/// worktree was removed and that runs again.
///
/// A branch [`clean_up`] deleted with its landed work is made again from the
/// repository's base, so the work goes on from where the base is.
pub fn restore(main: &Path, folder: &Path, branch: &str) -> Result<()> {
    let exists = git_ok(main, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]);
    let base = if exists { None } else { bases(main, main).into_iter().next() };
    if !exists && base.is_none() {
        bail!("Its branch {branch} is gone");
    }
    // A worktree removed by hand leaves its record behind until pruned.
    let _ = git(main, &["worktree", "prune"], None);
    let mut command = command(main, &["worktree", "add"]);
    if let Some(base) = &base {
        command.arg("-b").arg(branch).arg(folder).arg(base);
    } else {
        command.arg(folder).arg(branch);
    }
    let output = command.stdin(Stdio::null()).output().context("Could not run git")?;
    if !output.status.success() {
        bail!("git worktree add failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// A worktree of a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub folder: PathBuf,
    pub branch: Option<String>,
    /// Why it's locked, if it is.
    pub lock: Option<String>,
}

/// Every worktree of the repository whose main checkout is `main`, the main
/// checkout first, then by folder as git lists them; none outside a repository.
pub fn all_worktrees(main: &Path) -> Vec<Listed> {
    let Ok(main) = main.canonicalize() else { return Vec::new() };
    let Some(out) = git_out(&main, &["worktree", "list", "--porcelain"]) else { return Vec::new() };
    let mut listed = Vec::new();
    for entry in out.split("\n\n") {
        let mut lines = entry.lines();
        let Some(folder) = lines.next().and_then(|line| line.strip_prefix("worktree ")) else { continue };
        let mut worktree = Listed { folder: PathBuf::from(folder), branch: None, lock: None };
        for line in lines {
            if let Some(branch) = line.strip_prefix("branch ") {
                worktree.branch = Some(branch.strip_prefix("refs/heads/").unwrap_or(branch).to_owned());
            } else if line == "locked" {
                worktree.lock = Some(String::new());
            } else if let Some(reason) = line.strip_prefix("locked ") {
                worktree.lock = Some(reason.to_owned());
            }
        }
        listed.push(worktree);
    }
    listed
}

/// Whether `folder` is in one of the agents' folders ([`AGENT_FOLDERS`]) of
/// the repository whose main checkout is `main`.
pub fn is_agents(main: &Path, folder: &Path) -> bool {
    let main = main.canonicalize().unwrap_or_else(|_| main.to_path_buf());
    AGENT_FOLDERS.iter().map(|agents| main.join(agents)).any(|agents| folder.starts_with(&agents) && folder != agents)
}

/// The worktrees of the repository whose main checkout is `main` that the
/// agents made, in [`AGENT_FOLDERS`]; none outside a repository.
pub fn agent_worktrees(main: &Path) -> Vec<Listed> {
    all_worktrees(main).into_iter().filter(|worktree| is_agents(main, &worktree.folder)).collect()
}

/// Whether the agent that locked a worktree, saying so in `reason` (Claude
/// Code's "claude session … (pid 123 start 456)", its process and when it
/// started), still runs. Where that can't be told, a lock counts as held.
pub fn lock_held(reason: &str) -> bool {
    let number = |label: &str| {
        reason
            .split(label)
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|number| number.parse::<u64>().ok())
    };
    match number("pid ") {
        #[cfg(target_os = "linux")]
        Some(pid) => {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
            // Another process given the same id since: its start differs.
            let started = stat.rsplit_once(')').and_then(|(_, fields)| fields.split_whitespace().nth(19));
            match (number("start "), started.and_then(|started| started.parse::<u64>().ok())) {
                (Some(recorded), Some(started)) => recorded == started,
                _ => true,
            }
        }
        _ => true,
    }
}

/// When git last recorded a change in the worktree at `folder`: its `HEAD`,
/// index or `HEAD`'s log, whichever is newest.
pub fn last_used(folder: &Path) -> Option<SystemTime> {
    let git_dir = git_out(folder, &["rev-parse", "--absolute-git-dir"])?;
    let git_dir = PathBuf::from(git_dir.trim());
    ["HEAD", "index", "logs/HEAD"]
        .iter()
        .filter_map(|file| std::fs::metadata(git_dir.join(file)).and_then(|meta| meta.modified()).ok())
        .max()
}

/// How much disk `folder` takes, in bytes, following no links; what can't
/// be read counts nothing.
pub fn disk_use(folder: &Path) -> u64 {
    let mut total = 0;
    // A file linked in several places (as build tools do) counts once.
    let mut linked = std::collections::HashSet::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            }
            if let Some(id) = hard_link(&meta)
                && !linked.insert(id)
            {
                continue;
            }
            total += allocated(&meta);
        }
    }
    total
}

#[cfg(unix)]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    meta.blocks() * 512
}

#[cfg(not(unix))]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    meta.len()
}

/// A file with more than one link, by its device and inode.
#[cfg(unix)]
fn hard_link(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    (meta.is_file() && meta.nlink() > 1).then(|| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn hard_link(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = crate::git::git_command();
    command.arg("-C").arg(dir).arg("--no-optional-locks").args(args);
    command.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null());
    command
}

fn git(dir: &Path, args: &[&str], path: Option<&Path>) -> std::io::Result<std::process::Output> {
    let mut command = command(dir, args);
    if let Some(path) = path {
        command.arg(path);
    }
    command.output()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git(dir, args, None).is_ok_and(|output| output.status.success())
}

fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let output = command(dir, args).stderr(Stdio::null()).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests;
