//! A review's git, as the git connector reads it into the data layer and the
//! views read it back: pinned after the request, read again as its branches
//! move, its merge found on its base branch, merge claims checked.

use std::path::{Path, PathBuf};

use ar_data::{Actor as DataActor, Hub};
use ar_repo::git::started_here;

use super::*;
use crate::data::{self, TaskAction};
use crate::model::{LineRange, ReviewChange, ReviewRequest, Verdict};
use crate::review::NewReview;
use crate::tasks::{Applied, NewTask};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(dir: &Path, file: &str, text: &str, message: &str) -> String {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", message]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A repository on `main` and a worktree of it at `wt` on branch `work`, with
/// one commit there changing line 3 of `a.txt`.
struct Fixture {
    _dir: tempfile::TempDir,
    cache: tempfile::TempDir,
    main: PathBuf,
    worktree: PathBuf,
    hub: Hub,
    worker: ThreadRef,
    ticket: TaskId,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        commit(&main, "a.txt", "l1\nl2\nl3\nl4\nl5\n", "Start");
        let worktree = dir.path().join("wt");
        git(&main, &["worktree", "add", "-q", worktree.to_str().unwrap(), "-b", "work"]);
        commit(&worktree, "a.txt", "l1\nl2\nlet total = items.iter().sum::<u32>();\nl4\nl5\n", "Change line 3");
        let hub = Hub::in_memory().unwrap();
        let worker = ThreadRef { project: main.clone(), id: "w".into() };
        let new = NewTask { title: "Fix it".into(), project: Some(main.clone()), ready: true, ..NewTask::default() };
        let ticket = apply(&hub, &Role::Operator, Op::Create(new)).created.unwrap();
        apply(&hub, &Role::Operator, Op::Attach { id: ticket, thread: worker.clone(), executing: true });
        Self { _dir: dir, cache: tempfile::tempdir().unwrap(), main, worktree, hub, worker, ticket }
    }

    fn tasks(&self) -> Tasks {
        self.hub.read(data::load).unwrap()
    }

    fn review(&self, id: ReviewId) -> CodeReview {
        self.tasks().review(id).unwrap().clone()
    }

    fn git_of(&self, id: ReviewId) -> ReviewGit {
        self.hub.read(|read| of(read, id)).unwrap().unwrap()
    }

    /// The agent asks for a review of its worktree's work, as `request_review` does.
    fn ask(&self, target: Option<&str>) -> ReviewId {
        let pin = Some(PinAsk { folder: self.worktree.clone(), target: target.map(str::to_owned), threads: 0 });
        let request = ReviewRequest { summary: "Fixed line 3".into(), ..ReviewRequest::default() };
        let new = NewReview { title: "Fix it".into(), request, pin, ..NewReview::default() };
        let role = Role::Agent { thread: self.worker.clone() };
        let op = Op::RequestReview { review: new, texts: Texts::new() };
        apply(&self.hub, &role, op).review.unwrap()
    }

    /// What the git connector does for the requests waiting.
    fn connector_pins(&self) {
        for request in self.hub.read(requests).unwrap() {
            let review = self.review(request.review);
            let action = if let Some(asked) = request.pin.as_ref() {
                match pin(&review, asked, self.cache.path(), 10) {
                    Ok(Pinned { git, snapshot, texts }) => ReviewGitAction::Pinned {
                        git: Box::new(git),
                        snapshot: Some(Box::new(snapshot)),
                        texts,
                        asked_at: request.at,
                    },
                    Err(error) => ReviewGitAction::PinFailed { review: review.id, error, asked_at: request.at },
                }
            } else {
                let kept = self.hub.read(|read| of(read, review.id)).unwrap();
                let git = read(&review, kept.as_ref(), self.cache.path(), 10);
                ReviewGitAction::Read { git: Box::new(git), asked_at: request.at }
            };
            self.hub.apply(&connector(), &action).unwrap();
        }
    }

    /// What the git connector does as the review's branches may have moved.
    fn connector_reads(&self, id: ReviewId) {
        let review = self.review(id);
        let kept = self.hub.read(|read| of(read, id)).unwrap();
        if kept.as_ref().is_some_and(|kept| current(kept, tips(&review).as_ref())) {
            return;
        }
        let git = read(&review, kept.as_ref(), self.cache.path(), 20);
        self.hub.apply(&connector(), &ReviewGitAction::Read { git: Box::new(git), asked_at: 20 }).unwrap();
    }
}

