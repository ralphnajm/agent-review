//! What reviewing a pull request from GitHub queues for it, and how a pull treats what hasn't
//! gone out yet.

use std::path::PathBuf;

use ar_data::{Actor as DataActor, Hub};
use serde_json::json;

use super::super::PulledPerson;
use super::super::github_edits::{self, GITHUB, GithubEditAction};
use super::super::reviews::{PulledReview, PulledReviewComment, PulledReviews, PulledRound, PulledThread};
use crate::connection::{ConnectionAction, HostedRepo, PullRequests};
use crate::model::{MergeCommit, ReviewAnswer, ReviewChange, Verdict};
use crate::review::{ReviewChecks, ReviewId};
use crate::{Account, CodeReview, HostedAction, Op, RemoteId, Role, Status, TaskAction};

fn connector() -> DataActor {
    DataActor::Connector { name: GITHUB.into() }
}

fn viewer() -> PulledPerson {
    PulledPerson {
        id: "ada".into(),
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
        id: "PR_1".into(),
        number: 17,
        url: "https://github.com/o/demo/pull/17".into(),
        title: "A change".into(),
        body: String::new(),
        author: Some("grace".into()),
        reviewers: vec!["ada".into()],
        branch: "sample".into(),
        head: "head".into(),
        base_branch: "main".into(),
        base: "base".into(),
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
            id: "PRRT_1".into(),
            path: "README.md".into(),
            line: Some(3),
            end_line: None,
            old_side: false,
            start_old_side: None,
            resolved: false,
            outdated: false,
            comments: vec![comment("PRRC_1", "grace", 5, "Why this?")],
        }],
        comments: Vec::new(),
    }
}

fn store(hub: &Hub, review: PulledReview, asked_at: i64) {
    let page = PulledReviews {
        repo: PathBuf::from("/demo"),
        scope: "o/demo".into(),
        selection: PullRequests::InvolvingMe,
        viewer: viewer(),
        people: Vec::new(),
        reviews: vec![review],
        missing: Vec::new(),
        asked_at,
    };
    hub.apply(&connector(), &HostedAction::StoreReviews(Box::new(page))).unwrap();
}

fn world() -> (Hub, ReviewId) {
    let hub = Hub::in_memory().unwrap();
    hub.apply(
        &connector(),
        &ConnectionAction::Verified {
            host: crate::Host::Github,
            viewer: Account { id: "ada".into(), login: Some("ada".into()), url: None },
            teams: Vec::new(),
            repos: vec![HostedRepo { name: "o/demo".into(), path: PathBuf::from("/demo"), reachable: true }],
            from_cli: false,
        },
    )
    .unwrap();
    store(&hub, pulled(), 3);
    let id = hub.read(|read| Ok(read.all::<CodeReview>()?[0].id)).unwrap();
    (hub, id)
}

fn review(hub: &Hub, id: ReviewId) -> CodeReview {
    hub.read(|read| crate::data::review(read, id)).unwrap().unwrap()
}

fn say(hub: &Hub, role: Role, op: Op) -> Result<ar_data::Applied, ar_data::Error> {
    let actor = crate::data::actor(&role);
    hub.apply(&actor, &TaskAction::new(role, op))
}

fn comment_op(id: ReviewId, thread: Option<u64>, text: &str) -> Op {
    Op::ReviewComment { id, thread, text: Some(text.into()), resolve: None, path: None, lines: None, code: None }
}

fn resolve_op(id: ReviewId, thread: u64, resolve: bool) -> Op {
    Op::ReviewComment {
        id,
        thread: Some(thread),
        text: None,
        resolve: Some(resolve),
        path: None,
        lines: None,
        code: None,
    }
}

fn unsent(hub: &Hub) -> Vec<(String, serde_json::Value)> {
    hub.read(|read| Ok(read.unsent(GITHUB)?.into_iter().map(|row| (row.effect.kind, row.effect.payload)).collect()))
        .unwrap()
}

fn bot() -> Role {
    Role::Bot { id: "hubie".into() }
}

