//! What a thread's agent waits on (its questions, its plan, a tool it asks to
//! run), asked of whom: a thread working for a bot, without the operator,
//! asks the bot, as a message in the bot's thread that wakes it; any other
//! asks the operator, and so does a bot's worker whose bot can't take it
//! (deleted, or its agent unavailable). The bot decides with the deciding
//! thread tools (`thread_answer`, `thread_permit`, `thread_plan`), carried
//! out here, or asks the operator in its own thread first. The operator may
//! still answer in the worker's thread. A ticket's assignee stays its participant.

use gpui::{Context, Entity};

use super::workspace::WorkspaceView;
use crate::runner::ThreadRunner;
use ar_agents::PermissionRequest;
use ar_agents::decision::Decision;
use ar_agents::delivery::Origin;
use ar_tasks::participants::{self, AskedOf};
use ar_tasks::{Role, ThreadRef};
use ar_tools::threads as thread_tools;

impl WorkspaceView {
    /// Sends `request`, new in `runner`'s thread `thread`, to whom it asks:
    /// its bot, when it works for one without the operator and that bot can
    /// take it. The bot's thread it went to; `None` when it asks the operator.
    pub(super) fn route_request(
        &mut self,
        runner: &Entity<ThreadRunner>,
        thread: &ThreadRef,
        request: &PermissionRequest,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let participants = runner.read(cx).participants().clone();
        let AskedOf::Bot(id) = participants::asked_of(&participants, |id| self.bot_can_take(id)) else {
            return None;
        };
        let bot = self.bots.iter().find(|bot| bot.id == id)?.clone();
        let title = self.workspace.thread(&thread.project, &thread.id).map_or_default(|meta| meta.title.clone());
        let task = self.tasks.tasks().executed_by(thread).map(|task| format!("{} ({})", task.id, task.title));
        let text = thread_tools::forwarded(&thread.id, &title, task.as_deref(), request);
        let home = self.bot_runner(&bot, cx);
        let body = format!("{}\n\n{}", request.summary, ar_agents::decision::describe(request));
        let card = self.thread_card(thread, body);
        home.update(cx, |home, cx| home.deliver_cards(text, Origin::Worker, vec![card], cx));
        runner.update(cx, |runner, cx| runner.route(request.id.clone(), bot.name.clone(), cx));
        tracing::info!(thread = %thread.id, request = %request.id, bot = %bot.id, "Asked the bot what its thread asks");
        Some(bot.thread)
    }

    /// Whether bot `id` can take what its threads ask: it's there, and its agent is available.
    fn bot_can_take(&self, id: &str) -> bool {
        self.bots.iter().any(|bot| bot.id == id && self.agents.iter().any(|agent| agent.kind == bot.agent))
    }

    /// The role the agent of `caller` acts in: its bot's, for a bot's thread.
    pub(super) fn caller_role(&self, caller: &ThreadRef) -> Role {
        match self.bot_of_thread(&caller.id) {
            Some(bot) => Role::Bot { id: bot.id.clone(), projects: bot.access.projects(self.workspace.projects()) },
            None => Role::Agent { thread: caller.clone() },
        }
    }

    /// Decides `request` of thread `id` for the agent of `caller`, with
    /// `note` passed on to that thread's agent: refused unless `caller` may
    /// reach the thread and decide for it, and the request still waits.
    pub(super) fn decide_request(
        &mut self,
        caller: &ThreadRef,
        id: &str,
        request: &str,
        decision: &Decision,
        note: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let target = self.reachable_thread(caller, id)?;
        let runner = self.load_runner(&target.project, &target.id, cx).ok_or(format!("Thread {id} isn't there"))?;
        let role = self.caller_role(caller);
        let history = self.tasks.tasks().executed_by(&target).map_or_default(|task| self.tasks.history(task.id));
        if !participants::may_decide(&role, runner.read(cx).participants(), &history) {
            return Err(format!(
                "Thread {id} doesn't work for you: only its bot, or the agent coordinating operator-owned work, decides what it asks"
            ));
        }
        runner.update(cx, |runner, cx| runner.decide(request, decision, cx))?;
        if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
            let from = match &role {
                Role::Bot { id, .. } => {
                    self.bots.iter().find(|bot| bot.id == *id).map_or_else(|| id.clone(), |bot| bot.name.clone())
                }
                _ => self.thread_name(caller),
            };
            let text = format!("From {from}, which decided your request {request}: {note}");
            let card = self.thread_card(caller, note.to_owned());
            runner.update(cx, |runner, cx| runner.deliver_cards(text, Origin::Thread, vec![card], cx));
        }
        tracing::info!(thread = %target.id, request, by = %caller.id, "Decided what the thread asked");
        let done = match decision {
            Decision::Answers(_) => "Answered",
            Decision::Permit { allow: true } => "Allowed",
            Decision::Permit { allow: false } => "Denied",
            Decision::Plan { approve: true } => "Approved",
            Decision::Plan { approve: false } => "Sent back to planning",
        };
        Ok(format!("{done}: request {request} of thread {id}. Its agent carries on."))
    }
}
