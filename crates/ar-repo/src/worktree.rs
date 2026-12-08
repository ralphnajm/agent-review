//! Removing a linked worktree once its work has landed: only when nothing
//! in it would be lost, its changes all committed and its commits merged
//! into the main branch or pushed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};

use crate::files::WorkspaceInfo;
use crate::git::{Repo, main_checkout};
use crate::pinned;

/// Whether a linked worktree has a committed change left to squash into its base.
pub fn has_work_to_merge(info: &WorkspaceInfo) -> bool {
    let check = || -> Option<bool> {
        info.worktree_of.as_ref()?;
        let branch = info.branch.as_deref()?;
        let base = info.base_branch.as_deref().filter(|base| *base != branch)?;
        let repo = Repo::discover(info.root.as_deref()?).ok()?;
        let tip = repo.resolve(&format!("refs/heads/{base}")).ok()?;
        let head = repo.head()?;
        let fork = repo.merge_base(&tip, &head).ok()?;
        Some(
            fork != head
                && !repo.blobs_between(&fork, &head).ok()?.is_empty()
                && !repo.blobs_between(&tip, &head).ok()?.is_empty()
                && pinned::landed(&repo.root, &fork, &head, base).is_none()
                && pinned::landed(&repo.root, &fork, &head, &format!("origin/{base}")).is_none(),
        )
    };
    check().unwrap_or_default()
}

/// Whether a worktree can go, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Removal {
    /// Nothing would be lost.
    Safe(Landed),
    /// It has changes not committed yet.
    Uncommitted,
    /// Its commits are neither merged nor pushed.
    NotLanded,
    /// It isn't a linked worktree (it's the main checkout, or no repository).
    NotWorktree,
}

/// Where a worktree's commits are.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Landed {
    /// In this main branch.
    Merged(String),
    /// On a remote branch.
    Pushed,
}

/// Whether the worktree at `folder` can be removed without losing anything.
pub fn removal(folder: &Path) -> Removal {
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
    if let Some(base) = Repo::discover(&main).ok().and_then(|main| main.main_branch())
        && [base.clone(), format!("origin/{base}")]
            .iter()
            .any(|base| git_ok(folder, &["merge-base", "--is-ancestor", "HEAD", base]))
    {
        return Removal::Safe(Landed::Merged(base));
    }
    let pushed =
        git_out(folder, &["branch", "--remotes", "--contains", "HEAD"]).is_some_and(|out| !out.trim().is_empty());
    if pushed { Removal::Safe(Landed::Pushed) } else { Removal::NotLanded }
}

/// Removes the worktree at `folder`, which [`removal`] found safe; git
/// refuses itself if it has changes. Its branch stays.
pub fn remove(folder: &Path) -> Result<PathBuf> {
    if !matches!(removal(folder), Removal::Safe(_)) {
        bail!("{} has work that isn't merged or pushed", folder.display());
    }
    remove_checkout(folder)
}

/// A chat's clean worktree can also go if all its commits stay on its local branch.
pub fn can_remove_for_deleted_chat(folder: &Path) -> bool {
    match removal(folder) {
        Removal::Safe(_) => true,
        Removal::NotLanded => Repo::discover(folder).ok().and_then(|repo| repo.branch()).is_some(),
        Removal::Uncommitted | Removal::NotWorktree => false,
    }
}

/// Removes a deleted chat's worktree, checking it again just before asking git.
pub fn remove_for_deleted_chat(folder: &Path) -> Result<PathBuf> {
    if !can_remove_for_deleted_chat(folder) {
        bail!("{} has uncommitted changes or commits without a branch", folder.display());
    }
    remove_checkout(folder)
}

fn remove_checkout(folder: &Path) -> Result<PathBuf> {
    let main = main_checkout(folder).context("It isn't in a git repository")?;
    // An agent locks the worktrees it makes while it might use them.
    let _ = git(&main, &["worktree", "unlock"], Some(folder));
    let output = git(&main, &["worktree", "remove"], Some(folder)).context("Could not run git")?;
    if !output.status.success() {
        bail!("git worktree remove failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(main)
}

fn git(dir: &Path, args: &[&str], path: Option<&Path>) -> std::io::Result<std::process::Output> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).arg("--no-optional-locks").args(args);
    if let Some(path) = path {
        command.arg(path);
    }
    command.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null()).output()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git(dir, args, None).is_ok_and(|output| output.status.success())
}

fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let output = git(dir, args, None).ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A repository on `main` with one commit, and a worktree of it on `work`.
    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (main, tree) = (dir.path().join("main"), dir.path().join("tree"));
        std::fs::create_dir(&main).unwrap();
        run(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        run(&main, &["add", "."]);
        run(&main, &["commit", "-qm", "a"]);
        run(&main, &["worktree", "add", "-q", "-b", "work", tree.to_str().unwrap()]);
        (dir, main, tree)
    }

    #[test]
    fn only_committed_work_that_has_yet_to_land_can_merge() {
        let (_dir, main, tree) = setup();
        let can_merge = || has_work_to_merge(&WorkspaceInfo::of(&tree));
        assert!(!can_merge());
        std::fs::write(tree.join("b.txt"), "b\n").unwrap();
        assert!(!can_merge());
        run(&tree, &["add", "."]);
        run(&tree, &["commit", "-qm", "b"]);
        assert!(can_merge());
        assert!(!has_work_to_merge(&WorkspaceInfo::of(&main)));

        run(&main, &["merge", "--squash", "work"]);
        run(&main, &["commit", "-qm", "Squash work"]);
        std::fs::write(main.join("c.txt"), "c\n").unwrap();
        run(&main, &["add", "."]);
        run(&main, &["commit", "-qm", "Other work on base"]);
        assert!(!can_merge());
    }

    #[test]
    fn only_a_clean_worktree_whose_work_landed_can_go() {
        let (_dir, main, tree) = setup();
        assert_eq!(removal(&main), Removal::NotWorktree);
        // Nothing done in it yet: its commit is the main branch's.
        assert_eq!(removal(&tree), Removal::Safe(Landed::Merged("main".into())));

        std::fs::write(tree.join("b.txt"), "b\n").unwrap();
        assert_eq!(removal(&tree), Removal::Uncommitted);
        run(&tree, &["add", "."]);
        run(&tree, &["commit", "-qm", "b"]);
        assert_eq!(removal(&tree), Removal::NotLanded);
        assert!(remove(&tree).is_err());
        assert!(tree.exists());

        run(&main, &["merge", "-q", "work"]);
        assert_eq!(removal(&tree), Removal::Safe(Landed::Merged("main".into())));
        run(&main, &["worktree", "lock", tree.to_str().unwrap()]);
        assert_eq!(remove(&tree).unwrap().canonicalize().unwrap(), main.canonicalize().unwrap());
        assert!(!tree.exists());
    }

    #[test]
    fn deleting_a_chat_can_remove_its_clean_worktree_with_local_commits() {
        let (_dir, main, tree) = setup();
        std::fs::write(tree.join("b.txt"), "b\n").unwrap();
        assert!(!can_remove_for_deleted_chat(&tree));
        assert!(remove_for_deleted_chat(&tree).is_err());
        run(&tree, &["add", "."]);
        run(&tree, &["commit", "-qm", "b"]);
        let head = git_out(&tree, &["rev-parse", "HEAD"]).unwrap();
        run(&tree, &["checkout", "--detach"]);
        assert!(!can_remove_for_deleted_chat(&tree));
        run(&tree, &["checkout", "work"]);
        assert_eq!(removal(&tree), Removal::NotLanded);
        remove_for_deleted_chat(&tree).unwrap();
        assert!(!tree.exists());
        assert_eq!(git_out(&main, &["rev-parse", "work"]), Some(head));
    }

    #[test]
    fn pushed_work_can_go_too() {
        let (dir, _main, tree) = setup();
        let remote = dir.path().join("remote.git");
        run(dir.path(), &["init", "-q", "--bare", remote.to_str().unwrap()]);
        std::fs::write(tree.join("c.txt"), "c\n").unwrap();
        run(&tree, &["add", "."]);
        run(&tree, &["commit", "-qm", "c"]);
        run(&tree, &["remote", "add", "origin", remote.to_str().unwrap()]);
        assert_eq!(removal(&tree), Removal::NotLanded);
        run(&tree, &["push", "-q", "origin", "work"]);
        assert_eq!(removal(&tree), Removal::Safe(Landed::Pushed));
    }
}
