//! The tasks in the app: kept in the data layer (`ar_tasks::data`), changed
//! only through task and review actions, and followed through a [`Live`]
//! query so the board, the task page and the reviews show what's committed,
//! from this process or (once the hub catches up) another.

use std::sync::Arc;

use gpui::{App, Entity, Global};

use crate::data::{self, Live};
use ar_data::{Error, Hub, Reader};
use ar_tasks::data::{self as stored, TaskAction};
use ar_tasks::history::Entry;
use ar_tasks::hosted_keys::HostedKeys;
use ar_tasks::model::ReviewAnswer;
use ar_tasks::people::{self, Person};
use ar_tasks::project_updates::{self, Health, ProjectUpdate, ProjectUpdateAction, ProjectUpdateId};
use ar_tasks::projects::{self, Project, ProjectAction, ProjectId};
use ar_tasks::reviews::ReviewAction;
use ar_tasks::{Applied, Op, ReviewId, Role, TaskId, Tasks};

/// Every task as last committed, and the people they can be for, with the
/// change log's position it was read at.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub seq: i64,
    pub tasks: Tasks,
    pub people: Vec<Person>,
    /// Every project, archived ones too, in the order the lists show.
    pub projects: Vec<Project>,
    /// Every project update, newest first.
    pub updates: Vec<ProjectUpdate>,
}

/// Reads [`Snapshot`]: the tasks and people, and the last commit that changed them.
pub fn snapshot(read: &Reader<'_>) -> Result<Snapshot, Error> {
    Ok(Snapshot {
        seq: read.revision(stored::KINDS)?,
        tasks: stored::load(read)?,
        people: people::all(read)?,
        projects: projects::list(read, true)?,
        updates: project_updates::all(read)?,
    })
}

/// Why a change to the tasks wasn't made.
#[derive(Debug)]
pub enum TaskError {
    /// The rules or the caller's role don't allow it, or a task isn't there.
    Refused(String),
    /// The data couldn't be written.
    Data(String),
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => f.write_str(why),
            Self::Data(err) => write!(f, "Couldn't save the tasks: {err}"),
        }
    }
}

impl From<Error> for TaskError {
    fn from(err: Error) -> Self {
        match err {
            Error::Refused(why) => Self::Refused(why.to_string()),
            err => Self::Data(err.to_string()),
        }
    }
}

/// The keys of the hosted tickets and reviews as last committed, shared with
/// whatever draws text (a chat, a ticket's comments) through the app's globals,
/// which can't borrow the workspace the book belongs to.
#[derive(Clone, Default)]
struct HostedHandle(Arc<std::sync::RwLock<Arc<HostedKeys>>>);

impl Global for HostedHandle {}

/// The keys of the hosted tickets and reviews Agent Hub has: nothing is
/// linked until there are some. Reads local data only and is cheap to call.
pub fn hosted_keys(cx: &App) -> Arc<HostedKeys> {
    cx.try_global::<HostedHandle>()
        .map_or_default(|handle| handle.0.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone())
}

/// The tasks as the app has them: the latest commit's, kept at hand for the
/// views, which read them every frame.
pub struct TaskBook {
    hub: Arc<Hub>,
    /// The tasks, as of the commit `seq`.
    snapshot: Snapshot,
    live: Entity<Live<Snapshot>>,
    /// Why the tasks from before the data layer weren't brought in, if they
    /// weren't: then no task changes (the actions refuse) and the view says why.
    import_problem: Option<String>,
    hosted: HostedHandle,
}

impl TaskBook {
    /// The tasks in the app's hub, followed from now on (observe [`Self::live`]
    /// and pass what it reads to [`Self::follow`]).
    pub fn new(cx: &mut App) -> Self {
        let hub = data::hub(cx);
        let live = Live::new(stored::KINDS, snapshot, cx);
        let snapshot = live.read(cx).get().clone();
        let import_problem =
            hub.read(|read| ar_data::import::problem(read, ar_tasks::legacy::DOMAIN)).unwrap_or_else(|err| {
                tracing::error!("Could not read whether the tasks were imported: {err}");
                None
            });
        let hosted = HostedHandle::default();
        cx.set_global(hosted.clone());
        let book = Self { hub, snapshot, live, import_problem, hosted };
        book.reindex();
        book
    }

