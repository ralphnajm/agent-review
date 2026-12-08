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

/// A branch's committed work, pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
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
pub fn pin(info: &WorkspaceInfo, target: Option<&str>) -> Result<Pinned, PinError> {
    let root = info.root.as_ref().ok_or(PinError::NoCommits)?;
    let repo = Repo::discover(root)?;
    repo.head().ok_or(PinError::NoCommits)?;
    Ok(compare(&repo, info.branch.as_deref().ok_or(PinError::NoCommits)?, target)?)
}

/// A legacy review starts following the thread's current branch. Only commits enter the comparison.
pub fn legacy(info: &WorkspaceInfo) -> Result<Option<Pinned>> {
    let (Some(root), Some(branch)) = (&info.root, &info.branch) else { return Ok(None) };
    compare(&Repo::discover(root)?, branch, None).map(Some)
}

fn compare(repo: &Repo, branch: &str, target: Option<&str>) -> Result<Pinned> {
    let target =
        target.map(str::to_owned).or_else(|| repo.default_review_target()).context("No default base branch")?;
    let (base, head) = repo.review_range(branch, &target)?;
    Ok(Pinned {
        files: repo.blobs_between(&base, &head)?,
        commits: repo.commits_between(&base, &head, MAX_COMMITS)?,
        base,
        head,
        branch: Some(branch.to_owned()),
        base_branch: Some(target),
    })
}

