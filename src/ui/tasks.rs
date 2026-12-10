//! Tasks at work: changes to tasks and what follows on their threads, the
//! threads' states moving their tasks, and starting tasks in threads.
//!
//! The rules live in `ar_tasks::sync`; this carries them out on the
//! workspace's thread runners.

use std::path::{Path, PathBuf};

use gpui::{Context, Entity};

use super::workspace::WorkspaceView;
use crate::clock::{now, now_millis};
use crate::runner::{ThreadInit, ThreadRunner};
use crate::tasks::TaskError;
use crate::usage::clock_time;
use ar_agents::delivery::{BotNotice, MessageCard, NoticeKind, Origin, PauseNotice};
use ar_store::threads::new_thread_id;
use ar_tasks::sync::{self, Effect, Notice, ThreadEvent};
use ar_tasks::{Actor, Applied, FileStore, Op, ReviewId, Role, Status, TaskId, ThreadRef, participants::task_party};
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
    /// Moving an agent's task into development is refused here, before it
    /// changes anything, when its agent couldn't start on it.
    pub(crate) fn apply_task(&mut self, role: &Role, mut op: Op, cx: &mut Context<Self>) -> Result<Applied, TaskError> {
        let starts_watching =
            matches!(&op, Op::Create(new) if new.watch) || matches!(op, Op::SetWatch { watch: true, .. });
        if starts_watching
            && let Role::Agent { thread } = role
            && self.is_user_chat(thread, cx)
        {
            return Err(TaskError::Refused("Task watching is available in task threads and bots".into()));
        }
        if let Op::SetStatus { id, status: Status::InDevelopment, .. } = &op {
            self.check_start(*id, cx).map_err(TaskError::Refused)?;
        }
        let picked_up = if let Op::PickUp { thread, reported_model, .. } = &mut op {
            let runner = self.runners.get(&thread.id).cloned();
            *reported_model = runner.as_ref().and_then(|runner| runner.read(cx).reported_model());
            runner
        } else {
            None
        };
        let applied = self.tasks.apply(role, op)?;
        self.applied_task(&applied, cx);
        if let Some(runner) = picked_up
            && applied
                .entries
                .iter()
                .any(|(_, entry)| matches!(entry.change, ar_tasks::history::Change::Started { .. }))
        {
            runner.update(cx, |runner, cx| runner.begin_routing_turn(true, cx));
        }
        Ok(applied)
    }

    /// What follows a change to the tasks made here: the views, automations, and the threads.
    pub(crate) fn applied_task(&mut self, applied: &Applied, cx: &mut Context<Self>) {
        let effects = sync::effects(self.tasks.tasks(), applied);
        self.automation_events_from(applied, cx);
        self.tasks_followed(cx);
        self.run_effects(effects, cx);
    }

    /// The tasks changed, here or (heard through the live query) elsewhere: the views follow.
    pub(crate) fn tasks_followed(&mut self, cx: &mut Context<Self>) {
        if self.board.selected.is_some() && self.task_page_open().is_none() {
            self.clear_task_page();
        }
        self.follow_task_parties(cx);
        self.tasks_changed(cx);
        self.notify_task_requests(cx);
        cx.notify();
    }

    /// Moves the task of `runner`'s thread as `event` says.
    pub(crate) fn thread_event(&mut self, runner: &Entity<ThreadRunner>, event: &ThreadEvent, cx: &mut Context<Self>) {
        let thread = {
            let runner = runner.read(cx);
            ThreadRef { project: runner.cwd().to_path_buf(), id: runner.id().to_owned() }
        };
        self.thread_event_unread(&thread, event, cx);
        self.follow_thread(&thread, event, cx);
    }

    /// Moves the task of `thread` as `event` says.
    pub(crate) fn follow_thread(&mut self, thread: &ThreadRef, event: &ThreadEvent, cx: &mut Context<Self>) {
        // The agent answering the operator's comment on its task in review leaves it there.
        let answering = match event {
            ThreadEvent::Running => self.answering_comments.remove(&thread.id),
            // Unless the comment goes next.
            ThreadEvent::TurnEnded { more_waiting: false, .. } | ThreadEvent::Failed { .. } => {
                self.answering_comments.remove(&thread.id);
                false
            }
            _ => false,
        };
        let event = if answering { &ThreadEvent::Corresponding } else { event };
        let replied_to = self.fire_watches(thread, event, cx);
        let mut effects = sync::thread_notices(self.tasks.tasks(), thread, event, |recipient| {
            self.worker_completed(thread, cx)
                || match recipient {
                    Actor::Bot { id } => self.bots.iter().any(|bot| {
                        bot.id == *id
                            && (replied_to.contains(&bot.thread) || self.last_bot_stop(thread, &bot.thread, cx))
                    }),
                    _ => false,
                }
        });
        for op in sync::on_thread(self.tasks.tasks(), thread, event) {
            match self.tasks.apply(&Role::App, op) {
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
        if matches!(event, ThreadEvent::Paused { .. }) {
            self.hand_over_at_limit(thread, cx);
        }
        // The operator marked it done: they needn't hear it.
        if matches!(event, ThreadEvent::MarkedDone) {
            effects.retain(|effect| !matches!(effect, Effect::NotifyOperator { .. }));
        }
        self.tasks_changed(cx);
        self.run_effects(effects, cx);
        cx.notify();
    }

    fn follow_task_parties(&mut self, cx: &mut Context<Self>) {
        let runners: Vec<_> = self.runners.values().cloned().collect();
        for runner in runners {
            self.follow_task_party(&runner, cx);
        }
    }

    pub(super) fn follow_task_party(&mut self, runner: &Entity<ThreadRunner>, cx: &mut Context<Self>) {
        let thread = {
            let runner = runner.read(cx);
            ThreadRef { project: runner.cwd().into(), id: runner.id().into() }
        };
        let party = self.tasks.tasks().executed_by(&thread).map(|task| task_party(&task.assignee));
        for request in runner.update(cx, |runner, cx| runner.set_task_party(party, cx)) {
            self.tell_request(runner, &thread, &request, cx);
        }
    }

    fn run_effects(&mut self, effects: Vec<Effect>, cx: &mut Context<Self>) {
        for effect in effects {
            match effect {
                Effect::StopTurn(thread) => {
                    if let Some(runner) = self.runners.get(&thread.id).cloned() {
                        runner.update(cx, ThreadRunner::stop);
                    } else if let Some(mut meta) = self.workspace.thread(&thread.project, &thread.id).cloned()
                        && meta.resume_on_start
                    {
                        meta.resume_on_start = false;
                        self.apply_thread(&ar_store::thread_data::ThreadAction::Save {
                            project: thread.project.clone(),
                            meta: meta.clone(),
                        });
                        self.workspace.save_thread(&thread.project, meta);
                    }
                }
                Effect::MarkThreadDone(thread) => match self.runners.get(&thread.id).cloned() {
                    Some(runner) => runner.update(cx, ThreadRunner::mark_done),
                    None => self.mark_meta_done(&thread.project, &thread.id),
                },
                // Agents open the task's files by their paths.
                Effect::Deliver { task, thread, text } => {
                    let text = ar_tasks::files::absolute(&text, &FileStore::app().task_dir(task));
                    self.deliver(&thread, task, text, cx);
                }
                // Known before the message goes, so the turn it starts is taken as an answer.
                Effect::AnswerComment { task, thread, text } => {
                    let text = ar_tasks::files::absolute(&text, &FileStore::app().task_dir(task));
                    self.answering_comments.insert(thread.id.clone());
                    self.deliver(&thread, task, text, cx);
                }
                Effect::Notify { task, to: Actor::Agent { thread }, text } => {
                    if !self.is_user_chat(&thread, cx) {
                        let text = ar_tasks::files::absolute(&text, &FileStore::app().task_dir(task));
                        self.deliver(&thread, task, text, cx);
                    }
                }
                Effect::Notify { task, to: Actor::Bot { id }, text }
                | Effect::Stalled { task, to: Actor::Bot { id }, text, .. } => {
                    let card = self.task_card(task, text.clone());
                    self.queue_bot_notice(
                        &id,
                        BotNotice {
                            group: task.to_string(),
                            origin: Origin::Task,
                            card,
                            kind: NoticeKind::Message(text),
                        },
                        cx,
                    );
                }
                Effect::BotComment { task, id, text } => {
                    let text = ar_tasks::files::absolute(&text, &FileStore::app().task_dir(task));
                    let card = self.task_card(task, text);
                    self.queue_bot_notice(
                        &id,
                        BotNotice { group: task.to_string(), origin: Origin::Task, card, kind: NoticeKind::Comment },
                        cx,
                    );
                }
                Effect::BotStatus { task, id, from, to } => {
                    let group = task.to_string();
                    // Routine status changes only update a batch that already had news for this ticket.
                    if !matches!(to, Status::Blocked | Status::InReview | Status::Done | Status::Cancelled)
                        && !self
                            .bots
                            .iter()
                            .find(|bot| bot.id == id)
                            .and_then(|bot| self.runners.get(&bot.thread))
                            .is_some_and(|runner| runner.read(cx).has_bot_status(&group))
                    {
                        continue;
                    }
                    let card = self.task_card(task, String::new());
                    let outcome = matches!(to, Status::InReview | Status::Done)
                        .then(|| self.tasks.tasks().get(task).and_then(|task| task.outcome.clone()))
                        .flatten()
                        .map(|text| ar_tasks::files::absolute(&text, &FileStore::app().task_dir(task)));
                    let path = vec![from.label().to_lowercase(), to.label().to_lowercase()];
                    self.queue_bot_notice(
                        &id,
                        BotNotice { group, origin: Origin::Task, card, kind: NoticeKind::Status { path, outcome } },
                        cx,
                    );
                }
                Effect::Notify { to, text, .. } => tracing::info!("For {to:?}: {text}"),
                Effect::ReviewDeliver { .. } | Effect::ReviewRound { .. } | Effect::ReviewBatch { .. } => {}
                Effect::ReviewNotify { review, to: Actor::Agent { thread }, text } => {
                    if !self.is_user_chat(&thread, cx) {
                        self.deliver_review(&thread, review, text, cx);
                    }
                }
                Effect::ReviewNotify { review, to: Actor::Bot { id }, text } => {
                    let card = self.review_card(review, text.clone());
                    let group = self
                        .tasks
                        .tasks()
                        .review(review)
                        .and_then(ar_tasks::CodeReview::ticket)
                        .map_or_else(|| review.to_string(), |task| task.to_string());
                    self.queue_bot_notice(
                        &id,
                        BotNotice { group, origin: Origin::Task, card, kind: NoticeKind::Message(text) },
                        cx,
                    );
                }
                Effect::NotifyPause { task, thread, to, since } => {
                    let runner = match to {
                        Actor::Bot { id } => {
                            self.bots.iter().find(|bot| bot.id == id).cloned().map(|bot| self.bot_runner(&bot, cx))
                        }
                        Actor::Agent { thread } if !self.is_user_chat(&thread, cx) => {
                            self.load_runner(&thread.project, &thread.id, cx)
                        }
                        _ => None,
                    };
                    if let Some(runner) = runner {
                        let card = self.task_card(task, String::new());
                        let label = self
                            .tasks
                            .tasks()
                            .get(task)
                            .map_or_else(|| task.to_string(), |task| format!("{} ({})", task.id, task.title));
                        let notice = PauseNotice { origin: Origin::Task, thread: thread.id, since, label, card };
                        runner.update(cx, |runner, cx| runner.queue_pause_notice(task.to_string(), notice, cx));
                    }
                }
                // An agent's reply in a review's thread, or someone else's comment on its
                // conversation, reaches the operator as other review activity does: a
                // notification that opens the review.
                Effect::ReviewNotify { review, to: Actor::Operator, text } => self.notify_review(review, text, cx),
                Effect::ReviewNotify { to, text, .. } => tracing::info!("For {to:?}: {text}"),
                Effect::Stalled { thread, .. } => self.notify_stalled(&thread, cx),
                // A task the operator watches moved, or someone commented on it: a
                // notification, unless it waits on them now and so had its own.
                Effect::NotifyOperator { task, notice: Notice::Status(status) } => {
                    if !self.operator_requests.contains(&task) {
                        self.notify_task(task, status.label(), cx);
                    }
                }
                Effect::NotifyOperator { task, notice: Notice::Comment } => self.notify_task(task, "New comment", cx),
                // The move into development was checked: its agent starts on it.
                Effect::Start(id) => {
                    if let Err(err) = self.start_task(&Role::App, id, &StartTask::default(), cx) {
                        tracing::warn!("Couldn't start {id}: {err}");
                    }
                }
            }
        }
    }

    pub(super) fn is_user_chat(&self, thread: &ThreadRef, cx: &gpui::App) -> bool {
        let participants = self
            .runners
            .get(&thread.id)
            .map(|runner| runner.read(cx).participants())
            .or_else(|| self.workspace.thread(&thread.project, &thread.id).map(|meta| &meta.participants));
        participants.is_some_and(|participants| self.user_chats().contains(&thread.id, participants))
    }

    pub(super) fn queue_bot_notice(&mut self, id: &str, notice: BotNotice, cx: &mut Context<Self>) {
        if let Some(bot) = self.bots.iter().find(|bot| bot.id == id).cloned() {
            let runner = self.bot_runner(&bot, cx);
            runner.update(cx, |runner, cx| runner.queue_bot_notice(notice, cx));
        }
    }

    /// Sends `text` to the agent of `thread`, as soon as it can take it.
    pub(super) fn deliver(&mut self, thread: &ThreadRef, task: TaskId, text: String, cx: &mut Context<Self>) {
        if let Some(runner) = self.load_runner(&thread.project, &thread.id, cx) {
            let card = self.task_card(task, text.clone());
            runner.update(cx, |runner, cx| runner.deliver_cards(text, Origin::Task, vec![card], cx));
        } else {
            tracing::warn!("Couldn't reach thread {}: it isn't there", thread.id);
        }
    }

    pub(super) fn receive_review_feedback(
        &mut self,
        incoming: &[ar_tasks::review_delivery::Incoming],
        cx: &mut Context<Self>,
    ) {
        for delivery in incoming {
            let feedback = &delivery.feedback;
            let thread = &feedback.thread;
            let runner = self.load_runner(&thread.project, &thread.id, cx).or_else(|| {
                if feedback.kind != ar_tasks::review_delivery::Kind::Round {
                    return None;
                }
                let review = self.tasks.tasks().review(feedback.review)?;
                // A previous attempt may already have created its replacement.
                let requester = review.requester.clone();
                requester
                    .and_then(|to| self.load_runner(&to.project, &to.id, cx))
                    .or_else(|| self.merging_thread(feedback.review, cx))
            });
            let result = if let Some(runner) = runner {
                let card = self.review_card(feedback.review, feedback.text.clone());
                runner.update(cx, |runner, cx| runner.accept_review_feedback(delivery, card, cx))
            } else {
                tracing::warn!(thread = thread.id, review = %feedback.review, "Review author has no thread to receive feedback");
                let action = ar_tasks::review_delivery::Take { id: &delivery.id, queue: None };
                crate::data::database().apply(&ar_data::Actor::App, &action).map(|_| ())
            };
            if let Err(err) = result
                && !matches!(err, ar_data::Error::Refused(ar_data::Refused::NotFound(_)))
            {
                tracing::warn!(thread = thread.id, delivery = delivery.id, "Couldn't queue review feedback: {err}");
            }
        }
    }

    /// Sends `text` about review `review` to the agent of `thread`, as soon
    /// as it can take it; to a new thread that merges its work, when that's
    /// what it waits for and `thread` is gone.
    pub(super) fn deliver_review(
        &mut self,
        thread: &ThreadRef,
        review: ReviewId,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let runner = self.load_runner(&thread.project, &thread.id, cx).or_else(|| self.merging_thread(review, cx));
        if let Some(runner) = runner {
            let card = self.review_card(review, text.clone());
            runner.update(cx, |runner, cx| runner.deliver_cards(text, Origin::Task, vec![card], cx));
        } else {
            tracing::warn!("Couldn't reach thread {}: it isn't there", thread.id);
        }
    }

    /// A new thread to merge the work of review `id`, when it waits to be
    /// merged and the thread that asked for it is gone: its ticket's agent
    /// (or else the first there is), in the review's project. It's the
    /// review's requester from then on.
    fn merging_thread(&mut self, id: ReviewId, cx: &mut Context<Self>) -> Option<Entity<ThreadRunner>> {
        let tasks = self.tasks.tasks();
        let review = tasks.review(id)?;
        if !review.request.awaits_merge() {
            return None;
        }
        let project = review.project.clone().filter(|project| self.workspace.projects().contains(project))?;
        let ticket = review.ticket().and_then(|ticket| tasks.get(ticket));
        let spec = ticket
            .and_then(|ticket| ticket.agent.clone())
            .filter(|spec| self.agents.iter().any(|agent| agent.kind == spec.kind));
        let ar_tasks::AgentSpec { kind, model, effort } = match spec {
            Some(spec) => spec,
            None => ar_tasks::AgentSpec { kind: self.agents.first()?.kind, model: None, effort: None },
        };
        let thread = ThreadRef { project: project.clone(), id: new_thread_id(now_millis()) };
        let runner = self.add_runner(&project, ThreadInit::new(thread.id.clone()), cx);
        // In the project's folder, where the base branch is checked out.
        runner.update(cx, |runner, _| {
            runner.choose(kind, model, effort);
            runner.in_worktree = false;
        });
        if let Err(err) = self.apply_task(&Role::App, Op::ReviewRequester { id, thread }, cx) {
            tracing::warn!("Couldn't give review {id} its merging thread: {err}");
        }
        Some(runner)
    }

    /// The card a message about review `id` shows as in its thread.
    pub(super) fn review_card(&self, id: ReviewId, text: String) -> MessageCard {
        let review = self.tasks.tasks().review(id);
        let title = review.map_or_else(|| format!("Review {id}"), |review| format!("Review {id} · {}", review.title));
        MessageCard { title, text, source: None }
    }

    pub(super) fn task_card(&self, id: TaskId, text: String) -> MessageCard {
        let task = self.tasks.tasks().get_including_deleted(id);
        let title = task.map_or_else(|| id.to_string(), |task| format!("{} · {}", task.id, task.title));
        let source =
            task.and_then(|task| task.threads.executing.as_ref()).and_then(|thread| self.message_source(thread));
        MessageCard { title, text, source }
    }

    /// Checks that a task's agent is enabled and its project is open before
    /// moving it into development.
    fn check_start(&self, id: TaskId, cx: &gpui::App) -> Result<(), String> {
        let Some(task) = self.tasks.tasks().get(id) else { return Ok(()) };
        if task.status == Status::InDevelopment {
            return Ok(());
        }
        // The agent the app picks for it, or the one it was given (or its thread has).
        let kind = if task.any_agent && task.threads.executing.is_none() {
            ar_tasks::routing::pick(&self.vendors(cx), now())
                .ok_or("None of your agents can take it: turn one on and sign in")?
                .agent
        } else {
            match &task.agent {
                Some(spec) => spec.kind,
                None => return Ok(()),
            }
        };
        if !self.agents.iter().any(|agent| agent.kind == kind) {
            return Err(format!("{} isn't one of your agents", kind.name()));
        }
        let executing = task.threads.executing.is_some();
        match &task.project {
            Some(project) if !executing && !self.workspace.projects().contains(project) => {
                return Err(format!("Add {} as a repo first", project.display()));
            }
            None if !executing => return Err(format!("{id} has no repo to work in")),
            _ => {}
        }
        Ok(())
    }

    /// The agents a task that names none can start with: those on and not
    /// signed out or too old, with their usage and cooldown as the app's
    /// usage book has them.
    pub(crate) fn vendors(&self, cx: &gpui::App) -> Vec<ar_tasks::routing::Vendor> {
        crate::usage::vendors(self.agents.iter().map(|agent| agent.kind), self.catalog.read(cx), cx)
    }

    /// Gives task `id`, when it names no agent and has no thread yet, the
    /// agent with the most usage left (`ar_tasks::routing`), saying why on
    /// the ticket. When every agent is out it goes to the one that frees up
    /// first and says so in a comment; the pick is returned then, for its
    /// thread to wait in the usage pause until that agent frees up.
    fn route_task(&mut self, id: TaskId, cx: &mut Context<Self>) -> Result<Option<ar_tasks::routing::Pick>, String> {
        let Some(task) = self.tasks.tasks().get(id) else { return Ok(None) };
        let at = now();
        let pick = ar_tasks::routing::pick(&self.vendors(cx), at);
        if task.any_agent && task.threads.executing.is_none() && pick.is_none() {
            return Err(format!("None of your agents can take {id}: turn one on and sign in"));
        }
        let why = |pick: &ar_tasks::routing::Pick| pick.why.text(pick.agent, |time| clock_time(time, at));
        let Some(op) = ar_tasks::routing::route_op(task, pick.as_ref(), why) else { return Ok(None) };
        if let Op::Route { agent, why: Some(why), .. } = &op {
            tracing::info!("Routing {id} to {}: {why}", agent.kind.name());
        }
        self.apply_task(&Role::App, op, cx).map_err(|err| err.to_string())?;
        let waits = pick.filter(ar_tasks::routing::Pick::waits);
        if let Some(pick) = &waits
            && let Err(err) = self.apply_task(&Role::App, Op::Comment { id, text: format!("{}.", why(pick)) }, cx)
        {
            tracing::warn!("Couldn't say on {id} that it waits for a limit: {err}");
        }
        Ok(waits)
    }

    /// Routes the ticket of `runner`'s thread again as its wait for an agent
    /// ends ([`crate::runner::RoutedWaitOver`]), before its session starts:
    /// the agent picked when every agent was out may not be the best one now.
    /// The thread takes the agent picked, and the ticket says why. A ticket
    /// that names its agent now, or a thread that can't change agents, isn't
    /// routed: its work waits on for that agent while it's at its limit.
    pub(super) fn route_again(&mut self, runner: &Entity<ThreadRunner>, cx: &mut Context<Self>) {
        let thread = {
            let runner = runner.read(cx);
            ThreadRef { project: runner.cwd().into(), id: runner.id().into() }
        };
        let Some(task) = self.tasks.tasks().executed_by(&thread).filter(|task| task.is_open()).cloned() else {
            return;
        };
        let at = now();
        let pick = ar_tasks::routing::pick(&self.vendors(cx), at).filter(|pick| !pick.waits());
        let Some(pick) = pick.filter(|_| task.any_agent) else {
            // Pinned while it waited: the thread takes the agent named, while it can.
            if let Some(spec) = task.agent.as_ref().filter(|_| !task.any_agent) {
                let model = crate::agents::ticket_model(spec, task.strongest);
                runner.update(cx, |runner, _| {
                    if runner.choose(spec.kind, model, spec.effort.clone()) {
                        runner.in_worktree &= supports_worktrees(spec.kind);
                    }
                });
            }
            runner.update(cx, ThreadRunner::wait_for_own_agent);
            return;
        };
        let from = runner.read(cx).agent_kind();
        let agent = ar_tasks::AgentSpec { kind: pick.agent, model: None, effort: None };
        if from != Some(pick.agent) {
            let model = crate::agents::ticket_model(&agent, task.strongest);
            // A thread whose session started keeps its agent.
            let chosen = runner.update(cx, |runner, _| {
                let chosen = runner.choose(pick.agent, model, None);
                if chosen {
                    runner.in_worktree &= supports_worktrees(pick.agent);
                }
                chosen
            });
            if !chosen {
                runner.update(cx, ThreadRunner::wait_for_own_agent);
                return;
            }
        }
        let why = pick.why.text(pick.agent, |time| clock_time(time, at));
        let route = Op::Route { id: task.id, agent, why: Some(why.clone()) };
        if let Err(err) = self.apply_task(&Role::App, route, cx) {
            tracing::warn!("Couldn't route {} again: {err}", task.id);
            return;
        }
        tracing::info!("Routing {} again, to {}: {why}", task.id, pick.agent.name());
        if from != Some(pick.agent) {
            let text = format!("Starting on {} instead: {why}.", pick.agent.name());
            if let Err(err) = self.apply_task(&Role::App, Op::Comment { id: task.id, text }, cx) {
                tracing::warn!("Couldn't say on {} that it starts on another agent: {err}", task.id);
            }
        }
    }

    /// Moves the thread of a ticket naming no agent to another agent with
    /// room, when its agent's usage limit paused it (`ar_tasks::routing::handover`):
    /// with a handoff, keeping its folder, putting the limited agent in
    /// cooldown until its reset and saying so on the ticket. A ticket naming
    /// its agent, or a thread moved once already, waits for the limit instead.
    /// Paid extra usage is never turned on.
    pub(super) fn hand_over_at_limit(&mut self, thread: &ThreadRef, cx: &mut Context<Self>) {
        let Some(task) = self.tasks.tasks().executed_by(thread).filter(|task| task.is_open()).cloned() else {
            return;
        };
        let Some(runner) = self.runners.get(&thread.id).cloned() else { return };
        let Some(from) = runner.read(cx).agent_kind() else { return };
        let at = now();
        let mut vendors = self.vendors(cx);
        if !vendors.iter().any(|vendor| vendor.agent == from) {
            vendors.push(ar_tasks::routing::Vendor { agent: from, usage: None, cooldown_until: None });
        }
        // The pause says the agent is limited, even before its usage book does.
        if let Some(vendor) = vendors.iter_mut().find(|vendor| vendor.agent == from) {
            let usage = vendor.usage.get_or_insert_with(|| ar_agents::usage::UsageStatus::new(from));
            if let Some(update) = runner.read(cx).limit_usage() {
                usage.apply(update.clone(), at);
            }
            if !usage.is_limited(at) {
                let until = runner.read(cx).pause().and_then(|pause| pause.until);
                usage.limited = Some(ar_agents::usage::Limited { until, reason: None });
            }
        }
        let Some((to, out)) = ar_tasks::routing::handover(&task, from, &vendors, at) else {
            tracing::info!("Task {} waits for {}'s limit", task.id, from.name());
            return;
        };
        let reason = out.text(from, |time| clock_time(time, at));
        let continue_with =
            crate::runner::ContinueWith { agent: to, model: None, effort: None, reason: Some(reason.clone()) };
        match self.continue_thread_at_limit(thread, &continue_with, cx) {
            Ok(mark) => {
                tracing::info!(thread = %thread.id, "Moved task {} to {}: {reason}", task.id, mark.with);
                if let (Some(book), Some(until)) =
                    (crate::usage::UsageBook::global(cx), ar_tasks::routing::cooldown_until(&out))
                {
                    book.update(cx, |book, cx| book.cool_down(from, until, cx));
                }
                let text = format!("Moved to {}: {reason}.", to.name());
                if let Err(err) = self.apply_task(&Role::App, Op::Comment { id: task.id, text }, cx) {
                    tracing::warn!("Couldn't say on {} that it moved: {err}", task.id);
                }
            }
            Err(err) => {
                // Not moved: it waits for its agent's limit, and the ticket says why.
                tracing::warn!("Couldn't move task {} to {} at its limit: {err}", task.id, to.name());
                let text = format!(
                    "Couldn't move to {}, so it waits for {}'s limit: {}.",
                    to.name(),
                    from.name(),
                    err.trim_end_matches('.')
                );
                if let Err(err) = self.apply_task(&Role::App, Op::Comment { id: task.id, text }, cx) {
                    tracing::warn!("Couldn't say on {} that it didn't move: {err}", task.id);
                }
            }
        }
    }

    /// Starts task `id`'s agent on it: in a new thread, or in the one given or
    /// already working on it, with the task as its message, as `role`.
    /// Returns the thread.
    pub(crate) fn start_task(
        &mut self,
        role: &Role,
        id: TaskId,
        start: &StartTask,
        cx: &mut Context<Self>,
    ) -> Result<ThreadRef, String> {
        let waits = self.route_task(id, cx)?;
        let task = self.tasks.tasks().get(id).ok_or_else(|| format!("There's no task {id}"))?.clone();
        let spec = task.agent.clone().ok_or_else(|| format!("Assign {id} to an agent first"))?;
        // The agent's own setup for a ticket's work, unless the ticket names a model.
        let model = crate::agents::ticket_model(&spec, task.strongest);
        let ar_tasks::AgentSpec { kind, effort, .. } = spec;
        if !self.agents.iter().any(|agent| agent.kind == kind) {
            return Err(format!("{} isn't one of your agents", kind.name()));
        }
        let files = FileStore::app();
        let message =
            sync::task_message(self.tasks.tasks(), id, &files).ok_or_else(|| format!("There's no task {id}"))?;
        // Its images go along as images, for the agents that take them.
        let images: Vec<PathBuf> =
            task.files.iter().filter(|file| file.is_image()).map(|file| files.path(id, file)).collect();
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
            let project = task.project.clone().ok_or_else(|| format!("{id} has no repo to work in"))?;
            if !self.workspace.projects().contains(&project) {
                return Err(format!("Add {} as a repo first", project.display()));
            }
            ThreadRef { project, id: new_thread_id(now_millis()) }
        };
        let is_new =
            !self.runners.contains_key(&thread.id) && self.workspace.thread(&thread.project, &thread.id).is_none();
        let existing = if is_new {
            None
        } else {
            Some(
                self.load_runner(&thread.project, &thread.id, cx)
                    .ok_or_else(|| format!("Thread {} isn't there", thread.id))?,
            )
        };
        let thread_agent = existing.as_ref().and_then(|runner| runner.read(cx).routing_agent(cx));
        // The tasks check the start before any new thread is made for it.
        let applied = self
            .tasks
            .apply_with_thread_agent(role, Op::Start { id, thread: thread.clone() }, thread_agent)
            .map_err(|err| err.to_string())?;
        self.applied_task(&applied, cx);
        if let Some(left) = left
            && let Some(runner) = self.load_runner(&left.project, &left.id, cx)
        {
            // The thread it leaves stops waiting for its agent's limit; what it held stays for the user.
            runner.update(cx, ThreadRunner::cancel_pause);
        }
        let runner = if let Some(runner) = existing {
            runner
        } else {
            let runner = self.add_runner(&thread.project, ThreadInit::new(thread.id.clone()), cx);
            let worktree = start.worktree.unwrap_or_else(|| supports_worktrees(kind));
            runner.update(cx, |runner, _| {
                runner.choose(kind, model, effort);
                runner.in_worktree = worktree;
                // A ticket's first session plans first, where its agent can.
                runner.plan_first = true;
            });
            runner
        };
        self.follow_task_party(&runner, cx);
        runner.update(cx, |runner, cx| {
            // Every agent is out: the work waits in the usage pause until the one picked frees up.
            if let Some(pick) = &waits {
                runner.wait_for_vendor(pick.waits_until(), cx);
            }
            runner.deliver_images(message, images, Origin::Task, cx);
        });
        Ok(thread)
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
        // A bot's thread acts as the bot, and any other acts as its agent.
        let role = self.caller_role(&caller);
        // Other threads, reached directly.
        if tool.starts_with("thread_") {
            return self.thread_tool(&caller, tool, arguments, cx);
        }
        let folder = runner.read(cx).folder().read(cx).path().to_path_buf();
        // Processes it starts are the app's to run.
        if tool.starts_with("process_") {
            return Self::process_tool(thread, &folder, &role, tool, arguments, cx);
        }
        // A bot's automations have tools of their own.
        if tool.starts_with("automation_") {
            let bot = self.bot_of_thread(thread).cloned().ok_or("Only bots have automations")?;
            return self.automation_tool(&bot, tool, arguments, cx);
        }
        let call = task_tools::parse(tool, arguments).map_err(|err| format!("{err:#}"))?;
        // Moved into development: the thread working on it goes on, if a usage limit paused it and is gone.
        let develop = match &call {
            Call::Change { id, changes }
                if changes.iter().any(|change| {
                    matches!(change, task_tools::Change::Status { status: Status::InDevelopment, .. })
                }) =>
            {
                id.or_else(|| self.tasks.tasks().executed_by(&caller).map(|task| task.id))
            }
            _ => None,
        };
        let call = match task_tools::carry_out(&mut Base { view: self, cx }, &role, &caller, &folder, call) {
            Ok(Ok(answer)) => return Ok(self.go_on_with_task(develop, answer, cx)),
            Ok(Err(err)) => return Err(err),
            Err(call) => *call,
        };
        match call {
            Call::Review { new, target } => self.request_review(&role, &caller, *new, target.as_deref(), cx),
            Call::ReviewMerged { review, commit } => self.report_merge(&role, &caller, review, &commit, cx),
            Call::WorkMerged { id, commit } => self.report_work_merge(&role, &caller, id, &commit, cx),
            Call::Pause { id, reason, until } => self.pause_task(&caller, id, reason, until, cx),
            Call::Resume { id } => self.resume_task(&caller, id, cx),
            _ => Err("The app couldn't carry out this call".into()),
        }
    }

    /// The thread working on task `id` (the caller's own when `None`), loaded.
    fn task_worker(
        &mut self,
        caller: &ThreadRef,
        id: Option<TaskId>,
        cx: &mut Context<Self>,
    ) -> Result<(TaskId, ThreadRef, Entity<ThreadRunner>), String> {
        let tasks = self.tasks.tasks();
        let task = match id {
            Some(id) => tasks.get(id).ok_or(format!("There's no task {id}"))?,
            None => tasks.executed_by(caller).ok_or("This conversation works on no task: give the task's id")?,
        };
        let id = task.id;
        let thread = task.threads.executing.clone().ok_or(format!(
            "No thread works on task {id}: there's no work to pause or resume. To keep it from starting, leave it \
             in todo or backlog."
        ))?;
        let runner = self
            .load_runner(&thread.project, &thread.id, cx)
            .ok_or(format!("Task {id}'s thread {} isn't there", thread.id))?;
        Ok((id, thread, runner))
    }

    /// Pauses the work on task `id` for the agent of `caller`: its thread
    /// stops, and holds until it's resumed or `until` comes.
    fn pause_task(
        &mut self,
        caller: &ThreadRef,
        id: Option<TaskId>,
        reason: Option<String>,
        until: Option<i64>,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let (id, thread, runner) = self.task_worker(caller, id, cx)?;
        if thread == *caller {
            return Err("That's your own task: end your turn instead of pausing it".into());
        }
        let by = ar_store::threads::PausedBy { name: self.caller_name(caller), reason };
        runner.update(cx, |runner, cx| runner.pause_for(by, until, cx));
        tracing::info!(task = %id, thread = %thread.id, by = %caller.id, ?until, "Paused a task's work");
        let at = now();
        let until = until.map_or_else(
            || "until task_resume (or the user's Resume)".to_owned(),
            |until| {
                format!(
                    "until {} local time (in {}), or task_resume",
                    clock_time(until, at),
                    crate::usage::span(until - at)
                )
            },
        );
        Ok(format!(
            "Paused task {id}: its thread {} was stopped and waits {until}. What's sent to it waits too. Its \
             folder, commits and conversation stay.",
            thread.id
        ))
    }

    /// Resumes the paused work on task `id` for the agent of `caller`.
    fn resume_task(
        &mut self,
        caller: &ThreadRef,
        id: Option<TaskId>,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let (id, thread, runner) = self.task_worker(caller, id, cx)?;
        if !runner.update(cx, ThreadRunner::resume_pause) {
            return Ok(format!("Task {id}'s work isn't paused."));
        }
        tracing::info!(task = %id, thread = %thread.id, by = %caller.id, "Resumed a task's work");
        // Under the pause, it was waiting for an agent with room: it waits for one again.
        let at = now();
        let waiting = runner.read(cx).pause().filter(|pause| pause.routed).map(|pause| {
            let first = ar_tasks::routing::pick(&self.vendors(cx), at).map(|pick| pick.agent);
            (first, pause.until)
        });
        Ok(resumed_answer(id, &thread.id, waiting, at))
    }

    /// Has the thread working on task `id`, moved into development, go on
    /// past a usage limit's pause if the limit is gone; `answer`, the tool's,
    /// says what came of it.
    fn go_on_with_task(&mut self, id: Option<TaskId>, answer: String, cx: &mut Context<Self>) -> String {
        let Some(thread) = id.and_then(|id| self.tasks.tasks().get(id)).and_then(|task| task.threads.executing.clone())
        else {
            return answer;
        };
        let Some(runner) = self.load_runner(&thread.project, &thread.id, cx) else { return answer };
        match runner.update(cx, ThreadRunner::go_on_if_free).answer(now()) {
            Some(pause) => format!("{answer}\n\nIts thread {}: {pause}", thread.id),
            None => answer,
        }
    }

    /// Marks thread `id` of `project`, which isn't running, done in its saved record.
    pub(crate) fn mark_meta_done(&mut self, project: &Path, id: &str) {
        let Some(mut meta) = self.workspace.thread(project, id).cloned() else { return };
        if self.bot_of_thread(id).is_some() || meta.state == ar_store::threads::ThreadState::Done {
            return;
        }
        meta.state = ar_store::threads::ThreadState::Done;
        meta.resume_on_start = false;
        let finished = now();
        meta.updated = finished;
        meta.finished_at = Some(finished);
        self.apply_thread(&ar_store::thread_data::ThreadAction::MarkDone { id: id.to_owned(), at: finished });
        self.workspace.save_thread(project, meta);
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
            agent: Some(ar_tasks::AgentSpec { kind: agent.kind, model: None, effort: None }),
            ready: true,
            ..ar_tasks::NewTask::default()
        };
        let created = self.apply_task(&Role::Operator, Op::Create(new), cx).ok().and_then(|applied| applied.created);
        let Some(id) = created else { return };
        let worktree = Some(std::env::var("AR_TEST_WORKTREE").is_ok_and(|value| value == "1"));
        match self.start_task(&Role::Operator, id, &StartTask { thread: None, worktree }, cx) {
            Ok(thread) => {
                self.add_chat(&thread.id, window, cx);
                self.open.insert(project, thread.id);
            }
            Err(err) => tracing::warn!("The test task didn't start: {err}"),
        }
    }
}

