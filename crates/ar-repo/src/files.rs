//! A thread's workspace: the folder it works in, its branch, and what changed
//! there, for the file viewer and the agent's tools.
//!
//! What changed is what isn't committed yet: the working tree against the
//! workspace's own `HEAD`, on any branch or worktree. A branch's commits since
//! it left the main branch are listed beside it.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};

use crate::changes::{ChangeKind, ChangedFile};
use crate::diff::{FileDiff, MAX_TEXT_BYTES};
use crate::git::{self, Commit, EMPTY_TREE, Repo};

/// Where a thread works.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceInfo {
    /// The folder the agent runs in.
    pub folder: PathBuf,
    /// The repository's top-level folder, if the folder is in one.
    pub root: Option<PathBuf>,
    /// The repository's main checkout, when the folder is a linked worktree of it.
    pub worktree_of: Option<PathBuf>,
    /// The branch checked out; `None` when detached or outside a repository.
    pub branch: Option<String>,
    /// The branch changes are measured from, such as `main`.
    pub base_branch: Option<String>,
}

impl WorkspaceInfo {
    pub fn of(folder: &Path) -> Self {
        let Ok(repo) = Repo::discover(folder) else {
            return Self {
                folder: folder.to_path_buf(),
                root: None,
                worktree_of: None,
                branch: None,
                base_branch: None,
            };
        };
        let worktree_of = git::main_checkout(&repo.root).filter(|main| *main != repo.root);
        Self {
            folder: folder.to_path_buf(),
            branch: repo.branch(),
            base_branch: repo.main_branch(),
            worktree_of,
            root: Some(repo.root),
        }
    }

    /// The folder's name, as the chat's header shows it.
    pub fn name(&self) -> String {
        let folder = self.root.as_deref().unwrap_or(&self.folder);
        folder.file_name().map_or_else(|| folder.display().to_string(), |name| name.to_string_lossy().into_owned())
    }
}

/// A changed file and how much changed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    pub additions: u32,
    pub deletions: u32,
}

/// What changed in a workspace.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Changes {
    /// What the changes are measured from: always `HEAD`.
    pub base: String,
    pub files: Vec<FileChange>,
    diffs: HashMap<String, FileDiff>,
    /// The commits made since the base branch, newest first; none when on it.
    pub commits: Vec<Commit>,
}

impl Changes {
    pub fn diff(&self, path: &str) -> Option<&FileDiff> {
        self.diffs.get(path)
    }

    pub fn kind_of(&self, path: &str) -> Option<ChangeKind> {
        self.files.iter().find(|file| file.path == path).map(|file| file.kind)
    }
}

/// The most commits since the base branch the changes list.
const MAX_COMMITS: usize = 100;