#[test]
fn the_operators_words_on_a_pull_request_are_queued_and_a_bots_stay_here_unless_posted_for_them() {
    let (hub, id) = world();
    let say = |role: Role, op: Op| say(&hub, role, op);

    say(Role::Operator, comment_op(id, None, "Looks good overall")).unwrap();
    say(Role::Operator, comment_op(id, Some(1), "Because of the docs")).unwrap();
    let kinds: Vec<_> = unsent(&hub).into_iter().map(|(kind, _)| kind).collect();
    assert_eq!(kinds, ["pr.comment", "pr.thread.reply"]);
    assert!(unsent(&hub)[0].1["nonce"].as_str().is_some_and(|nonce| nonce.len() >= 32));

    // A bot's own words stay here, on the review, and nothing is queued for them.
    let before = unsent(&hub).len();
    say(bot(), comment_op(id, None, "My note")).unwrap();
    say(bot(), comment_op(id, Some(1), "My reply")).unwrap();
    assert_eq!(unsent(&hub).len(), before);
    assert!(review(&hub, id).request.threads[0].comments.iter().any(|c| c.text == "My reply"));

    // Asked for, they go, as the operator's.
    say(bot(), Op::ForOperator(Box::new(comment_op(id, None, "Post this")))).unwrap();
    let rows = unsent(&hub);
    assert_eq!(rows.len(), before + 1);
    assert_eq!(rows.last().unwrap().1["body"], "Post this");
}

#[test]
fn a_resolve_goes_to_github_and_a_bots_resolve_is_refused_unless_posted_for_the_operator() {
    let (hub, id) = world();
    assert!(say(&hub, bot(), resolve_op(id, 1, true)).is_err(), "it would be undone by the next pull");
    assert!(!review(&hub, id).request.threads[0].resolved);
    say(&hub, Role::Operator, resolve_op(id, 1, true)).unwrap();
    assert!(review(&hub, id).request.threads[0].resolved);
    let rows = unsent(&hub);
    assert_eq!(rows[0].0, "pr.thread.resolve");
    // A reply opens it again, which goes as well.
    say(&hub, Role::Operator, comment_op(id, Some(1), "Reopening")).unwrap();
    assert!(!review(&hub, id).request.threads[0].resolved);
    let kinds: Vec<_> = unsent(&hub).into_iter().map(|(kind, _)| kind).collect();
    assert_eq!(kinds, ["pr.thread.resolve", "pr.thread.reply", "pr.thread.unresolve"]);
    say(&hub, bot(), Op::ForOperator(Box::new(resolve_op(id, 1, true)))).unwrap();
    assert_eq!(unsent(&hub).len(), 4);
}

#[test]
fn a_verdict_is_one_review_and_approving_leaves_the_pull_request_open() {
    let (hub, id) = world();
    let answer = |verdict: Verdict| Op::Answer {
        id,
        answer: ReviewAnswer {
            verdict,
            comment: Some("Thanks".into()),
            line_comments: Vec::new(),
            replies: Vec::new(),
        },
    };
    say(&hub, Role::Operator, answer(Verdict::Approved)).unwrap();
    let mine = review(&hub, id);
    assert!(mine.is_open(), "approved isn't merged");
    assert!(mine.request.answer.is_none());
    let rows = unsent(&hub);
    assert_eq!((rows[0].0.as_str(), rows[0].1["event"].as_str()), ("pr.review", Some("APPROVE")));
    assert_eq!(rows[0].1["body"], "Thanks");
    // Merging and closing are what the buttons do, never a verdict.
    for verdict in [Verdict::Merge, Verdict::Closed] {
        assert!(say(&hub, Role::Operator, answer(verdict)).is_err());
    }
    // A bot's verdict stays here; posted for the operator it goes as one review.
    say(&hub, bot(), answer(Verdict::ChangesRequested)).unwrap();
    assert_eq!(unsent(&hub).len(), 1);
    say(&hub, bot(), Op::ForOperator(Box::new(answer(Verdict::ChangesRequested)))).unwrap();
    assert_eq!(unsent(&hub)[1].1["event"], "REQUEST_CHANGES");
}

#[test]
fn merge_and_close_are_the_operators_and_queue_one_effect() {
    let (hub, id) = world();
    for action in [GithubEditAction::Merge { review: id }, GithubEditAction::Close { review: id }] {
        assert!(hub.apply(&DataActor::Agent { thread: "t".into() }, &action).is_err());
    }
    hub.apply(&DataActor::Operator, &GithubEditAction::Merge { review: id }).unwrap();
    let rows = unsent(&hub);
    assert_eq!(rows[0].0, "pr.merge");
    assert_eq!(rows[0].1["target"]["pr"], "PR_1");
    assert_eq!(rows[0].1["head"], "head");
    assert!(hub.apply(&DataActor::Operator, &GithubEditAction::Merge { review: id }).is_err(), "once");
    let waiting = hub.read(|read| github_edits::Outgoing::of(read, id)).unwrap();
    assert!(waiting.merging().is_some());
}

