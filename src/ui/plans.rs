//! Tickets' Plans and the threads working on them: a worker's plan from
//! plan mode becomes its ticket's next version, proposed; answering the
//! request (the plan card, or `thread_plan`) records the decision on that
//! version; deciding the version on the ticket (its page, or `task_plan`)
//! answers the request it came as. See `ar_tasks::plan`.

use gpui::{Context, Entity};

use super::workspace::WorkspaceView;
use crate::runner::ThreadRunner;
use ar_agents::decision::Decision;
use ar_agents::{PermissionRequest, Prompt};
use ar_tasks::{Actor, Op, Role, TaskId, ThreadRef};

impl WorkspaceView {
    /// Keeps the plan `request` asks to approve, new in `thread`, as the next
    /// version of the Plan of the ticket the thread works on, proposed by its agent.
    pub(super) fn plan_requested(&mut self, thread: &ThreadRef, request: &PermissionRequest, cx: &mut Context<Self>) {
        let Some(Prompt::Plan { plan }) = &request.prompt else { return };
        let Some(id) = self.tasks.tasks().executed_by(thread).map(|task| task.id) else { return };
        let op = Op::WritePlan { id, text: plan.clone(), request: Some(request.id.clone()), note: None };
        if let Err(err) = self.apply_task(&Role::Agent { thread: thread.clone() }, op, cx) {
            tracing::warn!(thread = %thread.id, "Couldn't keep the plan as {id}'s: {err}");
        }
    }

    /// Records on its ticket's Plan that `by` approved the plan of request
    /// `request` in `thread`, or sent it back with `note`, as it was answered.
    pub(super) fn plan_answered(
        &mut self,
        thread: &ThreadRef,
        request: &str,
        approve: bool,
        by: Actor,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.tasks.tasks().executed_by(thread).map(|task| task.id) else { return };
        let version = self.tasks.tasks().plan(id).and_then(|plan| plan.for_request(request));
        // Decided on the ticket first, which answered it.
        let Some(version) = version.filter(|version| version.is_proposed()).map(|version| version.n) else { return };
        let op = Op::DecidePlan { id, version: Some(version), approve, note, by: Some(by) };
        if let Err(err) = self.apply_task(&Role::App, op, cx) {
            tracing::warn!(thread = %thread.id, "Couldn't record the decision on {id}'s plan: {err}");
        }
    }

    /// The operator answered the plan card of `runner`'s thread.
    pub(super) fn operator_answered_plan(
        &mut self,
        runner: &Entity<ThreadRunner>,
        request: &str,
        approve: bool,
        cx: &mut Context<Self>,
    ) {
        let thread = {
            let runner = runner.read(cx);
            ThreadRef { project: runner.cwd().to_path_buf(), id: runner.id().to_owned() }
        };
        self.plan_answered(&thread, request, approve, Actor::Operator, None, cx);
    }

    /// Answers request `request` of `thread`'s agent, waiting on the version
    /// of ticket `task`'s Plan it proposed, as that version was decided on
    /// the ticket; what was said of it goes to the agent too. Nothing, once
    /// the request doesn't wait any more.
    pub(super) fn answer_plan(
        &mut self,
        task: TaskId,
        thread: &ThreadRef,
        request: &str,
        approve: bool,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(runner) = self.load_runner(&thread.project, &thread.id, cx) else { return };
        if runner.read(cx).transcript.asking(request).is_none() {
            return;
        }
        let decision = Decision::Plan { approve };
        if let Err(err) = runner.update(cx, |runner, cx| runner.decide(request, &decision, cx)) {
            tracing::warn!(thread = %thread.id, "Couldn't answer the plan decided on {task}: {err}");
            return;
        }
        if let Some(note) = note {
            let text = if approve {
                format!("Your plan for {task} was approved: {note}")
            } else {
                format!("Your plan for {task} was sent back: {note}")
            };
            self.deliver(thread, task, text, cx);
        }
    }
}
