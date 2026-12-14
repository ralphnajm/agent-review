//! A ticket's planner run: moving a ticket into Planning starts a thread of its own, in the
//! ticket's repo, which reads the code and writes the ticket's Plan (`task_plan`); the
//! ticket then blocks on its owner. What the owner says (Send back, a comment) comes to
//! the same thread as a message, and it writes the next version. The rules, and what
//! ends the run, are `ar_tasks::sync` and `ar_tasks::tasks`; this carries them out.
//!
//! The planner reads, so it works in a git worktree of its own (where its agent can make
//! one), never in the repo's main checkout, and it's asked to build nothing. Its
//! worktree is kept as the thread goes on, and goes the way a done thread's does once
//! the plan is approved or the ticket moves on.

use gpui::Context;

use super::workspace::WorkspaceView;
use crate::clock::now_millis;
use crate::runner::ThreadInit;
use ar_agents::delivery::Origin;
use ar_store::threads::new_thread_id;
use ar_tasks::sync;
use ar_tasks::{AgentSpec, FileStore, Op, Role, Task, TaskId, ThreadRef};

impl WorkspaceView {
    /// Who plans `task`: the agent and model it names, else the planner Settings has.
    pub(super) fn planner_of(task: &Task) -> AgentSpec {
        task.planner.clone().unwrap_or_else(|| {
            let planner = crate::data::settings().read(|settings| settings.planner.clone());
            AgentSpec { kind: planner.agent, model: planner.model, effort: None }
        })
    }

    /// Checks that `id`'s planner could start before it moves into Planning: its agent is
    /// enabled and works in a worktree, and its repo is open.
    pub(super) fn check_plan(&self, id: TaskId) -> Result<(), String> {
        let Some(task) = self.tasks.tasks().get(id) else { return Ok(()) };
        if task.in_plan_flow() {
            return Ok(());
        }
        let kind = Self::planner_of(task).kind;
        if !self.agents.iter().any(|agent| agent.kind == kind) {
            return Err(format!("The planner, {}, isn't one of your agents", kind.name()));
        }
        if !super::tasks::supports_worktrees(kind) {
            return Err(format!(
                "{} can't plan in a worktree of its own yet: pick Claude Code as this ticket's planner or in Settings",
                kind.name()
            ));
        }
        match &task.repo {
            Some(repo) if !self.workspace.repos().contains(repo) => {
                Err(format!("Add {} as a repo first", repo.display()))
            }
            None => Err(format!("{id} has no repo for its planner to read")),
            Some(_) => Ok(()),
        }
    }

    /// Starts the planner of `id`, which was moved into Planning: the thread it had
    /// (when its agent is still the planner's) goes on, else a new one starts. Returns the thread.
    pub(super) fn start_planner(&mut self, id: TaskId, cx: &mut Context<Self>) -> Result<ThreadRef, String> {
        let task = self.tasks.tasks().get(id).ok_or_else(|| format!("There's no task {id}"))?.clone();
        let spec = Self::planner_of(&task);
        let kind = spec.kind;
        if !self.agents.iter().any(|agent| agent.kind == kind) {
            return Err(format!("{} isn't one of your agents", kind.name()));
        }
        let kept = task.threads.planner.clone().filter(|thread| {
            let agent = match self.runners.get(&thread.id) {
                Some(runner) => runner.read(cx).agent_kind(),
                None => self.workspace.thread(&thread.repo, &thread.id).map(|meta| meta.agent),
            };
            agent.is_none_or(|agent| agent == kind)
        });
        let files = FileStore::app();
        let history = self.tasks.history(id);
        let (thread, message) = if let Some(thread) = kept {
            let text = format!(
                "{id} ({}) is in Planning again. Read what's changed (its comments, and the plan so far: task_get, \
                 task_plan), write the next version of the plan with task_plan, and end your turn.",
                task.title
            );
            (thread, text)
        } else {
            let repo = task.repo.clone().ok_or_else(|| format!("{id} has no repo for its planner to read"))?;
            if !self.workspace.repos().contains(&repo) {
                return Err(format!("Add {} as a repo first", repo.display()));
            }
            let message = sync::planner_message(self.tasks.tasks(), id, &files, &history)
                .ok_or_else(|| format!("There's no task {id}"))?;
            (ThreadRef { repo, id: new_thread_id(now_millis()) }, message)
        };
        let existing =
            if self.runners.contains_key(&thread.id) || self.workspace.thread(&thread.repo, &thread.id).is_some() {
                Some(
                    self.load_runner(&thread.repo, &thread.id, cx)
                        .ok_or_else(|| format!("Thread {} isn't there", thread.id))?,
                )
            } else {
                None
            };
        let runner = if let Some(runner) = existing {
            runner
        } else {
            let runner = self.add_runner(&thread.repo, ThreadInit::new(thread.id.clone()), cx);
            runner.update(cx, |runner, _| {
                runner.choose(kind, spec.model, spec.effort);
                // It reads the code in a worktree of its own, never the repo's main checkout.
                runner.in_worktree = true;
            });
            runner
        };
        self.apply_task(&Role::App, Op::StartPlanning { id, thread: thread.clone() }, cx)
            .map_err(|err| err.to_string())?;
        self.follow_task_party(&runner, cx);
        runner.update(cx, |runner, cx| runner.deliver_images(message, Vec::new(), Origin::Task, cx));
        Ok(thread)
    }
}