#[test]
fn nothing_is_queued_when_github_is_turned_off_for_the_repo() {
    let (hub, id) = world();
    hub.apply(&DataActor::Operator, &ConnectionAction::SetRepo { repo: PathBuf::from("/demo"), on: false }).unwrap();
    assert!(say(&hub, Role::Operator, comment_op(id, None, "Hello")).is_err());
    assert_eq!(unsent(&hub).len(), 0);
}

#[test]
fn a_reply_that_hasnt_gone_out_survives_a_pull_and_is_never_doubled_once_acknowledged() {
    let (hub, id) = world();
    say(&hub, Role::Operator, comment_op(id, Some(1), "Because of the docs")).unwrap();
    // A pull before the send: the reply is still there, after the pulled comment.
    let mut pull = pulled();
    pull.updated = 9;
    store(&hub, pull.clone(), 10);
    let texts = |hub: &Hub| -> Vec<(String, bool)> {
        review(hub, id).request.threads[0]
            .comments
            .iter()
            .map(|comment| (comment.text.clone(), comment.remote.is_some()))
            .collect()
    };
    assert_eq!(texts(&hub), [("Why this?".into(), true), ("Because of the docs".into(), false)]);
    // The send went out and was acknowledged.
    let (kind, payload) = unsent(&hub).remove(0);
    assert_eq!(kind, "pr.thread.reply");
    let push: github_edits::ReplyPush = serde_json::from_value(payload).unwrap();
    let remote = RemoteId { id: Some("PRRC_2".into()), url: None };
    hub.apply(&connector(), &GithubEditAction::ReplySent { push: push.clone(), remote }).unwrap();
    assert_eq!(texts(&hub)[1], ("Because of the docs".into(), true));
    // The pull that follows has it, with the hidden marker, and there's still one.
    let mut next = pull;
    next.updated = 11;
    next.threads[0].comments.push(comment(
        "PRRC_2",
        "ada",
        12,
        &github_edits::with_marker("Because of the docs", &push.nonce),
    ));
    store(&hub, next, 13);
    assert_eq!(texts(&hub), [("Why this?".into(), true), ("Because of the docs".into(), true)]);
}

#[test]
fn what_was_sent_before_its_answer_came_back_is_found_by_its_marker_and_not_added_twice() {
    let (hub, id) = world();
    say(&hub, Role::Operator, comment_op(id, None, "Looks good")).unwrap();
    say(&hub, Role::Operator, comment_op(id, Some(1), "Because of the docs")).unwrap();
    let rows = unsent(&hub);
    let nonce = |n: usize| rows[n].1["nonce"].as_str().unwrap().to_owned();
    // The pull lands after GitHub took both and before their acknowledgements were written.
    let mut pull = pulled();
    pull.updated = 20;
    pull.threads[0].comments.push(comment(
        "PRRC_2",
        "ada",
        12,
        &github_edits::with_marker("Because of the docs", &nonce(1)),
    ));
    pull.comments.push(comment("IC_1", "ada", 11, &github_edits::with_marker("Looks good", &nonce(0))));
    store(&hub, pull, 21);
    let mine = review(&hub, id);
    let conversation = mine
        .request
        .timeline
        .iter()
        .filter(|event| matches!(&event.what, ReviewChange::Comment { text, .. } if text == "Looks good"))
        .count();
    assert_eq!(conversation, 1);
    assert_eq!(mine.request.threads[0].comments.len(), 2);
    assert!(mine.request.threads[0].comments.iter().all(|comment| !comment.text.contains("agent-hub")));
}

