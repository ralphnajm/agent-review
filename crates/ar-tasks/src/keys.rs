//! Keys at the edge: the hosted id namespaces and their counters, and finding
//! the item a word of text names, where the word can be a key on a host
//! (`WW-9514`, `agent-review#123`) or one an item had before.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

use ar_data::{Entity, Error, Reader, Tx};

use crate::documents::Document;
use crate::model::{Task, TaskId};
use crate::review::{CodeReview, ReviewId};

/// The number the next hosted ticket gets (`h42`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedCounter {
    pub next: u64,
}

impl Entity for HostedCounter {
    const KIND: &'static str = "hosted_task_counter";
    fn id(&self) -> String {
        "next".into()
    }
}

/// The number the next hosted review gets (`q42`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedReviewCounter {
    pub next: u64,
}

impl Entity for HostedReviewCounter {
    const KIND: &'static str = "hosted_review_counter";
    fn id(&self) -> String {
        "next".into()
    }
}

/// Takes the next hosted ticket id. Local numbers (`AH-N`) are untouched.
pub fn next_hosted_task(tx: &mut Tx<'_>) -> Result<TaskId, Error> {
    let next = tx.read().get::<HostedCounter>("next")?.map_or(1, |counter| counter.next);
    tx.put(&HostedCounter { next: next + 1 });
    Ok(TaskId::hosted(next))
}

/// Takes the next hosted review id. Local numbers (`CR-N`) are untouched.
pub fn next_hosted_review(tx: &mut Tx<'_>) -> Result<ReviewId, Error> {
    let next = tx.read().get::<HostedReviewCounter>("next")?.map_or(1, |counter| counter.next);
    tx.put(&HostedReviewCounter { next: next + 1 });
    Ok(ReviewId::hosted(next))
}

/// The entities of kind `T` whose remote key is `key` (case as written, then
/// upper case, which is how trackers write theirs). Uses `entities_by_remote_key`.
fn by_remote_key<T: Entity>(read: &Reader<'_>, key: &str) -> Result<Vec<T>, Error> {
    let found = read.filter::<T>("json_extract(body, '$.remote.key') = ?2", &[&key])?;
    if !found.is_empty() || key == key.to_uppercase() {
        return Ok(found);
    }
    read.filter::<T>("json_extract(body, '$.remote.key') = ?2", &[&key.to_uppercase()])
}

/// The ticket `word` names: `AH-155` (or `t155`, `h42`) when it's kept, else a
/// key on a host, else a key the ticket had (its `aliases`).
pub fn resolve_task(read: &Reader<'_>, word: &str) -> Result<Option<TaskId>, Error> {
    let word = word.trim();
    if let Ok(id) = TaskId::from_str(word)
        && read.get::<Task>(&id.key())?.is_some()
    {
        return Ok(Some(id));
    }
    if let Some(task) = by_remote_key::<Task>(read, word)?.into_iter().next() {
        return Ok(Some(task.id));
    }
    let aliased = read.filter::<Task>(
        "EXISTS (SELECT 1 FROM json_each(body, '$.aliases') WHERE upper(value) = upper(?2))",
        &[&word],
    )?;
    Ok(aliased.into_iter().next().map(|task| task.id))
}

/// The review `word` names: `CR-9` (or `r9`, `q3`) when it's kept, else its key on its host
/// (`agent-review#123`).
pub fn resolve_review(read: &Reader<'_>, word: &str) -> Result<Option<ReviewId>, Error> {
    let word = word.trim();
    if let Ok(id) = ReviewId::from_str(word)
        && read.get::<CodeReview>(&id.key())?.is_some()
    {
        return Ok(Some(id));
    }
    Ok(by_remote_key::<CodeReview>(read, word)?.into_iter().next().map(|review| review.id))
}

/// The document whose remote key is `key`, for those hosts that give one.
pub fn resolve_document(read: &Reader<'_>, key: &str) -> Result<Option<Document>, Error> {
    Ok(by_remote_key::<Document>(read, key.trim())?.into_iter().next())
}

#[cfg(test)]
mod tests {
    use ar_data::{Action, Hub, Refused};

    use crate::remote::{Host, Remote};

    use super::*;

    #[derive(Debug)]
    struct Fixture;

    impl Action for Fixture {
        fn name(&self) -> &'static str {
            "test.hosted"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            let id = next_hosted_task(tx).unwrap();
            let mut task: Task = serde_json::from_value(serde_json::json!({
                "id": id.key(), "title": "Hosted", "created_by": {"type": "app"}, "created": 1, "updated": 1,
            }))
            .unwrap();
            task.remote = Some(Remote { key: Some("WW-9514".into()), ..Remote::new(Host::Linear, "work") });
            task.aliases = vec!["WW-12".into(), "AH-155".into()];
            tx.put(&task);
            let id = next_hosted_review(tx).unwrap();
            let mut review: CodeReview = serde_json::from_value(serde_json::json!({
                "id": id.key(), "title": "Pull request", "on": {"type": "ticket", "ticket": "h1"},
                "created_by": {"type": "app"}, "created": 1, "updated": 1,
            }))
            .unwrap();
            review.remote = Some(Remote { key: Some("agent-review#123".into()), ..Remote::new(Host::Github, "gh") });
            tx.put(&review);
            Ok(())
        }
    }

    #[test]
    fn hosted_items_are_found_by_their_remote_keys_and_aliases() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&ar_data::Actor::App, &Fixture).unwrap();
        hub.read(|read| {
            let task = resolve_task(read, "WW-9514")?.unwrap();
            assert!(task.is_hosted());
            assert_eq!(task.key(), "h1");
            assert_eq!(resolve_task(read, "ww-9514")?, Some(task));
            assert_eq!(resolve_task(read, "WW-12")?, Some(task), "a key it had");
            assert_eq!(resolve_task(read, "AH-155")?, Some(task), "the number it had here");
            assert_eq!(resolve_task(read, "h1")?, Some(task), "its stored key");
            assert_eq!(resolve_task(read, "WW-1")?, None);
            let review = resolve_review(read, "agent-review#123")?.unwrap();
            assert_eq!(review.key(), "q1");
            assert_eq!(resolve_review(read, "q1")?, Some(review));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn hosted_items_take_no_local_number() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&ar_data::Actor::App, &Fixture).unwrap();
        let tasks = hub.read(crate::data::load).unwrap();
        assert_eq!((tasks.next_number(), tasks.next_review_number()), (1, 1));
        assert_eq!(tasks.key_of(TaskId::hosted(1)), "WW-9514");
        assert_eq!(tasks.review_key_of(ReviewId::hosted(1)), "agent-review#123");
        assert_eq!(tasks.key_of(TaskId(5)), "AH-5", "a ticket not kept shows as its id");
    }

    #[test]
    fn a_hosted_id_survives_a_stored_row_and_json_extract() {
        let hub = Hub::in_memory().unwrap();
        hub.apply(&ar_data::Actor::App, &Fixture).unwrap();
        hub.read(|read| {
            // The id is stored as its string, never as a bare number.
            let count = read.count_where::<Task>("json_extract(body, '$.id') = ?2", &[&"h1"])?;
            assert_eq!(count, 1);
            let task = read.get::<Task>("h1")?.unwrap();
            assert_eq!(task.id, TaskId::hosted(1));
            assert_eq!(task.key(), "WW-9514");
            Ok(())
        })
        .unwrap();
        // Even past what a float keeps exactly, the numbers stay small.
        assert!(TaskId::hosted(u32::MAX.into()).0 < (1 << 53));
    }
}
