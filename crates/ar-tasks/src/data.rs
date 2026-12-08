//! The tasks in the data layer (`hub.db`): each task an entity, each history
//! entry an entity, and the number the next task gets. Every change runs as a
//! [`TaskAction`]: it loads the tasks in its transaction, applies its [`Op`]
//! with the same rules and permission checks as in memory, and writes the
//! tasks it changed with their new history, all at once or not at all.

use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use ar_data::{Action, Entity, Error, Reader, Refused as DataRefused, Tx};
use ar_store::thread_data::{StoredThread, project_key};

use crate::history::Entry;
use crate::model::{Status, Task, TaskId};
use crate::permissions::Role;
use crate::query::{AssigneeFilter, Filter};
use crate::tasks::{Applied, Op, Refused, Tasks};

impl Entity for Task {
    const KIND: &'static str = "task";
    fn id(&self) -> String {
        self.id.to_string()
    }
}

/// One entry of a task's history, numbered in its task's order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub task: TaskId,
    pub n: u64,
    #[serde(flatten)]
    pub entry: Entry,
}

impl Entity for HistoryEntry {
    const KIND: &'static str = "task_entry";
    fn id(&self) -> String {
        // Zero-padded, so the ids sort in the task's order.
        format!("{}.{:08}", self.task, self.n)
    }
}

/// The number the next task gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counter {
    pub next: u64,
}

impl Entity for Counter {
    const KIND: &'static str = "task_counter";
    fn id(&self) -> String {
        "next".into()
    }
}

/// The kinds a view of the tasks follows.
pub const KINDS: &[&str] = &[Task::KIND, Counter::KIND];

/// The pre-split task rows, read in full so their other fields survive migration.
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
struct CombinedAssignment(serde_json::Value);

impl Entity for CombinedAssignment {
    const KIND: &'static str = Task::KIND;

    fn id(&self) -> String {
        self.0["id"].as_str().unwrap_or_default().to_owned()
    }
}

const COMBINED: &str = "json_extract(body, '$.assignee.type') = 'agent'";

#[derive(Debug)]
struct SplitAssignments;

impl Action for SplitAssignments {
    fn name(&self) -> &'static str {
        "task.split_assignments"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), DataRefused> {
        for row in tx.read().filter::<CombinedAssignment>(COMBINED, &[]).map_err(invalid)? {
            let id: TaskId = row.id().parse().map_err(DataRefused::Invalid)?;
            let entries = history(&tx.read(), id).map_err(invalid)?;
            let task = crate::legacy::split_assignment(row.0, &entries)
                .map_err(|err| DataRefused::Invalid(format!("Could not migrate {id}: {err}")))?;
            tx.put(&task);
        }
        Ok(())
    }
}

/// Upgrades combined assignments before the app or its tool servers read tasks.
pub fn migrate(hub: &ar_data::Hub) -> Result<(), Error> {
    if hub.read(|read| read.count_where::<CombinedAssignment>(COMBINED, &[]))? > 0 {
        hub.apply(&ar_data::Actor::App, &SplitAssignments)?;
    }
    Ok(())
}

/// Every task (the deleted ones too, for restoring) and the next number.
pub fn load(read: &Reader<'_>) -> Result<Tasks, Error> {
    let next = read.get::<Counter>("next")?.map_or(1, |counter| counter.next);
    Ok(Tasks::new(read.all::<Task>()?, next))
}

/// Everything that happened to `id`, oldest first.
pub fn history(read: &Reader<'_>, id: TaskId) -> Result<Vec<Entry>, Error> {
    let task = id.to_string();
    let entries = read.filter::<HistoryEntry>("json_extract(body, '$.task') = ?2", &[&task])?;
    Ok(entries.into_iter().map(|entry| entry.entry).collect())
}

/// The tasks the board shows at `now`: open ones, and those closed in the
/// last two weeks (see [`crate::query::BOARD_KEEPS_CLOSED`]), not deleted.
pub fn board(read: &Reader<'_>, now: i64) -> Result<Vec<Task>, Error> {
    let since = now - crate::query::BOARD_KEEPS_CLOSED;
    read.filter::<Task>(
        "json_extract(body, '$.deleted') IS NOT 1
         AND (json_extract(body, '$.status') NOT IN ('done', 'cancelled') OR json_extract(body, '$.updated') >= ?2)",
        &[&since],
    )
}