fn connector() -> DataActor {
    DataActor::Connector { name: CONNECTOR.into() }
}

fn apply(hub: &Hub, role: &Role, op: Op) -> Applied {
    let action = TaskAction::new(role.clone(), op);
    hub.apply(&data::actor(role), &action).unwrap();
    action.take().unwrap().0
}

#[test]
fn a_request_is_recorded_at_once_and_the_connector_pins_it() {
    let fixture = Fixture::new();
    let started = started_here();
    let id = fixture.ask(None);
    // Recording the request ran no git: the connector pins.
    assert_eq!(started_here(), started);
    let asked = fixture.hub.read(requests).unwrap();
    assert_eq!((asked.len(), asked[0].pin.is_some()), (1, true));
    assert_eq!(fixture.review(id).request.snapshot, None);
    assert!(fixture.hub.read(book).unwrap().is_updating(id));
    // Only the connector says what git read.
    let nothing = Box::new(ReviewGit::new(id, 1));
    assert!(fixture.hub.apply(&DataActor::App, &ReviewGitAction::Read { git: nothing, asked_at: 1 }).is_err());

    fixture.connector_pins();
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    let base = git(&fixture.main, &["rev-parse", "main"]);
    let snapshot = fixture.review(id).request.snapshot.unwrap();
    assert_eq!((snapshot.head.as_str(), snapshot.branch.as_deref()), (head.as_str(), Some("work")));
    assert_eq!(snapshot.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
    // The head is kept alive for the review's history.
    assert_eq!(git(&fixture.main, &["rev-parse", &format!("refs/agent-hub/reviews/{}/head", id.key())]), head);
    // What the views read: no request left, the range, its files and commits.
    let book = fixture.hub.read(book).unwrap();
    assert!(!book.is_updating(id));
    let read = book.get(id).unwrap();
    assert_eq!(read.range, Some(Range { base: base.clone(), head: head.clone() }));
    assert_eq!(read.head, Some(Tip { branch: "work".into(), commit: head.clone() }));
    assert_eq!(read.base, Some(Tip { branch: "main".into(), commit: base }));
    let files = read.changes();
    assert_eq!((files[0].path.as_str(), files[0].additions, files[0].deletions), ("a.txt", 1, 1));
    assert_eq!(read.versions()["a.txt"], git(&fixture.worktree, &["rev-parse", "HEAD:a.txt"]));
    assert_eq!(read.commits.iter().map(|commit| commit.subject.as_str()).collect::<Vec<_>>(), ["Change line 3"]);
    assert_eq!((read.landed.as_ref(), read.error.as_ref()), (None, None));
    // Its diff is cached by its commits, out of the database, for the screen.
    let content = git_content::Content::Range { base: snapshot.base.clone(), head: head.clone() };
    assert!(
        git_content::diff(fixture.cache.path(), &content)
            .unwrap()
            .patch
            .contains("+let total = items.iter().sum::<u32>();")
    );
}

#[test]
fn the_review_follows_its_branch_threads_and_all_and_an_update_says_what_changed() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    // The operator comments on line 3.
    let lines = Some(LineRange::new(false, 3, false, 3));
    let comment = Op::ReviewComment {
        id,
        thread: None,
        text: Some("Why capital?".into()),
        resolve: None,
        path: Some("a.txt".into()),
        lines,
        code: Some("let total = items.iter().sum::<u32>();".into()),
    };
    apply(&fixture.hub, &Role::Operator, comment);
    let read_before = fixture.git_of(id);

    // Nothing moved: reading again isn't needed.
    let started = started_here();
    fixture.connector_reads(id);
    assert_eq!(fixture.git_of(id), read_before);
    assert!(started_here() > started, "comparing the tips takes git");

    // A new commit on the branch: the range follows it, and the thread its line.
    commit(&fixture.worktree, "a.txt", "l0\nl1\nl2\nlet total = items.iter().sum::<u32>();\nl4\nl5\n", "Add line 0");
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    fixture.connector_reads(id);
    let read = fixture.git_of(id);
    assert_eq!(read.range.as_ref().unwrap().head, head);
    assert_eq!(read.commits.len(), 2);
    let place = &read.threads[0];
    assert_eq!((place.id, place.line, place.outdated), (1, Some(4), false));
    // The review itself still shows what was asked for, until asked again.
    assert_ne!(fixture.review(id).request.snapshot.unwrap().head, head);

    // The base branch moves on: the base's tip follows, the merge-base stays.
    let base_before = read.range.clone().unwrap().base;
    let tip = commit(&fixture.main, "b.txt", "b\n", "Elsewhere");
    fixture.connector_reads(id);
    let read = fixture.git_of(id);
    assert_eq!(read.base.as_ref().unwrap().commit, tip);
    assert_eq!(read.range.unwrap().base, base_before);

    // The agent changes line 3 and asks again: the update says what changed, and the thread is outdated.
    commit(&fixture.worktree, "a.txt", "l0\nl1\nl2\nthree\nl4\nl5\n", "Lowercase");
    fixture.ask(None);
    fixture.connector_pins();
    let request = fixture.review(id).request;
    let updated = request.timeline.iter().rev().find_map(|event| match &event.what {
        ReviewChange::Updated { changed, version } => Some((changed.clone(), version.clone())),
        _ => None,
    });
    let (changed, version) = updated.unwrap();
    assert_eq!(changed, ["a.txt"]);
    // The pin records what the request compared on its event.
    let version = version.unwrap();
    assert_eq!(version.head, git(&fixture.worktree, &["rev-parse", "HEAD"]));
    assert_eq!(version.target_tip, git(&fixture.main, &["rev-parse", "main"]));
    assert_eq!(version.merge_base, git(&fixture.main, &["merge-base", "main", "work"]));
    assert!(request.threads[0].outdated);
    assert_eq!(fixture.git_of(id).threads, []);
}

