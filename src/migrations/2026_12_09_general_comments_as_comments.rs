//! A comment on a review as a whole, written in its Overview or with
//! `review_comment` naming no thread or file, was a comment thread on "the
//! review", which took replies and was resolved. It's now a comment on the
//! review's conversation, as on a pull request's: an event in its timeline
//! (`ReviewChange::Comment`), with nothing to resolve. Each such thread
//! becomes one comment for each thing said in it, in order of time, and what
//! happened to the thread (started, resolved, reopened) goes with it. An
//! Overview comment was sent as an answer without a verdict; that answer goes
//! too when the comment was all it carried.
//!
//! A comment on the whole that came with an answer that requested changes, or
//! with comments on lines, stays a thread: it goes with that answer.

use std::collections::BTreeSet;

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};
use ar_tasks::CodeReview;
use ar_tasks::model::{ReviewChange, ReviewEvent, ReviewRequest, Verdict};

pub const SCRIPT: Script = Script { name: "2026_12_09_general_comments_as_comments", run };

/// The reviews with a thread on no file: a scan of the reviews, which the
/// script narrows to those whose thread is a comment on the whole.
pub(super) const GENERAL_THREADS: &str = "EXISTS (SELECT 1 FROM json_each(body, '$.request.threads') \
     WHERE json_extract(value, '$.path') IS NULL)";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(|read| Ok(comments_to_convert(&read.filter::<CodeReview>(GENERAL_THREADS, &[])?)))?;
    if old > 0 {
        run.apply(&MakeComments)?;
    }
    Ok(old)
}

/// How many threads in `reviews` are comments on the whole, to convert.
pub(super) fn comments_to_convert(reviews: &[CodeReview]) -> usize {
    reviews.iter().map(|review| general_comments(&review.request).len()).sum()
}

/// The threads of `request` that are comments on the whole: on no file, and
/// started on their own (`Commented`) or by an answer without a verdict that
/// carried nothing else.
fn general_comments(request: &ReviewRequest) -> BTreeSet<u64> {
    let general = |thread: &u64| request.thread(*thread).is_some_and(|thread| thread.path.is_none());
    let mut found = BTreeSet::new();
    for event in &request.timeline {
        match &event.what {
            ReviewChange::Commented { thread } if general(thread) => {
                found.insert(*thread);
            }
            ReviewChange::Submitted { verdict: Verdict::Commented, comment: None, threads, round: None, .. }
                if !threads.is_empty() && threads.iter().all(general) =>
            {
                found.extend(threads.iter().copied());
            }
            _ => {}
        }
    }
    found
}

/// Makes `threads` of `request` comments in its timeline.
fn make_comments(request: &mut ReviewRequest, threads: &BTreeSet<u64>) {
    let names_them = |what: &ReviewChange| match what {
        ReviewChange::Commented { thread } | ReviewChange::Resolved { thread } | ReviewChange::Reopened { thread } => {
            threads.contains(thread)
        }
        ReviewChange::Submitted {
            verdict: Verdict::Commented, comment: None, threads: started, round: None, ..
        } => !started.is_empty() && started.iter().all(|thread| threads.contains(thread)),
        _ => false,
    };
    request.timeline.retain(|event| !names_them(&event.what));
    let (converted, kept) = std::mem::take(&mut request.threads).into_iter().partition(|t| threads.contains(&t.id));
    request.threads = kept;
    let mut comments: Vec<ReviewEvent> = converted
        .into_iter()
        .flat_map(|thread| thread.comments)
        .map(|said| ReviewEvent {
            at: said.at,
            by: said.by,
            what: ReviewChange::Comment { remote: None, text: said.text },
        })
        .collect();
    comments.sort_by_key(|comment| comment.at);
    // Each in its place in time, after what happened at the same moment.
    for comment in comments {
        let at = request.timeline.partition_point(|event| event.at <= comment.at);
        request.timeline.insert(at, comment);
    }
}

#[derive(Debug)]
struct MakeComments;

