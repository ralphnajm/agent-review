//! Mark earlier requests as having no recorded version. Their target tip
//! wasn't saved, so the latest snapshot can't reconstruct those comparisons.

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Error, Refused, Tx};
use ar_tasks::CodeReview;

pub const SCRIPT: Script = Script { name: "2026_12_09_review_request_versions", run };

const WITHOUT_VERSION: &str = "
    EXISTS (SELECT 1 FROM json_each(body, '$.request.timeline')
        WHERE json_extract(value, '$.event') IN ('requested', 'updated')
          AND json_type(value, '$.version') IS NULL)
";

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let count = run.read(|read| Ok(read.filter::<CodeReview>(WITHOUT_VERSION, &[])?.len()))?;
    if count > 0 {
        run.apply(&RecordMissingVersions)?;
    }
    Ok(count)
}

#[derive(Debug)]
struct RecordMissingVersions;

impl Action for RecordMissingVersions {
    fn name(&self) -> &'static str {
        "review.record_missing_versions"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        // Deserializing these events leaves version at None, serialized as null.
        for review in tx
            .read()
            .filter::<CodeReview>(WITHOUT_VERSION, &[])
            .map_err(|err: Error| Refused::Invalid(err.to_string()))?
        {
            tx.put(&review);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Entity, Hub};
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn earlier_requests_get_no_version_and_existing_versions_stay() {
        #[derive(Debug, serde::Deserialize, serde::Serialize)]
        #[serde(transparent)]
        struct OldReview(Value);

        impl Entity for OldReview {
            const KIND: &'static str = CodeReview::KIND;

            fn id(&self) -> String {
                "r1".to_owned()
            }
        }

        #[derive(Debug)]
        struct Seed;

        impl Action for Seed {
            fn name(&self) -> &'static str {
                "test.review_without_versions"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
                let by = json!({"type": "agent", "thread": {"project": "/p", "id": "a"}});
                tx.put(&OldReview(json!({
                    "id": "r1", "title": "Review", "on": {"type": "ticket", "ticket": "t1"},
                    "created_by": by, "created": 1, "updated": 3,
                    "reviewers": [{"party": {"type": "person", "id": "operator"}}],
                    "request": {"timeline": [
                        {"at": 1, "by": by, "event": "requested"},
                        {"at": 2, "by": by, "event": "updated", "changed": ["a.rs"]},
                        {"at": 3, "by": by, "event": "updated",
                         "version": {"target_tip": "target", "merge_base": "base", "head": "head"}}
                    ]}
                })));
                Ok(())
            }
        }

        let hub = Hub::in_memory().unwrap();
        hub.apply(&Actor::App, &Seed).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 1);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0);
        let review = hub.read(|read| read.get::<CodeReview>("r1")).unwrap().unwrap();
        let events = &review.request.timeline;
        assert!(events[0].version().is_none());
        assert!(events[1].version().is_none());
        assert_eq!(events[2].version().unwrap().head, "head");
    }
}