#[test]
fn work_squash_merged_into_its_base_is_found_and_merges_the_review() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    assert_eq!(found_merges(&fixture.tasks(), &fixture.hub.read(book).unwrap()), []);
    // Someone squash-merges the branch into main; the watcher sees main move.
    git(&fixture.main, &["merge", "--squash", "-q", "work"]);
    git(&fixture.main, &["commit", "-qm", "Merge the work"]);
    let squash = git(&fixture.main, &["rev-parse", "HEAD"]);
    fixture.connector_reads(id);
    let landed = fixture.git_of(id).landed.unwrap();
    assert_eq!(landed, Landed { commit: squash.clone(), subject: "Merge the work".into() });
    // The app follows the data: no poll of its own.
    let found = found_merges(&fixture.tasks(), &fixture.hub.read(book).unwrap());
    assert_eq!(found, [(id, landed.clone())]);
    let merged = Op::ReviewMerged { id, commit: landed.commit, subject: landed.subject };
    apply(&fixture.hub, &Role::App, merged);
    let review = fixture.review(id);
    assert_eq!(review.request.merged.as_ref().map(|merged| merged.commit.as_str()), Some(squash.as_str()));
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::Done);
    assert_eq!(found_merges(&fixture.tasks(), &fixture.hub.read(book).unwrap()), []);
    // Merged, it shows what landed: read again on request, it's not followed.
    assert!(!follows(&review));
    fixture.hub.apply(&DataActor::App, &ReviewGitAction::Ask { review: id }).unwrap();
    fixture.connector_pins();
    let read = fixture.git_of(id);
    assert_eq!(read.range.unwrap().head, squash);
    assert_eq!((read.head, read.landed), (None, None));
}

#[test]
fn a_pin_that_fails_tells_the_agent_why() {
    let fixture = Fixture::new();
    let id = fixture.ask(Some("nowhere"));
    let request = fixture.hub.read(requests).unwrap().remove(0);
    let review = fixture.review(id);
    let error = pin(&review, request.pin.as_ref().unwrap(), fixture.cache.path(), 10).err().unwrap();
    assert!(error.contains("nowhere"), "{error}");
    let failed = ReviewGitAction::PinFailed { review: id, error, asked_at: request.at };
    let committed = fixture.hub.apply(&connector(), &failed).unwrap();
    let told: Vec<_> = committed.effects.iter().map(|effect| effect.payload["text"].as_str().unwrap()).collect();
    assert_eq!(told.len(), 1);
    assert!(told[0].starts_with(&format!("Agent Hub couldn't pin what review {id} shows: No branch named nowhere")));
    assert_eq!(committed.effects[0].payload["thread"]["id"], "w");
    assert!(fixture.git_of(id).error.is_some());
    assert!(!fixture.hub.read(book).unwrap().is_updating(id));
}