/// The tasks `role` sees that match `filter`, as [`Tasks::list`] sorts them:
/// what the indexes answer (project, status, parent, kind of assignee) is
/// asked of the database, the rest checked here.
pub fn select(read: &Reader<'_>, role: &Role, filter: &Filter) -> Result<Vec<Task>, Error> {
    let mut conditions = vec!["json_extract(body, '$.deleted') IS NOT 1".to_owned()];
    // Every value is text; `?1` is the kind.
    let mut values: Vec<String> = Vec::new();
    let place = |value: String, values: &mut Vec<String>| {
        values.push(value);
        format!("?{}", values.len() + 1)
    };
    match &filter.project {
        Some(Some(project)) => {
            let at = place(project.to_string_lossy().into_owned(), &mut values);
            conditions.push(format!("json_extract(body, '$.project') = {at}"));
        }
        Some(None) => conditions.push("json_extract(body, '$.project') IS NULL".into()),
        None => {}
    }
    if !filter.statuses.is_empty() {
        // Tasks not written since the rename are still `in_progress`.
        let written = filter.statuses.iter().flat_map(|status| match status {
            Status::InDevelopment => vec![status_name(*status), "in_progress".to_owned()],
            other => vec![status_name(*other)],
        });
        let names: Vec<String> = written.map(|name| place(name, &mut values)).collect();
        conditions.push(format!("json_extract(body, '$.status') IN ({})", names.join(", ")));
    }
    if let Some(parent) = filter.parent {
        let at = place(parent.to_string(), &mut values);
        conditions.push(format!("json_extract(body, '$.parent') = {at}"));
    }
    if let Some(assignee) = &filter.assignee {
        let kind = match assignee {
            AssigneeFilter::Unassigned => Some("unassigned"),
            AssigneeFilter::Operator => Some("operator"),
            AssigneeFilter::Bot(_) => Some("bot"),
            AssigneeFilter::Agent(_) => None,
        };
        if let Some(kind) = kind {
            let at = place(kind.to_owned(), &mut values);
            conditions.push(format!("json_extract(body, '$.assignee.type') = {at}"));
        }
    }
    let values: Vec<&dyn ar_data::ToSql> = values.iter().map(|value| value as &dyn ar_data::ToSql).collect();
    let found = read.filter::<Task>(&conditions.join(" AND "), &values)?;
    let mut tasks: Vec<&Task> = found.iter().filter(|task| role.sees(task) && filter.matches(task)).collect();
    crate::query::sort(&mut tasks);
    Ok(tasks.into_iter().cloned().collect())
}

/// A status as the tasks are written: `in_development`.
fn status_name(status: Status) -> String {
    serde_json::to_value(status).ok().and_then(|value| value.as_str().map(str::to_owned)).unwrap_or_default()
}

/// Whether the data layer's `actor` is who `role` says acts: the same
/// operator, app, bot, or agent's thread.
pub fn acts_as(actor: &ar_data::Actor, role: &Role) -> bool {
    match (actor, role) {
        (ar_data::Actor::Operator, Role::Operator) | (ar_data::Actor::App, Role::App) => true,
        (ar_data::Actor::Bot { id }, Role::Bot { id: bot, .. }) => id == bot,
        (ar_data::Actor::Agent { thread }, Role::Agent { thread: own }) => *thread == own.id,
        _ => false,
    }
}

/// The data layer's actor for `role`.
pub fn actor(role: &Role) -> ar_data::Actor {
    match role {
        Role::Operator => ar_data::Actor::Operator,
        Role::App => ar_data::Actor::App,
        Role::Bot { id, .. } => ar_data::Actor::Bot { id: id.clone() },
        Role::Agent { thread } => ar_data::Actor::Agent { thread: thread.id.clone() },
    }
}

/// A change to the tasks, for `role`, which the action's actor must be.
#[derive(Debug)]
pub struct TaskAction {
    pub role: Role,
    pub op: Op,
    thread_agent: Option<crate::AgentSpec>,
    /// What it did and the tasks after it, once it applied.
    done: Mutex<Option<(Applied, Tasks)>>,
}

impl TaskAction {
    pub fn new(role: Role, op: Op) -> Self {
        Self { role, op, thread_agent: None, done: Mutex::new(None) }
    }

    /// The agent of a thread reused for this start or continuation.
    #[must_use]
    pub fn with_thread_agent(mut self, agent: Option<crate::AgentSpec>) -> Self {
        self.thread_agent = agent;
        self
    }

