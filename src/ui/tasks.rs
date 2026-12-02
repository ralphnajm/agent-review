//! Tasks at work: changes to tasks and what follows on their threads, the
//! threads' states moving their tasks, and starting tasks in threads.
//!
//! The rules live in `ar_tasks::sync`; this carries them out on the
//! workspace's thread runners.

use std::path::Path;

use gpui::{Context, Entity};

use super::workspace::WorkspaceView;
use crate::clock::{now, now_millis};
use crate::runner::{ThreadInit, ThreadRunner};
use ar_agents::delivery::Origin;
use ar_store::threads::new_thread_id;
use ar_tasks::sync::{self, Effect, ThreadEvent};
use ar_tasks::{Actor, Applied, Assignee, Op, Role, Status, StoreError, TaskId, ThreadRef};
use ar_tools::tasks::{self as task_tools, Call};

/// Where a task starts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartTask {
    /// An existing thread to work in, rather than a new one.
    pub thread: Option<ThreadRef>,
    /// Whether a new thread works in a git worktree of its own; by default it
    /// does when its agent can make one.
    pub worktree: Option<bool>,
}

impl WorkspaceView {
    /// Applies `op` to the tasks for `role`, then what follows on threads.
    pub(crate) fn apply_task(&mut self, role: &Role, op: Op, cx: &mut Context<Self>) -> Result<Applied, StoreError> {
        let applied = self.tasks.apply(role, op, now())?;
        if self.board.selected.is_some_and(|id| self.tasks.tasks().get(id).is_none()) {
            self.board.selected = None;
            self.board.comment = None;
            self.board.editing = None;
        }
        let effects = sync::effects(self.tasks.tasks(), &applied);
        self.automation_events_from(&applied, cx);
        self.tasks_changed(cx);
        self.run_effects(effects, cx);
        cx.notify();
        Ok(applied)
    }

    /// Moves the task of `runner`'s thread as `event` says.
    pub(crate) fn thread_event(&mut self, runner: &Entity<ThreadRunner>, event: &ThreadEvent, cx: &mut Context<Self>) {
        let thread = {
            let runner = runner.read(cx);
            ThreadRef { project: runner.cwd().to_path_buf(), id: runner.id().to_owned() }
        };
        self.notify_thread_event(&thread, event, cx);
        self.follow_thread(&thread, event, cx);
    }

    /// Moves the task of `thread` as `event` says.
    pub(crate) fn follow_thread(&mut self, thread: &ThreadRef, event: &ThreadEvent, cx: &mut Context<Self>) {
        let mut effects = sync::thread_notices(self.tasks.tasks(), thread, event);
        for op in sync::on_thread(self.tasks.tasks(), thread, event) {
            match self.tasks.apply(&Role::App, op, now()) {
                Ok(applied) => {
                    effects.extend(sync::effects(self.tasks.tasks(), &applied));
                    self.automation_events_from(&applied, cx);
                }
                Err(err) => tracing::warn!("Couldn't follow thread {} in its task: {err}", thread.id),
            }
        }
        if matches!(event, ThreadEvent::TurnEnded { .. }) {
            self.worker_finished(thread, cx);
        }
        self.tasks_changed(cx);
        self.run_effects(effects, cx);
        cx.notify();
    }

    fn run_effects(&mut self, effects: Vec<Effect>, cx: &mut Context<Self>) {
        for effect in effects {
            match effect {
                Effect::StopTurn(thread) => {
                    if let Some(runner) = self.runners.get(&thread.id).cloned()
                        && runner.read(cx).is_busy()
                    {
                        runner.update(cx, ThreadRunner::stop);
                    }
                }
                Effect::MarkThreadDone(thread) => match self.runners.get(&thread.id).cloned() {
                    Some(runner) => runner.update(cx, ThreadRunner::mark_done),
                    None => self.mark_meta_done(&thread.project, &thread.id),
                },
                Effect::Deliver { thread, text } | Effect::Notify { to: Actor::Agent { thread }, text } => {
                    self.deliver(&thread, text, cx);
                }
                // Bots come later; until then what they'd hear is logged.
                Effect::Notify { to, text } => tracing::info!("For {to:?}: {text}"),
                Effect::Start(id) => {
                    if let Err(err) = self.start_task(&Role::App, id, &StartTask::default(), cx) {
                        tracing::warn!("Couldn't start {id}: {err}");
                    }
                }
            }
        }
    }

