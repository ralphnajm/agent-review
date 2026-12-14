//! Access to a repository through the `git` command-line tool.
//!
//! Shelling out keeps the binary small and honours the user's git
//! configuration (attributes, `safe.directory`, filters, …) exactly.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::changes::ChangedFile;
use crate::diff::{self, FileDiff};
use crate::review::Author;

/// The well-known id of git's empty tree, used as the base before the first commit.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

pub(crate) const DIFF_ARGS: [&str; 7] =
    ["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--find-renames", "--src-prefix=a/", "--dst-prefix=b/"];

/// Context enough for any file to show whole around its changes.
pub(crate) const WHOLE_FILE: &str = "--unified=100000000";

/// The fields `git show` prints for a commit, in the order [`parse_commit`] reads them.
pub(crate) const COMMIT_FORMAT: &str = "--format=%H%x1f%an%x1f%ae%x1f%at%x1f%s%x1f%b";

thread_local! {
    /// How many `git` processes this thread made, for [`started_here`].
    static STARTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A `git` command to run. Every git process the crate starts is made here,
/// so [`started_here`] counts them.
pub(crate) fn git_command() -> Command {
    STARTED.with(|started| started.set(started.get() + 1));
    Command::new("git")
}

/// How many `git` processes this thread has made so far: a test seam, for
/// checking that code which must leave git to the git connector (the review
/// views and tools) starts none.
pub fn started_here() -> u64 {
    STARTED.with(std::cell::Cell::get)
}

/// A commit, with its full message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Commit {
    pub id: String,
    pub author: String,
    pub email: String,
    /// Unix seconds.
    pub time: i64,
    pub subject: String,
    /// The rest of the message.
    pub body: String,
}

impl Commit {
    pub fn short_id(&self) -> &str {
        self.id.get(..7).unwrap_or(&self.id)
    }
}

/// What is reviewed: the uncommitted changes in the working directory, or a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Worktree,
    Commit(Commit),
}

/// A repository, optionally narrowed to a sub-directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// Top-level directory of the working tree.
    pub root: PathBuf,
    /// Absolute path of the git directory.
    pub git_dir: PathBuf,
    /// Sub-directory (relative to `root`) the review is limited to.
    pub scope: Option<PathBuf>,
}

/// What a commit, or the working directory, changed.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// The files changed, by path.
    pub files: Vec<ChangedFile>,
    pub diffs: HashMap<String, FileDiff>,
}

