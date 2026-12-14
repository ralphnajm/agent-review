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

fn commit(dir: &Path, file: &str, text: &str, message: &str) {
    std::fs::write(dir.join(file), text).unwrap();
    run(dir, &["add", "."]);
    run(dir, &["commit", "-qm", message]);
}

/// A repository on `main` with one commit, and a worktree of it on `work`.
fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let (main, tree) = (dir.path().join("main"), dir.path().join("tree"));
    std::fs::create_dir(&main).unwrap();
    run(&main, &["init", "-q", "-b", "main"]);
    commit(&main, "a.txt", "a\n", "a");
    run(&main, &["worktree", "add", "-q", "-b", "work", tree.to_str().unwrap()]);
    (dir, main, tree)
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
    assert_eq!(remove(&tree, Rule::Landed), Err(NotRemoved::Kept(Kept::NotLanded(1))));
    assert!(tree.exists());

    run(&main, &["merge", "-q", "work"]);
    assert_eq!(removal(&tree), Removal::Safe(Landed::Merged("main".into())));
    run(&main, &["worktree", "lock", tree.to_str().unwrap()]);
    assert_eq!(remove(&tree, Rule::Landed).unwrap().canonicalize().unwrap(), main.canonicalize().unwrap());
    assert!(!tree.exists());
}

#[test]
fn a_cherry_picked_commit_has_landed() {
    let (_dir, main, tree) = setup();
    commit(&tree, "b.txt", "b\n", "b");
    // The base moved on before the pick, so the picked commit is a new one.
    commit(&main, "c.txt", "c\n", "c");
    let head = git_out(&tree, &["rev-parse", "HEAD"]).unwrap();
    run(&main, &["cherry-pick", head.trim()]);
    assert!(!git_ok(&tree, &["merge-base", "--is-ancestor", "HEAD", "main"]));
    assert_eq!(check(&tree, Rule::Landed), Check::Removable);
    remove(&tree, Rule::Landed).unwrap();
    assert!(!tree.exists());
    assert_eq!(git_out(&main, &["rev-parse", "work"]), Some(head));
}

#[test]
fn squashed_work_has_landed_even_once_the_base_changed_the_same_lines() {
    let (_dir, main, tree) = setup();
    commit(&tree, "a.txt", "a\nb\n", "b");
    commit(&tree, "a.txt", "a\nb\nc\n", "c");
    run(&main, &["merge", "-q", "--squash", "work"]);
    run(&main, &["commit", "-qm", "Squashed"]);
    assert_eq!(removal(&tree), Removal::Safe(Landed::Merged("main".into())));
    // The base changes the lines the work added: merging it again would conflict.
    commit(&main, "a.txt", "a\nB\nC\n", "Edit");
    assert_eq!(removal(&tree), Removal::Safe(Landed::Merged("main".into())));
}

#[test]
fn the_branch_the_main_checkout_is_on_is_a_base_too() {
    let (_dir, main, tree) = setup();
    run(&main, &["checkout", "-q", "-b", "rewrite"]);
    commit(&tree, "b.txt", "b\n", "b");
    let head = git_out(&tree, &["rev-parse", "HEAD"]).unwrap();
    run(&main, &["cherry-pick", head.trim()]);
    assert_eq!(removal(&tree), Removal::Safe(Landed::Merged("rewrite".into())));
}

#[test]
fn a_dirty_worktree_is_kept_and_ignored_files_dont_count() {
    let (_dir, main, tree) = setup();
    commit(&main, ".gitignore", "target/\n", "Ignore");
    run(&tree, &["merge", "-q", "main"]);
    std::fs::create_dir(tree.join("target")).unwrap();
    std::fs::write(tree.join("target/out"), "built").unwrap();
    assert_eq!(check(&tree, Rule::Landed), Check::Removable);
    std::fs::write(tree.join("a.txt"), "changed\n").unwrap();
    std::fs::write(tree.join("new.txt"), "new\n").unwrap();
    assert_eq!(check(&tree, Rule::Landed), Check::Kept(Kept::Uncommitted(2)));
    // Settled work is kept all the same when it isn't committed.
    assert_eq!(remove(&tree, Rule::Settled), Err(NotRemoved::Kept(Kept::Uncommitted(2))));
    assert!(tree.join("new.txt").exists());
    // The user can still remove it, losing what isn't committed; the branch stays.
    force_remove(&tree).unwrap();
    assert!(!tree.exists());
    assert!(git_ok(&main, &["rev-parse", "--verify", "--quiet", "refs/heads/work"]));
}

