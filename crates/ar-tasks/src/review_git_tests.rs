//! A review's git, as the git connector reads it into the data layer and the
//! views read it back: pinned after the request, read again as its branches
//! move, its merge found on its base branch, merge claims checked.

use std::path::{Path, PathBuf};

use ar_data::{Actor as DataActor, Hub};
use ar_repo::git::started_here;

use super::*;
use crate::data::{self, TaskAction};
use crate::model::{LineRange, ReviewChange, ReviewRequest, Verdict};
use crate::review::{NewReview, ReviewOn};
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
        let worker = ThreadRef { repo: main.clone(), id: "w".into() };
        let new = NewTask { title: "Fix it".into(), repo: Some(main.clone()), ready: true, ..NewTask::default() };
        let ticket = apply(&hub, &Role::Operator, Op::Create(new)).created.unwrap();
        apply(&hub, &Role::Operator, Op::Attach { id: ticket, thread: worker.clone(), executing: true });
        let claude = crate::AgentSpec { kind: ar_agents::AgentKind::Claude, model: None, effort: None };
        let agent = crate::AgentChange::Set(Some(claude));
        apply(&hub, &Role::Operator, Op::Assign { id: ticket, assignee: None, agent });
        let start = Op::SetStatus { id: ticket, status: crate::Status::InDevelopment, comment: None };
        apply(&hub, &Role::Operator, start);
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
        let pin = Some(PinAsk {
            folder: self.worktree.clone(),
            target: target.map(str::to_owned),
            branch: None,
            threads: 0,
            ask: 0,
        });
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
                        snapshot: Box::new(snapshot),
                        texts,
                        ask: asked.ask,
                    },
                    Err(error) => ReviewGitAction::PinFailed { review: review.id, error, ask: asked.ask },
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
    let failed = ReviewGitAction::PinFailed { review: id, error, ask: request.pin.as_ref().unwrap().ask };
    let committed = fixture.hub.apply(&connector(), &failed).unwrap();
    let told: Vec<_> = committed.effects.iter().map(|effect| effect.payload["text"].as_str().unwrap()).collect();
    assert_eq!(told.len(), 1);
    assert!(told[0].starts_with(&format!("Agent Hub couldn't pin what review {id} shows: No branch named nowhere")));
    assert_eq!(committed.effects[0].payload["thread"]["id"], "w");
    assert!(fixture.git_of(id).error.is_some());
    assert!(!fixture.hub.read(book).unwrap().is_updating(id));
}

fn claim(fixture: &Fixture, id: &str, of: Claimed, commit: &str) -> MergeClaim {
    MergeClaim {
        id: id.to_owned(),
        of,
        commit: commit.to_owned(),
        by: Actor::Agent { thread: fixture.worker.clone() },
        thread: fixture.worker.clone(),
        folder: fixture.worktree.clone(),
        at: 0,
        outcome: None,
    }
}

fn agent() -> DataActor {
    DataActor::Agent { thread: "w".into() }
}

/// What the connector does for claim `id`, with the review it's about.
fn check_claim(fixture: &Fixture, id: &str) -> Option<ClaimOutcome> {
    let claim = fixture.hub.read(claims).unwrap().into_iter().find(|claim| claim.id == id).unwrap();
    let review = match claim.of {
        Claimed::Review { review } => Some(fixture.review(review)),
        Claimed::Work { .. } => None,
    };
    let outcome = check(&claim, review.as_ref())?;
    let checked = ReviewGitAction::Checked { claim: id.to_owned(), outcome: outcome.clone() };
    assert!(fixture.hub.apply(&DataActor::App, &checked).is_err());
    fixture.hub.apply(&connector(), &checked).unwrap();
    Some(outcome)
}

/// What the app does with claim `id` once it's checked.
fn settle(fixture: &Fixture, id: &str) -> Settlement {
    let settle = SettleClaim::new(id.to_owned());
    fixture.hub.apply(&DataActor::App, &settle).unwrap();
    settle.take().unwrap()
}

