use std::process::{Command, Stdio};

use ar_data::Hub;

use super::*;
use crate::thread_data::StoredThread;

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
    assert!(status.success(), "git {args:?}");
}

/// A repository with an agent's worktree for each of `names`, under `.claude/worktrees`.
fn repo(names: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("demo");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join(".gitignore"), ".claude/\n").unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "Start"]);
    for name in names {
        let folder = main.join(".claude/worktrees").join(name);
        git(&main, &["worktree", "add", "-q", "-b", &format!("worktree-{name}"), folder.to_str().unwrap()]);
    }
    (dir, main.canonicalize().unwrap())
}

fn thread(id: &str, state: &str, folder: &Path) -> StoredThread {
    let meta = serde_json::from_value(serde_json::json!({
        "id": id, "agent": "claude", "title": id, "created": 1, "updated": 1, "state": state, "workspace": folder,
    }))
    .unwrap();
    StoredThread { repo_key: "p".into(), meta }
}

/// A day and more after now: what no thread owns has gone unused long enough.
fn later() -> SystemTime {
    SystemTime::now() + ORPHAN_IDLE + Duration::from_secs(60)
}

#[test]
fn a_sweep_leaves_the_worktrees_threads_work_in_and_removes_the_rest_it_safely_can() {
    let (_dir, main) = repo(&["running", "paused", "waiting", "done", "dirty", "orphan", "fresh"]);
    let folder = |name: &str| main.join(".claude/worktrees").join(name);
    std::fs::write(folder("dirty").join("notes.txt"), "draft").unwrap();
    let threads = vec![
        thread("r", "running", &folder("running")),
        thread("p", "paused", &folder("paused")),
        thread("w", "idle", &folder("waiting")),
        thread("d", "done", &folder("done")),
        thread("x", "done", &folder("dirty")),
    ];
    let owners = |folder: &Path| owners_among(&threads, |_| false, folder);
    let planned = plan(&main, owners, later());
    let verdict = |name: &str| {
        planned.iter().find(|planned| planned.worktree.folder == folder(name)).map(|planned| planned.verdict.clone())
    };
    // Running, paused and waiting threads keep theirs, landed or not.
    for name in ["running", "paused", "waiting"] {
        assert_eq!(verdict(name), Some(Verdict::Keep(Reason::Working)), "{name}");
    }
    assert_eq!(verdict("done"), Some(Verdict::Remove { thread: Some("d".into()), rule: Rule::Landed }));
    assert_eq!(verdict("dirty"), Some(Verdict::Keep(Reason::Kept(Kept::Uncommitted(1)))));
    assert_eq!(verdict("orphan"), Some(Verdict::Remove { thread: None, rule: Rule::Landed }));
    // Used just now, no thread owning it: a thread may be starting in it.
    let now = plan(&main, |_: &Path| Vec::new(), SystemTime::now());
    let fresh = now.iter().find(|planned| planned.worktree.folder == folder("fresh")).unwrap();
    assert_eq!(fresh.verdict, Verdict::Keep(Reason::Recent));

    // What it lands as: the removals queued for the git connector, the
    // dirty one kept for its thread, and what's left measured.
    let hub = Hub::in_memory().unwrap();
    hub.apply(&Actor::App, &SweepAction::Ask { repo: main.clone() }).unwrap();
    assert!(hub.read(|read| asked(read, &main)).unwrap());
    let action = swept(&main, planned, hub.now());
    assert!(hub.apply(&Actor::App, &action).is_err());
    let applied = hub.apply(&Actor::Connector { name: CONNECTOR.into() }, &action).unwrap();
    let mut removing: Vec<RemoveWorktree> =
        applied.effects.iter().map(|effect| serde_json::from_value(effect.payload.clone()).unwrap()).collect();
    removing.sort_by(|a, b| a.folder.cmp(&b.folder));
    let folders: Vec<_> = removing.iter().map(|request| request.folder.clone()).collect();
    assert_eq!(folders, ["done", "fresh", "orphan"].map(folder));
    assert!(removing.iter().all(|request| request.auto && request.rule() == Rule::Landed));
    let status = |thread: &str| hub.read(|read| git_data::removal(read, thread)).unwrap().map(|removal| removal.status);
    assert_eq!(status("d"), Some(RemovalStatus::Pending));
    assert_eq!(status("x"), Some(RemovalStatus::Kept { kept: Kept::Uncommitted(1) }));
    assert_eq!(status("r"), None);
    let summary = hub.read(|read| summary(read, &main)).unwrap().unwrap();
    let left: Vec<_> = summary.worktrees.iter().map(|worktree| worktree.folder.clone()).collect();
    let mut expected: Vec<PathBuf> = ["running", "paused", "waiting", "dirty"].map(folder).into();
    expected.sort();
    let mut sorted = left.clone();
    sorted.sort();
    assert_eq!(sorted, expected);
    assert!(summary.bytes() > 0);
    assert!(!hub.read(|read| asked(read, &main)).unwrap());

    // The git connector removes one: the summary no longer counts it.
    let connector = Actor::Connector { name: git_data::CONNECTOR.into() };
    let done = removing.iter().find(|request| request.folder == folder("done")).unwrap();
    let result = git_data::remove_worktree(done, 5).map(|main| main.map(Box::new));
    let removed = git_data::GitAction::Removed { thread: "d".into(), folder: folder("done"), result };
    hub.apply(&connector, &removed).unwrap();
    assert!(!folder("done").exists());
    assert_eq!(status("d"), Some(RemovalStatus::Done));
    // Swept again: the dirty one's record stays as it was.
    let again = swept(&main, plan(&main, |path: &Path| owners_among(&threads, |_| false, path), later()), 9);
    let applied = hub.apply(&Actor::Connector { name: CONNECTOR.into() }, &again).unwrap();
    assert!(!applied.changes.changes.iter().any(|change| change.kind == WorktreeRemoval::KIND));
}