/// The workspace's tasks, as the task tools change them: each change followed
/// on the threads as any other.
struct Base<'a, 'b> {
    view: &'a mut WorkspaceView,
    cx: &'a mut Context<'b, WorkspaceView>,
}

impl task_tools::TaskBase for Base<'_, '_> {
    fn tasks(&self) -> &ar_tasks::Tasks {
        self.view.tasks.tasks()
    }

    fn apply(&mut self, role: &Role, op: Op) -> Result<Applied, String> {
        self.view.apply_task(role, op, self.cx).map_err(|err| err.to_string())
    }

    fn history(&self, id: TaskId) -> Vec<ar_tasks::history::Entry> {
        self.view.tasks.history(id)
    }

    fn files(&self) -> FileStore {
        FileStore::app()
    }

    fn mentionable(&self) -> Vec<ar_tasks::mentions::Mentionable> {
        self.view.mentionable()
    }
}

/// Whether `kind`'s agent can start a session in a worktree of its own.
fn supports_worktrees(kind: ar_agents::AgentKind) -> bool {
    crate::agents::adapter(kind).is_some_and(ar_agents::Adapter::worktrees)
}

/// What `task_resume` answers once task `id`'s work in thread `thread` is
/// resumed: it carries on, unless it went back to `waiting` for an agent
/// with room (the one routing expects first, and when, if known).
fn resumed_answer(
    id: TaskId,
    thread: &str,
    waiting: Option<(Option<ar_agents::AgentKind>, Option<i64>)>,
    now: i64,
) -> String {
    let Some((agent, until)) = waiting else {
        return format!("Resumed task {id}: its thread {thread} carries on where it left off.");
    };
    let first = match (agent, until.filter(|until| *until > now)) {
        (Some(agent), Some(until)) => format!(
            " ({} until {} local time, in {})",
            agent.name(),
            clock_time(until, now),
            crate::usage::span(until - now)
        ),
        (Some(agent), None) => format!(" ({} first)", agent.name()),
        (None, _) => String::new(),
    };
    format!(
        "Resumed task {id}: its thread {thread} is waiting for an agent with room{first}, as before the pause. Its work \
         starts as soon as one takes work, routed again then."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resuming_work_that_waited_for_an_agent_says_it_waits_again() {
        let (id, now) = (TaskId(7), 1_700_000_000);
        let carries_on = resumed_answer(id, "th1", None, now);
        assert_eq!(carries_on, format!("Resumed task {id}: its thread th1 carries on where it left off."));

        let until = now + 90 * 60;
        let waits = resumed_answer(id, "th1", Some((Some(ar_agents::AgentKind::Claude), Some(until))), now);
        let at = clock_time(until, now);
        assert!(
            waits.starts_with(&format!(
                "Resumed task {id}: its thread th1 is waiting for an agent with room (Claude Code until {at} local \
                 time, in 1h 30m)"
            )),
            "{waits}"
        );
        assert!(!waits.contains("carries on"), "{waits}");
        let unknown = resumed_answer(id, "th1", Some((None, None)), now);
        assert!(unknown.contains("waiting for an agent with room, as before the pause"), "{unknown}");
    }
}
