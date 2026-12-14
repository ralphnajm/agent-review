//! Permanent deletion of tasks in Recently deleted. The database transaction
//! also records the disk cleanup, which can be retried after an interruption.

use std::collections::BTreeSet;
use std::path::PathBuf;

use ar_data::{Action, Actor, Entity, Error, Hub, Refused, Tx};
use serde::{Deserialize, Serialize};

use crate::data::{self, HistoryEntry, invalid};
use crate::reviews::ReviewDraft;
use crate::{CodeReview, FileStore, Task, TaskId, routing_history};

pub use ar_store::bots::TRASH_DAYS;

const TRASH_SECONDS: i64 = TRASH_DAYS * 24 * 60 * 60;

/// Permanently deletes a task from the trash, as the operator.
pub fn delete_forever(hub: &Hub, files: &FileStore, id: TaskId) -> Result<(), Error> {
    hub.apply(&Actor::Operator, &Purge::Task(id))?;
    clean_up(hub, files);
    Ok(())
}

/// Empties the expired part of the trash and finishes any interrupted cleanup.
pub fn purge_expired(hub: &Hub, files: &FileStore, now: i64) -> Result<(), Error> {
    hub.apply(&Actor::App, &Purge::Expired { cutoff: now.saturating_sub(TRASH_SECONDS) })?;
    clean_up(hub, files);
    Ok(())
}

#[derive(Debug)]
enum Purge {
    Task(TaskId),
    Expired { cutoff: i64 },
}

impl Action for Purge {
    fn name(&self) -> &'static str {
        "task.purge"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        let allowed =
            matches!((self, tx.actor()), (Self::Task(_), Actor::Operator) | (Self::Expired { .. }, Actor::App));
        if !allowed {
            return Err(Refused::NotAllowed("Only the operator or Agent Hub can purge tasks".into()));
        }
        ar_data::import::refuse_while_unimported(tx, crate::legacy::DOMAIN)?;
        let mut tasks = data::load(&tx.read()).map_err(invalid)?;
        let mut remove = BTreeSet::new();
        match *self {
            Self::Task(id) => {
                if !tasks.get_including_deleted(id).is_some_and(|task| task.deleted) {
                    return Err(Refused::NotFound(format!("{id} is not in Recently deleted")));
                }
                remove.insert(id);
                remove.extend(tasks.deleted_subtasks(id));
            }
            Self::Expired { cutoff } => {
                remove.extend(tasks.records().filter(|task| task.deleted && task.updated <= cutoff).map(|t| t.id));
            }
        }
        if remove.is_empty() {
            return Ok(());
        }

        ar_data::ui_state::forget_tasks(tx, &remove.iter().map(|id| id.0).collect())?;
        for id in &remove {
            tasks.records_mut().remove(id).expect("a purged task was selected from the store");
            purge_record(tx, *id)?;
        }
        // The reviews belong to the purged tickets even when they were left
        // open in the trash period: they go with them, with the refs that
        // keep what they showed (by their ids, and by the task ids they had).
        let reviews: Vec<CodeReview> = tasks
            .review_records()
            .filter(|review| review.ticket().is_some_and(|ticket| remove.contains(&ticket)))
            .cloned()
            .collect();
        for mut review in reviews {
            if review.remote.is_some() {
                review.on = crate::ReviewOn::Unlinked;
                tx.put(&review);
                continue;
            }
            tasks.review_records_mut().remove(&review.id);
            tx.delete::<CodeReview>(&review.id.key());
            tx.delete::<ReviewDraft>(&review.id.key());
            if let Some(repo) = review.repo.clone() {
                let refs = std::iter::once(review.id.key());
                let refs = refs.chain(review.request.aliases.iter().map(|alias| alias.key())).collect();
                tx.put(&Cleanup { task: review.id.key(), review_repo: Some(repo), refs });
            }
        }
        for task in tasks.records_mut().values_mut() {
            let parent_removed = task.parent.is_some_and(|parent| remove.contains(&parent));
            if parent_removed {
                task.parent = None;
            }
            let blockers = task.blocked_by.len();
            task.blocked_by.retain(|by| !remove.contains(by));
            if parent_removed || task.blocked_by.len() != blockers {
                tx.put(task);
            }
        }
        Ok(())
    }
}