#[test]
fn a_round_sent_before_its_answer_came_back_keeps_the_numbers_of_its_threads() {
    let (hub, id) = world();
    let answer = Op::Answer {
        id,
        answer: ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: Some("Needs a test".into()),
            line_comments: vec![crate::model::LineComment {
                path: "src/lib.rs".into(),
                line: Some(4),
                end_line: None,
                old_side: false,
                start_old_side: None,
                code: None,
                from: None,
                text: "Rename this".into(),
            }],
            replies: Vec::new(),
        },
    };
    say(&hub, Role::Operator, answer).unwrap();
    let (kind, payload) = unsent(&hub).remove(0);
    assert_eq!(kind, "pr.review");
    let push: github_edits::ReviewPush = serde_json::from_value(payload).unwrap();
    assert_eq!(push.threads[0].n, 2);
    assert_eq!((push.threads[0].line, push.threads[0].side.as_str()), (Some(4), "RIGHT"));
    let mut pull = pulled();
    pull.updated = 30;
    pull.rounds.push(PulledRound {
        remote: RemoteId { id: Some("PRR_9".into()), url: None },
        by: Some("ada".into()),
        at: 25,
        verdict: Verdict::ChangesRequested,
        body: github_edits::with_marker("Needs a test", &push.nonce),
    });
    let mut thread = PulledThread {
        id: "PRRT_9".into(),
        path: "src/lib.rs".into(),
        line: Some(4),
        end_line: None,
        old_side: false,
        start_old_side: None,
        resolved: false,
        outdated: false,
        comments: vec![comment("PRRC_9", "ada", 25, "Rename this")],
    };
    thread.comments[0].round = Some("PRR_9".into());
    pull.threads.push(thread);
    store(&hub, pull, 31);
    let mine = review(&hub, id);
    let submitted: Vec<_> = mine
        .request
        .timeline
        .iter()
        .filter_map(|event| match &event.what {
            ReviewChange::Submitted { remote, comment, threads, .. } => {
                Some((remote.is_some(), comment.clone(), threads.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(submitted, [(true, Some("Needs a test".into()), vec![2])]);
    assert_eq!(mine.request.threads.len(), 2);
    assert_eq!(mine.request.threads[1].id, 2);
    assert!(mine.request.threads[1].remote.is_some());
    // The ticket-less review keeps following GitHub: the round asked for changes.
    assert!(mine.is_open());
}

#[test]
fn an_unsent_resolve_stands_through_a_pull() {
    let (hub, id) = world();
    say(&hub, Role::Operator, resolve_op(id, 1, true)).unwrap();
    let mut pull = pulled();
    pull.updated = 9;
    store(&hub, pull.clone(), 10);
    assert!(review(&hub, id).request.threads[0].resolved, "GitHub still has it open: the resolve is on its way");
    // The same as what it sends: still the edit's.
    pull.updated = 11;
    pull.threads[0].resolved = true;
    store(&hub, pull, 12);
    assert!(review(&hub, id).request.threads[0].resolved);
}

#[test]
fn a_merged_pull_request_finishes_its_ticket_and_changes_requested_moves_it_back() {
    let (hub, id) = world();
    let ticket = {
        let action = TaskAction::new(
            Role::Operator,
            Op::Create(crate::NewTask { title: "Sample ticket".into(), ..crate::NewTask::default() }),
        );
        hub.apply(&DataActor::Operator, &action).unwrap();
        action.take().unwrap().1.all().last().unwrap().id
    };
    hub.apply(&DataActor::Operator, &super::super::reviews::LinkReview { review: id, ticket: ticket.key() }).unwrap();
    let status = |hub: &Hub| hub.read(|read| read.get::<crate::Task>(&ticket.key())).unwrap().unwrap().status;
    assert_eq!(status(&hub), Status::InReview);
    let answer = Op::Answer {
        id,
        answer: ReviewAnswer {
            verdict: Verdict::ChangesRequested,
            comment: Some("Redo".into()),
            line_comments: Vec::new(),
            replies: Vec::new(),
        },
    };
    say(&hub, Role::Operator, answer).unwrap();
    assert_eq!(status(&hub), Status::InDevelopment);
    let mut merged = pulled();
    merged.open = false;
    merged.updated = 40;
    merged.merged = Some(MergeCommit { commit: "abc".into(), subject: "Land it".into(), at: 40 });
    store(&hub, merged, 41);
    assert_eq!(status(&hub), Status::Done);
}

#[test]
fn rows_from_before_the_flag_still_read() {
    // `Op::ForOperator` wraps ops and nothing stored changed shape: no migration is needed.
    let change: ReviewChange = serde_json::from_value(json!({"event": "comment", "text": "Old"})).unwrap();
    assert!(matches!(change, ReviewChange::Comment { remote: None, .. }));
}
