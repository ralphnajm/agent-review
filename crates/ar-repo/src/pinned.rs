//! Branch comparisons and the snapshots kept when reviews are requested.
//! A snapshot keeps the head alive for review history and comment anchors.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context as _, Result, bail};

use crate::changes::ChangedFile;
use crate::diff;
use crate::files::{BranchChanges, FileChange, WorkspaceInfo};
use crate::git::{COMMIT_FORMAT, Commit, DIFF_ARGS, Repo, WHOLE_FILE, parse_commit};

/// What stands for the version of a file the work deleted.
pub const DELETED: &str = "deleted";

/// The most commits a review lists.
const MAX_COMMITS: usize = 100;

/// The ref that keeps review `id`'s pinned head, such as `t12`.
pub fn head_ref(id: &str) -> String {
    format!("refs/agent-hub/reviews/{id}/head")
}

/// Keep the two exact objects of a hosted review under our refs. Explicit
/// destinations and an empty refmap ignore origin's configured tracking refs.
pub fn fetch_review(repo: &Repo, id: &str, head: &str, base: &str) -> Result<()> {
    let commit = |oid: &str| matches!(oid.len(), 40 | 64) && oid.bytes().all(|c| c.is_ascii_hexdigit());
    if !commit(head)
        || !commit(base)
        || !id.strip_prefix(['r', 'q']).is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    {
        bail!("Invalid pull request comparison");
    }
    let head_ref = head_ref(id);
    let base_ref = format!("refs/agent-hub/reviews/{id}/base");
    let ready = |reference: &str, oid: &str| repo.resolve(reference).is_ok_and(|there| there == oid);
    if ready(&head_ref, head) && ready(&base_ref, base) {
        return Ok(());
    }

    if repo.resolve(head).is_ok() && repo.resolve(base).is_ok() {
        let mut child = repo
            .command()
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Could not run git update-ref")?;
        if let Some(mut input) = child.stdin.take() {
            use std::io::Write as _;
            writeln!(input, "update {head_ref} {head}\nupdate {base_ref} {base}")?;
        }
        if !child.wait()?.success() {
            bail!("Couldn't keep the pull request commits");
        }
        return Ok(());
    }

    let output = repo
        .command()
        .args(["-c", "http.lowSpeedLimit=1", "-c", "http.lowSpeedTime=20"])
        .args([
            "fetch",
            "--atomic",
            "--no-tags",
            "--no-prune",
            "--no-prune-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            "--refmap=",
            "origin",
        ])
        .arg(format!("+{head}:{head_ref}"))
        .arg(format!("+{base}:{base_ref}"))
        .output()
        .context("Could not run git fetch")?;
    if !output.status.success() {
        // Git's output can include credentials from the configured origin URL.
        bail!("Couldn't fetch the pull request commits from origin");
    }
    Ok(())
}

/// A branch's committed work, pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    /// The tip of the local target branch when the comparison was taken.
    pub target_tip: String,
    /// Where the branch left its base branch.
    pub base: String,
    /// The branch's head commit.
    pub head: String,
    pub branch: Option<String>,
    pub base_branch: Option<String>,
    /// The files that differ, with their blob ids at `head` ([`DELETED`] for deleted ones).
    pub files: Vec<(String, String)>,
    /// The commits from `base` to `head`, newest first.
    pub commits: Vec<Commit>,
}

/// Why work can't be pinned.
#[derive(Debug)]
pub enum PinError {
    /// The folder isn't in a repository, or has no commit yet.
    NoCommits,
    Git(anyhow::Error),
}

impl std::fmt::Display for PinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCommits => f.write_str("There's no commit to review here yet."),
            Self::Git(err) => write!(f, "{err:#}"),
        }
    }
}

impl From<anyhow::Error> for PinError {
    fn from(err: anyhow::Error) -> Self {
        Self::Git(err)
    }
}

/// Pins the committed branch comparison when a review is requested or updated.
pub fn pin(info: &WorkspaceInfo, target: &str) -> Result<Pinned, PinError> {
    let root = info.root.as_ref().ok_or(PinError::NoCommits)?;
    let repo = Repo::discover(root)?;
    repo.head().ok_or(PinError::NoCommits)?;
    Ok(compare(&repo, info.branch.as_deref().ok_or(PinError::NoCommits)?, Some(target))?)
}

