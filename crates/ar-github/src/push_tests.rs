//! Sending to GitHub, through the engine and a `curl` that answers from recorded fixtures.

use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ar_data::sync::Engine;
use ar_data::{Actor, Hub};
use ar_tasks::connection::{ConnectionAction, HostedRepo, PullRequests};
use ar_tasks::hosted::PulledPerson;
use ar_tasks::hosted::github_edits::{GithubEditAction, with_marker};
use ar_tasks::hosted::reviews::{PulledReview, PulledReviewComment, PulledReviews, PulledThread};
use ar_tasks::model::{ReviewAnswer, ReviewChange, Verdict};
use ar_tasks::review::ReviewChecks;
use ar_tasks::{Account, CodeReview, Host, HostedAction, Op, RemoteId, ReviewId, Role, TaskAction};

use super::*;

fn fixture(file: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// The nonce the marked fixtures carry, which a test swaps for the one its effect has.
const NONCE: &str = "nonce-fixture";

/// A `curl` that answers by a word of the request on its standard input: the fixtures for the
/// key, one per time it's asked (the last again after that), with a status. Each key it matched
/// is logged to `ops`, and what was asked to `bodies`.
fn fake_curl(dir: &Path, answers: &[(&str, &[&str], u16)], nonce: Option<&str>) -> Http {
    let mut script = String::from("#!/bin/sh\ninput=$(cat)\n");
    let ops = dir.join("ops");
    let bodies = dir.join("bodies");
    let _ = writeln!(script, "printf '%s\\n' \"$input\" >> '{}'", bodies.display());
    for (index, (key, files, status)) in answers.iter().enumerate() {
        let count = dir.join(format!("count{index}"));
        let mut pick = String::new();
        for (at, file) in files.iter().enumerate() {
            let body = dir.join(format!("{index}-{at}.json"));
            std::fs::write(&body, fixture(file).replace(NONCE, nonce.unwrap_or(NONCE))).unwrap();
            let _ = write!(pick, "if [ \"$n\" -le {at} ]; then cat '{}'; el", body.display());
        }
        pick.push_str("se :; fi");
        let last = dir.join(format!("{index}-{}.json", files.len() - 1));
        let _ = writeln!(
            script,
            "case \"$input\" in *'{key}'*) n=$(cat '{c}' 2>/dev/null || echo 0); echo $((n+1)) > '{c}'; echo '{key}' >> '{ops}'; \
             {pick}; if [ \"$n\" -ge {len} ]; then cat '{last}'; fi; printf '\\n%s' {status}; exit 0;; esac",
            c = count.display(),
            ops = ops.display(),
            len = files.len(),
            last = last.display(),
        );
    }
    script.push_str("printf '\\n%s' 404\n");
    let program = dir.join("curl");
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    Http::with_curl(program)
}

fn viewer() -> PulledPerson {
    PulledPerson {
        id: "583231".into(),
        name: "Ada".into(),
        login: Some("ada".into()),
        email: None,
        avatar: None,
        url: None,
    }
}

fn comment(id: &str, by: &str, at: i64, body: &str) -> PulledReviewComment {
    PulledReviewComment {
        remote: RemoteId { id: Some(id.into()), url: None },
        by: Some(by.into()),
        at,
        body: body.into(),
        round: None,
    }
}

fn pulled() -> PulledReview {
    PulledReview {
        id: "PR_demo_17".into(),
        number: 17,
        url: "https://github.com/fixture/demo/pull/17".into(),
        title: "Import the demo patch".into(),
        body: String::new(),
        author: Some("grace".into()),
        reviewers: vec!["583231".into()],
        branch: "github-feature".into(),
        head: "a".repeat(40),
        base_branch: "main".into(),
        base: "b".repeat(40),
        created: 1,
        updated: 2,
        open: true,
        draft: false,
        changes_requested: false,
        involves_viewer: true,
        checks: ReviewChecks::Passing,
        merged: None,
        rounds: Vec::new(),
        threads: vec![PulledThread {
            id: "PRRT_first".into(),
            path: "README.md".into(),
            line: Some(5),
            end_line: None,
            old_side: false,
            start_old_side: None,
            resolved: false,
            outdated: false,
            comments: vec![comment("PRRC_first", "grace", 5, "Keep this explanation with the change.")],
        }],
        comments: Vec::new(),
    }
}

struct World {
    hub: Arc<Hub>,
    engine: Option<Engine>,
    dir: tempfile::TempDir,
    review: ReviewId,
}

fn connector_actor() -> Actor {
    Actor::Connector { name: "github".into() }
}

/// A hub with the pull request stored, and the engine sending through `answers`.
fn world(answers: &[(&str, &[&str], u16)]) -> World {
    let mut world = World::new();
    world.start(answers, None);
    world
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let hub = Arc::new(Hub::in_memory().unwrap());
        let repo = PathBuf::from("/demo");
        hub.apply(
            &connector_actor(),
            &ConnectionAction::Verified {
                host: Host::Github,
                viewer: Account { id: "583231".into(), login: Some("ada".into()), url: None },
                teams: Vec::new(),
                repos: vec![HostedRepo { name: "fixture/demo".into(), path: repo.clone(), reachable: true }],
                from_cli: false,
            },
        )
        .unwrap();
        let page = PulledReviews {
            repo,
            scope: "fixture/demo".into(),
            selection: PullRequests::InvolvingMe,
            viewer: viewer(),
            people: Vec::new(),
            reviews: vec![pulled()],
            missing: Vec::new(),
            asked_at: 3,
        };
        hub.apply(&connector_actor(), &HostedAction::StoreReviews(Box::new(page))).unwrap();
        let review = hub.read(|read| Ok(read.all::<CodeReview>()?[0].id)).unwrap();
        Self { hub, engine: None, dir, review }
    }

    /// Starts sending; `nonce` is put where the marked fixtures have theirs.
    fn start(&mut self, answers: &[(&str, &[&str], u16)], nonce: Option<&str>) {
        let mut with_user = vec![("/user", &["user.json"][..], 200)];
        with_user.extend_from_slice(answers);
        let http = fake_curl(self.dir.path(), &with_user, nonce);
        let sources = Sources {
            saved: Arc::new(|| Some("ghp_secret".into())),
            cli_allowed: Arc::new(|| true),
            cli: Arc::new(|| None),
            repos: Arc::new(Vec::new),
        };
        let connector = GithubConnector::new(sources).with_http(http);
        // Nothing else to wait out between requests.
        let connector = GithubConnector { pacer: Pacer::new(Duration::ZERO), ..connector };
        self.engine = Some(Engine::start(&self.hub, vec![Box::new(connector)]).unwrap());
    }

    /// The nonce of the first effect waiting to go out.
    fn nonce(&self) -> String {
        self.unsent()[0].effect.payload["nonce"].as_str().unwrap().to_owned()
    }
}