    /// What it did and the tasks after it, once applied (and committed).
    pub fn take(&self) -> Option<(Applied, Tasks)> {
        self.done.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Action for TaskAction {
    fn name(&self) -> &'static str {
        match &self.op {
            Op::Create(_) => "task.create",
            Op::RequestReview { .. } => "task.request_review",
            Op::PinReview { .. } => "task.pin_review",
            Op::ReviewMerged { .. } => "task.review_merged",
            Op::WorkMerged { .. } => "task.work_merged",
            Op::ReviewComment { .. } => "task.review_comment",
            Op::Delete { .. } => "task.delete",
            Op::Restore { .. } => "task.restore",
            Op::Edit { .. } => "task.edit",
            Op::SetStatus { .. } => "task.set_status",
            Op::Assign { .. } => "task.assign",
            Op::SetParent { .. } => "task.set_parent",
            Op::Block { .. } => "task.block",
            Op::Unblock { .. } => "task.unblock",
            Op::Attach { .. } => "task.attach",
            Op::PickUp { .. } => "task.pick_up",
            Op::Detach { .. } => "task.detach",
            Op::Start { .. } => "task.start",
            Op::Comment { .. } => "task.comment",
            Op::SetWatch { .. } => "task.set_watch",
            Op::AddFiles { .. } => "task.add_files",
            Op::RemoveFile { .. } => "task.remove_file",
            Op::Complete { .. } => "task.complete",
            Op::Answer { .. } => "task.answer",
            Op::Continue { .. } => "task.continue",
            Op::SetIdle { .. } => "task.set_idle",
            Op::Route { .. } => "task.route",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), DataRefused> {
        let done = run(tx, &self.role, &self.op, self.thread_agent.as_ref())?;
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = Some(done);
        Ok(())
    }
}

/// Applies `op` for `role` in `tx`: the tasks as the transaction sees them,
/// changed by the rules, and what changed written back.
pub(crate) fn run(
    tx: &mut Tx<'_>,
    role: &Role,
    op: &Op,
    thread_agent: Option<&crate::AgentSpec>,
) -> Result<(Applied, Tasks), DataRefused> {
    if !acts_as(tx.actor(), role) {
        return Err(DataRefused::NotAllowed(format!("{:?} can't act on the tasks as {role:?}", tx.actor())));
    }
    // Nothing changes while the tasks from before aren't in.
    ar_data::import::refuse_while_unimported(tx, crate::legacy::DOMAIN)?;
    let mut tasks = load(&tx.read()).map_err(invalid)?;
    let before = tasks.clone();
    let applied = tasks
        .apply_with_threads(role, op.clone(), tx.now(), |thread| {
            Ok(tx
                .read()
                .get::<StoredThread>(&thread.id)
                .map_err(|err| Refused::Invalid(err.to_string()))?
                .filter(|stored| stored.project_key == project_key(&thread.project))
                .map(|stored| stored.meta))
        })
        .map_err(refused)?;
    write(tx, &before, &tasks, &applied)?;
    crate::routing_history::follow_task(tx, &before, &tasks, &applied, op, thread_agent)?;
    Ok((applied, tasks))
}

/// Writes what changed from `before` to `tasks`, with the history `applied` added.
fn write(tx: &mut Tx<'_>, before: &Tasks, tasks: &Tasks, applied: &Applied) -> Result<(), DataRefused> {
    for task in tasks.records() {
        let previous = before.get_including_deleted(task.id);
        if previous != Some(task) {
            tx.put(task);
            if let Some(thread) = &task.threads.executing
                && task.is_open()
                && previous.is_none_or(|old| {
                    !old.is_open() || old.threads.executing.as_ref() != Some(thread) || old.assignee != task.assignee
                })
            {
                crate::participants::write_task_party(tx, thread, &task.assignee)?;
            }
        }
    }
    for id in applied.changed() {
        let task = id.to_string();
        let kept =
            tx.read().count_where::<HistoryEntry>("json_extract(body, '$.task') = ?2", &[&task]).map_err(invalid)?;
        let first = u64::try_from(kept).unwrap_or(u64::MAX - 1) + 1;
        for (n, (_, entry)) in (first..).zip(applied.entries.iter().filter(|(of, _)| *of == id)) {
            tx.put(&HistoryEntry { task: id, n, entry: entry.clone() });
        }
    }
    if tasks.next_number() != before.next_number() {
        tx.put(&Counter { next: tasks.next_number() });
    }
    Ok(())
}

/// Gives the reviews kept from before reviews belonged to tickets theirs
/// ([`Tasks::ticket_reviews`]), as the app starts.
pub struct TicketReviews;

impl Action for TicketReviews {
    fn name(&self) -> &'static str {
        "task.ticket_reviews"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), DataRefused> {
        if *tx.actor() != ar_data::Actor::App {
            return Err(DataRefused::NotAllowed("Only Agent Hub moves reviews onto tickets".into()));
        }
        ar_data::import::refuse_while_unimported(tx, crate::legacy::DOMAIN)?;
        let mut tasks = load(&tx.read()).map_err(invalid)?;
        crate::trash::keep_review_links(tx, &mut tasks)?;
        let before = tasks.clone();
        let applied = tasks.ticket_reviews(tx.now());
        write(tx, &before, &tasks, &applied)
    }
}

/// Moves the reviews on no ticket onto tickets of their own, in one action;
/// how many it moved. Safe at every start: once moved, there are none.
pub fn ticket_reviews(hub: &ar_data::Hub) -> Result<usize, Error> {
    let orphans = hub.read(|read| Ok(load(read)?.all().filter(|t| t.is_review() && t.parent.is_none()).count()))?;
    if orphans > 0 {
        hub.apply(&ar_data::Actor::App, &TicketReviews)?;
    }
    Ok(orphans)
}

/// Makes each chain of follow-up reviews kept from before a ticket had one
/// review one review ([`crate::review_threads::merge_chains`]), as the app starts.
pub struct MergeReviewChains;

impl Action for MergeReviewChains {
    fn name(&self) -> &'static str {
        "task.merge_review_chains"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), DataRefused> {
        if *tx.actor() != ar_data::Actor::App {
            return Err(DataRefused::NotAllowed("Only Agent Hub merges follow-up reviews".into()));
        }
        ar_data::import::refuse_while_unimported(tx, crate::legacy::DOMAIN)?;
        let mut tasks = load(&tx.read()).map_err(invalid)?;
        let before = tasks.clone();
        let merged = crate::review_threads::merge_chains(&mut tasks);
        write(tx, &before, &tasks, &Applied::default())?;
        for (old, _) in &merged.removed {
            tx.delete::<Task>(&old.to_string());
            // What was written on a round that's over went with its answer.
            tx.delete::<crate::reviews::ReviewDraft>(&old.to_string());
        }
        Ok(())
    }
}

