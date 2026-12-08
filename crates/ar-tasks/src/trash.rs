//! Permanent deletion of tasks in Recently deleted. The database transaction
//! also records the disk cleanup, which can be retried after an interruption.

use std::collections::BTreeSet;
use std::path::PathBuf;

use ar_data::{Action, Actor, Entity, Error, Hub, Refused, Tx};
use serde::{Deserialize, Serialize};

use crate::data::{self, HistoryEntry, invalid};
use crate::history::{Change, Field};
use crate::reviews::ReviewDraft;
use crate::{FileStore, Task, TaskId, Tasks, routing_history};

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

        // The reviews belong to the purged tickets even when they were left
        // open in the trash period. Include any follow-up reviews as well.
        let mut parents: Vec<_> = remove.iter().copied().collect();
        while let Some(parent) = parents.pop() {
            for review in tasks.records().filter(|task| task.is_review() && task.parent == Some(parent)) {
                if remove.insert(review.id) {
                    parents.push(review.id);
                }
            }
        }
        ar_data::ui_state::forget_tasks(tx, &remove.iter().map(|id| id.0).collect())?;
        for id in &remove {
            let task = tasks.records_mut().remove(id).expect("a purged task was selected from the store");
            let review = task.review_request();
            let aliases = review.map_or_else(Vec::new, |request| request.aliases.clone());
            let pinned = review.is_some_and(|request| request.snapshot.is_some() || !request.aliases.is_empty());
            for id in std::iter::once(*id).chain(aliases) {
                purge_record(tx, id, task.project.clone().filter(|_| pinned))?;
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

fn purge_record(tx: &mut Tx<'_>, id: TaskId, review_project: Option<PathBuf>) -> Result<(), Refused> {
    let key = id.to_string();
    for entry in tx.read().filter::<HistoryEntry>("json_extract(body, '$.task') = ?2", &[&key]).map_err(invalid)? {
        tx.delete::<HistoryEntry>(&entry.id());
    }
    for work in routing_history::for_task(&tx.read(), id).map_err(invalid)? {
        tx.delete::<routing_history::Work>(&work.id());
    }
    tx.delete::<ReviewDraft>(&key);
    tx.delete::<Task>(&key);
    tx.put(&Cleanup { task: id, review_project });
    Ok(())
}

/// Older task deletions detached a review along with ordinary subtasks.
/// A review orphaned by the deletion still belongs to that ticket.
pub(crate) fn keep_review_links(tx: &mut Tx<'_>, tasks: &mut Tasks) -> Result<(), Refused> {
    let mut links = Vec::new();
    for review in tasks.all().filter(|task| task.is_review() && task.parent.is_none()) {
        let entries = data::history(&tx.read(), review.id).map_err(invalid)?;
        let parent_edit =
            entries.iter().rev().find(|entry| matches!(entry.change, Change::Set { field: Field::Parent, .. }));
        let Some(entry) = parent_edit else { continue };
        let Change::Set { from, to, .. } = &entry.change else { continue };
        let Some(parent) = from.as_str().and_then(|id| id.parse().ok()).filter(|_| to.is_null()) else { continue };
        if tasks.get_including_deleted(parent).is_some_and(|task| task.deleted)
            && data::history(&tx.read(), parent).map_err(invalid)?.iter().any(|deletion| {
                matches!(deletion.change, Change::Deleted) && deletion.at == entry.at && deletion.actor == entry.actor
            })
        {
            links.push((review.id, parent));
        }
    }
    for (id, parent) in links {
        let review = tasks.records_mut().get_mut(&id).expect("the review was loaded");
        review.parent = Some(parent);
        tx.put(review);
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
struct Cleanup {
    task: TaskId,
    review_project: Option<PathBuf>,
}

impl Entity for Cleanup {
    const KIND: &'static str = "task_purge_cleanup";

    fn id(&self) -> String {
        self.task.to_string()
    }
}

impl Cleanup {
    fn run(&self, files: &FileStore) -> anyhow::Result<()> {
        files.purge(self.task)?;
        if let Some(project) = &self.review_project {
            ar_repo::pinned::forget(project, &self.id())?;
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
        assert!(hub.read(|read| read.get::<Cleanup>(&task.to_string())).unwrap().is_none());
    }
}