/// The main working tree of the repository containing `path`: its top-level
/// folder, or for a linked worktree the checkout it belongs to. `None` outside
/// a repository.
pub fn main_checkout(path: &Path) -> Option<PathBuf> {
    let output = git_command()
        .arg("-C")
        .arg(path)
        .args(["--no-optional-locks", "rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let toplevel = PathBuf::from(lines.next()?);
    let common_dir = Path::new(lines.next()?);
    match common_dir.parent() {
        Some(parent) if common_dir.file_name().is_some_and(|name| name == ".git") => Some(parent.to_path_buf()),
        _ => Some(toplevel),
    }
}

impl Repo {
    /// Initializes a working tree in `path` if it isn't already inside one.
    pub fn init(path: &Path) -> Result<Self> {
        if let Ok(repo) = Self::discover(path) {
            return Ok(repo);
        }
        let output = git_command()
            .arg("-C")
            .arg(path)
            .args(["--no-optional-locks", "init"])
            .stdin(Stdio::null())
            .output()
            .context("Could not run git. Is it installed?")?;
        if !output.status.success() {
            bail!("git init failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Self::discover(path)
    }

    /// Finds the repository that contains `path`.
    pub fn discover(path: &Path) -> Result<Self> {
        let path = path.canonicalize().with_context(|| format!("{} does not exist", path.display()))?;
        let output = git_command()
            .arg("-C")
            .arg(&path)
            .args(["--no-optional-locks", "rev-parse", "--show-toplevel", "--absolute-git-dir"])
            .stdin(Stdio::null())
            .output()
            .context("Could not run git. Is it installed?")?;
        if !output.status.success() {
            bail!("{} is not inside a Git repository", path.display());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut lines = stdout.lines();
        let (Some(root), Some(git_dir)) = (lines.next(), lines.next()) else {
            bail!("{} is not a Git working tree", path.display());
        };
        let root = PathBuf::from(root);
        let scope = path.strip_prefix(&root).ok().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf);
        Ok(Self { root, git_dir: PathBuf::from(git_dir), scope })
    }

    /// The directory the user opened.
    pub fn path(&self) -> PathBuf {
        self.scope.as_ref().map_or_else(|| self.root.clone(), |s| self.root.join(s))
    }

    /// Display name for the repo.
    pub fn name(&self) -> String {
        let path = self.path();
        path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
    }

    pub(crate) fn command(&self) -> Command {
        let mut cmd = git_command();
        cmd.arg("-C")
            .arg(&self.root)
            // Never write to the index: that would wake our own file watcher.
            .args(["--no-optional-locks", "-c", "core.quotepath=off", "-c", "color.ui=never"])
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .stdin(Stdio::null());
        cmd
    }

    /// Who the repository's commits are authored by (`user.name` and `user.email`), if set.
    pub fn author(&self) -> Option<Author> {
        let config = |key: &str| {
            let output = self.command().args(["config", key]).output().ok()?;
            let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            (output.status.success() && !value.is_empty()).then_some(value)
        };
        Some(Author { name: config("user.name")?, email: config("user.email") })
    }

    fn pathspec(&self) -> [&std::ffi::OsStr; 2] {
        let scope = self.scope.as_deref().map_or(std::ffi::OsStr::new("."), Path::as_os_str);
        [std::ffi::OsStr::new("--"), scope]
    }

    fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let output = self.command().args(args).args(self.pathspec()).output().context("Could not run git")?;
        if !output.status.success() {
            bail!("git {} failed: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(output.stdout)
    }

    /// The branch checked out; `None` when `HEAD` is detached.
    pub fn branch(&self) -> Option<String> {
        let output = self.command().args(["branch", "--show-current"]).output().ok()?;
        let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (output.status.success() && !branch.is_empty()).then_some(branch)
    }

    /// The URL of the remote `origin`, or else of the first remote; `None` without one.
    pub fn remote_url(&self) -> Option<String> {
        let out = |args: &[&str]| {
            let output = self.command().args(args).output().ok()?;
            output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        let remotes = out(&["remote"])?;
        let name = remotes.lines().find(|name| *name == "origin").or_else(|| remotes.lines().next())?;
        out(&["remote", "get-url", name]).filter(|url| !url.is_empty())
    }

    /// Whether there are changes not committed yet, untracked files included.
    pub fn has_uncommitted_changes(&self) -> Result<bool> {
        Ok(!self.run(&["status", "--porcelain", "--untracked-files=normal"])?.is_empty())
    }

    /// The uncommitted changes: everything in the working directory that
    /// differs from `HEAD`, untracked files included.
    pub fn worktree_snapshot(&self) -> Result<Snapshot> {
        let head = self.head();
        self.snapshot_since(head.as_deref().unwrap_or(EMPTY_TREE))
    }

    /// Everything in the working directory that differs from commit `base`:
    /// the commits since, and what isn't committed yet, untracked files included.
    pub fn snapshot_since(&self, base: &str) -> Result<Snapshot> {
        check_id(base)?;
        let mut args = DIFF_ARGS.to_vec();
        args.push(base);
        let mut diffs = parse_diffs(&self.run(&args)?);
        let untracked = self.run(&["ls-files", "-z", "--others", "--exclude-standard"])?;
        for path in untracked.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let path = String::from_utf8_lossy(path).into_owned();
            let diff = self.untracked_diff(&path);
            diffs.insert(path, diff);
        }
        let mut files: Vec<ChangedFile> = diffs.values().map(ChangedFile::of).collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Snapshot { files, diffs })
    }

    /// What [`Self::snapshot_since`] finds, and the same as one patch with
    /// each file whole as context, as a pull request's diff shows it.
    pub fn patch_since(&self, base: &str) -> Result<(Snapshot, String)> {
        check_id(base)?;
        let mut args = DIFF_ARGS.to_vec();
        args.extend([WHOLE_FILE, base]);
        let output = self.run(&args)?;
        let mut text = String::from_utf8_lossy(&output).into_owned();
        let mut diffs = parse_diffs(&output);
        let untracked = self.run(&["ls-files", "-z", "--others", "--exclude-standard"])?;
        for name in untracked.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let name = String::from_utf8_lossy(name).into_owned();
            let diff = self.untracked_diff(&name);
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&diff.to_patch());
            diffs.insert(name, diff);
        }
        let mut files: Vec<ChangedFile> = diffs.values().map(ChangedFile::of).collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok((Snapshot { files, diffs }, text))
    }

    fn untracked_diff(&self, path: &str) -> FileDiff {
        let full = self.root.join(path);
        match std::fs::metadata(&full) {
            Ok(meta) if meta.is_file() && meta.len() <= diff::MAX_TEXT_BYTES => {
                diff::untracked(path, &std::fs::read(&full).unwrap_or_default())
            }
            // Too large to show, or a symlink to a directory, a socket, …: an empty new file.
            _ => diff::untracked(path, b""),
        }
    }

    /// The text of `path` in the working directory. `None` for files too
    /// large to show, or that are gone.
    pub fn worktree_text(&self, path: &str) -> Result<Option<String>> {
        let full = self.root.join(path);
        match std::fs::metadata(&full) {
            Ok(meta) if meta.is_file() && meta.len() <= diff::MAX_TEXT_BYTES => {
                Ok(Some(String::from_utf8_lossy(&std::fs::read(&full)?).into_owned()))
            }
            _ => Ok(None),
        }
    }

    /// The latest `limit` commits of `HEAD`, newest first. Limited to the
    /// commits that change the reviewed folder, if any.
    pub fn history(&self, limit: usize) -> Result<Vec<Commit>> {
        self.log(0, limit)
    }

    /// `limit` commits of `HEAD` after the newest `skip`, newest first: a page of the history.
    pub fn log(&self, skip: usize, limit: usize) -> Result<Vec<Commit>> {
        if self.head().is_none() {
            return Ok(Vec::new());
        }
        let (skip, limit) = (format!("--skip={skip}"), format!("--max-count={limit}"));
        let output = self.run(&["log", "-z", &skip, &limit, COMMIT_FORMAT, "HEAD"])?;
        Ok(output.split(|b| *b == 0).filter_map(parse_commit).collect())
    }

    /// A page of the commits that changed `path` (relative to the top-level
    /// folder), following it across renames, newest first, each with the
    /// path the file had in it. Empty before the first commit.
    pub fn file_log(&self, path: &str, skip: usize, limit: usize) -> Result<Vec<(Commit, String)>> {
        if self.head().is_none() {
            return Ok(Vec::new());
        }
        let (skip, limit) = (format!("--skip={skip}"), format!("--max-count={limit}"));
        let output = self
            .command()
            .args(["--literal-pathspecs", "log", "-z", "--follow", "--name-only", &skip, &limit])
            .arg("--format=%x00%H%x1f%an%x1f%ae%x1f%at%x1f%s")
            .args(["HEAD", "--", path])
            .output()
            .context("Could not run git")?;
        if !output.status.success() {
            bail!("git log failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        // The extra NUL before each commit separates it from the previous
        // commit's paths. Git inserts one LF before the first path.
        let fields: Vec<_> = output.stdout.split(|byte| *byte == 0).collect();
        Ok(fields
            .split(|field| field.is_empty())
            .filter_map(|record| {
                let (head, files) = record.split_first()?;
                let commit = parse_commit(head)?;
                let at = files.first().and_then(|file| file.strip_prefix(b"\n")).unwrap_or(path.as_bytes());
                Some((commit, String::from_utf8_lossy(at).into_owned()))
            })
            .collect())
    }

    /// The commits on `HEAD` since `base`, newest first, at most `limit`.
    pub fn commits_since(&self, base: &str, limit: usize) -> Result<Vec<Commit>> {
        let limit = format!("--max-count={limit}");
        let range = format!("{base}..HEAD");
        let output = self.run(&["log", "-z", &limit, COMMIT_FORMAT, &range])?;
        Ok(output.split(|b| *b == 0).filter_map(parse_commit).collect())
    }

    /// The changes from commit `base` to commit `id`.
    pub fn range_snapshot(&self, base: &str, id: &str) -> Result<Snapshot> {
        check_id(base)?;
        check_id(id)?;
        let mut args = DIFF_ARGS.to_vec();
        args.extend([base, id]);
        let diffs = parse_diffs(&self.run(&args)?);
        let mut files: Vec<ChangedFile> = diffs.values().map(ChangedFile::of).collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Snapshot { files, diffs })
    }

    /// The commit `HEAD` points at; `None` before the first commit.
    pub fn head(&self) -> Option<String> {
        self.rev_parse("HEAD")
    }

    /// Where the histories of commits `a` and `b` meet.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<String> {
        let output = self.command().args(["merge-base", "--end-of-options", a, b]).output()?;
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !output.status.success() || id.is_empty() {
            bail!("{a} and {b} have no history in common");
        }
        Ok(id)
    }

    /// The commit `rev` names, as a full id.
    pub fn resolve(&self, rev: &str) -> Result<String> {
        self.rev_parse(&format!("{rev}^{{commit}}")).with_context(|| format!("{rev} is not a commit"))
    }

    /// The abbreviated commit id as Git prints it in its log.
    pub fn abbreviate(&self, id: &str) -> Result<String> {
        check_id(id)?;
        let output = self.command().args(["rev-parse", "--short", id]).output()?;
        if !output.status.success() {
            bail!("Could not abbreviate commit {id}");
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// Whether `commit` is the result of squash-merging `head` into its parent.
    /// Git computes the merged tree without touching either checkout or index.
    pub fn matches_squash(&self, commit: &str, head: &str) -> bool {
        if check_id(commit).is_err() || check_id(head).is_err() {
            return false;
        }
        let parent = format!("{commit}^");
        let Some(tree) = self.rev_parse(&format!("{commit}^{{tree}}")) else { return false };
        if self.rev_parse(&format!("{parent}^{{tree}}")).as_ref() == Some(&tree) {
            return false;
        }
        self.command()
            .args(["merge-tree", "--write-tree", &parent, head])
            .output()
            .is_ok_and(|output| output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == tree)
    }

    /// Whether merging these commits conflicts, with the paths Git reports.
    /// The trial merge writes its tree and blobs to a disposable object store.
    pub fn merge_conflicts(&self, target: &str, head: &str) -> Result<Option<Vec<String>>> {
        check_id(target)?;
        check_id(head)?;
        let objects = self.command().args(["rev-parse", "--path-format=absolute", "--git-path", "objects"]).output()?;
        if !objects.status.success() {
            bail!("Couldn't locate Git objects: {}", String::from_utf8_lossy(&objects.stderr).trim());
        }
        let scratch = tempfile::tempdir()?;
        std::fs::create_dir(scratch.path().join("info"))?;
        std::fs::write(scratch.path().join("info/alternates"), &objects.stdout)?;
        let output = self
            .command()
            .env("GIT_OBJECT_DIRECTORY", scratch.path())
            .args(["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", target, head])
            .output()?;
        match output.status.code() {
            Some(0) => Ok(None),
            Some(1) => Ok(Some(
                output
                    .stdout
                    .split(|byte| *byte == 0)
                    .skip(1)
                    .take_while(|path| !path.is_empty())
                    .map(|path| String::from_utf8_lossy(path).into_owned())
                    .collect(),
            )),
            _ => bail!("Couldn't check for merge conflicts: {}", String::from_utf8_lossy(&output.stderr).trim()),
        }
    }

    /// What commit `id` alone is compared to: its parent, or nothing before the first commit.
    pub fn parent_or_empty(&self, id: &str) -> String {
        self.rev_parse(&format!("{id}^")).unwrap_or_else(|| EMPTY_TREE.to_owned())
    }

    fn rev_parse(&self, rev: &str) -> Option<String> {
        let output =
            self.command().args(["rev-parse", "--verify", "--quiet", "--end-of-options", rev]).output().ok()?;
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (output.status.success() && !id.is_empty()).then_some(id)
    }

    /// Commit `id`, with its full message.
    pub fn commit(&self, id: &str) -> Result<Commit> {
        check_id(id)?;
        let output = self.command().args(["show", "--no-patch", COMMIT_FORMAT, id]).output()?;
        if !output.status.success() {
            bail!("Commit {id} no longer exists");
        }
        parse_commit(&output.stdout).with_context(|| format!("Could not read commit {id}"))
    }

    /// The text of `path` as commit `id` left it. `None` for files too large
    /// to show, or that the commit deleted.
    pub fn commit_text(&self, id: &str, path: &str) -> Result<Option<String>> {
        let bytes = self.commit_bytes(id, path)?;
        Ok(bytes
            .filter(|bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= diff::MAX_TEXT_BYTES)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// The bytes of a file at a commit, or none if the commit has no such blob.
    pub fn commit_bytes(&self, id: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let output =
            self.command().args(["cat-file", "blob", &format!("{id}:{path}")]).output().context("Could not run git")?;
        Ok(output.status.success().then_some(output.stdout))
    }

    /// The tracked files and the untracked ones git doesn't ignore, in the
    /// opened folder, relative to the top-level folder.
    pub fn files(&self) -> Result<Vec<String>> {
        let output = self.run(&["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--deduplicate"])?;
        Ok(output
            .split(|b| *b == 0)
            .filter(|file| !file.is_empty())
            .map(|file| String::from_utf8_lossy(file).into_owned())
            .collect())
    }

    /// Directories containing tracked or non-ignored files, for the file watcher.
    pub fn watched_dirs(&self) -> Result<BTreeSet<PathBuf>> {
        let output = self.run(&["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
        let mut dirs = BTreeSet::new();
        dirs.insert(self.path());
        for file in output.split(|b| *b == 0).filter(|f| !f.is_empty()) {
            let mut dir = Path::new(&*String::from_utf8_lossy(file)).parent().map(Path::to_path_buf);
            while let Some(current) = dir {
                if current.as_os_str().is_empty() || !dirs.insert(self.root.join(&current)) {
                    break;
                }
                dir = current.parent().map(Path::to_path_buf);
            }
        }
        Ok(dirs)
    }

    /// The repository's main branch: the remote's default branch, or else a
    /// local `main` or `master`.
    pub fn main_branch(&self) -> Option<String> {
        let remote = self.command().args(["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]).output();
        if let Ok(output) = remote
            && output.status.success()
        {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if let Some(branch) = name.strip_prefix("origin/").filter(|b| !b.is_empty()) {
                return Some(branch.to_owned());
            }
        }
        ["main", "master"]
            .into_iter()
            .find(|branch| self.rev_parse(&format!("refs/heads/{branch}")).is_some())
            .map(str::to_owned)
    }

    /// Which of `paths`, relative to the top-level folder, git ignores.
    pub fn ignored(&self, paths: &[String]) -> BTreeSet<String> {
        use std::io::Write as _;
        if paths.is_empty() {
            return BTreeSet::new();
        }
        let child = self
            .command()
            .args(["check-ignore", "-z", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { return BTreeSet::new() };
        if let Some(mut stdin) = child.stdin.take() {
            let input: Vec<u8> = paths.iter().flat_map(|path| path.bytes().chain([0])).collect();
            let _ = stdin.write_all(&input);
        }
        let Ok(output) = child.wait_with_output() else { return BTreeSet::new() };
        output
            .stdout
            .split(|b| *b == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect()
    }

    /// Whether git ignores `path`.
    pub fn is_ignored(&self, path: &Path) -> bool {
        self.command()
            .args(["check-ignore", "-q", "--"])
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

fn check_id(id: &str) -> Result<()> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{id} is not a commit id");
    }
    Ok(())
}

fn parse_diffs(output: &[u8]) -> HashMap<String, FileDiff> {
    diff::parse(&String::from_utf8_lossy(output)).into_iter().map(|d| (d.path().to_owned(), d)).collect()
}

/// Parses a commit `git show` or `git log` printed in [`COMMIT_FORMAT`].
pub(crate) fn parse_commit(output: &[u8]) -> Option<Commit> {
    let record = String::from_utf8_lossy(output);
    let mut fields = record.trim_start_matches('\n').splitn(6, '\x1f');
    let id = fields.next().filter(|id| !id.is_empty())?.trim().to_owned();
    let author = fields.next()?.to_owned();
    let email = fields.next()?.to_owned();
    let time = fields.next()?.parse().unwrap_or(0);
    let subject = fields.next()?.to_owned();
    let body = fields.next().unwrap_or_default().trim().to_owned();
    Some(Commit { id, author, email, time, subject, body })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::ChangeKind;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn the_remote_is_origin_or_else_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        let repo = Repo::discover(root).unwrap();
        assert_eq!(repo.remote_url(), None);
        git(root, &["remote", "add", "fork", "https://example.com/fork.git"]);
        assert_eq!(repo.remote_url().as_deref(), Some("https://example.com/fork.git"));
        git(root, &["remote", "add", "origin", "https://example.com/demo.git"]);
        assert_eq!(repo.remote_url().as_deref(), Some("https://example.com/demo.git"));
    }

    #[test]
    fn reads_commits_and_their_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        let repo = Repo::discover(root).unwrap();
        assert_eq!(repo.head(), None);

        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "Start"]);
        let start = repo.head().unwrap();
        // No parent: everything.
        assert_eq!(repo.parent_or_empty(&start), EMPTY_TREE);
        let initial = repo.range_snapshot(EMPTY_TREE, &start).unwrap();
        assert_eq!(initial.files, [ChangedFile { path: "a.txt".into(), kind: ChangeKind::Added }]);

        git(root, &["checkout", "-q", "-b", "feature"]);
        assert_eq!(repo.branch().as_deref(), Some("feature"));
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "Add b"]);
        let middle = repo.head().unwrap();
        assert_eq!(repo.parent_or_empty(&middle), start);
        std::fs::write(root.join("a.txt"), "a\nmore\n").unwrap();
        std::fs::write(root.join("c.txt"), "c\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "Add c", "-m", "Details."]);
        let head = repo.head().unwrap();
        assert_eq!(repo.parent_or_empty(&head), middle);
        let history = repo.history(10).unwrap();
        let subjects: Vec<&str> = history.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, ["Add c", "Add b", "Start"]);
        assert_eq!((history[0].body.as_str(), history[1].body.as_str()), ("Details.", ""));
        assert_eq!(repo.history(1).unwrap().len(), 1);

        // Compared to an earlier commit: everything since.
        let snapshot = repo.range_snapshot(&start, &head).unwrap();
        let files: Vec<(&str, ChangeKind)> = snapshot.files.iter().map(|f| (f.path.as_str(), f.kind)).collect();
        assert_eq!(
            files,
            [("a.txt", ChangeKind::Modified), ("b.txt", ChangeKind::Added), ("c.txt", ChangeKind::Added)]
        );
        assert_eq!(snapshot.diffs["a.txt"].additions, 1);
        assert!(repo.range_snapshot("HEAD~1", &head).is_err());

        assert_eq!(repo.commit_text(&start, "a.txt").unwrap().as_deref(), Some("a\n"));
        assert_eq!(repo.commit_text(&start, "b.txt").unwrap(), None);
        assert_eq!(repo.resolve("HEAD~1").unwrap(), middle);
        assert_eq!(repo.merge_base("main", &head).unwrap(), start);
        assert_eq!(repo.merge_base(&middle, &head).unwrap(), middle);
        assert!(repo.resolve("nope").is_err());
        let commit = repo.commit(&head).unwrap();
        assert_eq!(
            (commit.subject.as_str(), commit.body.as_str(), commit.author.as_str()),
            ("Add c", "Details.", "Test")
        );
        assert_eq!(commit.id, head);
        assert!(repo.commit("0123456789abcdef0123456789abcdef01234567").is_err());

        assert!(!repo.has_uncommitted_changes().unwrap());
        assert_eq!(repo.worktree_snapshot().unwrap().files, []);
        std::fs::write(root.join("d.txt"), "d\n").unwrap();
        std::fs::write(root.join("b.txt"), "b\nmore\n").unwrap();
        assert!(repo.has_uncommitted_changes().unwrap());
        // The uncommitted changes, untracked files included.
        let worktree = repo.worktree_snapshot().unwrap();
        let files: Vec<(&str, ChangeKind)> = worktree.files.iter().map(|f| (f.path.as_str(), f.kind)).collect();
        assert_eq!(files, [("b.txt", ChangeKind::Modified), ("d.txt", ChangeKind::Added)]);
        assert_eq!(worktree.diffs["d.txt"].additions, 1);
        assert_eq!(repo.worktree_text("b.txt").unwrap().as_deref(), Some("b\nmore\n"));
        assert_eq!(repo.worktree_text("gone.txt").unwrap(), None);
        git(root, &["checkout", "-q", "--", "b.txt"]);

        // Limited to a folder: only the changes inside it.
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/e.txt"), "e\n").unwrap();
        git(root, &["add", "sub"]);
        git(root, &["commit", "-q", "-m", "Add e"]);
        let scoped = Repo::discover(&root.join("sub")).unwrap();
        assert_eq!(scoped.scope.as_deref(), Some(Path::new("sub")));
        let files: Vec<String> =
            scoped.range_snapshot(&start, &repo.head().unwrap()).unwrap().files.into_iter().map(|f| f.path).collect();
        assert_eq!(files, ["sub/e.txt"]);
    }

    #[test]
    fn reads_the_author_from_git_config() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.name", "Ada Lovelace"]);
        git(dir.path(), &["config", "user.email", "ada@example.com"]);
        let author = Repo::discover(dir.path()).unwrap().author().unwrap();
        assert_eq!(author.name, "Ada Lovelace");
        assert_eq!(author.email.as_deref(), Some("ada@example.com"));
    }

    #[test]
    fn finds_the_main_checkout_of_worktrees_and_subfolders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let main = root.join("main");
        std::fs::create_dir_all(main.join("sub/dir")).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&main, &["worktree", "add", "-q", root.join("linked").to_str().unwrap()]);

        assert_eq!(main_checkout(&main.join("sub/dir")), Some(main.clone()));
        assert_eq!(main_checkout(&root.join("linked")), Some(main));
        assert_eq!(main_checkout(&root), None);
    }

    #[test]
    fn pages_the_history_and_follows_a_file_across_renames() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        let repo = Repo::discover(root).unwrap();
        assert_eq!(repo.log(0, 10).unwrap().len(), 0);
        assert_eq!(repo.file_log("a.txt", 0, 10).unwrap().len(), 0);
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "Start"]);
        git(root, &["mv", "a.txt", "c.txt"]);
        git(root, &["commit", "-q", "-m", "Rename a"]);
        std::fs::write(root.join("b.txt"), "b\nb\n").unwrap();
        git(root, &["commit", "-qam", "Touch b"]);
        std::fs::write(root.join("c.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        git(root, &["commit", "-qam", "Extend c"]);

        let subjects = |commits: Vec<Commit>| commits.into_iter().map(|c| c.subject).collect::<Vec<_>>();
        assert_eq!(subjects(repo.log(0, 2).unwrap()), ["Extend c", "Touch b"]);
        assert_eq!(subjects(repo.log(2, 5).unwrap()), ["Rename a", "Start"]);
        let file: Vec<(String, String)> =
            repo.file_log("c.txt", 0, 10).unwrap().into_iter().map(|(c, path)| (c.subject, path)).collect();
        assert_eq!(
            file,
            [
                ("Extend c".to_owned(), "c.txt".to_owned()),
                ("Rename a".to_owned(), "c.txt".to_owned()),
                ("Start".to_owned(), "a.txt".to_owned()),
            ]
        );
        assert_eq!(repo.file_log("c.txt", 1, 1).unwrap().len(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn file_history_keeps_paths_with_quotes_and_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "core.quotePath", "true"]);
        let old = "café \"notes\".txt";
        let new = "\ncafé notes.txt";
        std::fs::write(root.join(old), "notes\n").unwrap();
        git(root, &["add", "--", old]);
        git(root, &["commit", "-qm", "Start"]);
        git(root, &["mv", "--", old, new]);
        git(root, &["commit", "-qm", "Rename"]);

        let repo = Repo::discover(root).unwrap();
        let history: Vec<_> =
            repo.file_log(new, 0, 10).unwrap().into_iter().map(|(commit, path)| (commit.subject, path)).collect();
        assert_eq!(history, [("Rename".to_owned(), new.to_owned()), ("Start".to_owned(), old.to_owned())]);
    }

    #[test]
    fn rejects_non_repositories() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Repo::discover(dir.path()).is_err());
    }
}