#[test]
fn a_merge_claim_is_checked_by_the_connector_and_followed_by_the_app() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    apply(
        &fixture.hub,
        &Role::Operator,
        Op::Answer {
            id,
            answer: crate::model::ReviewAnswer {
                verdict: Verdict::Approved,
                comment: None,
                line_comments: Vec::new(),
                replies: Vec::new(),
            },
        },
    );
    let agent = DataActor::Agent { thread: "w".into() };
    let claim = |commit: &str| MergeClaim {
        of: Claimed::Review { review: id },
        commit: commit.to_owned(),
        by: Actor::Agent { thread: fixture.worker.clone() },
        thread: fixture.worker.clone(),
        folder: fixture.worktree.clone(),
        at: 0,
        outcome: None,
    };
    let check_claim = || {
        let claim = fixture.hub.read(claims).unwrap().remove(0);
        let outcome = check(&claim, Some(&fixture.review(id)));
        let checked = ReviewGitAction::Checked { of: claim.of.clone(), at: claim.at, outcome: outcome.clone() };
        assert!(fixture.hub.apply(&DataActor::App, &checked).is_err());
        fixture.hub.apply(&connector(), &checked).unwrap();
        outcome
    };
    // The branch's own head isn't on main.
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    let started = started_here();
    fixture.hub.apply(&agent, &ReviewGitAction::Claim(claim(&head))).unwrap();
    // Recording the claim ran no git: the connector checks it.
    assert_eq!(started_here(), started);
    let ClaimOutcome::Rejected { message } = check_claim() else { panic!("not on main") };
    assert!(message.contains("isn't on main"), "{message}");
    // The app follows it, and only the app settles it.
    let settled = ReviewGitAction::Settled { of: Claimed::Review { review: id } };
    assert!(fixture.hub.apply(&agent, &settled).is_err());
    fixture.hub.apply(&DataActor::App, &settled).unwrap();
    assert_eq!(fixture.hub.read(claims).unwrap(), []);

    // A squash merge on main is verified.
    git(&fixture.main, &["merge", "--squash", "-q", "work"]);
    git(&fixture.main, &["commit", "-qm", "Merge the work"]);
    let squash = git(&fixture.main, &["rev-parse", "HEAD"]);
    fixture.hub.apply(&agent, &ReviewGitAction::Claim(claim(&squash[..9]))).unwrap();
    let outcome = check_claim();
    let short = squash[..7].to_owned();
    let expected =
        ClaimOutcome::Verified { commit: squash, short, subject: "Merge the work".into(), base: "main".into() };
    assert_eq!(outcome, expected);
    assert_eq!(fixture.hub.read(claims).unwrap()[0].outcome, Some(expected));
    // While its claim waits, the app doesn't take it as found by itself.
    fixture.connector_reads(id);
    assert!(fixture.git_of(id).landed.is_some());
    assert_eq!(found_merges(&fixture.tasks(), &fixture.hub.read(book).unwrap()), []);
}

#[test]
fn a_thread_started_before_the_pin_of_an_update_is_on_the_work_as_updated() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    // A comment from a tool has no code of its own: a change to its file may be to its line.
    let comment = |text: &str| Op::ReviewComment {
        id,
        thread: None,
        text: Some(text.into()),
        resolve: None,
        path: Some("a.txt".into()),
        lines: Some(LineRange::new(false, 3, false, 3)),
        code: None,
    };
    apply(&fixture.hub, &Role::Operator, comment("Before the update"));
    commit(&fixture.worktree, "a.txt", "l1\nl2\nlet total = items.iter().sum::<u32>();\nl4\nfive\n", "Change line 5");
    fixture.ask(None);
    // Asked again, the agent comments at once, on the work as it is now, before the pin.
    apply(&fixture.hub, &Role::Agent { thread: fixture.worker.clone() }, comment("After the update"));
    fixture.connector_pins();
    let threads = fixture.review(id).request.threads;
    let outdated: Vec<(u64, bool)> = threads.iter().map(|thread| (thread.id, thread.outdated)).collect();
    assert_eq!(outdated, [(1, true), (2, false)]);
}