#[test]
fn a_merge_claim_is_checked_by_the_connector_and_followed_by_the_app() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    approve(&fixture, id).unwrap();
    let of = Claimed::Review { review: id };
    // The branch's own head isn't on main.
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    let started = started_here();
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "c1", of.clone(), &head))).unwrap();
    // Recording the claim ran no git: the connector checks it.
    assert_eq!(started_here(), started);
    let Some(ClaimOutcome::Rejected { message }) = check_claim(&fixture, "c1") else { panic!("not on main") };
    assert!(message.contains("isn't on main"), "{message}");
    // The app follows it, and only the app settles it, once.
    assert!(fixture.hub.apply(&agent(), &SettleClaim::new("c1".into())).is_err());
    assert_eq!(settle(&fixture, "c1").result.err(), Some(message));
    assert!(fixture.hub.apply(&DataActor::App, &SettleClaim::new("c1".into())).is_err());
    assert_eq!(fixture.hub.read(claims).unwrap(), []);

    // A squash merge on main is verified.
    git(&fixture.main, &["merge", "--squash", "-q", "work"]);
    git(&fixture.main, &["commit", "-qm", "Merge the work"]);
    let squash = git(&fixture.main, &["rev-parse", "HEAD"]);
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "c2", of, &squash[..9]))).unwrap();
    let outcome = check_claim(&fixture, "c2");
    let short = squash[..7].to_owned();
    let expected =
        ClaimOutcome::Verified { commit: squash.clone(), short, subject: "Merge the work".into(), base: "main".into() };
    assert_eq!(outcome.as_ref(), Some(&expected));
    assert_eq!(fixture.hub.read(claims).unwrap()[0].outcome, Some(expected));
    // While its claim waits, the app doesn't take it as found by itself.
    fixture.connector_reads(id);
    assert!(fixture.git_of(id).landed.is_some());
    assert_eq!(found_merges(&fixture.tasks(), &fixture.hub.read(book).unwrap()), []);
    // Settled, the review is merged and its ticket done in the same write.
    assert!(settle(&fixture, "c2").result.is_ok());
    let merged = fixture.review(id).request.merged.unwrap();
    assert_eq!(merged.commit, squash);
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::Done);
    assert_eq!(fixture.hub.read(claims).unwrap(), []);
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

fn answer(fixture: &Fixture, id: ReviewId, verdict: Verdict) -> Result<(), Error> {
    let answer = crate::model::ReviewAnswer { verdict, comment: None, line_comments: Vec::new(), replies: Vec::new() };
    let action = TaskAction::new(Role::Operator, Op::Answer { id, answer });
    fixture.hub.apply(&data::actor(&Role::Operator), &action).map(drop)
}

fn approve(fixture: &Fixture, id: ReviewId) -> Result<(), Error> {
    answer(fixture, id, Verdict::Approved)
}

#[test]
fn a_review_waiting_on_its_pin_cant_be_approved_or_merged() {
    let fixture = Fixture::new();
    let id = fixture.ask(Some("main"));
    assert!(fixture.review(id).request.unpinned());
    // Approved before the pin, with no branch pair yet, it would look like work with nothing to merge.
    let refused = approve(&fixture, id).unwrap_err().to_string();
    assert!(refused.contains("still pinning its diff"), "{refused}");
    assert!(answer(&fixture, id, Verdict::Merge).is_err());
    let merged = TaskAction::new(Role::App, Op::ReviewMerged { id, commit: "abc".into(), subject: "Merged".into() });
    assert!(fixture.hub.apply(&DataActor::App, &merged).is_err());
    // Asking for changes or commenting needs no pin.
    answer(&fixture, id, Verdict::ChangesRequested).unwrap();
    fixture.ask(Some("main"));
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::InReview);

    fixture.connector_pins();
    assert!(!fixture.review(id).request.unpinned());
    approve(&fixture, id).unwrap();
    // Work on a branch of its own is done once it's merged.
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::InReview);
    assert!(fixture.review(id).request.awaits_merge());
}