impl Repo {
    fn default_review_target(&self) -> Option<String> {
        let output = self.command().args(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]).output().ok()?;
        if output.status.success()
            && let Some(target) = String::from_utf8_lossy(&output.stdout).trim().strip_prefix("refs/remotes/")
            && self.review_target_ref(target).is_ok()
        {
            return Some(target.to_owned());
        }
        self.main_branch()
    }

    /// The local or remote-tracking ref explicitly named by a review.
    pub fn review_target_ref(&self, target: &str) -> Result<String> {
        [format!("refs/heads/{target}"), format!("refs/remotes/{target}")]
            .into_iter()
            .find(|name| {
                self.command()
                    .args(["show-ref", "--verify", "--quiet", "--", name])
                    .status()
                    .is_ok_and(|status| status.success())
            })
            .with_context(|| format!("No branch named {target}. Give a local or remote-tracking branch."))
    }

    /// The current committed three-dot comparison between the review's branches.
    pub fn review_range(&self, branch: &str, target: &str) -> Result<(String, String)> {
        let head = self.resolve(&format!("refs/heads/{branch}"))?;
        let target = self.review_target_ref(target)?;
        Ok((self.merge_base(&target, &head)?, head))
    }

    /// The local checkout for a squash into this target. Remote-tracking refs
    /// are compared as-is and their corresponding local branch is where the agent commits.
    pub fn review_merge_branch(&self, target: &str) -> Result<String> {
        let reference = self.review_target_ref(target)?;
        if let Some(local) = reference.strip_prefix("refs/heads/") {
            return Ok(local.to_owned());
        }
        let symbolic = self.command().args(["symbolic-ref", "--quiet", &reference]).output()?;
        let reference = if symbolic.status.success() {
            String::from_utf8_lossy(&symbolic.stdout).trim().to_owned()
        } else {
            reference
        };
        let remote_branch = reference.strip_prefix("refs/remotes/").context("Expected a remote-tracking branch")?;
        let (_, branch) = remote_branch.split_once('/').context("Expected a remote-tracking branch")?;
        Ok(branch.to_owned())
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

/// The commit that put a review's work (`base` to `head`) on
/// `base_branch`, if it's there: the head
/// itself when the branch was merged or the base moved up to it, or else a
/// commit since `base` that makes the same change (a squash-merge, a
/// cherry-pick, a rebase of a single commit).
pub fn landed(root: &Path, base: &str, head: &str, base_branch: &str) -> Option<Commit> {
    let repo = Repo::discover(root).ok()?;
    if base == head {
        return None;
    }
    let target = repo.review_target_ref(base_branch).ok()?;
    let local = repo.review_merge_branch(base_branch).ok()?;
    let local = format!("refs/heads/{local}");
    let tips = std::iter::once(target.as_str())
        .chain((target != local && repo.is_ancestor(&target, &local)).then_some(local.as_str()));
    let tips: Vec<_> = tips.collect();
    if tips.iter().any(|tip| repo.is_ancestor(head, tip)) {
        return repo.commit(head).ok();
    }
    let change = repo.patch_ids(&["diff", base, head]).into_iter().next()?.0;
    tips.iter().find_map(|tip| {
        let range = format!("{base}..{tip}");
        let same = repo.patch_ids(&["log", "-p", "--no-merges", "--max-count=500", "--format=commit %H", &range]);
        let commit = same.into_iter().find(|(id, _)| *id == change)?.1;
        repo.commit(&commit).ok()
    })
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
            let (Some(blob), Some(status)) = (parts.nth(3), parts.next()) else { continue };
            let blob = if status.starts_with('D') { DELETED.to_owned() } else { blob.to_owned() };
            files.push((String::from_utf8_lossy(path).into_owned(), blob));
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
        let pinned = pin(&info, None).unwrap();
        assert_eq!((pinned.base.as_str(), pinned.head.as_str()), (start.as_str(), head.as_str()));
        assert_eq!(pinned.branch.as_deref(), Some("work"));
        assert_eq!(pinned.base_branch.as_deref(), Some("main"));
        assert_eq!(pinned.files, [("a.txt".to_owned(), git(root, &["rev-parse", "HEAD:a.txt"]))]);
        assert_eq!(pinned.commits.iter().map(|c| c.subject.as_str()).collect::<Vec<_>>(), ["Add three"]);
        std::fs::write(root.join("notes.txt"), "scratch\n").unwrap();
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(pin(&info, None).unwrap(), pinned);
    }

    #[test]
    fn reviews_default_to_the_remote_default_and_follow_the_current_branch_refs() {
        let (dir, old_main, _) = repo();
        let root = dir.path();
        git(root, &["checkout", "-q", "--detach", &old_main]);
        let upstream = commit(root, "upstream.txt", "upstream\n", "Upstream work");
        git(root, &["update-ref", "refs/remotes/origin/main", &upstream]);
        git(root, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        git(root, &["checkout", "-q", "-b", "review"]);
        let first = commit(root, "work.txt", "first\n", "First change");
        let info = WorkspaceInfo::of(root);

        let snapshot = pin(&info, None).unwrap();
        assert_eq!(snapshot.base_branch.as_deref(), Some("origin/main"));
        assert_eq!(snapshot.base, upstream);
        assert_eq!(snapshot.head, first);
        assert_eq!(snapshot.files.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(), ["work.txt"]);

        let local = pin(&info, Some("main")).unwrap();
        assert_eq!(local.base, old_main);
        assert_eq!(local.files.len(), 2);
        assert!(pin(&info, Some("main~0")).is_err());
        assert!(pin(&info, Some("missing")).is_err());

        let second = commit(root, "follow-up.txt", "second\n", "Second change");
        std::fs::write(root.join("upstream.txt"), "uncommitted\n").unwrap();
        let repo = Repo::discover(root).unwrap();
        assert_eq!(repo.review_merge_branch("origin/HEAD").unwrap(), "main");
        let (base, head) = repo.review_range("review", "origin/main").unwrap();
        assert_eq!((&base, &head), (&upstream, &second));
        let shown = changes(root, &base, &head).unwrap();
        assert_eq!(
            shown.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(),
            ["follow-up.txt", "work.txt"]
        );
        assert_eq!(snapshot.head, first);

        // Moving the target up to the first change removes it from the comparison.
        git(root, &["update-ref", "refs/remotes/origin/main", &first]);
        let (base, head) = repo.review_range("review", "origin/main").unwrap();
        assert_eq!(base, first);
        assert_eq!(changes(root, &base, &head).unwrap().files[0].path, "follow-up.txt");
        assert!(branch_landed(root, "review", "origin/main", &upstream).is_none());
    }

    #[test]
    fn a_legacy_review_migrates_to_an_empty_pair_when_only_uncommitted_work_exists() {
        let (dir, main, _) = repo();
        let root = dir.path();
        git(root, &["reset", "-q", "--hard", &main]);
        let upstream = commit(root, "upstream.txt", "upstream\n", "Upstream work");
        git(root, &["update-ref", "refs/remotes/origin/main", &upstream]);
        git(root, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        std::fs::write(root.join("upstream.txt"), "uncommitted\n").unwrap();

        let snapshot = legacy(&WorkspaceInfo::of(root)).unwrap().unwrap();
        assert_eq!(snapshot.branch.as_deref(), Some("work"));
        assert_eq!(snapshot.base_branch.as_deref(), Some("origin/main"));
        assert_eq!((snapshot.base, snapshot.head), (upstream.clone(), upstream));
        assert!(snapshot.files.is_empty() && snapshot.commits.is_empty());
        assert_eq!(std::fs::read_to_string(root.join("upstream.txt")).unwrap(), "uncommitted\n");
    }

    #[test]
    fn the_pinned_head_survives_a_rebase_and_an_update_pins_the_new_one() {
        let (dir, start, head) = repo();
        let root = dir.path();
        let pinned = pin(&WorkspaceInfo::of(root), None).unwrap();
        keep(root, &head_ref("t7"), &pinned.head).unwrap();
        // The work lands in main, and the branch is rebased onto it: nothing of its own is left.
        git(root, &["checkout", "-q", "main"]);
        git(root, &["cherry-pick", &head]);
        git(root, &["checkout", "-q", "work"]);
        git(root, &["rebase", "-q", "main"]);
        git(root, &["reflog", "expire", "--expire=now", "--all"]);
        git(root, &["gc", "-q", "--prune=now"]);
        assert_eq!(git(root, &["rev-parse", "HEAD"]), git(root, &["rev-parse", "main"]));
        assert_eq!(pin(&WorkspaceInfo::of(root), None).unwrap().files, Vec::<(String, String)>::new());
        // The review still shows what it was asked for.
        assert_eq!(git(root, &["rev-parse", &head_ref("t7")]), head);
        let shown = changes(root, &pinned.base, &pinned.head).unwrap();
        assert_eq!(shown.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
        assert!(shown.patch.contains("+three"), "{}", shown.patch);
        assert_eq!((shown.base.as_str(), shown.commits.len()), (start.as_str(), 1));
        assert_eq!(text(root, &head, "a.txt").as_deref(), Some("one\ntwo\nthree\n"));

        // More work, asked again: the ref moves to the new head.
        let next = commit(root, "b.txt", "new\n", "Add b");
        let again = pin(&WorkspaceInfo::of(root), None).unwrap();
        assert_eq!(again.head, next);
        keep(root, &head_ref("t7"), &again.head).unwrap();
        assert_eq!(git(root, &["rev-parse", &head_ref("t7")]), next);
        assert_eq!(again.files.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(), ["b.txt"]);
    }
}