impl World {
    fn say(&self, role: Role, op: Op) {
        let actor = ar_tasks::data::actor(&role);
        self.hub.apply(&actor, &TaskAction::new(role, op)).unwrap();
    }

    fn review(&self) -> CodeReview {
        self.hub.read(|read| ar_tasks::data::review(read, self.review)).unwrap().unwrap()
    }

    fn unsent(&self) -> Vec<ar_data::sync::Unsent> {
        self.hub.read(|read| read.unsent("github")).unwrap()
    }

    /// Waits until the outbox has nothing waiting that isn't failed.
    fn drained(&self) -> Vec<ar_data::sync::Unsent> {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let left = self.unsent();
            if left.iter().all(|row| row.failed) || Instant::now() > until {
                return left;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn ops(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("ops")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn asked(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("bodies")).unwrap_or_default()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.shutdown();
        }
    }
}

fn comment_op(id: ReviewId, thread: Option<u64>, text: &str) -> Op {
    Op::ReviewComment { id, thread, text: Some(text.into()), resolve: None, path: None, lines: None, code: None }
}

/// What was asked of GitHub, in order, without the check of who the token is.
fn mutations(ops: &[String]) -> Vec<&str> {
    ops.iter().map(String::as_str).filter(|op| *op != "/user").collect()
}

#[test]
fn a_comment_is_sent_with_its_marker_and_the_ids_come_back_and_the_token_never_does() {
    let world = world(&[
        ("FindComment", &["push_find_comment_empty.json"], 200),
        ("AddComment", &["push_add_comment.json"], 200),
    ]);
    world.say(Role::Operator, comment_op(world.review, None, "Looks good"));
    assert_eq!(world.drained().len(), 0);
    assert_eq!(mutations(&world.ops()), ["FindComment", "AddComment"]);
    let asked = world.asked();
    assert!(asked.contains("agent-hub:") && asked.contains("Looks good"));
    let mine = world.review();
    let sent = mine
        .request
        .timeline
        .iter()
        .find_map(|event| match &event.what {
            ReviewChange::Comment { text, remote } if text == "Looks good" => remote.clone(),
            _ => None,
        })
        .expect("its id is stored");
    assert_eq!(sent.id.as_deref(), Some("IC_new"));
    // The token is on curl's standard input as a header and nowhere else.
    assert!(!world.dir.path().join("ops").to_str().unwrap().contains("ghp_secret"));
}

#[test]
fn a_comment_that_went_out_before_its_answer_was_written_is_found_by_its_marker_and_not_sent_again() {
    let mut world = World::new();
    world.say(Role::Operator, comment_op(world.review, None, "Looks good"));
    let nonce = world.nonce();
    world.start(
        &[("FindComment", &["push_find_comment_marked.json"], 200), ("AddComment", &["push_add_comment.json"], 200)],
        Some(&nonce),
    );
    assert_eq!(world.drained().len(), 0);
    assert_eq!(mutations(&world.ops()), ["FindComment"], "found, not sent again");
    let id = world.review().request.timeline.iter().find_map(|event| match &event.what {
        ReviewChange::Comment { text, remote } if text == "Looks good" => remote.clone()?.id,
        _ => None,
    });
    assert_eq!(id.as_deref(), Some("IC_sent"));
}

#[test]
fn the_marker_is_what_finds_a_send_that_already_went_out() {
    let seen = |body: &str| ar_tasks::hosted::github_edits::split_marker(body);
    let marked = with_marker("Looks good", "nonce-fixture");
    assert_eq!(seen(&marked), ("Looks good".to_owned(), Some("nonce-fixture".to_owned())));
    assert_eq!(seen(&with_marker("", "n")), (String::new(), Some("n".to_owned())));
    assert_eq!(seen("Nothing hidden"), ("Nothing hidden".to_owned(), None));
    let fixture: serde_json::Value = serde_json::from_str(&fixture("push_find_comment_marked.json")).unwrap();
    let body = fixture["data"]["node"]["comments"]["nodes"][1]["body"].as_str().unwrap();
    assert_eq!(seen(body).1.as_deref(), Some("nonce-fixture"));
}

#[test]
fn a_review_with_a_thread_and_a_reply_is_one_review_and_the_ids_are_stored() {
    let mut world = World::new();
    let answer = Op::Answer {
        id: world.review,
        answer: ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: Some("Needs a test".into()),
            line_comments: vec![ar_tasks::model::LineComment {
                path: "src/lib.rs".into(),
                line: Some(4),
                end_line: None,
                old_side: false,
                start_old_side: None,
                code: None,
                from: None,
                text: "Rename this".into(),
            }],
            replies: vec![ar_tasks::model::ReviewReply { thread: 1, text: "Agreed, done.".into(), resolve: false }],
        },
    };
    world.say(Role::Operator, answer);
    let nonce = world.nonce();
    world.start(
        &[
            ("FindReview", &["push_find_review_empty.json", "push_find_review_sent.json"], 200),
            ("AddReview", &["push_add_review.json"], 200),
            ("AddReply", &["push_add_reply.json"], 200),
            ("Submit", &["push_submit.json"], 200),
        ],
        Some(&nonce),
    );
    assert!(world.drained().is_empty(), "{:?}", world.unsent());
    assert_eq!(mutations(&world.ops()), ["FindReview", "AddReview", "AddReply", "Submit", "FindReview"]);
    let asked = world.asked();
    assert!(asked.contains("REQUEST_CHANGES") && asked.contains("Rename this") && asked.contains("PRRT_first"));
    let mine = world.review();
    let thread = mine.request.threads.iter().find(|thread| thread.id == 2).unwrap();
    assert_eq!(thread.remote.as_ref().and_then(|remote| remote.id.as_deref()), Some("PRRT_new"));
    assert_eq!(thread.comments[0].remote.as_ref().and_then(|remote| remote.id.as_deref()), Some("PRRC_line"));
    let reply = &mine.request.threads[0].comments.last().unwrap();
    assert_eq!(reply.remote.as_ref().and_then(|remote| remote.id.as_deref()), Some("PRRC_reply2"));
    let round = mine.request.timeline.iter().find_map(|event| match &event.what {
        ReviewChange::Submitted { remote, .. } => remote.clone(),
        _ => None,
    });
    assert_eq!(round.and_then(|round| round.id).as_deref(), Some("PRR_new"));
}