impl Action for MakeComments {
    fn name(&self) -> &'static str {
        "review.general_comments_as_comments"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for mut review in tx.read().filter::<CodeReview>(GENERAL_THREADS, &[]).map_err(invalid)? {
            let threads = general_comments(&review.request);
            if !threads.is_empty() {
                make_comments(&mut review.request, &threads);
                tx.put(&review);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::data::load;
    use ar_tasks::model::{Actor, CommentThread, ThreadComment};
    use ar_tasks::{ReviewId, ReviewOn, TaskId};

    use super::*;

    fn thread(id: u64, path: Option<&str>, said: &[(i64, Actor, &str)], resolved: bool) -> CommentThread {
        CommentThread {
            remote: None,
            id,
            path: path.map(str::to_owned),
            line: path.map(|_| 3),
            end_line: None,
            old_side: false,
            start_old_side: None,
            code: None,
            comments: said
                .iter()
                .map(|(at, by, text)| ThreadComment { remote: None, by: by.clone(), at: *at, text: (*text).to_owned() })
                .collect(),
            resolved,
            outdated: false,
        }
    }

    fn event(at: i64, by: Actor, what: ReviewChange) -> ReviewEvent {
        ReviewEvent { at, by, what }
    }

    fn review(id: u64, request: ReviewRequest) -> CodeReview {
        CodeReview {
            remote: None,
            id: ReviewId(id),
            title: format!("Review {id}"),
            repo: None,
            on: ReviewOn::Ticket { ticket: TaskId(1) },
            reviewers: Vec::new(),
            requester: None,
            created_by: Actor::Operator,
            status: ar_tasks::ReviewStatus::Open,
            request,
            created: 1,
            updated: 2,
        }
    }

    #[derive(Debug)]
    struct Before(Vec<CodeReview>);

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.general_threads"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for review in &self.0 {
                tx.put(review);
            }
            Ok(())
        }
    }

    #[test]
    fn comments_on_the_whole_become_comments_once_and_answers_keep_theirs() {
        let agent = Actor::Agent { thread: ar_tasks::ThreadRef { repo: "/p".into(), id: "a".into() } };
        let operator = Actor::Operator;
        let commented = |threads: Vec<u64>| ReviewChange::Submitted {
            remote: None,
            verdict: Verdict::Commented,
            comment: None,
            threads,
            round: None,
        };
        // r1: an Overview comment (an answer without a verdict carrying only it), replied to and
        // resolved; a comment from review_comment; a line thread; and changes requested with a
        // comment on the whole, which stays a thread.
        let r1 = ReviewRequest {
            threads: vec![
                thread(1, None, &[(10, operator.clone(), "Why a table?"), (12, agent.clone(), "It's shared")], true),
                thread(2, None, &[(11, agent.clone(), "Tests pass")], false),
                thread(3, Some("a.rs"), &[(20, operator.clone(), "Name it")], false),
                thread(4, None, &[(20, operator.clone(), "Close, but not yet")], false),
            ],
            timeline: vec![
                event(5, agent.clone(), ReviewChange::Requested { version: None }),
                event(10, operator.clone(), commented(vec![1])),
                event(11, agent.clone(), ReviewChange::Commented { thread: 2 }),
                event(13, agent.clone(), ReviewChange::Resolved { thread: 1 }),
                event(
                    20,
                    operator.clone(),
                    ReviewChange::Submitted {
                        remote: None,
                        verdict: Verdict::ChangesRequested,
                        comment: None,
                        threads: vec![4, 3],
                        round: None,
                    },
                ),
            ],
            ..ReviewRequest::default()
        };
        // r2: a comment without a verdict that came with a line comment stays as it was.
        let r2 = ReviewRequest {
            threads: vec![
                thread(1, None, &[(10, operator.clone(), "See the notes")], false),
                thread(2, Some("b.rs"), &[(10, operator.clone(), "Here")], false),
            ],
            timeline: vec![event(10, operator.clone(), commented(vec![1, 2]))],
            ..ReviewRequest::default()
        };
        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &Before(vec![review(1, r1), review(2, r2.clone())])).unwrap();

        assert_eq!(super::super::run_one(&hub, SCRIPT), 2);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        let tasks = hub.read(load).unwrap();
        let request = |id| &tasks.review_records().find(|review| review.id == ReviewId(id)).unwrap().request;
        let comment = |text: &str| ReviewChange::Comment { remote: None, text: text.to_owned() };
        let r1 = request(1);
        assert_eq!(r1.threads.iter().map(|thread| thread.id).collect::<Vec<_>>(), [3, 4]);
        assert_eq!(
            r1.timeline,
            [
                event(5, agent.clone(), ReviewChange::Requested { version: None }),
                event(10, operator.clone(), comment("Why a table?")),
                event(11, agent.clone(), comment("Tests pass")),
                event(12, agent.clone(), comment("It's shared")),
                event(
                    20,
                    operator,
                    ReviewChange::Submitted {
                        remote: None,
                        verdict: Verdict::ChangesRequested,
                        comment: None,
                        threads: vec![4, 3],
                        round: None
                    }
                ),
            ]
        );
        assert_eq!(*request(2), r2);
    }
}