#[test]
fn a_failed_pin_keeps_the_review_unpinned_until_its_author_asks_again() {
    let fixture = Fixture::new();
    let id = fixture.ask(Some("nowhere"));
    fixture.connector_pins();
    let request = fixture.review(id).request;
    assert!(request.unpinned());
    assert!(request.pin_error().unwrap().contains("nowhere"));
    let refused = approve(&fixture, id).unwrap_err().to_string();
    assert!(refused.contains("couldn't be pinned"), "{refused}");
    // Asked again with the right target, it's pinned against that one.
    fixture.ask(Some("main"));
    let pin = fixture.review(id).request.pin.unwrap();
    assert_eq!((pin.ask, pin.target.as_deref(), pin.error), (2, Some("main"), None));
    fixture.connector_pins();
    let request = fixture.review(id).request;
    assert_eq!(request.snapshot.as_ref().unwrap().base_branch.as_deref(), Some("main"));
    assert!(!request.unpinned());
}

#[test]
fn a_stale_pin_result_is_dropped_and_the_newest_fills_its_own_request() {
    let fixture = Fixture::new();
    let id = fixture.ask(Some("main"));
    let first = fixture.hub.read(requests).unwrap().remove(0).pin.unwrap();
    assert_eq!(first.ask, 1);
    let stale = pin(&fixture.review(id), &first, fixture.cache.path(), 10).unwrap();
    // The agent moves the branch and asks again (in the same second) while the first pin runs.
    let head = commit(&fixture.worktree, "a.txt", "l1\nl2\nthree\nl4\nl5\n", "Lowercase");
    fixture.ask(Some("main"));
    let Pinned { git: read, snapshot, texts } = stale;
    let late = ReviewGitAction::Pinned { git: Box::new(read), snapshot: Box::new(snapshot), texts, ask: first.ask };
    fixture.hub.apply(&connector(), &late).unwrap();
    // It changed nothing: the review still waits on the newer request's pin.
    assert_eq!(fixture.review(id).request.snapshot, None);
    assert!(fixture.hub.read(book).unwrap().is_updating(id));
    // A late failure of the first is stale too: the agent hears nothing of it.
    let failed = ReviewGitAction::PinFailed { review: id, error: "Gone".into(), ask: first.ask };
    assert_eq!(fixture.hub.apply(&connector(), &failed).unwrap().effects, []);
    assert_eq!(fixture.review(id).request.pin_error(), None);

    fixture.connector_pins();
    let request = fixture.review(id).request;
    assert_eq!(request.snapshot.unwrap().head, head);
    // Each request's event has the version it compared: the first none, the update the new head.
    let versions: Vec<&str> =
        request.timeline.iter().filter_map(|event| event.version()).map(|version| version.head.as_str()).collect();
    assert_eq!(versions, [head.as_str()]);
    assert_eq!(fixture.git_of(id).range.unwrap().head, head);
}

#[test]
fn a_bot_outside_git_can_report_a_reviews_merge() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    approve(&fixture, id).unwrap();
    git(&fixture.main, &["merge", "--squash", "-q", "work"]);
    git(&fixture.main, &["commit", "-qm", "Merge the work"]);
    let squash = git(&fixture.main, &["rev-parse", "HEAD"]);
    let mut claim = claim(&fixture, "bot-merge", Claimed::Review { review: id }, &squash);
    claim.folder = fixture.cache.path().to_owned();
    claim.thread = ThreadRef { repo: claim.folder.clone(), id: "bot-home".into() };
    claim.by = Actor::Bot { id: "hubie".into() };
    fixture.hub.apply(&DataActor::Bot { id: "hubie".into() }, &ReviewGitAction::Claim(claim)).unwrap();
    assert!(
        matches!(check_claim(&fixture, "bot-merge"), Some(ClaimOutcome::Verified { commit, .. }) if commit == squash)
    );
    assert!(settle(&fixture, "bot-merge").result.is_ok());
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::Done);
}

#[test]
fn a_merge_claim_before_the_pin_waits_for_it_and_is_checked_against_it() {
    let fixture = Fixture::new();
    let id = fixture.ask(Some("main"));
    // The worktree's own head, not merged anywhere.
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    let of = Claimed::Review { review: id };
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "c1", of, &head))).unwrap();
    // No branch pair yet: the claim waits.
    assert_eq!(check_claim(&fixture, "c1"), None);
    assert_eq!(fixture.hub.read(claims).unwrap()[0].outcome, None);
    fixture.connector_pins();
    let Some(ClaimOutcome::Rejected { message }) = check_claim(&fixture, "c1") else { panic!("not on main") };
    assert!(message.contains("isn't on main"), "{message}");
    assert!(settle(&fixture, "c1").result.is_err());
    assert_eq!(fixture.review(id).request.merged, None);
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::InReview);
}