#[test]
fn settled_work_goes_once_committed_on_a_branch() {
    let (_dir, _main, tree) = setup();
    commit(&tree, "b.txt", "b\n", "b");
    assert_eq!(check(&tree, Rule::Landed), Check::Kept(Kept::NotLanded(1)));
    assert_eq!(check(&tree, Rule::Settled), Check::Removable);
    commit(&tree, "c.txt", "c\n", "c");
    run(&tree, &["checkout", "-q", "--detach"]);
    commit(&tree, "d.txt", "d\n", "d");
    assert_eq!(check(&tree, Rule::Settled), Check::Kept(Kept::Detached));
    assert!(!can_remove_for_deleted_chat(&tree));
}

#[test]
fn deleting_a_chat_can_remove_its_clean_worktree_with_local_commits() {
    let (_dir, main, tree) = setup();
    std::fs::write(tree.join("b.txt"), "b\n").unwrap();
    assert!(!can_remove_for_deleted_chat(&tree));
    assert!(remove(&tree, Rule::Settled).is_err());
    run(&tree, &["add", "."]);
    run(&tree, &["commit", "-qm", "b"]);
    let head = git_out(&tree, &["rev-parse", "HEAD"]).unwrap();
    assert_eq!(removal(&tree), Removal::NotLanded);
    remove(&tree, Rule::Settled).unwrap();
    assert!(!tree.exists());
    assert_eq!(git_out(&main, &["rev-parse", "work"]), Some(head));
    // Its thread runs again: the worktree comes back on its branch.
    restore(&main, &tree, "work").unwrap();
    assert_eq!(git_out(&tree, &["branch", "--show-current"]).unwrap().trim(), "work");
    assert!(tree.join("b.txt").exists());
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

#[test]
fn the_agents_worktrees_are_listed_with_their_locks() {
    let (_dir, main, _tree) = setup();
    let claude = main.join(".claude/worktrees/fix");
    let codex = main.join(".codex/worktrees/notes");
    run(&main, &["worktree", "add", "-q", "-b", "worktree-fix", claude.to_str().unwrap()]);
    run(&main, &["worktree", "add", "-q", "-b", "codex-notes", codex.to_str().unwrap()]);
    run(&main, &["worktree", "lock", "--reason", "claude session fix (pid 4194304 start 1)", claude.to_str().unwrap()]);
    let listed = agent_worktrees(&main);
    // The worktree outside the agents' folders isn't theirs.
    let names: Vec<_> = listed.iter().map(|worktree| worktree.branch.as_deref().unwrap()).collect();
    assert_eq!(names, ["worktree-fix", "codex-notes"]);
    assert_eq!(listed[0].lock.as_deref(), Some("claude session fix (pid 4194304 start 1)"));
    assert_eq!(listed[1].lock, None);
    assert!(last_used(&claude).is_some());
    assert!(disk_use(&claude) > 0);
    // All of them, the main checkout first, the others as git lists them.
    let all: Vec<_> = all_worktrees(&main).into_iter().map(|worktree| worktree.branch.unwrap()).collect();
    assert_eq!(all, ["main", "worktree-fix", "codex-notes", "work"]);
}

#[test]
fn a_lock_is_held_while_its_agent_runs() {
    assert!(lock_held(&format!("claude session x (pid {})", std::process::id())));
    assert!(lock_held("locked by hand"));
    #[cfg(target_os = "linux")]
    {
        assert!(!lock_held("claude session x (pid 4194304 start 1)"));
        // The same id, but a process that started at another time: not the agent.
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let started = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().to_owned();
        let pid = std::process::id();
        assert!(lock_held(&format!("claude session x (pid {pid} start {started})")));
        assert!(!lock_held(&format!("claude session x (pid {pid} start 1{started})")));
    }
}

#[test]
fn a_pick_amended_with_an_extra_edit_elsewhere_has_landed() {
    // Landed by cherry-pick with a small fix in the same commit: the patch ids differ.
    let (_dir, main, tree) = setup();
    commit(&tree, "b.txt", "b\n", "b");
    commit(&main, "c.txt", "c\n", "c");
    let head = git_out(&tree, &["rev-parse", "HEAD"]).unwrap();
    run(&main, &["cherry-pick", head.trim()]);
    std::fs::write(main.join("steps.txt"), "fixed\n").unwrap();
    run(&main, &["add", "."]);
    run(&main, &["commit", "-q", "--amend", "--no-edit"]);
    assert!(git_out(&tree, &["cherry", "main", "HEAD"]).unwrap().starts_with('+'));
    assert_eq!(removal(&tree), Removal::Safe(Landed::Merged("main".into())));
}

#[test]
fn a_pick_whose_conflict_was_resolved_by_keeping_both_sides_is_not_recognized() {
    // A changelog conflict resolved with both entries: neither the patch ids
    // nor a merge (which conflicts again) match. That stays unlanded, kept
    // for the user rather than guessed at.
    let (_dir, main, tree) = setup();
    commit(&tree, "a.txt", "a\nmine\n", "mine");
    commit(&main, "a.txt", "a\ntheirs\n", "theirs");
    let head = git_out(&tree, &["rev-parse", "HEAD"]).unwrap();
    let _ = Command::new("git").arg("-C").arg(&main).args(["cherry-pick", head.trim()]).output();
    std::fs::write(main.join("a.txt"), "a\ntheirs\nmine\n").unwrap();
    run(&main, &["add", "."]);
    run(&main, &["-c", "core.editor=true", "cherry-pick", "--continue"]);
    assert_eq!(removal(&tree), Removal::NotLanded);
}

#[test]
fn clean_up_takes_the_folder_the_stale_lock_and_the_landed_branch_away() {
    let (_dir, main, tree) = setup();
    commit(&tree, "a.txt", "a\nb\n", "b");
    run(&main, &["merge", "-q", "--squash", "work"]);
    run(&main, &["commit", "-qm", "Squashed"]);
    // The agent that locked it has ended.
    run(&main, &["worktree", "lock", "--reason", "claude session x (pid 4194304 start 1)", tree.to_str().unwrap()]);
    let cleaned = clean_up(&tree, Some("work"), Rule::Landed, &[]).unwrap();
    assert_eq!(cleaned.branch.as_deref(), Some("work"));
    assert!(!tree.exists());
    assert!(!git_ok(&main, &["rev-parse", "--verify", "--quiet", "refs/heads/work"]));
    assert!(!git_out(&main, &["worktree", "list"]).unwrap().contains("tree"));
}

#[test]
fn clean_up_counts_the_commit_a_review_recorded_as_where_the_work_landed() {
    let (_dir, main, tree) = setup();
    commit(&tree, "b.txt", "b\n", "b");
    // Squashed into a branch that is neither the main branch nor the one checked out.
    run(&main, &["checkout", "-q", "-b", "target"]);
    run(&main, &["merge", "-q", "--squash", "work"]);
    run(&main, &["commit", "-qm", "Squashed"]);
    let merge = git_out(&main, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
    run(&main, &["checkout", "-q", "main"]);
    run(&main, &["branch", "-q", "-D", "target"]);
    assert_eq!(clean_up(&tree, Some("work"), Rule::Landed, &[]), Err(NotRemoved::Kept(Kept::NotLanded(1))));
    assert!(tree.exists());
    let cleaned = clean_up(&tree, Some("work"), Rule::Landed, &[merge]).unwrap();
    assert_eq!(cleaned.branch.as_deref(), Some("work"));
    assert!(!tree.exists());
}

#[test]
fn a_merged_reviews_recorded_commit_in_a_base_is_trusted_without_the_content_check() {
    let (_dir, main, tree) = setup();
    commit(&tree, "a.txt", "a\nmine\n", "mine");
    commit(&main, "a.txt", "a\ntheirs\n", "theirs");
    let head = git_out(&tree, &["rev-parse", "HEAD"]).unwrap();
    let _ = Command::new("git").arg("-C").arg(&main).args(["cherry-pick", head.trim()]).output();
    // The conflict kept both entries, as a changelog's do.
    std::fs::write(main.join("a.txt"), "a\ntheirs\nmine\n").unwrap();
    run(&main, &["add", "."]);
    run(&main, &["-c", "core.editor=true", "cherry-pick", "--continue"]);
    let merge = git_out(&main, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
    // Without the recorded commit, nothing recognizes it.
    assert_eq!(clean_up(&tree, Some("work"), Rule::Landed, &[]), Err(NotRemoved::Kept(Kept::NotLanded(1))));
    // Local changes still keep it.
    std::fs::write(tree.join("scratch.txt"), "x\n").unwrap();
    assert_eq!(
        clean_up(&tree, Some("work"), Rule::Landed, std::slice::from_ref(&merge)),
        Err(NotRemoved::Kept(Kept::Uncommitted(1)))
    );
    std::fs::remove_file(tree.join("scratch.txt")).unwrap();
    // A commit that isn't in a base proves nothing.
    run(&main, &["checkout", "-q", "-b", "elsewhere", "HEAD~1"]);
    commit(&main, "z.txt", "z\n", "z");
    let stray = git_out(&main, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
    run(&main, &["checkout", "-q", "main"]);
    run(&main, &["branch", "-q", "-D", "elsewhere"]);
    assert!(clean_up(&tree, Some("work"), Rule::Landed, &[stray]).is_err());
    let cleaned = clean_up(&tree, Some("work"), Rule::Landed, &[merge]).unwrap();
    assert_eq!(cleaned.branch.as_deref(), Some("work"));
    assert!(!tree.exists());
    assert!(!git_ok(&main, &["rev-parse", "--verify", "--quiet", "refs/heads/work"]));
}

#[test]
fn clean_up_keeps_unlanded_commits_untracked_files_and_a_running_agents_lock() {
    let (_dir, main, tree) = setup();
    commit(&tree, "b.txt", "b\n", "b");
    assert_eq!(clean_up(&tree, Some("work"), Rule::Landed, &[]), Err(NotRemoved::Kept(Kept::NotLanded(1))));
    run(&main, &["merge", "-q", "work"]);
    std::fs::write(tree.join("scratch.txt"), "x\n").unwrap();
    assert_eq!(clean_up(&tree, Some("work"), Rule::Landed, &[]), Err(NotRemoved::Kept(Kept::Uncommitted(1))));
    std::fs::remove_file(tree.join("scratch.txt")).unwrap();
    let reason = format!("claude session x (pid {})", std::process::id());
    run(&main, &["worktree", "lock", "--reason", &reason, tree.to_str().unwrap()]);
    assert_eq!(clean_up(&tree, Some("work"), Rule::Landed, &[]), Err(NotRemoved::Held));
    assert!(tree.exists());
}

#[test]
fn clean_up_of_settled_work_keeps_its_branch() {
    let (_dir, main, tree) = setup();
    commit(&tree, "b.txt", "b\n", "b");
    let cleaned = clean_up(&tree, Some("work"), Rule::Settled, &[]).unwrap();
    assert_eq!(cleaned.branch, None);
    assert!(!tree.exists());
    assert!(git_ok(&main, &["rev-parse", "--verify", "--quiet", "refs/heads/work"]));
}

#[test]
fn a_deleted_branch_is_made_again_from_the_base_when_its_worktree_is() {
    let (_dir, main, tree) = setup();
    clean_up(&tree, Some("work"), Rule::Landed, &[]).unwrap();
    restore(&main, &tree, "work").unwrap();
    assert!(tree.join("a.txt").exists());
    assert_eq!(git_out(&tree, &["branch", "--show-current"]).as_deref().map(str::trim), Some("work"));
}