    /// Sends `text` to the agent of `thread`, as soon as it can take it.
    fn deliver(&mut self, thread: &ThreadRef, text: String, cx: &mut Context<Self>) {
        if let Some(runner) = self.load_runner(&thread.project, &thread.id, cx) {
            runner.update(cx, |runner, cx| runner.deliver(text, Origin::Task, cx));
        } else {
            tracing::warn!("Couldn't reach thread {}: it isn't there", thread.id);
        }
    }

    /// Starts task `id` for `role`: its agent works on it in a new thread, or
    /// in the one given, with the task as its message; the operator's own
    /// task is just in progress. Returns the thread.
    pub(crate) fn start_task(
        &mut self,
        role: &Role,
        id: TaskId,
        start: &StartTask,
        cx: &mut Context<Self>,
    ) -> Result<Option<ThreadRef>, String> {
        let task = self.tasks.tasks().get(id).ok_or_else(|| format!("There's no task {id}"))?.clone();
        // A bot has at most its number of tasks running: those it starts, and those it made.
        let bot = match role {
            Role::Bot { id, .. } => Some(id.clone()),
            _ => match &task.created_by {
                Actor::Bot { id } => Some(id.clone()),
                _ => None,
            },
        };
        if let Some(bot) = bot.and_then(|bot| self.bots.iter().find(|known| known.id == bot).cloned()) {
            let running = self.bot_workers(&bot);
            if running >= bot.max_workers && task.status != Status::InProgress {
                return Err(format!(
                    "{} already has {running} tasks running, its most; start {id} when one is done",
                    bot.name
                ));
            }
        }
        let (kind, model, effort) = match &task.assignee {
            Assignee::Agent { kind, model, effort } => (*kind, model.clone(), effort.clone()),
            Assignee::Operator => {
                let op = Op::SetStatus { id, status: Status::InProgress, comment: None };
                self.apply_task(role, op, cx).map_err(|err| err.to_string())?;
                return Ok(None);
            }
            Assignee::Bot { .. } => return Err(format!("{id} is a bot's; bots start their own work")),
            Assignee::Unassigned => return Err(format!("Assign {id} to an agent first")),
        };
        if !self.agents.iter().any(|agent| agent.kind == kind) {
            return Err(format!("{} isn't one of your agents", kind.name()));
        }
        let message = sync::task_message(self.tasks.tasks(), id).ok_or_else(|| format!("There's no task {id}"))?;
        // An existing thread: the one given, or the one already working on it, unless the task
        // moved to another agent since (such as away from one whose usage limit paused it).
        let executing = task.threads.executing.clone().filter(|thread| {
            let agent = match self.runners.get(&thread.id) {
                Some(runner) => runner.read(cx).agent_kind(),
                None => self.workspace.thread(&thread.project, &thread.id).map(|meta| meta.agent),
            };
            agent.is_none_or(|agent| agent == kind)
        });
        // The thread it leaves, once the start is allowed.
        let left = task.threads.executing.clone().filter(|_| executing.is_none() && start.thread.is_none());
        let existing = start.thread.clone().or(executing);
        let thread = if let Some(thread) = existing {
            thread
        } else {
            let project = task.project.clone().ok_or_else(|| format!("{id} has no project to work in"))?;
            if !self.workspace.projects().contains(&project) {
                return Err(format!("Add {} as a project first", project.display()));
            }
            ThreadRef { project, id: new_thread_id(now_millis()) }
        };
        let is_new =
            !self.runners.contains_key(&thread.id) && self.workspace.thread(&thread.project, &thread.id).is_none();
        // The tasks check the start before any thread is made for it.
        self.apply_task(role, Op::Start { id, thread: thread.clone() }, cx).map_err(|err| err.to_string())?;
        if let Some(left) = left
            && let Some(runner) = self.load_runner(&left.project, &left.id, cx)
        {
            // The thread it leaves stops waiting for its agent's limit; what it held stays for the user.
            runner.update(cx, ThreadRunner::cancel_pause);
        }
        let runner = if is_new {
            let runner = self.add_runner(
                &thread.project,
                ThreadInit { id: thread.id.clone(), meta: None, items: Vec::new() },
                cx,
            );
            let worktree = start.worktree.unwrap_or_else(|| supports_worktrees(kind));
            runner.update(cx, |runner, _| {
                runner.choose(kind, model, effort);
                runner.in_worktree = worktree;
            });
            runner
        } else {
            self.load_runner(&thread.project, &thread.id, cx)
                .ok_or_else(|| format!("Thread {} isn't there", thread.id))?
        };
        runner.update(cx, |runner, cx| runner.deliver(message, Origin::Task, cx));
        Ok(Some(thread))
    }