#[test]
fn a_merge_claim_on_a_review_whose_pin_failed_is_answered_with_why() {
    let fixture = Fixture::new();
    let id = fixture.ask(Some("main"));
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    let of = Claimed::Review { review: id };
    // Claimed while the first pin runs; then the agent asks again, naming a branch that isn't there.
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "c1", of, &head))).unwrap();
    fixture.ask(Some("nowhere"));
    fixture.connector_pins();
    assert!(fixture.review(id).request.pin_error().is_some());
    // The claim doesn't wait for a pin that won't come: it's rejected, saying what to do.
    let Some(ClaimOutcome::Rejected { message }) = check_claim(&fixture, "c1") else { panic!("left waiting") };
    assert!(message.starts_with(&format!("Review {id} has no pinned diff: No branch named nowhere")), "{message}");
    assert!(message.ends_with("Ask for the review again with request_review."), "{message}");
    assert_eq!(settle(&fixture, "c1").result.err(), Some(message.clone()));
    // A claim the app would record now is refused at once, the same way, the ticket's own included.
    assert_eq!(fixture.review(id).request.unpinned_merge_reason(id), Some(message.clone()));
    assert_eq!(fixture.tasks().work_merge_refusal(fixture.ticket), Some(message));
    // Asked again with the right target, it's reported through the review, not by commit.
    fixture.ask(Some("main"));
    let pinning = fixture.tasks().work_merge_refusal(fixture.ticket).unwrap();
    assert!(pinning.contains("still pinning its diff"), "{pinning}");
    fixture.connector_pins();
    assert_eq!(fixture.review(id).request.unpinned_merge_reason(id), None);
    let refused = fixture.tasks().work_merge_refusal(fixture.ticket).unwrap();
    assert!(refused.contains("report a review's merge with review_answer"), "{refused}");
}

#[test]
fn two_claims_about_one_review_each_get_their_own_check() {
    let fixture = Fixture::new();
    let id = fixture.ask(Some("main"));
    fixture.connector_pins();
    approve(&fixture, id).unwrap();
    git(&fixture.main, &["merge", "--squash", "-q", "work"]);
    git(&fixture.main, &["commit", "-qm", "Merge the work"]);
    let squash = git(&fixture.main, &["rev-parse", "HEAD"]);
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    let of = Claimed::Review { review: id };
    // A wrong commit, then the right one, in the same second, before the connector checks the first.
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "wrong", of.clone(), &head))).unwrap();
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "right", of.clone(), &squash))).unwrap();
    // Each claim has an id of its own.
    let again = ReviewGitAction::Claim(claim(&fixture, "right", of, &squash));
    assert!(fixture.hub.apply(&agent(), &again).is_err());
    assert!(matches!(check_claim(&fixture, "wrong"), Some(ClaimOutcome::Rejected { .. })));
    let right = fixture.hub.read(claims).unwrap().into_iter().find(|claim| claim.id == "right").unwrap();
    assert_eq!(right.outcome, None);
    assert!(matches!(check_claim(&fixture, "right"), Some(ClaimOutcome::Verified { .. })));
    // Each is followed as its own check says.
    assert!(settle(&fixture, "wrong").result.is_err());
    let settled = settle(&fixture, "right");
    assert_eq!(settled.claim.commit, squash);
    assert!(settled.result.is_ok());
    assert_eq!(fixture.review(id).request.merged.unwrap().commit, squash);
}

