//! An update of a review (its author changed the work and asked again) kept
//! what the author said of it (`summary`) in its `updated` event, which the
//! Overview showed as one "updated the review" entry. As on a pull request,
//! pushing commits is apart from saying something: the commits show by
//! themselves, the update is only the review asked for again, and what the
//! author said is a comment of its own right after it, by them, at the same
//! time. An empty summary just goes.

use serde_json::{Value, json};

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::CodeReview;

pub const SCRIPT: Script = Script { name: "2026_12_09_update_summaries_as_comments", run };

/// A review's row as it is, read in full so its other fields survive.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
struct ReviewRow(Value);

impl Entity for ReviewRow {
    const KIND: &'static str = CodeReview::KIND;

    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

/// The reviews with an update that still says something: a scan of the reviews.
pub(super) const UPDATES_WITH_SUMMARIES: &str = "EXISTS (SELECT 1 FROM json_each(body, '$.request.timeline') \
     WHERE json_extract(value, '$.event') = 'updated' AND json_type(value, '$.summary') IS NOT NULL)";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(|read| {
        let rows = read.filter::<ReviewRow>(UPDATES_WITH_SUMMARIES, &[])?;
        Ok(rows.iter().map(|row| timeline(&row.0).iter().filter(|event| has_summary(event)).count()).sum())
    })?;
    if old > 0 {
        run.apply(&SummariesAsComments)?;
    }
    Ok(old)
}

fn timeline(review: &Value) -> &[Value] {
    review["request"]["timeline"].as_array().map_or(&[], Vec::as_slice)
}

fn has_summary(event: &Value) -> bool {
    event["event"] == "updated" && event.get("summary").is_some()
}

#[derive(Debug)]
struct SummariesAsComments;

impl Action for SummariesAsComments {
    fn name(&self) -> &'static str {
        "review.update_summaries_as_comments"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for row in tx.read().filter::<ReviewRow>(UPDATES_WITH_SUMMARIES, &[]).map_err(invalid)? {
            let id = row.id();
            let mut review = row.0;
            let mut events = Vec::new();
            for mut event in timeline(&review).to_vec() {
                let summary = event.as_object_mut().and_then(|event| event.remove("summary"));
                let text = summary.as_ref().and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
                let comment =
                    text.map(|text| json!({"at": event["at"], "by": event["by"], "event": "comment", "text": text}));
                events.push(event);
                events.extend(comment);
            }
            review["request"]["timeline"] = Value::Array(events);
            let review: CodeReview = serde_json::from_value(review)
                .map_err(|err| Refused::Invalid(format!("Could not migrate review {id}: {err}")))?;
            tx.put(&review);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::ReviewId;
    use ar_tasks::data::load;
    use ar_tasks::model::{Actor, ReviewChange, ReviewEvent, ThreadRef};

    use super::*;

    #[test]
    fn what_an_update_said_becomes_a_comment_after_it_once() {
        #[derive(Debug)]
        struct Before;

        impl Action for Before {
            fn name(&self) -> &'static str {
                "test.update_summaries"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                let agent = json!({"type": "agent", "thread": {"project": "/p", "id": "a"}});
                let review = |id: &str, timeline: Value| {
                    ReviewRow(json!({
                        "id": id, "title": id, "on": {"type": "ticket", "ticket": "t1"},
                        "created_by": {"type": "operator"}, "created": 1, "updated": 2,
                        "reviewers": [{"party": {"type": "person", "id": "operator"}}],
                        "request": {"summary": "First", "timeline": timeline}
                    }))
                };
                tx.put(&review(
                    "r1",
                    json!([
                        {"at": 5, "by": agent, "event": "requested"},
                        {"at": 6, "by": {"type": "operator"}, "event": "submitted", "verdict": {"type": "changes_requested"}},
                        {"at": 7, "by": agent, "event": "updated", "summary": " Renamed it ", "changed": ["a.rs"]},
                        {"at": 8, "by": agent, "event": "updated", "summary": "  "},
                        {"at": 9, "by": agent, "event": "updated"}
                    ]),
                ));
                // One already in the current shape stays as it is.
                tx.put(&review(
                    "r2",
                    json!([{"at": 5, "by": agent, "event": "updated"}, {"at": 5, "by": agent, "event": "comment", "text": "Hi"}]),
                ));
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &Before).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 2);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        let tasks = hub.read(load).unwrap();
        let timeline = |id| {
            let review = tasks.review_records().find(|review| review.id == ReviewId(id)).unwrap();
            review.request.timeline.iter().map(|event| (event.at, event.what.clone())).collect::<Vec<_>>()
        };
        let updated = |changed: &[&str]| ReviewChange::Updated {
            version: None,
            changed: changed.iter().map(|&p| p.into()).collect(),
        };
        let r1 = timeline(1);
        assert_eq!(
            r1[2..],
            [
                (7, updated(&["a.rs"])),
                (7, ReviewChange::Comment { remote: None, text: "Renamed it".into() }),
                (8, updated(&[])),
                (9, updated(&[])),
            ]
        );
        let agent = Actor::Agent { thread: ThreadRef { repo: "/p".into(), id: "a".into() } };
        let review = tasks.review_records().find(|review| review.id == ReviewId(1)).unwrap();
        assert_eq!(
            review.request.timeline[3],
            ReviewEvent { at: 7, by: agent, what: ReviewChange::Comment { remote: None, text: "Renamed it".into() } }
        );
        assert_eq!(timeline(2).len(), 2);
    }
}