#[test]
fn a_half_sent_review_of_ours_is_deleted_and_sent_again_and_a_submitted_one_is_not_sent_twice() {
    let answer = |world: &World| Op::Answer {
        id: world.review,
        answer: ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: Some("Needs a test".into()),
            line_comments: Vec::new(),
            replies: Vec::new(),
        },
    };
    // A pending review with our marker: a crash before it was submitted.
    let mut half = World::new();
    half.say(Role::Operator, answer(&half));
    let nonce = half.nonce();
    half.start(
        &[
            ("FindReview", &["push_find_review_pending.json", "push_find_review_sent.json"], 200),
            ("DeleteReview", &["push_delete_review.json"], 200),
            ("AddReview", &["push_add_review.json"], 200),
            ("Submit", &["push_submit.json"], 200),
        ],
        Some(&nonce),
    );
    assert_eq!(half.drained().len(), 0);
    assert_eq!(mutations(&half.ops()), ["FindReview", "DeleteReview", "AddReview", "Submit", "FindReview"]);
    drop(half);

    // Submitted already: only looked for.
    let mut sent = World::new();
    sent.say(Role::Operator, answer(&sent));
    let nonce = sent.nonce();
    sent.start(&[("FindReview", &["push_find_review_sent.json"], 200)], Some(&nonce));
    assert_eq!(sent.drained().len(), 0);
    assert_eq!(mutations(&sent.ops()), ["FindReview"]);
    let round = sent.review().request.timeline.iter().find_map(|event| match &event.what {
        ReviewChange::Submitted { remote, .. } => remote.clone()?.id,
        _ => None,
    });
    assert_eq!(round.as_deref(), Some("PRR_new"));
}