    /// Brings the hosted keys up to date with the tasks at hand: one pass over them.
    fn reindex(&self) {
        let keys = Arc::new(HostedKeys::from_tasks(&self.snapshot.tasks));
        *self.hosted.0.write().unwrap_or_else(std::sync::PoisonError::into_inner) = keys;
    }

    /// Why the tasks from before weren't brought in, while they aren't.
    pub fn import_problem(&self) -> Option<&str> {
        self.import_problem.as_deref()
    }

    /// The query the tasks come from, to observe.
    pub fn live(&self) -> &Entity<Live<Snapshot>> {
        &self.live
    }

    /// Takes `snapshot` from the live query, unless what's at hand is newer
    /// (a change made here since it was read). Whether it took it.
    pub fn follow(&mut self, snapshot: &Snapshot) -> bool {
        if snapshot.seq < self.snapshot.seq {
            return false;
        }
        self.snapshot = snapshot.clone();
        self.reindex();
        true
    }

    pub fn tasks(&self) -> &Tasks {
        &self.snapshot.tasks
    }

    pub(crate) fn hub(&self) -> &Hub {
        &self.hub
    }

    /// The people tasks can be for and watched by: the operator first.
    pub fn people(&self) -> &[Person] {
        &self.snapshot.people
    }

    /// Removes a task from Recently deleted and refreshes the committed view.
    pub fn delete_forever(&mut self, id: TaskId) -> Result<(), TaskError> {
        ar_tasks::trash::delete_forever(&self.hub, &ar_tasks::FileStore::of_hub(&self.hub), id)?;
        self.snapshot = self.hub.read(snapshot)?;
        self.reindex();
        Ok(())
    }

    /// Applies `op` for `role`: one task action, committed before it returns.
    pub fn apply(&mut self, role: &Role, op: Op) -> Result<Applied, TaskError> {
        self.apply_with_thread_agent(role, op, None)
    }

    pub fn apply_with_thread_agent(
        &mut self,
        role: &Role,
        op: Op,
        agent: Option<ar_tasks::AgentSpec>,
    ) -> Result<Applied, TaskError> {
        let action = TaskAction::new(role.clone(), op).with_thread_agent(agent);
        let committed = self.hub.apply(&stored::actor(role), &action)?;
        self.done(committed.changes.seq, action.take())
    }

    /// Answers review `id` as the operator, forgetting what was drafted on it.
    pub fn answer(&mut self, id: ReviewId, answer: ReviewAnswer) -> Result<Applied, TaskError> {
        let action = ReviewAction::answer(id, answer);
        let committed = self.hub.apply(&ar_data::Actor::Operator, &action)?;
        self.done(committed.changes.seq, action.take())
    }

    /// Follows checked merge claim `id` as the app: what it verified is
    /// recorded in the write that settles it. Refused once it's settled.
    pub fn settle_claim(&mut self, id: &str) -> Result<ar_tasks::review_git::Settlement, TaskError> {
        let action = ar_tasks::review_git::SettleClaim::new(id.to_owned());
        let committed = self.hub.apply(&ar_data::Actor::App, &action)?;
        let settled = action.take().ok_or_else(|| TaskError::Data("the claim wasn't settled".into()))?;
        if let Ok((_, tasks)) = &settled.result {
            let (people, projects, updates) = (
                std::mem::take(&mut self.snapshot.people),
                std::mem::take(&mut self.snapshot.projects),
                std::mem::take(&mut self.snapshot.updates),
            );
            self.snapshot = Snapshot { seq: committed.changes.seq, tasks: tasks.clone(), people, projects, updates };
            self.reindex();
        }
        Ok(settled)
    }

    fn done(&mut self, seq: i64, done: Option<(Applied, Tasks)>) -> Result<Applied, TaskError> {
        let (applied, tasks) = done.ok_or_else(|| TaskError::Data("the change wasn't made".into()))?;
        let (people, projects, updates) = (
            std::mem::take(&mut self.snapshot.people),
            std::mem::take(&mut self.snapshot.projects),
            std::mem::take(&mut self.snapshot.updates),
        );
        self.snapshot = Snapshot { seq, tasks, people, projects, updates };
        self.reindex();
        Ok(applied)
    }

    /// Every project, those archived too, in the order the lists show.
    pub fn projects(&self) -> &[Project] {
        &self.snapshot.projects
    }

    /// Project `id`, archived or not.
    pub fn project(&self, id: ProjectId) -> Option<&Project> {
        self.snapshot.projects.iter().find(|project| project.id == id)
    }