/// Makes the follow-up reviews kept from before part of one review per
/// chain, in one action, after backing the data up beside itself; how many
/// reviews it rewrote. Safe at every start: once rewritten, there are none.
pub fn merge_review_chains(hub: &ar_data::Hub) -> Result<usize, Error> {
    let legacy =
        hub.read(|read| Ok(load(read)?.records().filter(|task| crate::review_threads::is_legacy(task)).count()))?;
    if legacy > 0 {
        if let Some(backup) = hub.backup()? {
            tracing::info!("Backed up the data layer as {} before merging follow-up reviews", backup.display());
        }
        hub.apply(&ar_data::Actor::App, &MergeReviewChains)?;
    }
    Ok(legacy)
}

/// The tasks' refusal, as the data layer's.
pub fn refused(refused: Refused) -> DataRefused {
    match refused {
        Refused::NotFound(_) => DataRefused::NotFound(refused.to_string()),
        Refused::NotAllowed(why) => DataRefused::NotAllowed(why),
        Refused::Invalid(why) => DataRefused::Invalid(why),
    }
}

// By value, to pass to `map_err`.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn invalid(err: Error) -> DataRefused {
    DataRefused::Invalid(err.to_string())
}

#[cfg(test)]
mod migration_tests {
    use serde_json::json;

    use super::*;
    use crate::history::Change;
    use crate::{Actor, Assignee, Review};

    #[test]
    fn splits_existing_rows_using_history_and_keeps_review_and_deleted_tasks() {
        #[derive(Debug)]
        struct BeforeTheSplit;

        impl Action for BeforeTheSplit {
            fn name(&self) -> &'static str {
                "test.old_tasks"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), DataRefused> {
                for (id, creator) in [
                    ("t1", json!({"type": "bot", "id": "creator"})),
                    ("t2", json!({"type": "bot", "id": "creator"})),
                    ("t3", json!({"type": "operator"})),
                ] {
                    tx.put(&CombinedAssignment(json!({
                        "id": id, "title": id, "created_by": creator,
                        "assignee": {"type": "agent", "kind": "claude", "model": "opus", "effort": "high"},
                        "status": "in_progress", "review": {"type": "none"},
                        "created": 1, "updated": 2, "deleted": id == "t2"
                    })));
                }
                for (n, actor) in [(1, Actor::Bot { id: "starter".into() }), (2, Actor::App)] {
                    tx.put(&HistoryEntry {
                        task: TaskId(1),
                        n,
                        entry: Entry {
                            at: 2,
                            actor,
                            change: Change::Status { from: Status::ToDo, to: Status::InDevelopment, cause: None },
                        },
                    });
                }
                Ok(())
            }
        }