/// What changed in `info`'s repository: the working tree against its own
/// `HEAD`, with the commits made since the merge-base with the base branch
/// when on another branch. Empty outside a repository.
pub fn changes(info: &WorkspaceInfo) -> Result<Changes> {
    let Some(root) = &info.root else { return Ok(Changes::default()) };
    let repo = Repo::discover(root)?;
    let head = repo.head();
    let snapshot = repo.snapshot_since(head.as_deref().unwrap_or(EMPTY_TREE))?;
    let on_base = info.branch.is_some() && info.branch == info.base_branch;
    let commits = match (&info.base_branch, &head) {
        (Some(base), Some(head)) if !on_base => {
            repo.merge_base(base, head).and_then(|fork| repo.commits_since(&fork, MAX_COMMITS)).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let files = snapshot
        .files
        .iter()
        .map(|ChangedFile { path, kind }| {
            let diff = snapshot.diffs.get(path);
            FileChange {
                path: path.clone(),
                kind: *kind,
                additions: diff.map_or(0, |d| d.additions),
                deletions: diff.map_or(0, |d| d.deletions),
            }
        })
        .collect();
    Ok(Changes { base: "HEAD".to_owned(), files, diffs: snapshot.diffs, commits })
}

/// What a branch or worktree changed, as a pull request shows it.
#[derive(Debug, Clone, Default)]
pub struct BranchChanges {
    /// The commit the changes are measured from: where the branch left its
    /// base branch, or `HEAD` on the base branch itself.
    pub base: String,
    /// Whether that's where the branch left its base branch.
    pub forked: bool,
    pub files: Vec<FileChange>,
    /// Every changed file's diff, with the whole file as context, as `git diff` writes it.
    pub patch: String,
    /// The commits since the base, newest first.
    pub commits: Vec<Commit>,
}

/// What the branch checked out in `info`'s folder changed since it left its
/// base branch, with what isn't committed yet; on the base branch itself,
/// or detached, only what isn't committed. Empty outside a repository.
pub fn branch_changes(info: &WorkspaceInfo) -> Result<BranchChanges> {
    let Some(root) = &info.root else { return Ok(BranchChanges::default()) };
    let repo = Repo::discover(root)?;
    let head = repo.head();
    let on_base = info.branch.is_none() || info.branch == info.base_branch;
    let fork = match (&info.base_branch, &head) {
        (Some(base), Some(head)) if !on_base => repo.merge_base(base, head).ok(),
        _ => None,
    };
    let base = fork.clone().or(head).unwrap_or_else(|| EMPTY_TREE.to_owned());
    let (snapshot, patch) = repo.patch_since(&base)?;
    let commits = fork.as_deref().map(|fork| repo.commits_since(fork, MAX_COMMITS)).transpose()?.unwrap_or_default();
    let files = snapshot
        .files
        .iter()
        .map(|ChangedFile { path, kind }| {
            let diff = snapshot.diffs.get(path);
            FileChange {
                path: path.clone(),
                kind: *kind,
                additions: diff.map_or(0, |d| d.additions),
                deletions: diff.map_or(0, |d| d.deletions),
            }
        })
        .collect();
    Ok(BranchChanges { base, forked: fork.is_some(), files, patch, commits })
}

/// An entry of a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// Relative to the workspace folder, with `/` between parts.
    pub path: String,
    pub is_dir: bool,
}

/// The entries of `relative` in `folder`, folders first, then by name; without
/// `.git` and what git ignores.
pub fn list(folder: &Path, relative: &str) -> Result<Vec<Entry>> {
    list_of(folder, relative, true)
}

/// Lists entries as a plain folder even inside a repository when `git` is false.
pub fn list_of(folder: &Path, relative: &str, git: bool) -> Result<Vec<Entry>> {
    let dir = resolve(folder, relative)?;
    let mut entries: Vec<Entry> = std::fs::read_dir(&dir)?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                return None;
            }
            let path = if relative.is_empty() { name.clone() } else { format!("{relative}/{name}") };
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            Some(Entry { name, path, is_dir })
        })
        .collect();
    if git && let Ok(repo) = Repo::discover(folder) {
        // Paths for git are relative to the repository's top level.
        let prefix = folder.strip_prefix(&repo.root).unwrap_or(Path::new("")).to_string_lossy().replace('\\', "/");
        let in_repo = |path: &str| if prefix.is_empty() { path.to_owned() } else { format!("{prefix}/{path}") };
        let candidates: Vec<String> = entries.iter().map(|entry| in_repo(&entry.path)).collect();
        let ignored = repo.ignored(&candidates);
        entries.retain(|entry| !ignored.contains(&in_repo(&entry.path)));
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(entries)
}

/// The most entries [`index`] returns, so a huge folder can't stall a picker.
pub const MAX_INDEX: usize = 100_000;

/// Every file and folder in `folder`, for finding them by name: in a
/// repository, the files git tracks or doesn't ignore and the folders holding
/// them; elsewhere, everything but `.git`. Folders first, then by path, at most
/// [`MAX_INDEX`] entries.
pub fn index(folder: &Path) -> Result<Vec<Entry>> {
    index_of(folder, true)
}