#[test]
fn a_settled_tickets_unlanded_work_goes_and_an_open_ones_stays() {
    let (_dir, main) = repo(&["work"]);
    let folder = main.join(".claude/worktrees/work");
    std::fs::write(folder.join("b.txt"), "b").unwrap();
    git(&folder, &["add", "-A"]);
    git(&folder, &["commit", "-qm", "b"]);
    let threads = vec![thread("t", "done", &folder)];
    let open = plan(&main, |path: &Path| owners_among(&threads, |_| false, path), later());
    assert_eq!(open[0].verdict, Verdict::Keep(Reason::Kept(Kept::NotLanded(1))));
    let settled = plan(&main, |path: &Path| owners_among(&threads, |id| id == "t", path), later());
    assert_eq!(settled[0].verdict, Verdict::Remove { thread: Some("t".into()), rule: Rule::Settled });
}

#[test]
fn a_worktree_an_agent_holds_stays_without_a_thread() {
    let (_dir, main) = repo(&["held"]);
    let folder = main.join(".claude/worktrees/held");
    let reason = format!("claude session held (pid {})", std::process::id());
    git(&main, &["worktree", "lock", "--reason", &reason, folder.to_str().unwrap()]);
    let planned = plan(&main, |_: &Path| Vec::new(), later());
    assert_eq!(planned[0].verdict, Verdict::Keep(Reason::Held));
    // Its thread done, the app ended the agent: the lock is the app's to lift.
    let threads = vec![thread("t", "done", &folder)];
    let planned = plan(&main, |path: &Path| owners_among(&threads, |_| false, path), later());
    assert_eq!(planned[0].verdict, Verdict::Remove { thread: Some("t".into()), rule: Rule::Landed });
}

#[test]
fn an_idle_thread_whose_ticket_is_settled_is_done_with_its_worktree() {
    let (_dir, main) = repo(&["work"]);
    let folder = main.join(".claude/worktrees/work");
    let threads = vec![thread("t", "idle", &folder)];
    // Its ticket still open: the thread waits for the user, and keeps it.
    let open = plan(&main, |path: &Path| owners_among(&threads, |_| false, path), later());
    assert_eq!(open[0].verdict, Verdict::Keep(Reason::Working));
    let settled = plan(&main, |path: &Path| owners_among(&threads, |_| true, path), later());
    assert_eq!(settled[0].verdict, Verdict::Remove { thread: Some("t".into()), rule: Rule::Settled });
    // Nor does a failed, interrupted or paused one stand in its way: nothing goes on there.
    for state in ["failed", "interrupted", "paused"] {
        let other = vec![thread("t", state, &folder)];
        let planned = plan(&main, |path: &Path| owners_among(&other, |_| true, path), later());
        assert_eq!(planned[0].verdict, Verdict::Remove { thread: Some("t".into()), rule: Rule::Settled }, "{state}");
    }
    // Only a running one, which is stopped first.
    let running = vec![thread("t", "running", &folder)];
    let planned = plan(&main, |path: &Path| owners_among(&running, |_| true, path), later());
    assert_eq!(planned[0].verdict, Verdict::Keep(Reason::Working));
}