        let hub = ar_data::Hub::in_memory().unwrap();
        hub.apply(&ar_data::Actor::App, &BeforeTheSplit).unwrap();
        migrate(&hub).unwrap();
        migrate(&hub).unwrap();
        let tasks = hub.read(load).unwrap();
        let owner = |id| tasks.get_including_deleted(TaskId(id)).unwrap().assignee.clone();
        assert_eq!(owner(1), Assignee::Bot { id: "starter".into() });
        assert_eq!(owner(2), Assignee::Bot { id: "creator".into() });
        assert_eq!(owner(3), Assignee::Operator);
        assert!(tasks.get(TaskId(2)).is_none());
        let task = tasks.get(TaskId(1)).unwrap();
        assert_eq!(task.watchers, [Actor::Bot { id: "creator".into() }]);
        assert_eq!(tasks.get(TaskId(3)).unwrap().watchers, []);
        let spec = task.agent.as_ref().unwrap();
        assert_eq!(
            (spec.kind, spec.model.as_deref(), spec.effort.as_deref()),
            (ar_agents::AgentKind::Claude, Some("opus"), Some("high"))
        );
        assert_eq!(task.review, Review::None);
        assert_eq!(task.status, Status::InDevelopment);
        assert_eq!(hub.read(|read| history(read, TaskId(1))).unwrap().len(), 2);

        let filter = Filter {
            assignee: Some(AssigneeFilter::Bot("starter".into())),
            agent: Some(spec.kind),
            ..Filter::default()
        };
        assert_eq!(hub.read(|read| select(read, &Role::Operator, &filter)).unwrap(), std::slice::from_ref(task));
    }

    #[test]
    fn follow_up_reviews_become_one_review_once_after_a_backup() {
        #[derive(Debug)]
        struct BeforeReviewsStayedOpen;

        impl Action for BeforeReviewsStayedOpen {
            fn name(&self) -> &'static str {
                "test.old_reviews"
            }

            fn apply(&self, tx: &mut Tx<'_>) -> Result<(), DataRefused> {
                let author = json!({"type": "agent", "thread": {"project": "/work/app", "id": "a"}});
                tx.put(&CombinedAssignment(json!({
                    "id": "t1", "title": "Fix login", "project": "/work/app", "status": "in_review",
                    "created_by": {"type": "operator"}, "created": 1, "updated": 2
                })));
                let changes = json!({
                    "verdict": {"type": "changes_requested"},
                    "line_comments": [{"path": "a.rs", "line": 4, "text": "Check for None"}]
                });
                for (id, previous, status, answer) in [
                    (2, None, "done", Some(changes.clone())),
                    (3, Some("t2"), "done", Some(changes.clone())),
                    (4, Some("t3"), "done", Some(changes)),
                    (5, Some("t4"), "to_do", None),
                ] {
                    tx.put(&CombinedAssignment(json!({
                        "id": format!("t{id}"), "title": "Login fix", "project": "/work/app", "parent": "t1",
                        "kind": {"type": "review", "summary": "", "previous": previous, "answer": answer},
                        "assignee": {"type": "operator"}, "status": status, "created_by": author,
                        "created": id * 10, "updated": id * 10 + 5
                    })));
                }
                Ok(())
            }
        }

        let folder = tempfile::tempdir().unwrap();
        let hub = ar_data::Hub::open(&folder.path().join("hub.db")).unwrap();
        hub.apply(&ar_data::Actor::App, &BeforeReviewsStayedOpen).unwrap();
        let backups = || {
            let names = std::fs::read_dir(folder.path()).unwrap().map(|entry| entry.unwrap().file_name());
            names.filter(|name| name.to_string_lossy().ends_with(".bak")).count()
        };
        assert_eq!(backups(), 0);

        assert_eq!(merge_review_chains(&hub).unwrap(), 4);
        assert_eq!(backups(), 1);
        let tasks = hub.read(load).unwrap();
        let reviews: Vec<&Task> = tasks.reviews_of(TaskId(1));
        assert_eq!(reviews.iter().map(|task| task.id).collect::<Vec<_>>(), [TaskId(5)]);
        let request = reviews[0].review_request().unwrap();
        assert_eq!(request.aliases, [TaskId(2), TaskId(3), TaskId(4)]);
        assert_ne!(request.timeline, Vec::new());
        // The ids the follow-ups had still name it.
        for old in [2, 3, 4] {
            assert_eq!(tasks.review(TaskId(old)).map(|task| task.id), Some(TaskId(5)));
        }

        // Nothing is left to rewrite: no second backup.
        assert_eq!(merge_review_chains(&hub).unwrap(), 0);
        assert_eq!(backups(), 1);
    }
}