    /// Carries out the task tool `tool` called with `arguments` by the agent
    /// of thread `thread`, as that agent's role allows; what the tool answers.
    pub(crate) fn task_tool(
        &mut self,
        thread: &str,
        tool: &str,
        arguments: &serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let runner = self.runners.get(thread).ok_or("This conversation isn't running in Agent Hub")?;
        let caller = ThreadRef { project: runner.read(cx).cwd().to_path_buf(), id: thread.to_owned() };
        // A bot's thread acts as the bot, within its projects; any other as its agent.
        let role = match self.bot_of_thread(thread) {
            Some(bot) => Role::Bot { id: bot.id.clone(), projects: bot.access.projects(self.workspace.projects()) },
            None => Role::Agent { thread: caller.clone() },
        };
        // A bot's automations have tools of their own.
        if tool.starts_with("automation_") {
            let bot = self.bot_of_thread(thread).cloned().ok_or("Only bots have automations")?;
            return self.automation_tool(&bot, tool, arguments, cx);
        }
        let call = task_tools::parse(tool, arguments).map_err(|err| format!("{err:#}"))?;
        let own = self.tasks.tasks().executed_by(&caller).map(|task| task.id);
        let resolve =
            |id: Option<TaskId>| id.or(own).ok_or_else(|| "You have no task here; give the task's id".to_owned());
        let failed = |err: StoreError| err.to_string();
        match call {
            Call::Get(id) => {
                let id = resolve(id)?;
                let tasks = self.tasks.tasks();
                let task = tasks.get(id).filter(|task| role.sees(task)).ok_or(format!("There's no task {id}"))?;
                Ok(task_tools::full(tasks, task, &self.tasks.history(id)))
            }
            Call::List { mut filter, mine } => {
                if mine {
                    filter.created_by = Some(role.actor());
                }
                Ok(task_tools::lines(&self.tasks.tasks().list(&role, &filter)))
            }
            Call::Create(new) => {
                let applied = self.apply_task(&role, Op::Create(new), cx).map_err(failed)?;
                let task = applied.created.and_then(|id| self.tasks.tasks().get(id)).ok_or("The task wasn't made")?;
                Ok(format!("Made {}", task_tools::line(task)))
            }
            Call::Delete { id, with_subtasks } => {
                self.apply_task(&role, Op::Delete { id, with_subtasks }, cx).map_err(failed)?;
                Ok(format!("Deleted {id}"))
            }
            Call::Restore { id, with_subtasks } => {
                let applied = self.apply_task(&role, Op::Restore { id, with_subtasks }, cx).map_err(failed)?;
                let restored = applied.changed().into_iter().filter(|task| self.tasks.tasks().get(*task).is_some());
                Ok(format!("Restored {}", restored.map(|task| task.to_string()).collect::<Vec<_>>().join(", ")))
            }
            Call::Change { id, changes } => {
                let id = resolve(id)?;
                let project = self.tasks.tasks().get(id).and_then(|task| task.project.clone());
                let project = project.unwrap_or_else(|| caller.project.clone());
                for change in changes {
                    let op = change.op(id, &project, Some(&caller)).map_err(|err| format!("{err:#}"))?;
                    self.apply_task(&role, op, cx).map_err(failed)?;
                }
                let task = self.tasks.tasks().get(id).ok_or(format!("There's no task {id}"))?;
                Ok(task_tools::line(task))
            }
            Call::Review(new) => self.request_review(&role, &caller, new, cx),
            Call::Start { id, thread, worktree } => {
                let project = self.tasks.tasks().get(id).and_then(|task| task.project.clone());
                let thread =
                    thread.map(|id| ThreadRef { project: project.unwrap_or_else(|| caller.project.clone()), id });
                match self.start_task(&role, id, &StartTask { thread, worktree }, cx)? {
                    Some(thread) => Ok(format!("Started {id} in thread {}", thread.id)),
                    None => Ok(format!("{id} is in progress")),
                }
            }
        }
    }