/// Pins the committed comparison of local branch `branch` of the repository at
/// `root` with `target`, whatever is checked out there.
pub fn pin_branch(root: &Path, branch: &str, target: &str) -> Result<Pinned, PinError> {
    let repo = Repo::discover(root)?;
    repo.head().ok_or(PinError::NoCommits)?;
    if !repo.has_ref(&format!("refs/heads/{branch}")) {
        return Err(PinError::Git(anyhow::anyhow!("There's no branch {branch} in {}.", repo.root.display())));
    }
    Ok(compare(&repo, branch, Some(target))?)
}

/// A legacy review starts following the thread's current branch. Only commits enter the comparison.
pub fn legacy(info: &WorkspaceInfo) -> Result<Option<Pinned>> {
    let (Some(root), Some(branch)) = (&info.root, &info.branch) else { return Ok(None) };
    compare(&Repo::discover(root)?, branch, None).map(Some)
}

fn compare(repo: &Repo, branch: &str, target: Option<&str>) -> Result<Pinned> {
    let base_branch = repo.review_base_branch(target)?;
    let (target_tip, head) = repo.review_tips(branch, &base_branch)?;
    let base = repo.merge_base(&target_tip, &head)?;
    Ok(Pinned {
        target_tip,
        files: repo.blobs_between(&base, &head)?,
        commits: repo.commits_between(&base, &head, MAX_COMMITS)?,
        base,
        head,
        branch: Some(branch.to_owned()),
        base_branch: Some(base_branch),
    })
}