fn purge_record(tx: &mut Tx<'_>, id: TaskId) -> Result<(), Refused> {
    let key = id.key();
    for entry in tx.read().filter::<HistoryEntry>("json_extract(body, '$.task') = ?2", &[&key]).map_err(invalid)? {
        tx.delete::<HistoryEntry>(&entry.id());
    }
    for work in routing_history::for_task(&tx.read(), id).map_err(invalid)? {
        tx.delete::<routing_history::Work>(&work.id());
    }
    tx.delete::<Task>(&key);
    tx.put(&Cleanup { task: key, review_repo: None, refs: Vec::new() });
    Ok(())
}

/// What's left to clean up on disk after a purge: a task's files, or the
/// refs that kept what a review showed.
#[derive(Debug, Deserialize, Serialize)]
struct Cleanup {
    /// The task's id, or the review's.
    task: String,
    /// The review's repo, whose refs go.
    review_repo: Option<PathBuf>,
    /// The names its refs are under; none for one from when reviews were
    /// tasks, whose refs are under `task`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    refs: Vec<String>,
}

impl Entity for Cleanup {
    const KIND: &'static str = "task_purge_cleanup";

    fn id(&self) -> String {
        self.task.clone()
    }
}

impl Cleanup {
    fn run(&self, files: &FileStore) -> anyhow::Result<()> {
        if let Ok(task) = self.task.parse::<TaskId>() {
            files.purge(task)?;
        }
        if let Some(repo) = &self.review_repo {
            let named = if self.refs.is_empty() { std::slice::from_ref(&self.task) } else { self.refs.as_slice() };
            for name in named {
                ar_repo::pinned::forget(repo, name)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Cleaned(Vec<String>);

impl Action for Cleaned {
    fn name(&self) -> &'static str {
        "task.purge_cleaned"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        for id in &self.0 {
            tx.delete::<Cleanup>(id);
        }
        Ok(())
    }
}

fn clean_up(hub: &Hub, files: &FileStore) {
    let result = (|| {
        let mut cleaned = Vec::new();
        #[expect(clippy::redundant_closure_for_method_calls, reason = "the reader lifetime must be generic")]
        let pending = hub.read(|read| read.all::<Cleanup>())?;
        for cleanup in pending {
            match cleanup.run(files) {
                Ok(()) => cleaned.push(cleanup.id()),
                Err(err) => tracing::warn!(task = %cleanup.task, "Couldn't finish purging the task from disk: {err:#}"),
            }
        }
        if !cleaned.is_empty() {
            hub.apply(&Actor::App, &Cleaned(cleaned))?;
        }
        Ok::<(), Error>(())
    })();
    if let Err(err) = result {
        tracing::warn!("Couldn't finish cleaning up purged tasks: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NewTask, Op, Role, TaskAction};

    #[test]
    fn cleanup_resumes_after_the_purge_transaction_commits() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.db");
        let hub = Hub::open(&db).unwrap();
        let files = FileStore::of_hub(&hub);
        let apply = |op| hub.apply(&Actor::Operator, &TaskAction::new(Role::Operator, op)).unwrap();
        apply(Op::Create(NewTask { title: "Discard this".into(), ..NewTask::default() }));
        let task = TaskId(1);
        files.stage_bytes("t1-comment", "note.txt", b"unsent comment").unwrap();
        apply(Op::Delete { id: task, with_subtasks: false });
        assert!(hub.apply(&Actor::Agent { thread: "worker".into() }, &Purge::Task(task)).is_err());
        hub.apply(&Actor::Operator, &Purge::Task(task)).unwrap();
        assert!(files.draft_dir("t1-comment").exists());
        drop(hub);

        let hub = Hub::open(&db).unwrap();
        purge_expired(&hub, &files, 0).unwrap();
        assert!(!files.draft_dir("t1-comment").exists());
        assert!(hub.read(|read| read.get::<Cleanup>(&task.key())).unwrap().is_none());
    }
}