#[test]
fn resolve_and_close_read_the_state_first_and_do_nothing_when_it_already_matches() {
    let world = world(&[
        ("ThreadState", &["push_thread_resolved.json"], 200),
        ("Resolve", &["push_resolve.json"], 200),
        ("PullState", &["push_pull_open.json"], 200),
        ("Close", &["push_close.json"], 200),
    ]);
    world.say(
        Role::Operator,
        Op::ReviewComment {
            id: world.review,
            thread: Some(1),
            text: None,
            resolve: Some(true),
            path: None,
            lines: None,
            code: None,
        },
    );
    world.hub.apply(&Actor::Operator, &GithubEditAction::Close { review: world.review }).unwrap();
    assert_eq!(world.drained().len(), 0);
    assert_eq!(mutations(&world.ops()), ["ThreadState", "PullState", "Close"], "the resolve was already there");
}

#[test]
fn a_merge_squashes_where_the_repository_allows_it_and_falls_back_to_a_merge_commit() {
    for (state, method) in [("push_pull_open.json", "SQUASH"), ("push_pull_open_no_squash.json", "MERGE")] {
        let world = world(&[("PullState", &[state], 200), ("Merge", &["push_merge.json"], 200)]);
        world.hub.apply(&Actor::Operator, &GithubEditAction::Merge { review: world.review }).unwrap();
        assert_eq!(world.drained().len(), 0);
        let asked = world.asked();
        assert!(asked.contains(method), "{method}");
        assert!(asked.contains(&"a".repeat(40)), "expected head");
    }
}

