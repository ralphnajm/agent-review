//! A thread's workspace: the folder it works in, its branch, and what changed
//! there, for the file viewer and the agent's tools.
//!
//! What changed is measured from where the branch left the main branch, so a
//! branch's own commits count as well as what isn't committed yet; on the main
//! branch, from `HEAD`.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};

use crate::core::changes::{ChangeKind, ChangedFile};
use crate::core::diff::{FileDiff, MAX_TEXT_BYTES};
use crate::core::git::{self, EMPTY_TREE, Repo};

/// Where a thread works.
#[derive(Debug, Clone, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    pub additions: u32,
    pub deletions: u32,
}

/// What changed in a workspace.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    /// What the changes are measured from: `HEAD`, or the base branch.
    pub base: String,
    pub files: Vec<FileChange>,
    diffs: HashMap<String, FileDiff>,
}

impl Changes {
    pub fn diff(&self, path: &str) -> Option<&FileDiff> {
        self.diffs.get(path)
    }

    pub fn kind_of(&self, path: &str) -> Option<ChangeKind> {
        self.files.iter().find(|file| file.path == path).map(|file| file.kind)
    }
}

/// What changed in `info`'s repository: since the merge-base with the base
/// branch when on another branch, else since `HEAD`. Empty outside a repository.
pub fn changes(info: &WorkspaceInfo) -> Result<Changes> {
    let Some(root) = &info.root else { return Ok(Changes::default()) };
    let repo = Repo::discover(root)?;
    let head = repo.head();
    let on_base = info.branch.is_some() && info.branch == info.base_branch;
    let (base, label) = match (&info.base_branch, &head) {
        (Some(base), Some(head)) if !on_base => match repo.merge_base(base, head) {
            Ok(id) => (id, base.clone()),
            Err(_) => (head.clone(), "HEAD".to_owned()),
        },
        (_, Some(head)) => (head.clone(), "HEAD".to_owned()),
        (_, None) => (EMPTY_TREE.to_owned(), "HEAD".to_owned()),
    };
    let snapshot = repo.snapshot_since(&base)?;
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
    Ok(Changes { base: label, files, diffs: snapshot.diffs })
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
    if let Ok(repo) = Repo::discover(folder) {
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
    fn on_a_branch_changes_include_its_commits() {
        let (_dir, root) = repo();
        git(&root, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "Add b"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        let info = WorkspaceInfo::of(&root);
        let changes = changes(&info).unwrap();
        assert_eq!(changes.base, "main");
        let paths: Vec<_> = changes.files.iter().map(|file| (file.path.as_str(), file.kind)).collect();
        assert_eq!(paths, [("a.txt", ChangeKind::Modified), ("b.txt", ChangeKind::Added)]);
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