/// Every file and folder in `folder`, as [`index`] lists them, but as a
/// plain folder even inside a repository, when `git` is false.
pub fn index_of(folder: &Path, git: bool) -> Result<Vec<Entry>> {
    let repo = if git { Repo::discover(folder) } else { Err(anyhow::anyhow!("not read as a repository")) };
    let files = match repo {
        Ok(repo) => {
            // Paths from git are relative to the repository's top level.
            let prefix =
                folder.canonicalize()?.strip_prefix(&repo.root).map_or_else(|_| PathBuf::new(), Path::to_path_buf);
            let prefix = prefix.to_string_lossy().replace('\\', "/");
            let prefix = if prefix.is_empty() { prefix } else { format!("{prefix}/") };
            repo.files()?
                .into_iter()
                .filter_map(|path| path.strip_prefix(&prefix).map(str::to_owned))
                // Tracked files deleted from the folder are still in the index.
                .filter(|path| folder.join(path).symlink_metadata().is_ok())
                .take(MAX_INDEX)
                .collect()
        }
        Err(_) => walk(folder),
    };
    let mut dirs = std::collections::BTreeSet::new();
    for file in &files {
        let mut path = file.as_str();
        while let Some((parent, _)) = path.rsplit_once('/') {
            if !dirs.insert(parent.to_owned()) {
                break;
            }
            path = parent;
        }
    }
    let entry = |path: String, is_dir: bool| Entry {
        name: path.rsplit('/').next().unwrap_or_default().to_owned(),
        path,
        is_dir,
    };
    let mut files: Vec<Entry> = files.into_iter().map(|path| entry(path, false)).collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut entries: Vec<Entry> = dirs.into_iter().map(|path| entry(path, true)).collect();
    entries.extend(files);
    entries.truncate(MAX_INDEX);
    Ok(entries)
}

/// The files under `folder`, without `.git`, relative to it, stopping at [`MAX_INDEX`].
fn walk(folder: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(relative) = pending.pop() {
        let Ok(read) = std::fs::read_dir(folder.join(&relative)) else { continue };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let path = if relative.is_empty() { name } else { format!("{relative}/{name}") };
            // Not following links into folders keeps loops out.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path);
            } else {
                files.push(path);
                if files.len() >= MAX_INDEX {
                    return files;
                }
            }
        }
    }
    files
}

/// What a file holds, as the viewer shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Contents {
    Text(String),
    Binary,
    TooLarge,
    Missing,
}

/// The contents of `relative` in `folder`.
pub fn read(folder: &Path, relative: &str) -> Result<Contents> {
    let path = resolve(folder, relative)?;
    let Ok(meta) = std::fs::metadata(&path) else { return Ok(Contents::Missing) };
    if !meta.is_file() {
        return Ok(Contents::Missing);
    }
    if meta.len() > MAX_TEXT_BYTES {
        return Ok(Contents::TooLarge);
    }
    let bytes = std::fs::read(&path)?;
    if bytes.iter().take(8000).any(|b| *b == 0) {
        return Ok(Contents::Binary);
    }
    Ok(Contents::Text(String::from_utf8_lossy(&bytes).into_owned()))
}

