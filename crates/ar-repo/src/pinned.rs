//! What a review shows, pinned: the head commit of the work's branch against
//! where it left its base branch, both taken when the review is asked for
//! or updated, so a rebase, a reset or a merge afterwards changes nothing
//! of it. The head is kept alive by a ref of the app's own
//! (`refs/agent-hub/reviews/<id>/head`), which `git gc` respects.
//!
//! Reviews from before they were pinned recorded the blob ids of their
//! files instead; [`recover`] finds the commit that had them, or builds one
//! from them.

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
    /// Tracked files have changes that aren't committed, on this branch.
    Uncommitted {
        branch: Option<String>,
    },
    /// The folder isn't in a repository, or has no commit yet.
    NoCommits,
    Git(anyhow::Error),
}

impl std::fmt::Display for PinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Uncommitted { branch } => {
                let branch = branch.as_deref().unwrap_or("your branch");
                write!(f, "Commit your work to {branch} first; reviews show committed work.")
            }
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

/// Pins the work committed on the branch checked out in `info`'s folder:
/// its head against where it left its base branch (on the base branch
/// itself, against what its remote has). Refuses while tracked files have
/// uncommitted changes: a review shows committed work.
pub fn pin(info: &WorkspaceInfo) -> Result<Pinned, PinError> {
    let root = info.root.as_ref().ok_or(PinError::NoCommits)?;
    let repo = Repo::discover(root)?;
    let head = repo.head().ok_or(PinError::NoCommits)?;
    if repo.has_uncommitted_tracked_changes()? {
        return Err(PinError::Uncommitted { branch: info.branch.clone() });
    }
    let on_base = info.branch.is_none() || info.branch == info.base_branch;
    let from = match &info.base_branch {
        Some(base) if !on_base => Some(base.clone()),
        Some(base) => Some(format!("refs/remotes/origin/{base}")).filter(|remote| repo.resolve(remote).is_ok()),
        None => None,
    };
    let base = from.and_then(|from| repo.merge_base(&from, &head).ok()).unwrap_or_else(|| head.clone());
    Ok(Pinned {
        files: repo.blobs_between(&base, &head)?,
        commits: repo.commits_between(&base, &head, MAX_COMMITS)?,
        base,
        head,
        branch: info.branch.clone(),
        base_branch: info.base_branch.clone(),
    })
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

/// The commit that put a review's pinned work (`base` to `head`) on
/// `base_branch` (as it is here, or on its remote), if it's there: the head
/// itself when the branch was merged or the base moved up to it, or else a
/// commit since `base` that makes the same change (a squash-merge, a
/// cherry-pick, a rebase of a single commit).
pub fn landed(root: &Path, base: &str, head: &str, base_branch: &str) -> Option<Commit> {
    let repo = Repo::discover(root).ok()?;
    if base == head {
        return None;
    }
    let tips: Vec<String> = [base_branch.to_owned(), format!("refs/remotes/origin/{base_branch}")]
        .into_iter()
        .filter(|tip| repo.resolve(tip).is_ok())
        .collect();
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

/// Finds what a review from before reviews were pinned showed, from the
/// blob ids it recorded for its files (`blobs`: path and blob id): the
/// commit whose tree has them all, among every branch, remote and reflog
/// (so a commit a rebase dropped is still found), against its parent, or
/// against where it left the base branch when it isn't in it. Without such
/// a commit, one is made from the recorded blobs on top of the base branch
/// as it was at `asked` (Unix seconds), so they still show against it.
/// Nothing when the blobs are gone too. `label` names the review in that
/// commit's message.
pub fn recover(info: &WorkspaceInfo, blobs: &[(String, String)], asked: i64, label: &str) -> Result<Option<Pinned>> {
    let Some(root) = &info.root else { return Ok(None) };
    let repo = Repo::discover(root)?;
    if blobs.is_empty() {
        return Ok(None);
    }
    let base_branch = info.base_branch.clone();
    let in_base = |commit: &str| {
        base_branch.as_ref().is_some_and(|base| {
            [format!("refs/remotes/origin/{base}"), base.clone()].iter().any(|branch| repo.is_ancestor(commit, branch))
        })
    };
    let mut candidates: Vec<String> = Vec::new();
    for (path, blob) in blobs.iter().filter(|(_, blob)| blob != DELETED) {
        for commit in repo.commits_with_blob(path, blob) {
            if !candidates.contains(&commit) {
                candidates.push(commit);
            }
        }
    }
    let mut matching: Vec<String> = candidates.into_iter().filter(|commit| repo.tree_has(commit, blobs)).collect();
    // The one that's in the base branch, when the work landed there.
    matching.sort_by_key(|commit| !in_base(commit));
    let pinned = |base: String, head: String| -> Result<Pinned> {
        Ok(Pinned {
            files: repo.blobs_between(&base, &head)?,
            commits: repo.commits_between(&base, &head, MAX_COMMITS)?,
            base,
            head,
            branch: info.branch.clone(),
            base_branch: base_branch.clone(),
        })
    };
    if let Some(head) = matching.into_iter().next() {
        let parent = repo.parent_or_empty(&head);
        let base = match &base_branch {
            Some(base) if !in_base(&head) => repo.merge_base(base, &head).ok().filter(|fork| *fork != head),
            _ => None,
        };
        return pinned(base.unwrap_or(parent), head).map(Some);
    }
    if blobs.iter().any(|(_, blob)| blob != DELETED && !repo.has_object(blob)) {
        return Ok(None);
    }
    let Some(base) = base_branch
        .as_ref()
        .and_then(|branch| repo.commit_before(branch, asked))
        .or_else(|| base_branch.as_ref().and_then(|branch| repo.merge_base(branch, &repo.head()?).ok()))
        .or_else(|| repo.head())
    else {
        return Ok(None);
    };
    let head = repo.commit_with_blobs(&base, blobs, &format!("{label}, as it was asked for"))?;
    pinned(base, head).map(Some)
}

impl Repo {
    /// Whether tracked files have changes that aren't committed.
    pub fn has_uncommitted_tracked_changes(&self) -> Result<bool> {
        let output = self.command().args(["status", "--porcelain", "--untracked-files=no"]).output()?;
        if !output.status.success() {
            bail!("git status failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(!output.stdout.is_empty())
    }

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

    /// Whether the repository still has the object `id`.
    pub fn has_object(&self, id: &str) -> bool {
        self.command()
            .args(["cat-file", "-e", "--end-of-options", id])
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

    /// The commits that brought `path` to the version `blob` or took it from
    /// there, among every ref and reflog, newest first.
    fn commits_with_blob(&self, path: &str, blob: &str) -> Vec<String> {
        if blob.is_empty() || !blob.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Vec::new();
        }
        let find = format!("--find-object={blob}");
        let output = self.command().args(["log", "--all", "--reflog", "--format=%H", &find, "--", path]).output();
        let Ok(output) = output else { return Vec::new() };
        String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect()
    }

    /// Whether `commit`'s tree has each of `blobs` (path and blob id) as it is.
    fn tree_has(&self, commit: &str, blobs: &[(String, String)]) -> bool {
        blobs.iter().all(|(path, blob)| {
            let output = self
                .command()
                .args(["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{commit}:{path}")])
                .output();
            let found = output.ok().filter(|output| output.status.success());
            let found = found.map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
            if blob == DELETED { found.is_none() } else { found.as_deref() == Some(blob) }
        })
    }

    /// The last commit of `branch` made before `time` (Unix seconds).
    fn commit_before(&self, branch: &str, time: i64) -> Option<String> {
        let before = format!("--before={time}");
        let output = self.command().args(["rev-list", "-1", &before, "--end-of-options", branch]).output().ok()?;
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (output.status.success() && !id.is_empty()).then_some(id)
    }

    /// Makes a commit on top of `base` whose tree is `base`'s with `blobs`
    /// (path and blob id, [`DELETED`] to remove) in place; its id. Touches
    /// neither the index nor the working directory.
    fn commit_with_blobs(&self, base: &str, blobs: &[(String, String)], message: &str) -> Result<String> {
        // A scratch index: git makes the file.
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let index_path = std::env::temp_dir().join(format!("agent-hub-{}-{nanos}.index", std::process::id()));
        let git = |args: &[&str]| -> Result<String> {
            let output = self
                .command()
                .env("GIT_INDEX_FILE", &index_path)
                .args([
                    "-c",
                    "user.name=Agent Hub",
                    "-c",
                    "user.email=agent-hub@localhost",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()?;
            if !output.status.success() {
                bail!("git {} failed: {}", args[0], String::from_utf8_lossy(&output.stderr).trim());
            }
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        let made = (|| {
            git(&["read-tree", base])?;
            for (path, blob) in blobs {
                if blob == DELETED {
                    git(&["update-index", "--force-remove", "--", path])?;
                } else {
                    git(&["update-index", "--add", "--cacheinfo", &format!("100644,{blob},{path}")])?;
                }
            }
            let tree = git(&["write-tree"])?;
            git(&["commit-tree", &tree, "-p", base, "-m", message])
        })();
        let _ = std::fs::remove_file(&index_path);
        made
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
        let pinned = pin(&info).unwrap();
        assert_eq!((pinned.base.as_str(), pinned.head.as_str()), (start.as_str(), head.as_str()));
        assert_eq!(pinned.branch.as_deref(), Some("work"));
        assert_eq!(pinned.files, [("a.txt".to_owned(), git(root, &["rev-parse", "HEAD:a.txt"]))]);
        assert_eq!(pinned.commits.iter().map(|c| c.subject.as_str()).collect::<Vec<_>>(), ["Add three"]);
        // Untracked files don't stand in the way; changes to tracked ones do, and say what to do.
        std::fs::write(root.join("notes.txt"), "scratch\n").unwrap();
        assert!(pin(&info).is_ok());
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let refused = pin(&info).unwrap_err();
        assert!(matches!(&refused, PinError::Uncommitted { branch } if branch.as_deref() == Some("work")));
        assert_eq!(refused.to_string(), "Commit your work to work first; reviews show committed work.");
    }

    #[test]
    fn the_pinned_head_survives_a_rebase_and_an_update_pins_the_new_one() {
        let (dir, start, head) = repo();
        let root = dir.path();
        let pinned = pin(&WorkspaceInfo::of(root)).unwrap();
        keep(root, &head_ref("t7"), &pinned.head).unwrap();
        // The work lands in main, and the branch is rebased onto it: nothing of its own is left.
        git(root, &["checkout", "-q", "main"]);
        git(root, &["cherry-pick", &head]);
        git(root, &["checkout", "-q", "work"]);
        git(root, &["rebase", "-q", "main"]);
        git(root, &["reflog", "expire", "--expire=now", "--all"]);
        git(root, &["gc", "-q", "--prune=now"]);
        assert_eq!(git(root, &["rev-parse", "HEAD"]), git(root, &["rev-parse", "main"]));
        assert_eq!(pin(&WorkspaceInfo::of(root)).unwrap().files, Vec::<(String, String)>::new());
        // The review still shows what it was asked for.
        assert_eq!(git(root, &["rev-parse", &head_ref("t7")]), head);
        let shown = changes(root, &pinned.base, &pinned.head).unwrap();
        assert_eq!(shown.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
        assert!(shown.patch.contains("+three"), "{}", shown.patch);
        assert_eq!((shown.base.as_str(), shown.commits.len()), (start.as_str(), 1));
        assert_eq!(text(root, &head, "a.txt").as_deref(), Some("one\ntwo\nthree\n"));

        // More work, asked again: the ref moves to the new head.
        let next = commit(root, "b.txt", "new\n", "Add b");
        let again = pin(&WorkspaceInfo::of(root)).unwrap();
        assert_eq!(again.head, next);
        keep(root, &head_ref("t7"), &again.head).unwrap();
        assert_eq!(git(root, &["rev-parse", &head_ref("t7")]), next);
        assert_eq!(again.files.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(), ["b.txt"]);
    }

    #[test]
    fn a_review_whose_commit_a_rebase_dropped_is_recovered_from_its_blobs() {
        let (dir, _, head) = repo();
        let root = dir.path();
        let blob = git(root, &["rev-parse", "HEAD:a.txt"]);
        let blobs = vec![("a.txt".to_owned(), blob.clone())];
        // It landed upstream as another commit; the branch was rebased, dropping its own.
        git(root, &["checkout", "-q", "main"]);
        let before = git(root, &["rev-parse", "HEAD"]);
        git(root, &["cherry-pick", &head]);
        let landed = git(root, &["rev-parse", "HEAD"]);
        commit(root, "later.txt", "later\n", "Later work");
        git(root, &["checkout", "-q", "work"]);
        git(root, &["rebase", "-q", "main"]);
        let info = WorkspaceInfo::of(root);
        assert_eq!(pin(&info).unwrap().files, Vec::<(String, String)>::new());

        let found = recover(&info, &blobs, 0, "Review t71").unwrap().expect("its commit");
        // The commit in main, against its parent.
        assert_eq!((found.head.as_str(), found.base.as_str()), (landed.as_str(), before.as_str()));
        assert_eq!(found.files, blobs);
        let shown = changes(root, &found.base, &found.head).unwrap();
        assert!(shown.patch.contains("+three"));
    }

    #[test]
    fn a_dropped_commit_is_found_in_the_reflog_and_blobs_alone_still_show() {
        let (dir, start, head) = repo();
        let root = dir.path();
        let blob = git(root, &["rev-parse", "HEAD:a.txt"]);
        let blobs = vec![("a.txt".to_owned(), blob.clone())];
        // Reset away: only the reflog has the commit.
        git(root, &["reset", "-q", "--hard", "main"]);
        let info = WorkspaceInfo::of(root);
        let found = recover(&info, &blobs, 0, "Review t3").unwrap().expect("the commit in the reflog");
        assert_eq!((found.head.as_str(), found.base.as_str()), (head.as_str(), start.as_str()));

        // The reflog gone too, but the blob there: a commit is made from it on the base.
        git(root, &["reflog", "expire", "--expire=now", "--all"]);
        let now = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs())
            .unwrap();
        let made = recover(&info, &blobs, now + 60, "Review t3").unwrap().expect("a commit from the blobs");
        assert_eq!(made.base, start);
        assert_ne!(made.head, head);
        assert_eq!(made.files, blobs);
        assert!(changes(root, &made.base, &made.head).unwrap().patch.contains("+three"));
        assert_eq!(git(root, &["status", "--porcelain"]), "", "the working directory is untouched");

        // Nothing to go by once the blobs are gone.
        let gone = vec![("a.txt".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned())];
        assert!(recover(&info, &gone, now, "Review t3").unwrap().is_none());
    }
}
