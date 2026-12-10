//! A review now records the git connector's pin of its last request
//! (`ReviewRequest::pin`), numbered so a stale result is dropped, and can't
//! be approved or merged until it's pinned; a merge claim has an id of its
//! own, so two about the same work are each checked and answered.
//!
//! This gives the reviews asked for before that their pin's state: one
//! whose pin waits (a request to pin it is queued) gets it as its first
//! request, with the request's target, and the queued request its number;
//! one whose pin failed (no snapshot, the connector's read holds the error,
//! nothing queued) gets the failure, so its author asks again rather than
//! the review being taken for one from before snapshots
//! (`2026_12_08_reviews_as_branch_pairs`, which runs after it). Merge
//! claims kept under the work they're about get an id and are kept under it.

use serde_json::Value;

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::CodeReview;
use ar_tasks::model::PinState;
use ar_tasks::review_git::{Claimed, MergeClaim, ReviewGit, ReviewGitRequest};

pub const SCRIPT: Script = Script { name: "2026_12_10_review_pins_and_claims_numbered", run };

/// Queued pins from before they were numbered (from 1).
const UNNUMBERED_PINS: &str = "json_type(body, '$.pin') = 'object' AND IFNULL(json_extract(body, '$.pin.ask'), 0) = 0";
/// The connector's reads that hold an error: of a review whose pin may have failed.
const FAILED_READS: &str = "json_type(body, '$.error') = 'text'";
/// Merge claims from before they had ids.
const CLAIMS_WITHOUT_ID: &str = "json_type(body, '$.id') IS NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let found = run.read(|read| {
        Ok(read.count_where::<ReviewGitRequest>(UNNUMBERED_PINS, &[])?
            + failed_pins(read)?.len()
            + read.count_where::<OldClaim>(CLAIMS_WITHOUT_ID, &[])?)
    })?;
    if found > 0 {
        run.apply(&Convert)?;
    }
    Ok(found)
}

/// The reviews without a snapshot or a pin's state whose pin failed: the
/// connector's read of them holds an error, and no pin is queued.
fn failed_pins(read: &ar_data::Reader<'_>) -> Result<Vec<(CodeReview, String)>, Error> {
    let mut failed = Vec::new();
    for git in read.filter::<ReviewGit>(FAILED_READS, &[])? {
        let Some(review) = ar_tasks::data::review(read, git.review)? else { continue };
        let request = &review.request;
        if request.snapshot.is_some() || request.pin.is_some() || read.get::<ReviewGitRequest>(&git.id())?.is_some() {
            continue;
        }
        failed.push((review, git.error.unwrap_or_default()));
    }
    Ok(failed)
}

/// A merge claim as kept before it had an id.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
struct OldClaim(Value);

impl Entity for OldClaim {
    const KIND: &'static str = MergeClaim::KIND;
    fn id(&self) -> String {
        // Kept under the work it was about.
        match serde_json::from_value::<Claimed>(self.0["of"].clone()) {
            Ok(Claimed::Review { review }) => review.key(),
            Ok(Claimed::Work { task }) => task.key(),
            Err(_) => String::new(),
        }
    }
}

#[derive(Debug)]
struct Convert;

impl Action for Convert {
    fn name(&self) -> &'static str {
        "review.pins_and_claims_numbered"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for mut asked in tx.read().filter::<ReviewGitRequest>(UNNUMBERED_PINS, &[]).map_err(invalid)? {
            let Some(pin) = asked.pin.as_mut() else { continue };
            let Some(mut review) = ar_tasks::data::review(&tx.read(), asked.review).map_err(invalid)? else {
                continue;
            };
            let state = review.request.pin.get_or_insert_with(|| PinState {
                ask: 1,
                target: pin.target.clone(),
                ..PinState::default()
            });
            pin.ask = state.ask;
            tx.put(&review);
            tx.put(&asked);
        }
        for (mut review, error) in failed_pins(&tx.read()).map_err(invalid)? {
            review.request.pin = Some(PinState { ask: 1, error: Some(error), ..PinState::default() });
            tx.put(&review);
        }
        for old in tx.read().filter::<OldClaim>(CLAIMS_WITHOUT_ID, &[]).map_err(invalid)? {
            let key = old.id();
            let mut body = old.0;
            body["id"] = Value::String(uuid::Uuid::new_v4().to_string());
            tx.delete::<OldClaim>(&key);
            match serde_json::from_value::<MergeClaim>(body) {
                Ok(claim) => tx.put(&claim),
                Err(err) => tracing::warn!("Dropped an unreadable merge claim about {key}: {err}"),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use ar_tasks::ReviewId;
    use serde_json::json;

    use super::*;

    #[derive(Debug)]
    struct Before;

    impl Action for Before {
        fn name(&self) -> &'static str {
            "test.unnumbered_pins"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            let by = json!({"type": "agent", "thread": {"project": "/p", "id": "w"}});
            let review = |id: &str| {
                serde_json::from_value::<CodeReview>(json!({
                    "id": id, "title": "Review", "on": {"type": "ticket", "ticket": "t1"},
                    "created_by": by, "created": 1, "updated": 1,
                    "reviewers": [{"party": {"type": "person", "id": "operator"}}],
                    "request": {"timeline": [{"at": 1, "by": by, "event": "requested"}]}
                }))
                .unwrap()
            };
            // r1's pin waits; r2's failed; r3 is from before snapshots.
            for id in ["r1", "r2", "r3"] {
                tx.put(&review(id));
            }
            let pin = json!({"folder": "/p/wt", "target": "release", "threads": 0});
            let asked: ReviewGitRequest = serde_json::from_value(json!({"review": "r1", "at": 1, "pin": pin})).unwrap();
            tx.put(&asked);
            let mut failed = ReviewGit::new(ReviewId(2), 1);
            failed.error = Some("No branch named nowhere".into());
            tx.put(&failed);
            tx.put(&OldClaim(json!({
                "of": {"type": "review", "review": "r1"}, "commit": "abc",
                "by": by, "thread": {"project": "/p", "id": "w"}, "folder": "/p/wt", "at": 1
            })));
            Ok(())
        }
    }

    #[test]
    fn reviews_waiting_on_a_pin_get_its_state_and_claims_an_id() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Before).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 3);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let review = |id: u64| hub.read(|read| ar_tasks::data::review(read, ReviewId(id))).unwrap().unwrap();
        let waiting = review(1).request.pin.unwrap();
        assert_eq!((waiting.ask, waiting.target.as_deref(), waiting.pinned), (1, Some("release"), false));
        let asked = hub.read(ar_tasks::review_git::requests).unwrap();
        assert_eq!(asked[0].pin.as_ref().map(|pin| pin.ask), Some(1));
        let failed = review(2).request;
        assert!(failed.unpinned());
        assert_eq!(failed.pin_error(), Some("No branch named nowhere"));
        assert_eq!(review(3).request.pin, None);
        let claims = hub.read(ar_tasks::review_git::claims).unwrap();
        assert_eq!(claims.len(), 1);
        assert_ne!(claims[0].id, "");
        assert_eq!(claims[0].of, Claimed::Review { review: ReviewId(1) });
    }
}
