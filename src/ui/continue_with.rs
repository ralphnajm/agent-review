//! A thread goes on with another agent or model, in place, such as when its
//! agent reaches its usage limit. The thread's runner changes hands
//! ([`ThreadRunner::continue_with`]); here are what goes with it (the
//! thread's task follows to the new agent) and who may ask for it: the user
//! by picking another agent in the message box, an agent through the
//! `thread_continue_with` tool.

use gpui::Context;

use super::workspace::WorkspaceView;
use crate::agents;
use crate::runner::ContinueWith;
use ar_agents::transcript::Continued;
use ar_tasks::{AgentSpec, Op, Role, ThreadRef, participants, sync};

impl WorkspaceView {
    /// Carries `thread` on with the agent, model and effort of `to`, for
    /// `role`: its conversation stays, the new agent starts a session in
    /// the same folder with what the thread is about, and the task the
    /// thread works on becomes the new agent's, with an entry in its history.
    pub(crate) fn continue_thread(
        &mut self,
        thread: &ThreadRef,
        to: &ContinueWith,
        role: &Role,
        cx: &mut Context<Self>,
    ) -> Result<Continued, String> {
        let runner = self
            .load_runner(&thread.repo, &thread.id, cx)
            .ok_or_else(|| format!("Thread {} isn't there", thread.id))?;
        // The ticket it works on, if any, becomes the new agent's.
        let ticket = self.tasks.tasks().executed_by(thread);
        let task = ticket.map(|task| task.id);
        // A ticket goes on with the agent's setup for its work, unless a model is named.
        let ticket_model = ticket.and_then(|ticket| {
            let named = AgentSpec { kind: to.agent, model: to.model.clone(), effort: None };
            agents::ticket_model(&named, ticket.strongest)
        });
        let asks = task.and_then(|id| {
            sync::task_message(self.tasks.tasks(), id, &ar_tasks::FileStore::app(), &self.tasks.history(id))
        });
        let agents = self.agents.clone();
        let mark = runner.update(cx, |runner, cx| {
            // An agent turned on since the thread started is one it can go on with.
            runner.know_agents(&agents);
            runner.continue_with(to, asks.as_deref(), ticket_model, cx)
        })?;
        if let Some(id) = task {
            let agent = AgentSpec { kind: to.agent, model: to.model.clone(), effort: to.effort.clone() };
            let thread_agent = runner.read(cx).routing_agent(cx);
            let follow = |role: &Role, this: &mut Self| {
                let op =
                    Op::Continue { id, agent: agent.clone(), with: mark.with.clone(), reason: mark.reason.clone() };
                this.tasks.apply_with_thread_agent(role, op, thread_agent.clone())
            };
            // The thread went on; its task follows whoever asked, as the app if they can't change it.
            match follow(role, self).or_else(|err| follow(&Role::App, self).map_err(|again| format!("{err}; {again}")))
            {
                Ok(applied) => {
                    // The handoff is already sent, but its routing pick is only committed now.
                    runner.update(cx, |runner, cx| runner.begin_routing_turn(true, cx));
                    self.applied_task(&applied, cx);
                }
                Err(err) => {
                    tracing::warn!("Couldn't move task {id} to the agent thread {} goes on with: {err}", thread.id);
                }
            }
        }
        Ok(mark)
    }

    /// Carries thread `id` on with `to` for the agent of `caller`: refused
    /// unless `caller` may reach the thread and it works for them (they're
    /// its participant, or they run its task).
    pub(super) fn continue_thread_for(
        &mut self,
        caller: &ThreadRef,
        id: &str,
        to: &ContinueWith,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let target = self.reachable_thread(caller, id)?;
        let runner = self.load_runner(&target.repo, &target.id, cx).ok_or(format!("Thread {id} isn't there"))?;
        let role = self.caller_role(caller);
        let history = self.tasks.tasks().executed_by(&target).map_or_default(|task| self.tasks.history(task.id));
        if !participants::may_continue(&role, runner.read(cx).participants(), &history) {
            return Err(format!(
                "Thread {id} doesn't work for you: only its participant (the user, or the bot whose task it is) or whoever runs its task continues it with another agent"
            ));
        }
        let mark = self.continue_thread(&target, to, &role, cx)?;
        tracing::info!(thread = %target.id, with = %mark.with, by = %caller.id, "Continued the thread with another agent");
        let task =
            self.tasks.tasks().executed_by(&target).map_or_default(|task| format!(" Task {} is its now.", task.id));
        Ok(format!(
            "Thread {id} goes on with {} in place of {}, in the same folder, starting from a summary of the work so far.{task} thread_watch tells you when it ends its turn.",
            mark.with, mark.from
        ))
    }
}