impl Repo {
    /// Local branches to suggest when a new review did not name its target.
    pub fn review_targets(&self) -> Result<Vec<String>> {
        let output = self.command().args(["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads/"]).output()?;
        if !output.status.success() {
            bail!("Couldn't list branches: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        let mut branches: Vec<String> = String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect();
        if let Some(first) = self.main_branch().and_then(|main| branches.iter().position(|name| *name == main)) {
            branches[..=first].rotate_right(1);
        }
        Ok(branches)
    }

    /// The local branch a review merges into, and so compares with: `target`
    /// when it's a local branch, the local branch of a remote-tracking one
    /// (`origin/main` is `main`), or with no target, the local branch of the
    /// remote's default branch (or the repository's main branch, without a
    /// remote). Approving squashes into it, so a review shows what its merge adds.
    pub fn review_base_branch(&self, target: Option<&str>) -> Result<String> {
        let local = match target {
            None => self.main_branch().context("There's no default branch to merge into")?,
            Some(target) => self.local_branch_of(target)?,
        };
        if !self.has_ref(&format!("refs/heads/{local}")) {
            let from = target.filter(|target| *target != local).map(|target| format!(" from {target}"));
            bail!("There's no local branch {local} to merge into. Create it{} first.", from.unwrap_or_default());
        }
        Ok(local)
    }

    /// The local branch `target` names: itself, or the branch of the remote
    /// it tracks (following `origin/HEAD` to `origin/main`).
    fn local_branch_of(&self, target: &str) -> Result<String> {
        if self.has_ref(&format!("refs/heads/{target}")) {
            return Ok(target.to_owned());
        }
        let remote = format!("refs/remotes/{target}");
        if !self.has_ref(&remote) {
            bail!("No branch named {target}. Give a local or remote-tracking branch.");
        }
        let symbolic = self.command().args(["symbolic-ref", "--quiet", &remote]).output()?;
        let remote = if symbolic.status.success() {
            String::from_utf8_lossy(&symbolic.stdout).trim().to_owned()
        } else {
            remote
        };
        let tracked = remote.strip_prefix("refs/remotes/").context("Expected a remote-tracking branch")?;
        let (_, branch) = tracked.split_once('/').context("Expected a remote-tracking branch")?;
        Ok(branch.to_owned())
    }

    fn has_ref(&self, name: &str) -> bool {
        self.command()
            .args(["show-ref", "--verify", "--quiet", "--", name])
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The current committed three-dot comparison of `branch` with the newest
    /// tip of the local branch the review merges into
    /// ([`Repo::review_base_branch`] of `target`, see [`Repo::review_target`]):
    /// where the branch left it, and the branch's head.
    pub fn review_range(&self, branch: &str, target: &str) -> Result<(String, String)> {
        let base = self.review_base_branch(Some(target))?;
        let (target_tip, head) = self.review_tips(branch, &base)?;
        Ok((self.merge_base(&target_tip, &head)?, head))
    }

    /// The newest tip of the target and the head branch's, in that order.
    pub fn review_tips(&self, branch: &str, local_target: &str) -> Result<(String, String)> {
        Ok((self.review_target(local_target)?.0, self.resolve(&format!("refs/heads/{branch}"))?))
    }

    /// The newest tip of local target branch `local_target` and the ref it's
    /// read from: its remote-tracking branch when the local one is strictly
    /// behind it (a fetch moved the remote on), else the local branch itself.
    /// A review compares with this tip so it shows only its own branch's
    /// changes; approving still squashes into the local branch.
    pub fn review_target(&self, local_target: &str) -> Result<(String, String)> {
        let local = format!("refs/heads/{local_target}");
        let reference = self.upstream_ahead(local_target).unwrap_or(local);
        Ok((self.resolve(&reference)?, reference))
    }

    /// The remote-tracking branch of local `branch` (its upstream, or else
    /// `origin/<branch>`) when `branch` is strictly behind it: the remote has
    /// commits it doesn't, and it has none of its own.
    fn upstream_ahead(&self, branch: &str) -> Option<String> {
        let local = format!("refs/heads/{branch}");
        let upstream = self
            .command()
            .args(["rev-parse", "--quiet", "--symbolic-full-name", &format!("{local}@{{upstream}}")])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|name| name.starts_with("refs/remotes/"))
            .or_else(|| Some(format!("refs/remotes/origin/{branch}")).filter(|name| self.has_ref(name)))?;
        if self.resolve(&local).ok()? == self.resolve(&upstream).ok()? || !self.is_ancestor(&local, &upstream) {
            return None;
        }
        Some(upstream)
    }

    /// How many commits `target_tip` has that `head` doesn't; none at 0.
    pub fn behind_target(&self, head: &str, target_tip: &str) -> Option<usize> {
        let count = self.command().args(["rev-list", "--count", &format!("{head}..{target_tip}")]).output().ok()?;
        let commits: usize = String::from_utf8_lossy(&count.stdout).trim().parse().ok()?;
        (commits > 0).then_some(commits)
    }
}

/// Keeps `commit` alive in the repository at `root` under `name` (see [`head_ref`]).
pub fn keep(root: &Path, name: &str, commit: &str) -> Result<()> {
    Repo::discover(root)?.update_ref(name, commit)
}

/// Releases the head kept for a purged review.
pub fn forget(root: &Path, id: &str) -> Result<()> {
    let name = head_ref(id);
    let output = Repo::discover(root)?.command().args(["update-ref", "-d", "--end-of-options", &name]).output()?;
    if !output.status.success() {
        bail!("Couldn't remove {name}: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// What the commits from `base` to `head` changed in the repository at
/// `root`, as a pull request shows it.
pub fn changes(root: &Path, base: &str, head: &str) -> Result<BranchChanges> {
    let repo = Repo::discover(root)?;
    let patch = repo.patch_between(base, head)?;
    let mut diffs = diff::parse(&patch);
    diffs.sort_by(|a, b| a.path().cmp(b.path()));
    let files = diffs
        .iter()
        .map(|diff| FileChange {
            path: diff.path().to_owned(),
            kind: ChangedFile::of(diff).kind,
            additions: diff.additions,
            deletions: diff.deletions,
        })
        .collect();
    let commits = repo.commits_between(base, head, MAX_COMMITS)?;
    Ok(BranchChanges { base: base.to_owned(), forked: true, files, patch, commits })
}

/// The text of `path` at commit `head` in the repository at `root`; none
/// when it isn't there, or is too large to show.
pub fn text(root: &Path, head: &str, path: &str) -> Option<String> {
    Repo::discover(root).ok()?.commit_text(head, path).ok()?
}

/// The commit that put a review's work (`base` to `head`) on the local
/// branch it merges into ([`Repo::review_base_branch`] of `base_branch`), if
/// it's there: the head itself when the branch was merged or the base moved
/// up to it, or else a commit since `base` that makes the same change (a
/// squash-merge, a cherry-pick, a rebase of a single commit).
pub fn landed(root: &Path, base: &str, head: &str, base_branch: &str) -> Option<Commit> {
    let repo = Repo::discover(root).ok()?;
    if base == head {
        return None;
    }
    let tip = format!("refs/heads/{}", repo.review_base_branch(Some(base_branch)).ok()?);
    if repo.is_ancestor(head, &tip) {
        return repo.commit(head).ok();
    }
    let change = repo.patch_ids(&["diff", base, head]).into_iter().next()?.0;
    let range = format!("{base}..{tip}");
    let same = repo.patch_ids(&["log", "-p", "--no-merges", "--max-count=500", "--format=commit %H", &range]);
    let commit = same.into_iter().find(|(id, _)| *id == change)?.1;
    repo.commit(&commit).ok()
}

/// Checks the branch's current work rather than closing a review of a
/// moving branch when only its previously requested commit landed.
pub fn branch_landed(root: &Path, branch: &str, target: &str, original_base: &str) -> Option<Commit> {
    let repo = Repo::discover(root).ok()?;
    let (base, head) = repo.review_range(branch, target).ok()?;
    if base == head && repo.is_ancestor(original_base, &head) {
        return landed(root, original_base, &head, target);
    }
    landed(root, &base, &head, target)
}

impl Repo {
    /// The files that differ between commits `base` and `head`, with their
    /// blob ids at `head` ([`DELETED`] for those it doesn't have), by path.
    pub fn blobs_between(&self, base: &str, head: &str) -> Result<Vec<(String, String)>> {
        Ok(self.blob_pairs(base, head)?.into_iter().map(|(path, _, blob)| (path, blob)).collect())
    }

    /// The files that differ between commits `base` and `head` and were at
    /// `base`, with their blob ids there, by path.
    pub fn old_blobs_between(&self, base: &str, head: &str) -> Result<Vec<(String, String)>> {
        Ok(self.blob_pairs(base, head)?.into_iter().filter_map(|(path, old, _)| Some((path, old?))).collect())
    }

    /// The files that differ between commits `base` and `head`, with their
    /// blob ids at `base` (if they were there) and at `head` ([`DELETED`]
    /// for those it doesn't have), by path.
    fn blob_pairs(&self, base: &str, head: &str) -> Result<Vec<(String, Option<String>, String)>> {
        let output = self
            .command()
            .args(["diff-tree", "-r", "-z", "--no-renames", "--no-commit-id", "--end-of-options", base, head])
            .output()
            .context("Could not run git")?;
        if !output.status.success() {
            bail!("git diff-tree failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        // `:100644 100644 <old> <new> M\0<path>\0`, again and again.
        let mut fields = output.stdout.split(|byte| *byte == 0);
        let mut files = Vec::new();
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let meta = String::from_utf8_lossy(meta);
            let mut parts = meta.split_whitespace();
            let (Some(old), Some(blob), Some(status)) = (parts.nth(2), parts.next(), parts.next()) else { continue };
            let blob = if status.starts_with('D') { DELETED.to_owned() } else { blob.to_owned() };
            let old = (!status.starts_with('A')).then(|| old.to_owned());
            files.push((String::from_utf8_lossy(path).into_owned(), old, blob));
        }
        files.sort();
        Ok(files)
    }

    /// The commits from `base` to `head`, newest first, at most `limit`.
    pub fn commits_between(&self, base: &str, head: &str, limit: usize) -> Result<Vec<Commit>> {
        let limit = format!("--max-count={limit}");
        let range = format!("{base}..{head}");
        let output = self.command().args(["log", "-z", &limit, COMMIT_FORMAT, &range]).output()?;
        if !output.status.success() {
            bail!("git log failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(output.stdout.split(|b| *b == 0).filter_map(parse_commit).collect())
    }

    /// The changes from commit `base` to commit `head` as one patch, each
    /// file whole as context.
    pub fn patch_between(&self, base: &str, head: &str) -> Result<String> {
        let output = self.command().args(DIFF_ARGS).args([WHOLE_FILE, base, head]).output()?;
        if !output.status.success() {
            bail!("git diff failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// The bytes of blob `id`.
    pub fn blob(&self, id: &str) -> Result<Vec<u8>> {
        if id.len() < 40 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("{id} isn't a blob id");
        }
        let output = self.command().args(["cat-file", "blob", id]).output().context("Could not run git")?;
        if !output.status.success() {
            bail!("There's no blob {id}: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(output.stdout)
    }

    /// Points the ref `name` at `commit`, making or moving it.
    pub fn update_ref(&self, name: &str, commit: &str) -> Result<()> {
        let output = self.command().args(["update-ref", "--end-of-options", name, commit]).output()?;
        if !output.status.success() {
            bail!("Couldn't keep {commit} as {name}: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(())
    }

    /// Whether `commit` is `of` or one of its ancestors.
    pub fn is_ancestor(&self, commit: &str, of: &str) -> bool {
        self.command()
            .args(["merge-base", "--is-ancestor", "--end-of-options", commit, of])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The patch ids of what `git <args>` prints (one diff, or a log with
    /// patches), each with its commit (zeros for a plain diff): what a change
    /// is, whatever lines it's on.
    fn patch_ids(&self, args: &[&str]) -> Vec<(String, String)> {
        use std::io::Write as _;
        let Ok(patch) = self.command().args(args).stderr(Stdio::null()).output() else { return Vec::new() };
        let ids = self.command().args(["patch-id", "--stable"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
        let Ok(mut ids) = ids else { return Vec::new() };
        if let Some(mut stdin) = ids.stdin.take() {
            // Written from a thread of its own: git prints ids while it reads.
            std::thread::spawn(move || {
                let _ = stdin.write_all(&patch.stdout);
            });
        }
        let Ok(output) = ids.wait_with_output() else { return Vec::new() };
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_once(' ').map(|(id, commit)| (id.to_owned(), commit.to_owned())))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn commit(dir: &Path, file: &str, text: &str, message: &str) -> String {
        std::fs::write(dir.join(file), text).unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// A repository with `main` and a branch `work` checked out, one commit ahead.
    fn repo() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        let start = commit(root, "a.txt", "one\ntwo\n", "Start");
        git(root, &["checkout", "-q", "-b", "work"]);
        let head = commit(root, "a.txt", "one\ntwo\nthree\n", "Add three");
        (dir, start, head)
    }

    #[test]
    fn a_branch_is_pinned_whatever_is_checked_out() {
        let (dir, start, head) = repo();
        let root = dir.path();
        git(root, &["checkout", "-q", "main"]);
        let pinned = pin_branch(root, "work", "main").unwrap();
        assert_eq!((pinned.head, pinned.base, pinned.branch.as_deref()), (head, start, Some("work")));
        assert_eq!(pinned.files.len(), 1);
        let missing = pin_branch(root, "nope", "main").unwrap_err().to_string();
        assert!(missing.contains("There's no branch nope"), "{missing}");
    }

    #[test]
    fn work_that_reached_the_base_branch_is_found_there() {
        let (dir, start, head) = repo();
        let root = dir.path();
        let second = commit(root, "b.txt", "new\n", "Add b");
        assert_eq!(landed(root, &start, &second, "main"), None);
        // Main moves on, then takes the branch as one commit: the squash is found by what it changes.
        git(root, &["checkout", "-q", "main"]);
        commit(root, "c.txt", "elsewhere\n", "Something else");
        git(root, &["merge", "-q", "--squash", "work"]);
        git(root, &["commit", "-q", "-m", "Add three and b"]);
        let squash = git(root, &["rev-parse", "HEAD"]);
        let found = landed(root, &start, &second, "main").unwrap();
        assert_eq!((found.id.as_str(), found.subject.as_str()), (squash.as_str(), "Add three and b"));
        // Half the work isn't the work.
        assert_eq!(landed(root, &head, &second, "main"), None);
        // A branch merged as it is lands as its own head.
        git(root, &["checkout", "-q", "-b", "other"]);
        let other = commit(root, "d.txt", "more\n", "Add d");
        git(root, &["checkout", "-q", "main"]);
        git(root, &["merge", "-q", "--ff-only", "other"]);
        assert_eq!(landed(root, &squash, &other, "main").unwrap().id, other);
    }

    #[test]
    fn work_is_pinned_once_committed() {
        let (dir, start, head) = repo();
        let root = dir.path();
        let info = WorkspaceInfo::of(root);
        let pinned = pin(&info, "main").unwrap();
        assert_eq!((pinned.base.as_str(), pinned.head.as_str()), (start.as_str(), head.as_str()));
        assert_eq!(pinned.branch.as_deref(), Some("work"));
        assert_eq!(pinned.base_branch.as_deref(), Some("main"));
        assert_eq!(pinned.files, [("a.txt".to_owned(), git(root, &["rev-parse", "HEAD:a.txt"]))]);
        assert_eq!(pinned.commits.iter().map(|c| c.subject.as_str()).collect::<Vec<_>>(), ["Add three"]);
        std::fs::write(root.join("notes.txt"), "scratch\n").unwrap();
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(pin(&info, "main").unwrap(), pinned);
    }

    #[test]
    fn a_conflict_check_leaves_a_linked_worktree_and_its_object_store_alone() {
        let (dir, start, head) = repo();
        let root = dir.path();
        git(root, &["checkout", "-q", "main"]);
        let target = commit(root, "a.txt", "one\ntwo\nother\n", "Change the last line too");
        let linked = tempfile::tempdir().unwrap();
        let linked = linked.path();
        git(root, &["worktree", "add", linked.to_str().unwrap(), "work"]);
        let repo = Repo::discover(linked).unwrap();
        let objects = git(root, &["count-objects"]);
        let index_path = git(linked, &["rev-parse", "--path-format=absolute", "--git-path", "index"]);
        let index = std::fs::read(&index_path).unwrap();

        assert_eq!(repo.merge_conflicts(&start, &head).unwrap(), None);
        assert_eq!(repo.merge_conflicts(&target, &head).unwrap(), Some(vec!["a.txt".into()]));
        assert_eq!(git(root, &["count-objects"]), objects);
        assert_eq!(git(linked, &["rev-parse", "HEAD"]), head);
        assert_eq!(std::fs::read_to_string(linked.join("a.txt")).unwrap(), "one\ntwo\nthree\n");
        assert_eq!(std::fs::read(index_path).unwrap(), index);
    }

    /// `origin/main` at `commit`, and the remote's default branch.
    fn remote_main(root: &Path, commit: &str) {
        git(root, &["update-ref", "refs/remotes/origin/main", commit]);
        git(root, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    }

    fn paths(pinned: &Pinned) -> Vec<&str> {
        pinned.files.iter().map(|(path, _)| path.as_str()).collect()
    }

    #[test]
    fn reviews_compare_with_the_local_branch_they_merge_into_when_it_is_ahead_of_the_remote() {
        let (dir, start, _) = repo();
        let root = dir.path();
        remote_main(root, &start);
        // Two commits landed on local main and weren't pushed; the work starts from them.
        git(root, &["checkout", "-q", "main"]);
        commit(root, "landed.txt", "landed\n", "Landed work");
        let main = commit(root, "landed-too.txt", "landed too\n", "More landed work");
        git(root, &["checkout", "-q", "-b", "review"]);
        let head = commit(root, "work.txt", "work\n", "The work");
        let info = WorkspaceInfo::of(root);

        let snapshot = pin(&info, "main").unwrap();
        assert_eq!(snapshot.base_branch.as_deref(), Some("main"));
        assert_eq!((snapshot.base.as_str(), snapshot.head.as_str()), (main.as_str(), head.as_str()));
        assert_eq!(paths(&snapshot), ["work.txt"]);
        assert_eq!(snapshot.commits.iter().map(|c| c.subject.as_str()).collect::<Vec<_>>(), ["The work"]);
        // Naming the remote-tracking branch is naming the local one it lands in.
        assert_eq!(pin(&info, "origin/main").unwrap(), snapshot);
        assert_eq!(pin(&info, "origin/HEAD").unwrap(), snapshot);
        let repo = Repo::discover(root).unwrap();
        assert_eq!(repo.review_base_branch(Some("origin/main")).unwrap(), "main");
        assert_eq!(repo.review_target("main").unwrap().0, main, "ahead keeps the local tip");
        assert!(pin(&info, "main~0").is_err());
        assert!(pin(&info, "missing").is_err());

        // Approving squashes into local main, where the review then finds its work.
        git(root, &["checkout", "-q", "main"]);
        git(root, &["merge", "-q", "--squash", "review"]);
        git(root, &["commit", "-q", "-m", "Squash the work"]);
        let squash = git(root, &["rev-parse", "HEAD"]);
        assert_eq!(branch_landed(root, "review", "main", &snapshot.base).unwrap().id, squash);
        assert_eq!(landed(root, &snapshot.base, &snapshot.head, "origin/main").unwrap().id, squash);
    }

    #[test]
    fn a_branch_cut_from_the_remote_is_reviewed_as_only_its_own_commits_when_local_main_is_behind() {
        let (dir, old_main, _) = repo();
        let root = dir.path();
        git(root, &["checkout", "-q", "--detach", &old_main]);
        commit(root, "pulled.txt", "pulled\n", "Pulled work");
        let upstream = commit(root, "upstream.txt", "upstream\n", "Upstream work");
        remote_main(root, &upstream);
        git(root, &["checkout", "-q", "-b", "review"]);
        let first = commit(root, "work.txt", "first\n", "First change");
        let info = WorkspaceInfo::of(root);

        let snapshot = pin(&info, "main").unwrap();
        assert_eq!(snapshot.base_branch.as_deref(), Some("main"));
        assert_eq!((snapshot.base.as_str(), snapshot.head.as_str()), (upstream.as_str(), first.as_str()));
        assert_eq!(snapshot.target_tip, upstream);
        assert_eq!(paths(&snapshot), ["work.txt"]);
        assert_eq!(snapshot.commits.iter().map(|c| c.subject.as_str()).collect::<Vec<_>>(), ["First change"]);
        let repo = Repo::discover(root).unwrap();
        assert_eq!(repo.review_target("main").unwrap(), (upstream.clone(), "refs/remotes/origin/main".into()));
        assert_eq!(repo.behind_target(&first, &upstream), None);

        // The live range follows, and so do later commits.
        let second = commit(root, "follow-up.txt", "second\n", "Second change");
        assert_eq!(repo.review_range("review", "origin/main").unwrap(), (upstream.clone(), second.clone()));
        assert_eq!(repo.review_range("review", "main").unwrap(), (upstream.clone(), second));

        // Local main ahead of the remote, or diverged from it, keeps the local tip; so does no remote.
        git(root, &["update-ref", "refs/heads/main", &first]);
        assert_eq!(repo.review_target("main").unwrap(), (first.clone(), "refs/heads/main".into()));
        git(root, &["update-ref", "refs/heads/main", &old_main]);
        let diverged =
            git(root, &["commit-tree", "-p", &old_main, "-m", "Local only", &format!("{old_main}^{{tree}}")]);
        git(root, &["update-ref", "refs/heads/main", &diverged]);
        assert_eq!(repo.review_target("main").unwrap().0, diverged);
        git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
        assert_eq!(repo.review_target("main").unwrap(), (diverged, "refs/heads/main".into()));
    }

    #[test]
    fn a_branch_behind_the_target_reports_how_far_and_a_rebase_moves_the_base() {
        let (dir, old_main, _) = repo();
        let root = dir.path();
        git(root, &["checkout", "-q", "-b", "review", &old_main]);
        let first = commit(root, "work.txt", "first\n", "First change");
        // The target moves on by two commits.
        git(root, &["checkout", "-q", "main"]);
        commit(root, "m1.txt", "m1\n", "Main one");
        let main = commit(root, "m2.txt", "m2\n", "Main two");
        git(root, &["checkout", "-q", "review"]);
        let info = WorkspaceInfo::of(root);
        let repo = Repo::discover(root).unwrap();

        let snapshot = pin(&info, "main").unwrap();
        assert_eq!((snapshot.base.as_str(), snapshot.head.as_str()), (old_main.as_str(), first.as_str()));
        assert_eq!(paths(&snapshot), ["work.txt"]);
        assert_eq!(snapshot.target_tip, main);
        assert_eq!(repo.behind_target(&snapshot.head, &snapshot.target_tip), Some(2));

        // After a rebase, the base is the new tip and nothing is behind.
        git(root, &["rebase", "-q", "main"]);
        let rebased = git(root, &["rev-parse", "HEAD"]);
        assert_eq!(repo.review_range("review", "main").unwrap(), (main.clone(), rebased.clone()));
        let again = pin(&info, "main").unwrap();
        assert_eq!((again.base.as_str(), paths(&again)), (main.as_str(), vec!["work.txt"]));
        assert_eq!(repo.behind_target(&rebased, &again.target_tip), None);
    }

    #[test]
    fn a_branch_merged_on_the_remote_has_an_empty_range_against_it() {
        let (dir, old_main, head) = repo();
        let root = dir.path();
        remote_main(root, &head);
        git(root, &["update-ref", "refs/heads/main", &old_main]);
        let repo = Repo::discover(root).unwrap();
        let (base, tip) = repo.review_range("work", "main").unwrap();
        assert_eq!((base, tip), (head.clone(), head));
    }

    #[test]
    fn a_review_needs_the_local_branch_it_merges_into() {
        let (dir, start, _) = repo();
        let root = dir.path();
        git(root, &["update-ref", "refs/remotes/origin/release", &start]);
        let repo = Repo::discover(root).unwrap();
        let err = repo.review_base_branch(Some("origin/release")).unwrap_err().to_string();
        assert_eq!(err, "There's no local branch release to merge into. Create it from origin/release first.");
        // Without a remote, the repository's main branch.
        assert_eq!(repo.review_base_branch(None).unwrap(), "main");
    }

    #[test]
    fn a_legacy_review_migrates_to_an_empty_pair_when_only_uncommitted_work_exists() {
        let (dir, main, _) = repo();
        let root = dir.path();
        git(root, &["reset", "-q", "--hard", &main]);
        let upstream = commit(root, "upstream.txt", "upstream\n", "Upstream work");
        remote_main(root, &upstream);
        git(root, &["reset", "-q", "--hard", &main]);
        std::fs::write(root.join("a.txt"), "uncommitted\n").unwrap();

        let snapshot = legacy(&WorkspaceInfo::of(root)).unwrap().unwrap();
        assert_eq!(snapshot.branch.as_deref(), Some("work"));
        assert_eq!(snapshot.base_branch.as_deref(), Some("main"));
        assert_eq!((snapshot.base, snapshot.head), (main.clone(), main));
        assert!(snapshot.files.is_empty() && snapshot.commits.is_empty());
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "uncommitted\n");
    }

    #[test]
    fn the_pinned_head_survives_a_rebase_and_an_update_pins_the_new_one() {
        let (dir, start, head) = repo();
        let root = dir.path();
        let pinned = pin(&WorkspaceInfo::of(root), "main").unwrap();
        keep(root, &head_ref("t7"), &pinned.head).unwrap();
        // The work lands in main, and the branch is rebased onto it: nothing of its own is left.
        git(root, &["checkout", "-q", "main"]);
        git(root, &["cherry-pick", &head]);
        git(root, &["checkout", "-q", "work"]);
        git(root, &["rebase", "-q", "main"]);
        git(root, &["reflog", "expire", "--expire=now", "--all"]);
        git(root, &["gc", "-q", "--prune=now"]);
        assert_eq!(git(root, &["rev-parse", "HEAD"]), git(root, &["rev-parse", "main"]));
        assert_eq!(pin(&WorkspaceInfo::of(root), "main").unwrap().files, Vec::<(String, String)>::new());
        // The review still shows what it was asked for.
        assert_eq!(git(root, &["rev-parse", &head_ref("t7")]), head);
        let shown = changes(root, &pinned.base, &pinned.head).unwrap();
        assert_eq!(shown.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
        assert!(shown.patch.contains("+three"), "{}", shown.patch);
        assert_eq!((shown.base.as_str(), shown.commits.len()), (start.as_str(), 1));
        assert_eq!(text(root, &head, "a.txt").as_deref(), Some("one\ntwo\nthree\n"));

        // More work, asked again: the ref moves to the new head.
        let next = commit(root, "b.txt", "new\n", "Add b");
        let again = pin(&WorkspaceInfo::of(root), "main").unwrap();
        assert_eq!(again.head, next);
        keep(root, &head_ref("t7"), &again.head).unwrap();
        assert_eq!(git(root, &["rev-parse", &head_ref("t7")]), next);
        assert_eq!(again.files.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(), ["b.txt"]);
    }
}