#[test]
fn a_verified_merge_is_recorded_in_the_write_that_settles_its_claim() {
    let fixture = Fixture::new();
    // The ticket's work is squash-merged without a review.
    git(&fixture.main, &["merge", "--squash", "-q", "work"]);
    git(&fixture.main, &["commit", "-qm", "Merge the work"]);
    let squash = git(&fixture.main, &["rev-parse", "HEAD"]);
    let of = Claimed::Work { task: fixture.ticket };
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "c1", of, &squash))).unwrap();
    assert!(matches!(check_claim(&fixture, "c1"), Some(ClaimOutcome::Verified { .. })));
    // Checked, it stays until the app has followed it, however long that takes (the app closed meanwhile).
    assert!(fixture.hub.read(claims).unwrap()[0].outcome.is_some());
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::InDevelopment);
    let settled = settle(&fixture, "c1");
    let (_, tasks) = settled.result.unwrap();
    let task = tasks.get(fixture.ticket).unwrap();
    assert_eq!(task.status, crate::Status::Done);
    assert_eq!(task.outcome.as_deref(), Some(format!("Merged into main as {}", &squash[..7]).as_str()));
    // Both landed: the claim is gone, the ticket done.
    assert_eq!(fixture.hub.read(claims).unwrap(), []);
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::Done);
}

#[test]
fn a_merge_seen_first_is_checked_and_its_claim_goes_through() {
    let fixture = Fixture::new();
    let id = fixture.ask(Some("main"));
    fixture.connector_pins();
    approve(&fixture, id).unwrap();
    git(&fixture.main, &["merge", "--squash", "-q", "work"]);
    git(&fixture.main, &["commit", "-qm", "Merge the work"]);
    let squash = git(&fixture.main, &["rev-parse", "HEAD"]);
    // Agent Hub sees the work on main and closes the review as merged before the agent says so.
    fixture.connector_reads(id);
    let (_, landed) = found_merges(&fixture.tasks(), &fixture.hub.read(book).unwrap()).remove(0);
    apply(&fixture.hub, &Role::App, Op::ReviewMerged { id, commit: landed.commit, subject: landed.subject });
    // Its claim is still checked against the pinned branches, and settles as gone through.
    let of = Claimed::Review { review: id };
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "c1", of.clone(), &squash[..9]))).unwrap();
    assert!(matches!(check_claim(&fixture, "c1"), Some(ClaimOutcome::Verified { .. })));
    let settled = settle(&fixture, "c1");
    assert_eq!(settled.result.map(|(applied, _)| applied), Ok(Applied::default()));
    assert_eq!(fixture.review(id).request.merged.unwrap().commit, squash);
    // A wrong commit is still rejected.
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    fixture.hub.apply(&agent(), &ReviewGitAction::Claim(claim(&fixture, "c2", of, &head))).unwrap();
    assert!(matches!(check_claim(&fixture, "c2"), Some(ClaimOutcome::Rejected { .. })));
}

impl Fixture {
    /// `role` asks for a review of branch `branch` of the main repository, which isn't what's
    /// checked out there, on `ticket` (or, with none, on its thread).
    fn ask_branch(&self, role: &Role, ticket: Option<TaskId>, branch: &str) -> Result<ReviewId, Error> {
        let pin = PinAsk {
            folder: self.main.clone(),
            target: Some("main".into()),
            branch: Some(branch.into()),
            threads: 0,
            ask: 0,
        };
        let request = ReviewRequest { summary: "Polish".into(), ..ReviewRequest::default() };
        let new = NewReview {
            title: "Polish".into(),
            repo: Some(self.main.clone()),
            ticket,
            pin: Some(pin),
            request,
            ..NewReview::default()
        };
        let action = TaskAction::new(role.clone(), Op::RequestReview { review: new, texts: Texts::new() });
        self.hub.apply(&data::actor(role), &action)?;
        Ok(action.take().unwrap().0.review.unwrap())
    }
}