    /// Applies a project action for the operator: committed before it returns, the view refreshed.
    /// The project it made or changed.
    pub fn apply_project(&mut self, op: projects::Op) -> Result<ProjectId, TaskError> {
        let action = ProjectAction::new(Role::Operator, op);
        self.hub.apply(&stored::actor(&Role::Operator), &action)?;
        let id = action.take().ok_or_else(|| TaskError::Data("the change wasn't made".into()))?;
        self.snapshot = self.hub.read(snapshot)?;
        Ok(id)
    }

    /// The updates on project `id`, newest first.
    pub fn project_updates(&self, id: ProjectId) -> impl Iterator<Item = &ProjectUpdate> {
        self.snapshot.updates.iter().filter(move |update| update.project == id)
    }

    /// How project `id` is doing: its latest update's health, if it has one.
    pub fn project_health(&self, id: ProjectId) -> Option<Health> {
        self.project_updates(id).next().map(|update| update.health)
    }

    /// Applies a project update action for the operator: committed before it returns, the view
    /// refreshed. The update it posted, changed or deleted.
    pub fn apply_project_update(&mut self, op: project_updates::Op) -> Result<ProjectUpdateId, TaskError> {
        let action = ProjectUpdateAction::new(Role::Operator, op);
        self.hub.apply(&stored::actor(&Role::Operator), &action)?;
        let id = action.take().ok_or_else(|| TaskError::Data("the change wasn't made".into()))?;
        self.snapshot = self.hub.read(snapshot)?;
        Ok(id)
    }

    /// Everything that happened to `id`, oldest first.
    pub fn history(&self, id: TaskId) -> Vec<Entry> {
        self.history_rows(id).into_iter().map(|row| row.entry).collect()
    }

    pub fn history_rows(&self, id: TaskId) -> Vec<stored::HistoryEntry> {
        self.hub.read(|read| stored::history_rows(read, id)).unwrap_or_else(|err| {
            tracing::error!("Could not read the history of {id}: {err}");
            Vec::new()
        })
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use ar_data::Actor;
    use ar_tasks::{NewTask, Status};

    use super::*;

    fn new(title: &str) -> Op {
        Op::Create(NewTask { title: title.into(), ready: true, ..NewTask::default() })
    }

    #[test]
    fn the_board_follows_every_commit_and_keeps_its_own_newer_changes() {
        let cx = TestAppContext::single();
        let hub = Arc::new(Hub::in_memory().unwrap());
        let mut book = cx.update(|cx| {
            data::use_hub(hub.clone(), cx);
            TaskBook::new(cx)
        });
        let live = book.live().clone();
        let board = |cx: &TestAppContext| {
            live.read_with(cx, |live, _| {
                live.get().tasks.all().map(|task| (task.title.clone(), task.status)).collect::<Vec<_>>()
            })
        };
        // A change made elsewhere (the hub, not this book) reaches the live query.
        hub.apply(&Actor::Operator, &TaskAction::new(Role::Operator, new("Elsewhere"))).unwrap();
        cx.run_until_parked();
        assert_eq!(board(&cx), [("Elsewhere".to_owned(), Status::ToDo)]);
        assert!(book.follow(&live.read_with(&cx, |live, _| live.get().clone())));
        assert_eq!(book.tasks().len(), 1);

        // A change made here is at hand at once, and the query follows.
        let stale = live.read_with(&cx, |live, _| live.get().clone());
        let applied = book.apply(&Role::Operator, Op::SetStatus { id: TaskId(1), status: Status::Done, comment: None });
        assert!(applied.is_ok());
        assert_eq!(book.tasks().get(TaskId(1)).unwrap().status, Status::Done);
        // A read from before it doesn't take its place.
        assert!(!book.follow(&stale));
        assert_eq!(book.tasks().get(TaskId(1)).unwrap().status, Status::Done);
        cx.run_until_parked();
        assert_eq!(board(&cx), [("Elsewhere".to_owned(), Status::Done)]);

        // A refusal changes nothing.
        let blocked = book.apply(&Role::Operator, Op::Block { id: TaskId(1), by: TaskId(1) });
        assert!(matches!(blocked, Err(TaskError::Refused(_))));
        assert_eq!(book.tasks().get(TaskId(1)).unwrap().status, Status::Done);
    }
}