#[test]
fn a_merge_already_there_is_applied_and_a_refusal_shows_githubs_reason() {
    let merged = world(&[("PullState", &["push_pull_merged.json"], 200)]);
    merged.hub.apply(&Actor::Operator, &GithubEditAction::Merge { review: merged.review }).unwrap();
    assert_eq!(merged.drained().len(), 0);
    assert_eq!(mutations(&merged.ops()), ["PullState"]);
    drop(merged);

    let refused = world(&[("PullState", &["push_pull_open.json"], 200), ("Merge", &["push_merge_refused.json"], 200)]);
    refused.hub.apply(&Actor::Operator, &GithubEditAction::Merge { review: refused.review }).unwrap();
    let left = refused.drained();
    assert_eq!(left.len(), 1);
    assert!(left[0].failed);
    assert_eq!(left[0].error.as_deref(), Some("Base branch policy prohibits the merge."));
    // Nothing was applied here: the pull request is as it was.
    assert!(refused.review().is_open());
}

#[test]
fn what_github_refuses_is_shown_as_it_said_it_and_a_rate_limit_waits() {
    let forbidden = world(&[("FindComment", &["push_forbidden.json"], 200)]);
    forbidden.say(Role::Operator, comment_op(forbidden.review, None, "Hello"));
    let left = forbidden.drained();
    assert_eq!(left[0].error.as_deref(), Some("Needs write access to pull requests"));
    drop(forbidden);

    let own = world(&[
        ("FindReview", &["push_find_review_empty.json"], 200),
        ("AddReview", &["push_add_review.json"], 200),
        ("Submit", &["push_own_review.json"], 200),
        ("DeleteReview", &["push_delete_review.json"], 200),
    ]);
    own.say(
        Role::Operator,
        Op::Answer {
            id: own.review,
            answer: ReviewAnswer {
                verdict: Verdict::Approved,
                comment: None,
                line_comments: Vec::new(),
                replies: Vec::new(),
            },
        },
    );
    let left = own.drained();
    assert_eq!(left[0].error.as_deref(), Some("Can not approve your own pull request"));
    assert!(own.ops().contains(&"DeleteReview".to_owned()), "nothing is left half sent");
    // It stays here, as the review shows it.
    assert!(own.review().is_open());
    drop(own);

    let limited = world(&[("FindComment", &["push_rate_limited.json"], 200)]);
    limited.say(Role::Operator, comment_op(limited.review, None, "Hello"));
    std::thread::sleep(Duration::from_millis(500));
    let left = limited.unsent();
    assert_eq!(left.len(), 1);
    assert!(!left[0].failed, "waiting to try again, not refused");
}

#[test]
fn a_refusal_of_the_token_needs_sign_in_and_is_not_a_failure_of_the_change() {
    let world = world(&[("FindComment", &["bad_credentials.json"], 401)]);
    world.say(Role::Operator, comment_op(world.review, None, "Hello"));
    std::thread::sleep(Duration::from_millis(500));
    let left = world.unsent();
    assert_eq!(left.len(), 1);
    assert!(!left[0].failed, "it waits for a token that works");
}