#[test]
fn a_thread_reviews_a_branch_that_isnt_checked_out_anywhere_it_works() {
    let fixture = Fixture::new();
    // A bot's thread: its folder isn't the repository, and the branch isn't a ticket's.
    let bot = ThreadRef { repo: fixture.main.parent().unwrap().join("home"), id: "genie".into() };
    git(&fixture.main, &["branch", "polish", "work"]);
    let id = fixture.ask_branch(&Role::Agent { thread: bot.clone() }, None, "polish").unwrap();
    let review = fixture.review(id);
    assert_eq!(review.on, ReviewOn::Thread { thread: bot });
    assert_eq!(review.repo.as_deref(), Some(fixture.main.as_path()));
    assert_eq!(review.request.pin.as_ref().and_then(|pin| pin.branch.as_deref()), Some("polish"));
    fixture.connector_pins();
    let snapshot = fixture.review(id).request.snapshot.unwrap();
    assert_eq!(snapshot.branch.as_deref(), Some("polish"));
    assert_eq!(snapshot.head, git(&fixture.main, &["rev-parse", "polish"]));
    assert_eq!(snapshot.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
    // What git reads of it follows the branch in that repository, not a folder.
    let read = fixture.git_of(id);
    assert_eq!(read.head.map(|tip| tip.branch), Some("polish".into()));
    assert_eq!(read.commits.iter().map(|commit| commit.subject.as_str()).collect::<Vec<_>>(), ["Change line 3"]);
    // Asked again, it keeps both.
    let again = fixture.ask_branch(&Role::Agent { thread: fixture.review(id).requester.unwrap() }, None, "polish");
    assert_eq!(again.unwrap(), id);
    let pin = fixture.review(id).request.pin.unwrap();
    assert_eq!((pin.ask, pin.branch.as_deref()), (2, Some("polish")));
    assert_eq!(fixture.review(id).repo.as_deref(), Some(fixture.main.as_path()));
}

#[test]
fn a_ticket_review_can_name_its_branch_instead_of_the_agents_worktree() {
    let fixture = Fixture::new();
    git(&fixture.main, &["branch", "other", "work"]);
    let id = fixture.ask_branch(&Role::Operator, Some(fixture.ticket), "other").unwrap();
    assert_eq!(fixture.review(id).on, ReviewOn::Ticket { ticket: fixture.ticket });
    fixture.connector_pins();
    let snapshot = fixture.review(id).request.snapshot.unwrap();
    assert_eq!(snapshot.branch.as_deref(), Some("other"));
    assert_eq!(snapshot.head, git(&fixture.worktree, &["rev-parse", "HEAD"]));
}

#[test]
fn a_branch_that_isnt_there_fails_its_pin_in_plain_words() {
    let fixture = Fixture::new();
    let id = fixture.ask_branch(&Role::Operator, Some(fixture.ticket), "nope").unwrap();
    fixture.connector_pins();
    let review = fixture.review(id);
    assert!(review.request.unpinned());
    let error = review.request.pin_error().unwrap();
    assert!(error.contains("There's no branch nope"), "{error}");
}

impl Fixture {
    /// A bot's home, which isn't a repository, and a new branch `branch` of the work in main.
    fn bot_home_with_branch(&self, branch: &str) -> ThreadRef {
        git(&self.main, &["branch", branch, "work"]);
        ThreadRef { repo: self.main.parent().unwrap().join("home"), id: "hubie-home".into() }
    }

    /// Squash-merges `branch` into main: the commit.
    fn squash(&self, branch: &str) -> String {
        git(&self.main, &["merge", "--squash", "-q", branch]);
        git(&self.main, &["commit", "-qm", "Merge the work"]);
        git(&self.main, &["rev-parse", "HEAD"])
    }

    /// The bot says, from its home, that it merged review `id` as `commit`.
    fn bot_claims(&self, home: &ThreadRef, id: ReviewId, commit: &str) {
        let mut claim = claim(self, "bot-merge", Claimed::Review { review: id }, commit);
        claim.folder = home.repo.clone();
        claim.thread = home.clone();
        claim.by = Actor::Bot { id: "hubie".into() };
        self.hub.apply(&DataActor::Bot { id: "hubie".into() }, &ReviewGitAction::Claim(claim)).unwrap();
    }
}

#[test]
fn a_bot_outside_git_lands_a_named_branch_and_its_review_merges() {
    let fixture = Fixture::new();
    let home = fixture.bot_home_with_branch("landing");
    let bot = Role::Bot { id: "hubie".into() };
    let id = fixture.ask_branch(&bot, Some(fixture.ticket), "landing").unwrap();
    assert_eq!(fixture.review(id).repo.as_deref(), Some(fixture.main.as_path()));
    fixture.connector_pins();
    approve(&fixture, id).unwrap();
    let squash = fixture.squash("landing");
    fixture.bot_claims(&home, id, &squash);
    assert!(
        matches!(check_claim(&fixture, "bot-merge"), Some(ClaimOutcome::Verified { commit, .. }) if commit == squash)
    );
    assert!(settle(&fixture, "bot-merge").result.is_ok());
    assert_eq!(fixture.review(id).request.merged.unwrap().commit, squash);
    assert_eq!(fixture.tasks().get(fixture.ticket).unwrap().status, crate::Status::Done);
    assert_eq!(found_merges(&fixture.tasks(), &fixture.hub.read(book).unwrap()).len(), 0);
}

#[test]
fn asking_again_with_a_repo_and_branch_moves_the_review_to_that_repo() {
    let fixture = Fixture::new();
    let home = fixture.bot_home_with_branch("landing");
    // Opened with the folder the bot works from, which isn't the repository.
    let request = ReviewRequest { summary: "Polish".into(), ..ReviewRequest::default() };
    let new = NewReview {
        title: "Polish".into(),
        repo: Some(home.repo.clone()),
        ticket: Some(fixture.ticket),
        request,
        ..NewReview::default()
    };
    let op = Op::RequestReview { review: new, texts: Texts::new() };
    let id = apply(&fixture.hub, &Role::Operator, op).review.unwrap();
    assert_eq!(fixture.review(id).repo.as_deref(), Some(home.repo.as_path()));
    let again = fixture.ask_branch(&Role::Bot { id: "hubie".into() }, Some(fixture.ticket), "landing").unwrap();
    assert_eq!(again, id);
    assert_eq!(fixture.review(id).repo.as_deref(), Some(fixture.main.as_path()));
    fixture.connector_pins();
    approve(&fixture, id).unwrap();
    let squash = fixture.squash("landing");
    fixture.bot_claims(&home, id, &squash);
    assert!(matches!(check_claim(&fixture, "bot-merge"), Some(ClaimOutcome::Verified { .. })));
}

#[test]
fn an_agents_review_is_in_its_tickets_repo_not_the_folder_it_works_from() {
    let fixture = Fixture::new();
    let elsewhere = ThreadRef { repo: fixture.main.parent().unwrap().join("home"), id: "elsewhere".into() };
    let attach = Op::Attach { id: fixture.ticket, thread: elsewhere.clone(), executing: true };
    apply(&fixture.hub, &Role::Operator, attach);
    let request = ReviewRequest { summary: "Done".into(), ..ReviewRequest::default() };
    let new = NewReview { title: "Fix it".into(), request, ..NewReview::default() };
    let role = Role::Agent { thread: elsewhere };
    let id = apply(&fixture.hub, &role, Op::RequestReview { review: new, texts: Texts::new() }).review.unwrap();
    assert_eq!(fixture.review(id).repo.as_deref(), Some(fixture.main.as_path()));
}

/// What the connector does for a read of `id` whatever the tips: the messages it sent its author.
fn read_and_tell(fixture: &Fixture, id: ReviewId) -> Vec<String> {
    let review = fixture.review(id);
    let kept = fixture.hub.read(|read| of(read, id)).unwrap();
    let git = read(&review, kept.as_ref(), fixture.cache.path(), 30);
    let committed =
        fixture.hub.apply(&connector(), &ReviewGitAction::Read { git: Box::new(git), asked_at: 30 }).unwrap();
    committed.effects.iter().map(|effect| effect.payload["text"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn a_branch_behind_its_target_says_how_far_and_tells_its_author_once_per_move() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    assert_eq!(fixture.git_of(id).behind_target, None);
    assert_eq!(read_and_tell(&fixture, id), Vec::<String>::new());

    // The target moves on: the read says how far, and the author is told.
    let tip = commit(&fixture.main, "b.txt", "b\n", "Elsewhere");
    let told = read_and_tell(&fixture, id);
    let read = fixture.git_of(id);
    let behind = read.behind_target.clone().unwrap();
    assert_eq!((behind.commits, behind.tip.as_str(), behind.target()), (1, tip.as_str(), "main"));
    assert_eq!(read.behind_notified.as_deref(), Some(tip.as_str()));
    // Only the branch's own change is shown.
    assert_eq!(read.files.iter().map(|file| file.change.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
    assert_eq!(told.len(), 1);
    assert_eq!(
        told[0],
        format!(
            "Review {id}: work is 1 commit behind main ({}). Rebase it onto main and the review will update by \
             itself. Agent Hub doesn't rebase for you.",
            &tip[..8]
        )
    );
    // The same tip again: nothing more.
    assert_eq!(read_and_tell(&fixture, id), Vec::<String>::new());
    // Moved again: told once more, with the new count.
    let tip = commit(&fixture.main, "c.txt", "c\n", "Elsewhere again");
    let told = read_and_tell(&fixture, id);
    assert_eq!((told.len(), fixture.git_of(id).behind_target.unwrap().commits), (1, 2));
    assert!(told[0].contains("2 commits behind main"), "{}", told[0]);

    // A rebase: the base moves to the target's tip, and nothing is behind or remembered.
    git(&fixture.worktree, &["rebase", "-q", "main"]);
    assert_eq!(read_and_tell(&fixture, id), Vec::<String>::new());
    let read = fixture.git_of(id);
    assert_eq!((read.behind_target, read.behind_notified), (None, None));
    assert_eq!(read.range.unwrap().base, tip);
    assert_eq!(read.files.len(), 1);
    // Moving again afterwards tells again.
    commit(&fixture.main, "d.txt", "d\n", "Once more");
    assert_eq!(read_and_tell(&fixture, id).len(), 1);
}

#[test]
fn a_branch_cut_from_the_remote_is_read_against_it_and_its_moving_alone_is_noticed() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    let start = git(&fixture.main, &["rev-parse", "main"]);
    // The remote is ahead of local main: the branch was rebased onto it.
    git(&fixture.main, &["checkout", "-q", "--detach"]);
    let upstream = commit(&fixture.main, "up.txt", "up\n", "Upstream");
    git(&fixture.main, &["checkout", "-q", "main"]);
    git(&fixture.main, &["update-ref", "refs/remotes/origin/main", &upstream]);
    git(&fixture.worktree, &["rebase", "-q", &upstream]);
    let review = fixture.review(id);
    fixture.connector_reads(id);
    let read = fixture.git_of(id);
    assert_eq!(read.base.as_ref().unwrap().commit, upstream);
    assert_eq!(read.range.as_ref().unwrap().base, upstream);
    assert_eq!(read.files.iter().map(|file| file.change.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
    assert_eq!(read.behind_target, None);
    assert!(current(&read, tips(&review).as_ref()));
    assert_ne!(start, upstream);

    // A fetch that moves only origin/main makes the read stale, and the branch behind it.
    git(&fixture.main, &["checkout", "-q", "--detach", &upstream]);
    let newer = commit(&fixture.main, "newer.txt", "n\n", "Newer");
    git(&fixture.main, &["checkout", "-q", "main"]);
    git(&fixture.main, &["update-ref", "refs/remotes/origin/main", &newer]);
    assert!(!current(&read, tips(&review).as_ref()));
    fixture.connector_reads(id);
    let read = fixture.git_of(id);
    assert_eq!(read.behind_target.unwrap().commits, 1);
    assert_eq!(read.conflicts, None);
}

#[test]
fn a_merged_review_isnt_told_its_branch_is_behind() {
    let fixture = Fixture::new();
    let id = fixture.ask(None);
    fixture.connector_pins();
    git(&fixture.main, &["merge", "--squash", "-q", "work"]);
    git(&fixture.main, &["commit", "-qm", "Merge the work"]);
    fixture.connector_reads(id);
    let landed = fixture.git_of(id).landed.unwrap();
    apply(&fixture.hub, &Role::App, Op::ReviewMerged { id, commit: landed.commit, subject: landed.subject });
    commit(&fixture.main, "b.txt", "b\n", "Elsewhere");
    assert_eq!(read_and_tell(&fixture, id), Vec::<String>::new());
    assert_eq!(fixture.git_of(id).behind_target, None);
}