    /// Marks thread `id` of `project`, which isn't running, done in its saved record.
    pub(crate) fn mark_meta_done(&mut self, project: &Path, id: &str) {
        let Some(mut meta) = self.workspace.thread(project, id).cloned() else { return };
        if meta.state == ar_store::threads::ThreadState::Done {
            return;
        }
        meta.state = ar_store::threads::ThreadState::Done;
        let finished = now();
        meta.updated = finished;
        meta.finished_at = Some(finished);
        self.workspace.save_thread(project, meta.clone());
        let saved = self
            .store
            .append(project, &meta, &[])
            .and_then(|()| self.store.save_list(project, self.workspace.threads(project)));
        if let Err(err) = saved {
            tracing::error!("Could not save the thread: {err}");
        }
    }

    /// A test hook for screenshots: `AR_TEST_TASK="title|purpose"` makes a
    /// task for the first agent in the open project, starts it (in a worktree
    /// when `AR_TEST_WORKTREE=1`) and opens its thread.
    #[cfg(debug_assertions)]
    pub(crate) fn test_task(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let Ok(spec) = std::env::var("AR_TEST_TASK") else { return };
        let (Some(project), Some(agent)) = (self.workspace.active().map(Path::to_path_buf), self.agents.first()) else {
            return;
        };
        let (title, purpose) = spec.split_once('|').unwrap_or((spec.as_str(), ""));
        let new = ar_tasks::NewTask {
            title: title.to_owned(),
            purpose: purpose.to_owned(),
            project: Some(project.clone()),
            assignee: Assignee::Agent { kind: agent.kind, model: None, effort: None },
            ready: true,
            ..ar_tasks::NewTask::default()
        };
        let created = self.apply_task(&Role::Operator, Op::Create(new), cx).ok().and_then(|applied| applied.created);
        let Some(id) = created else { return };
        let worktree = Some(std::env::var("AR_TEST_WORKTREE").is_ok_and(|value| value == "1"));
        match self.start_task(&Role::Operator, id, &StartTask { thread: None, worktree }, cx) {
            Ok(Some(thread)) => {
                self.add_chat(&thread.id, window, cx);
                self.open.insert(project, thread.id);
            }
            Ok(None) => {}
            Err(err) => tracing::warn!("The test task didn't start: {err}"),
        }
    }
}

/// Whether `kind`'s agent can start a session in a worktree of its own.
fn supports_worktrees(kind: ar_agents::AgentKind) -> bool {
    crate::agents::adapter(kind).is_some_and(ar_agents::Adapter::worktrees)
}
