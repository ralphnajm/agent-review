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
use ar_agents::delivery::{BotNotice, NoticeKind, Origin, WorkerRequest};
use ar_agents::transcript::{Item, ToolStatus};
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
            if let Some(bot) = participants.bot().filter(|_| !participants.has_operator()) {
                tracing::warn!(thread = %thread.id, request = %request.id, bot, "No bot can take what its thread asks: it asks the operator");
            }
            return None;
        };
        let bot = self.bots.iter().find(|bot| bot.id == id)?.clone();
        let title = self.workspace.thread(&thread.repo, &thread.id).map_or_default(|meta| meta.title.clone());
        let task = self.tasks.tasks().executed_by(thread).map(|task| format!("{} ({})", task.id, task.title));
        let text = thread_tools::forwarded(&thread.id, &title, task.as_deref(), request);
        let body = format!("{}\n\n{}", request.summary, ar_agents::decision::describe(request));
        let card = self.thread_card(thread, body);
        let group = self.notice_group(thread);
        let transcript = &runner.read(cx).transcript;
        let pending = transcript
            .items
            .iter()
            .rposition(|item| {
                matches!(
                    item,
                    Item::Tool(tool) if matches!(&tool.status, ToolStatus::Asking(ask) if ask.id == request.id)
                )
            })
            .map(|index| WorkerRequest {
                thread: thread.id.clone(),
                index: transcript.offset + index,
                id: request.id.clone(),
            });
        self.queue_bot_notice(
            &bot.id,
            BotNotice { group, origin: Origin::Worker, card, kind: NoticeKind::Request { text, pending } },
            cx,
        );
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
            Some(bot) => Role::Bot { id: bot.id.clone() },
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
        let runner = self.load_runner(&target.repo, &target.id, cx).ok_or(format!("Thread {id} isn't there"))?;
        let role = self.caller_role(caller);
        let history = self.tasks.tasks().executed_by(&target).map_or_default(|task| self.tasks.history(task.id));
        if !participants::may_decide(&role, runner.read(cx).participants(), &history) {
            return Err(format!(
                "Thread {id} doesn't work for you: only its bot, or the agent coordinating operator-owned work, decides what it asks"
            ));
        }
        runner.update(cx, |runner, cx| runner.decide(request, decision, cx))?;
        if let Decision::Plan { approve } = decision {
            let said = note.map(str::trim).filter(|note| !note.is_empty()).map(str::to_owned);
            self.plan_answered(&target, request, *approve, role.actor(), said, cx);
        }
        if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
            let from = match &role {
                Role::Bot { id, .. } => {
                    self.bots.iter().find(|bot| bot.id == *id).map_or_else(|| id.clone(), |bot| bot.name.clone())
                }
                _ => self.thread_name(caller),
            };
            let text = format!("From {from}, which decided your request {request}: {note}");
            let card = self.thread_card(caller, note.to_owned());
            self.deliver_thread_message(caller, &target, &runner, text, card, cx);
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

/// What a worker's row shows it waits on the operator for: a request that
/// reaches them, in a thread they take part in. Otherwise it's its bot's.
pub(super) fn worker_asks<'a>(
    request: Option<&'a PermissionRequest>,
    participants: Option<&ar_store::threads::Participants>,
) -> Option<&'a PermissionRequest> {
    request.filter(|_| participants.is_some_and(ar_store::threads::Participants::has_operator))
}

/// What `name` asks the operator in `request`, as its row's tooltip says it.
pub(super) fn asks_line(name: &str, request: &PermissionRequest) -> String {
    match &request.prompt {
        Some(ar_agents::Prompt::Questions { questions }) => {
            let first = questions.first().map_or(request.summary.trim(), |question| question.question.trim());
            match questions.len() {
                0 | 1 => format!("{name} asks: {first}"),
                n => format!("{name} asks: {first} (and {} more)", n - 1),
            }
        }
        Some(ar_agents::Prompt::Plan { .. }) => format!("{name} asks you to approve a plan"),
        None => match request.summary.trim() {
            "" => format!("{name} asks to use {}", request.tool),
            summary => format!("{name} asks to use {}: {summary}", request.tool),
        },
    }
}

#[cfg(test)]
mod tests {
    use ar_agents::{Choice, Prompt, Question, ToolKind};
    use ar_store::threads::{Participant, Participants};

    use super::*;

    fn request(prompt: Option<Prompt>, summary: &str) -> PermissionRequest {
        PermissionRequest {
            id: "r1".into(),
            tool_call_id: None,
            tool: "Bash".into(),
            kind: ToolKind::Run,
            summary: summary.into(),
            input: String::new(),
            always: None,
            prompt,
        }
    }

    fn question(text: &str) -> Question {
        let options = vec![Choice { label: "Yes".into(), description: String::new() }];
        Question { question: text.into(), header: String::new(), options, multiple: false }
    }

    #[test]
    fn a_bots_worker_asking_permission_doesnt_need_the_operator() {
        let permission = request(None, "cargo test");
        let mut worker = Participants::started_by(Participant::Bot("hubie".into()));
        assert_eq!(worker_asks(Some(&permission), Some(&worker)), None, "it's its bot's to decide");
        // Once the operator takes part in it, it asks them on its own row.
        worker.join(Participant::Operator);
        assert_eq!(worker_asks(Some(&permission), Some(&worker)), Some(&permission));
        assert_eq!(worker_asks(None, Some(&worker)), None);
    }

    #[test]
    fn what_a_bot_asks_the_operator_says_what_it_is() {
        let asks = request(Some(Prompt::Questions { questions: vec![question("Keep connectors?")] }), "");
        assert_eq!(asks_line("Hubie", &asks), "Hubie asks: Keep connectors?");
        let two = Prompt::Questions { questions: vec![question("Keep connectors?"), question("Which port?")] };
        assert_eq!(asks_line("Hubie", &request(Some(two), "")), "Hubie asks: Keep connectors? (and 1 more)");
        let plan = request(Some(Prompt::Plan { plan: "1. Do it".into() }), "");
        assert_eq!(asks_line("Hubie", &plan), "Hubie asks you to approve a plan");
        assert_eq!(asks_line("Hubie", &request(None, "cargo test")), "Hubie asks to use Bash: cargo test");
    }
}
