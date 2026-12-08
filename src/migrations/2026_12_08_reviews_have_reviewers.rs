//! A review kept one reviewer (`reviewer`), which the agent asking for it
//! could name, and the operator when it named none. It now keeps a list of
//! reviewers (`reviewers`), the first of whom comes from where the work came
//! from, and to which others are added. Each review in the old shape keeps
//! the reviewer it had (the operator, when it had none written) as its first
//! and only one: it goes on waiting on whom it waited on.

use serde_json::{Value, json};

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::{CodeReview, Party};

pub const SCRIPT: Script = Script { name: "2026_12_08_reviews_have_reviewers", run };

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

/// The reviews in the old shape: a scan of the reviews.
const ONE_REVIEWER: &str = "json_type(body, '$.reviewers') IS NULL";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let old = run.read(|read| read.count_where::<ReviewRow>(ONE_REVIEWER, &[]))?;
    if old > 0 {
        run.apply(&ListReviewers)?;
    }
    Ok(old)
}

#[derive(Debug)]
struct ListReviewers;

impl Action for ListReviewers {
    fn name(&self) -> &'static str {
        "review.list_reviewers"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let invalid = |err: Error| Refused::Invalid(err.to_string());
        for mut row in tx.read().filter::<ReviewRow>(ONE_REVIEWER, &[]).map_err(invalid)? {
            let id = row.id();
            let Some(body) = row.0.as_object_mut() else {
                return Err(Refused::Invalid(format!("Review {id} isn't an object")));
            };
            // Written as a party (the operator once as a type of their own), or not at all.
            let party = body
                .remove("reviewer")
                .and_then(|reviewer| serde_json::from_value::<Party>(reviewer).ok())
                .unwrap_or_else(Party::operator);
            body.insert("reviewers".into(), json!([{ "party": party }]));
            let review: CodeReview = serde_json::from_value(row.0)
                .map_err(|err| Refused::Invalid(format!("Could not migrate review {id}: {err}")))?;
            tx.put(&review);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor as DataActor, Hub};
    use ar_tasks::data::load;
    use ar_tasks::{ReviewId, Reviewer};

    use super::*;

    #[test]
    fn reviews_with_one_reviewer_keep_it_as_their_first_once() {
        #[derive(Debug)]
        struct OneReviewer;

        impl Action for OneReviewer {
            fn name(&self) -> &'static str {
                "test.one_reviewer"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                let review = |id: &str, reviewer: Option<Value>| {
                    let mut row = json!({
                        "id": id, "title": id, "on": {"type": "ticket", "ticket": "t1"},
                        "created_by": {"type": "operator"}, "created": 1, "updated": 2
                    });
                    if let Some(reviewer) = reviewer {
                        row["reviewer"] = reviewer;
                    }
                    ReviewRow(row)
                };
                tx.put(&review("r1", Some(json!({"type": "bot", "id": "hubie"}))));
                tx.put(&review("r2", Some(json!({"type": "person", "id": "operator"}))));
                tx.put(&review("r3", Some(json!({"type": "operator"}))));
                tx.put(&review("r4", None));
                // A review written since stays as it is.
                let mut current = review("r5", None);
                current.0["reviewers"] = json!([
                    {"party": {"type": "bot", "id": "hubie"}},
                    {"party": {"type": "person", "id": "operator"}, "added_by": {"type": "bot", "id": "hubie"}, "note": "Look"}
                ]);
                tx.put(&current);
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&DataActor::App, &OneReviewer).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 4);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");
        let tasks = hub.read(load).unwrap();
        let reviewers = |id| tasks.review_records().find(|review| review.id == ReviewId(id)).unwrap().reviewers.clone();
        let hubie = Party::Bot { id: "hubie".into() };
        assert_eq!(reviewers(1), [Reviewer::first(hubie.clone())]);
        for id in [2, 3, 4] {
            assert_eq!(reviewers(id), [Reviewer::first(Party::operator())], "r{id}");
        }
        assert_eq!(reviewers(5).len(), 2);
        assert_eq!(reviewers(5)[1].note.as_deref(), Some("Look"));
        let row = hub.read(|read| read.get::<ReviewRow>("r1")).unwrap().unwrap();
        assert_eq!(row.0.get("reviewer"), None);
    }
}