/// `relative` inside `folder`, refusing paths that leave it.
pub fn resolve(folder: &Path, relative: &str) -> Result<PathBuf> {
    let relative = Path::new(relative);
    if relative.components().any(|part| !matches!(part, Component::Normal(_) | Component::CurDir)) {
        bail!("{} is outside the workspace", relative.display());
    }
    Ok(folder.join(relative))
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::process::{Command, Stdio};

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "Start"]);
        (dir, root)
    }

    #[test]
    fn on_the_main_branch_changes_are_what_isnt_committed() {
        let (_dir, root) = repo();
        let info = WorkspaceInfo::of(&root);
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert_eq!(info.base_branch.as_deref(), Some("main"));
        assert_eq!(info.worktree_of, None);
        std::fs::write(root.join("a.txt"), "one\n2\nthree\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        let changes = changes(&info).unwrap();
        assert_eq!(changes.base, "HEAD");
        assert_eq!(
            changes.files,
            [
                FileChange { path: "a.txt".into(), kind: ChangeKind::Modified, additions: 2, deletions: 1 },
                FileChange { path: "new.txt".into(), kind: ChangeKind::Added, additions: 1, deletions: 0 },
            ]
        );
        assert!(changes.diff("a.txt").is_some());
    }

    #[test]
    fn on_a_branch_changes_are_what_isnt_committed_beside_its_commits() {
        let (_dir, root) = repo();
        git(&root, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "Add b"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        let info = WorkspaceInfo::of(&root);
        let changes = changes(&info).unwrap();
        assert_eq!(changes.base, "HEAD");
        let paths: Vec<_> = changes.files.iter().map(|file| (file.path.as_str(), file.kind)).collect();
        assert_eq!(paths, [("a.txt", ChangeKind::Modified)]);
        assert!(changes.diff("b.txt").is_none());
        let subjects: Vec<_> = changes.commits.iter().map(|commit| commit.subject.as_str()).collect();
        assert_eq!(subjects, ["Add b"]);
    }

    #[test]
    fn a_branch_changed_its_commits_and_what_isnt_committed_since_it_left_main() {
        let (_dir, root) = repo();
        let lines = (1..=30).fold(String::new(), |mut lines, n| {
            let _ = writeln!(lines, "line {n}");
            lines
        });
        std::fs::write(root.join("long.txt"), &lines).unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "Long"]);
        git(&root, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "Add b"]);
        std::fs::write(root.join("long.txt"), lines.replace("line 15\n", "fifteen\n")).unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        let info = WorkspaceInfo::of(&root);
        let changes = branch_changes(&info).unwrap();
        assert!(changes.forked);
        let paths: Vec<_> = changes.files.iter().map(|file| (file.path.as_str(), file.kind)).collect();
        assert_eq!(
            paths,
            [("b.txt", ChangeKind::Added), ("long.txt", ChangeKind::Modified), ("new.txt", ChangeKind::Added)]
        );
        assert_eq!(changes.commits.len(), 1);
        // The whole file is there around its change, the untracked file too.
        let files = crate::diff::parse(&changes.patch);
        let long = files.iter().find(|file| file.path() == "long.txt").unwrap();
        assert_eq!(long.lines().count(), 31);
        assert_eq!((long.additions, long.deletions), (1, 1));
        let new = files.iter().find(|file| file.path() == "new.txt").unwrap();
        assert!(new.is_new && new.additions == 1);

        // On main, only what isn't committed.
        git(&root, &["checkout", "-q", "-f", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        let changes = branch_changes(&WorkspaceInfo::of(&root)).unwrap();
        assert!(!changes.forked && changes.commits.is_empty());
        let paths: Vec<_> = changes.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "new.txt"]);
    }

    #[test]
    fn in_a_linked_worktree_changes_are_against_its_own_head() {
        let (dir, root) = repo();
        let linked = dir.path().canonicalize().unwrap().join("linked");
        git(&root, &["worktree", "add", "-q", "-b", "fix", linked.to_str().unwrap()]);
        std::fs::write(linked.join("c.txt"), "c\n").unwrap();
        git(&linked, &["add", "."]);
        git(&linked, &["commit", "-q", "-m", "Add c"]);
        std::fs::write(linked.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        // What isn't committed in the main checkout stays out of the worktree's changes.
        std::fs::write(root.join("main-only.txt"), "x\n").unwrap();
        let info = WorkspaceInfo::of(&linked);
        let uncommitted = changes(&info).unwrap();
        assert_eq!(uncommitted.base, "HEAD");
        assert_eq!(
            uncommitted.files,
            [FileChange { path: "a.txt".into(), kind: ChangeKind::Modified, additions: 1, deletions: 0 }]
        );
        assert_eq!(uncommitted.commits.len(), 1);
        // Once it's committed, nothing is left to show.
        git(&linked, &["commit", "-q", "-am", "Three"]);
        let committed = changes(&info).unwrap();
        assert_eq!(committed.files, []);
        assert_eq!(committed.commits.len(), 2);
    }

    #[test]
    fn knows_a_linked_worktree() {
        let (dir, root) = repo();
        let linked = dir.path().canonicalize().unwrap().join("linked");
        git(&root, &["worktree", "add", "-q", "-b", "fix", linked.to_str().unwrap()]);
        let info = WorkspaceInfo::of(&linked);
        assert_eq!(info.worktree_of.as_deref(), Some(root.as_path()));
        assert_eq!(info.branch.as_deref(), Some("fix"));
        assert_eq!(info.name(), "linked");
    }

    #[test]
    fn lists_folders_first_without_ignored_files() {
        let (_dir, root) = repo();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        let names: Vec<_> = list(&root, "").unwrap().into_iter().map(|e| (e.name, e.is_dir)).collect();
        assert_eq!(names, [("src".into(), true), (".gitignore".into(), false), ("a.txt".into(), false)]);
        assert_eq!(list(&root, "src").unwrap()[0].path, "src/main.rs");
        assert!(list(&root, "../").is_err());
    }

    fn paths(entries: &[Entry]) -> Vec<(&str, bool)> {
        entries.iter().map(|entry| (entry.path.as_str(), entry.is_dir)).collect()
    }

    #[test]
    fn indexes_what_git_tracks_or_doesnt_ignore() {
        let (_dir, root) = repo();
        std::fs::create_dir_all(root.join("src/ui")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("src/ui/chat.rs"), "").unwrap();
        std::fs::write(root.join("target/debug/app"), "").unwrap();
        git(&root, &["add", "src"]);
        std::fs::write(root.join("src/new.rs"), "").unwrap();
        std::fs::remove_file(root.join("a.txt")).unwrap();
        let entries = index(&root).unwrap();
        assert_eq!(
            paths(&entries),
            [("src", true), ("src/ui", true), (".gitignore", false), ("src/new.rs", false), ("src/ui/chat.rs", false)]
        );
        assert_eq!(entries[4].name, "chat.rs");
        // A folder inside the repository is indexed relative to itself.
        assert_eq!(paths(&index(&root.join("src")).unwrap()), [("ui", true), ("new.rs", false), ("ui/chat.rs", false)]);
    }

    #[test]
    fn a_plain_folder_inside_a_repository_is_walked() {
        let (_dir, root) = repo();
        std::fs::create_dir_all(root.join("target/chat")).unwrap();
        std::fs::write(root.join(".gitignore"), "target\n").unwrap();
        std::fs::write(root.join("target/chat/notes.md"), "").unwrap();
        // Git ignores it; as a plain folder, everything in it is listed.
        assert_eq!(paths(&index(&root.join("target/chat")).unwrap()), []);
        assert_eq!(paths(&index_of(&root.join("target/chat"), false).unwrap()), [("notes.md", false)]);
    }

    #[test]
    fn indexes_a_folder_outside_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("notes/old")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("notes/old/a.md"), "").unwrap();
        std::fs::write(root.join("todo.txt"), "").unwrap();
        assert_eq!(
            paths(&index(root).unwrap()),
            [("notes", true), ("notes/old", true), ("notes/old/a.md", false), ("todo.txt", false)]
        );
    }

    #[test]
    fn reads_text_and_tells_binary_apart() {
        let (_dir, root) = repo();
        std::fs::write(root.join("bin"), [0u8, 1, 2]).unwrap();
        assert_eq!(read(&root, "a.txt").unwrap(), Contents::Text("one\ntwo\n".into()));
        assert_eq!(read(&root, "bin").unwrap(), Contents::Binary);
        assert_eq!(read(&root, "gone").unwrap(), Contents::Missing);
        assert!(read(&root, "/etc/passwd").is_err());
    }
}
