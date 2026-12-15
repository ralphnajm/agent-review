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
use ar_agents::AgentKind;
use ar_agents::delivery::{BotNotice, LimitOffer, MessageCard, NoticeKind, Origin, PauseNotice};
use ar_store::threads::new_thread_id;
use ar_tasks::sync::{self, Effect, Notice, ThreadEvent};
use ar_tasks::{Actor, Applied, FileStore, Op, ReviewId, Role, Status, TaskId, ThreadRef, participants::task_party};
use ar_tools::tasks::{self as task_tools, Call};

/// A usage limit pausing a thread ([`WorkspaceView::limit_pause`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LimitPause {
    /// Why, such as "Claude Code hit its 5-hour limit (resets 14:30)".
    pub reason: String,
    /// The agent the thread could go on with, if one has room.
    pub to: Option<AgentKind>,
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
            self.check_start(*id).map_err(TaskError::Refused)?;
        }
        if let Op::SetStatus { id, status: Status::Planning, .. } = &op
            && !matches!(role, Role::App)
        {
            self.check_plan(*id).map_err(TaskError::Refused)?;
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
        if self.board.page.selected.is_some() && self.task_page_open().is_none() {
            self.clear_task_page();
        }
        self.follow_task_parties(cx);
        self.tasks_changed(cx);
        self.notify_task_requests(cx);
        self.notify_bot_assignments(cx);
        cx.notify();
    }

    /// Moves the task of `runner`'s thread as `event` says.
    pub(crate) fn thread_event(&mut self, runner: &Entity<ThreadRunner>, event: &ThreadEvent, cx: &mut Context<Self>) {
        let thread = {
            let runner = runner.read(cx);
            ThreadRef { repo: runner.cwd().to_path_buf(), id: runner.id().to_owned() }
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
            ThreadRef { repo: runner.cwd().into(), id: runner.id().into() }
        };
        let party = self
            .tasks
            .tasks()
            .executed_by(&thread)
            .or_else(|| self.tasks.tasks().planned_by(&thread))
            .map(|task| task_party(&task.works_for()));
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
                    } else if let Some(mut meta) = self.workspace.thread(&thread.repo, &thread.id).cloned()
                        && meta.resume_on_start
                    {
                        meta.resume_on_start = false;
                        self.apply_thread(&ar_store::thread_data::ThreadAction::Save {
                            repo: thread.repo.clone(),
                            meta: meta.clone(),
                        });
                        self.workspace.save_thread(&thread.repo, meta);
                    }
                }
                Effect::MarkThreadDone(thread) => match self.runners.get(&thread.id).cloned() {
                    Some(runner) => runner.update(cx, ThreadRunner::mark_done),
                    None => self.mark_meta_done(&thread.repo, &thread.id),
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
                    self.route_bot_notice(
                        &id,
                        Some(task),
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
                    self.route_bot_notice(
                        &id,
                        Some(task),
                        BotNotice { group: task.to_string(), origin: Origin::Task, card, kind: NoticeKind::Comment },
                        cx,
                    );
                }
                Effect::BotStatus { task, id, from, to } => {
                    let group = task.to_string();
                    // Routine status changes only update a batch that already had news for this ticket.
                    if !matches!(to, Status::Blocked | Status::InReview | Status::Done | Status::Cancelled)
                        && !self
                            .side_threads
                            .iter()
                            .find(|side| side.bot == id && side.ticket == task.key() && side.ended.is_none())
                            .and_then(|side| self.runners.get(&side.thread))
                            .or_else(|| {
                                self.bots.iter().find(|bot| bot.id == id).and_then(|bot| self.runners.get(&bot.thread))
                            })
                            .is_some_and(|runner| runner.read(cx).has_bot_status(&group))
                    {
                        continue;
                    }
                    let card = self.task_card(task, String::new());
                    let outcome = matches!(to, Status::InReview | Status::Done)
                        .then(|| self.tasks.tasks().get(task).and_then(|task| task.outcome.clone()))
                        .flatten()
                        .map(|text| ar_tasks::files::absolute(&text, &FileStore::app().task_dir(task)));
                    // Its agent has no request_review: the bot opens the review of its work.
                    let worked = to == Status::InReview
                        && self.tasks.tasks().get(task).is_some_and(|task| task.threads.executing.is_some());
                    let outcome = if worked {
                        let hint =
                            format!("Open its review with request_review (ticket {task}) when it should be reviewed.");
                        Some(outcome.map_or(hint.clone(), |outcome| format!("{outcome}\n\n{hint}")))
                    } else {
                        outcome
                    };
                    let path = vec![from.label().to_lowercase(), to.label().to_lowercase()];
                    self.route_bot_notice(
                        &id,
                        Some(task),
                        BotNotice { group, origin: Origin::Task, card, kind: NoticeKind::Status { path, outcome } },
                        cx,
                    );
                    // The ticket's over: its side thread heard that, and ends.
                    if matches!(to, Status::Done | Status::Cancelled) {
                        self.end_side_threads(&id, task);
                    }
                }
                Effect::Notify { to, text, .. } => tracing::info!("For {to:?}: {text}"),
                Effect::ReviewDeliver { .. }
                | Effect::ReviewDeliverQuiet { .. }
                | Effect::ReviewRound { .. }
                | Effect::ReviewBatch { .. } => {}
                Effect::ReviewNotify { review, to: Actor::Agent { thread }, text } => {
                    if !self.is_user_chat(&thread, cx) {
                        self.deliver_review(&thread, review, text, cx);
                    }
                }
                Effect::ReviewNotify { review, to: Actor::Bot { id }, text } => {
                    let card = self.review_card(review, text.clone());
                    let ticket = self.tasks.tasks().review(review).and_then(ar_tasks::CodeReview::ticket);
                    let group = ticket.map_or_else(|| review.to_string(), |task| task.to_string());
                    self.route_bot_notice(
                        &id,
                        ticket,
                        BotNotice { group, origin: Origin::Task, card, kind: NoticeKind::Message(text) },
                        cx,
                    );
                }
                Effect::NotifyPause { task, thread, to, since } => {
                    let runner = match to {
                        Actor::Bot { id } => {
                            let bot = self.bots.iter().find(|bot| bot.id == id).cloned();
                            bot.map(|bot| self.bot_notice_runner(&bot, Some(task), false, cx))
                        }
                        Actor::Agent { thread } if !self.is_user_chat(&thread, cx) => {
                            self.load_runner(&thread.repo, &thread.id, cx)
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
                        let offer = self.limit_offer_notice(&thread, cx);
                        let notice = PauseNotice { origin: Origin::Task, thread: thread.id, since, label, card, offer };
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
                // Their blocked ticket was answered: it's theirs to move on.
                Effect::NotifyOperator { task, notice: Notice::Answered(party) } => {
                    if !self.operator_requests.contains(&task) {
                        let who = super::mentions::names(&[party], |party| self.party_name(party));
                        let reason = format!("{who} answered");
                        self.notify_task(task, reason, cx);
                    }
                }
                Effect::NotifyOperator { task, notice: Notice::Plan } => {
                    self.notify_task(task, "A plan waits on your approval", cx);
                }
                // The move into Planning was checked: its planner starts on it.
                Effect::Plan(id) => {
                    if let Err(err) = self.start_planner(id, cx) {
                        tracing::warn!("Couldn't start the planner of {id}: {err}");
                    }
                }
                // The move into development was checked: its agent starts on it.
                Effect::Start(id) => {
                    if let Err(err) = self.start_task(&Role::App, id, None, cx) {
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
            .or_else(|| self.workspace.thread(&thread.repo, &thread.id).map(|meta| &meta.participants));
        participants.is_some_and(|participants| self.user_chats().contains(&thread.id, participants))
    }

    /// Tells bot `id` something that isn't about a ticket: its main thread hears it.
    pub(super) fn queue_bot_notice(&mut self, id: &str, notice: BotNotice, cx: &mut Context<Self>) {
        self.route_bot_notice(id, None, notice, cx);
    }

    /// Tells bot `id` something about `ticket`, if it is about one: in that ticket's side thread,
    /// or in its main thread (see `bot_routing`).
    pub(super) fn route_bot_notice(
        &mut self,
        id: &str,
        ticket: Option<TaskId>,
        notice: BotNotice,
        cx: &mut Context<Self>,
    ) {
        if let Some(bot) = self.bots.iter().find(|bot| bot.id == id).cloned() {
            let assigned = matches!(notice.kind, NoticeKind::Assigned(_));
            let runner = self.bot_notice_runner(&bot, ticket, assigned, cx);
            runner.update(cx, |runner, cx| runner.queue_bot_notice(notice, cx));
        }
    }

    /// Sends `text` to the agent of `thread`, as soon as it can take it.
    pub(super) fn deliver(&mut self, thread: &ThreadRef, task: TaskId, text: String, cx: &mut Context<Self>) {
        if let Some(runner) = self.load_runner(&thread.repo, &thread.id, cx) {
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
            let runner = self.load_runner(&thread.repo, &thread.id, cx).or_else(|| {
                if feedback.kind != ar_tasks::review_delivery::Kind::Round {
                    return None;
                }
                let review = self.tasks.tasks().review(feedback.review)?;
                // A previous attempt may already have created its replacement.
                let requester = review.requester.clone();
                requester
                    .and_then(|to| self.load_runner(&to.repo, &to.id, cx))
                    .or_else(|| self.merging_thread(feedback.review, cx))
            });
            // What reaches a bot about a review of a ticket goes to the ticket's side thread.
            let runner = runner.map(|runner| {
                let bot = self.bot_of_thread(&thread.id).cloned();
                let ticket = self.tasks.tasks().review(feedback.review).and_then(ar_tasks::CodeReview::ticket);
                match bot {
                    Some(bot) if feedback.kind == ar_tasks::review_delivery::Kind::Batched && ticket.is_some() => {
                        self.bot_notice_runner(&bot, ticket, false, cx)
                    }
                    _ => runner,
                }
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
        let runner = self.load_runner(&thread.repo, &thread.id, cx).or_else(|| self.merging_thread(review, cx));
        if let Some(runner) = runner {
            let card = self.review_card(review, text.clone());
            runner.update(cx, |runner, cx| runner.deliver_cards(text, Origin::Task, vec![card], cx));
        } else {
            tracing::warn!("Couldn't reach thread {}: it isn't there", thread.id);
        }
    }

    /// A new thread to merge the work of review `id`, when it waits to be
    /// merged and the thread that asked for it is gone: its ticket's agent
    /// (or else the first there is), in the review's repo. It's the
    /// review's requester from then on.
    fn merging_thread(&mut self, id: ReviewId, cx: &mut Context<Self>) -> Option<Entity<ThreadRunner>> {
        let tasks = self.tasks.tasks();
        let review = tasks.review(id)?;
        if !review.request.awaits_merge() {
            return None;
        }
        let repo = review.repo.clone().filter(|repo| self.workspace.repos().contains(repo))?;
        let ticket = review.ticket().and_then(|ticket| tasks.get(ticket));
        let spec = ticket
            .and_then(|ticket| ticket.agent.clone())
            .filter(|spec| self.agents.iter().any(|agent| agent.kind == spec.kind));
        let ar_tasks::AgentSpec { kind, model, effort } = match spec {
            Some(spec) => spec,
            None => ar_tasks::AgentSpec { kind: self.agents.first()?.kind, model: None, effort: None },
        };
        let thread = ThreadRef { repo: repo.clone(), id: new_thread_id(now_millis()) };
        let runner = self.add_runner(&repo, ThreadInit::new(thread.id.clone()), cx);
        // In the repo's folder, where the base branch is checked out.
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
        let title = task.map_or_else(|| id.to_string(), |task| format!("{} · {}", task.key(), task.title));
        let source =
            task.and_then(|task| task.threads.executing.as_ref()).and_then(|thread| self.message_source(thread));
        MessageCard { title, text, source }
    }

    /// Checks that a task's agent is enabled and its repo is open before
    /// moving it into development.
    fn check_start(&self, id: TaskId) -> Result<(), String> {
        let Some(task) = self.tasks.tasks().get(id) else { return Ok(()) };
        if task.status == Status::InDevelopment {
            return Ok(());
        }
        let kind = task.agent_for_start(crate::data::settings().read(ar_data::settings::Settings::default_agent)).kind;
        if !self.agents.iter().any(|agent| agent.kind == kind) {
            return Err(format!("{} isn't one of your agents", kind.name()));
        }
        let executing = task.threads.executing.is_some();
        match &task.repo {
            Some(repo) if !executing && !self.workspace.repos().contains(repo) => {
                return Err(format!("Add {} as a repo first", repo.display()));
            }
            None if !executing => return Err(format!("{id} has no repo to work in")),
            _ => {}
        }
        Ok(())
    }

    /// The agent `thread`, paused at its agent's usage limit, could go on
    /// with, for a notice of the pause.
    pub(super) fn limit_offer_notice(&self, thread: &ThreadRef, cx: &gpui::App) -> Option<LimitOffer> {
        let limit = self.limit_pause(thread, cx)?;
        Some(LimitOffer { to: limit.to?, reason: limit.reason })
    }

    /// Describes the usage limit pausing the thread and the available agent,
    /// if any, for a manual continuation.
    pub(crate) fn limit_pause(&self, thread: &ThreadRef, cx: &gpui::App) -> Option<LimitPause> {
        let (pause, from, limit_usage) = if let Some(runner) = self.runners.get(&thread.id) {
            let runner = runner.read(cx);
            (runner.pause().cloned()?, runner.agent_kind()?, runner.limit_usage().cloned())
        } else {
            let meta = self.workspace.thread(&thread.repo, &thread.id)?;
            (meta.paused.clone()?, meta.agent, None)
        };
        if !pause.is_limit() {
            return None;
        }
        let at = now();
        let mut vendors = crate::usage::vendors(self.agents.iter().map(|agent| agent.kind), self.catalog.read(cx), cx);
        if !vendors.iter().any(|vendor| vendor.agent == from) {
            vendors.push(ar_tasks::routing::Vendor { agent: from, usage: None });
        }
        // The pause says the agent is limited, even before its usage book does.
        if let Some(vendor) = vendors.iter_mut().find(|vendor| vendor.agent == from) {
            let usage = vendor.usage.get_or_insert_with(|| ar_agents::usage::UsageStatus::new(from));
            if let Some(update) = limit_usage {
                usage.apply(update, at);
            }
            if !usage.is_limited(at) {
                usage.limited = Some(ar_agents::usage::Limited { until: pause.until, reason: None });
            }
        }
        let out = vendors.iter().find(|vendor| vendor.agent == from)?.limit(at)?;
        let to = ar_tasks::routing::offer(from, &vendors, at);
        Some(LimitPause { reason: out.text(from, |time| clock_time(time, at)), to })
    }

    /// Starts the ticket on its agent, reusing an existing thread on that
    /// agent when there is one. Returns the thread.
    pub(crate) fn start_task(
        &mut self,
        role: &Role,
        id: TaskId,
        worktree: Option<bool>,
        cx: &mut Context<Self>,
    ) -> Result<ThreadRef, String> {
        let task = self.tasks.tasks().get(id).ok_or_else(|| format!("There's no task {id}"))?.clone();
        let spec = task.agent_for_start(crate::data::settings().read(ar_data::settings::Settings::default_agent));
        // The agent's own setup for a ticket's work, unless the ticket names a model.
        let model = crate::agents::ticket_model(&spec, task.strongest);
        let ar_tasks::AgentSpec { kind, effort, .. } = spec;
        if !self.agents.iter().any(|agent| agent.kind == kind) {
            return Err(format!("{} isn't one of your agents", kind.name()));
        }
        let files = FileStore::app();
        let message = sync::task_message(self.tasks.tasks(), id, &files, &self.tasks.history(id))
            .ok_or_else(|| format!("There's no task {id}"))?;
        // Its images go along as images, for the agents that take them.
        let images: Vec<PathBuf> =
            task.files.iter().filter(|file| file.is_image()).map(|file| files.path(id, file)).collect();
        // Reuse the thread only when its agent matches the ticket's assignment.
        let executing = task.threads.executing.clone().filter(|thread| {
            let agent = match self.runners.get(&thread.id) {
                Some(runner) => runner.read(cx).agent_kind(),
                None => self.workspace.thread(&thread.repo, &thread.id).map(|meta| meta.agent),
            };
            agent.is_none_or(|agent| agent == kind)
        });
        // The thread it leaves, once the start is allowed.
        let left = task.threads.executing.clone().filter(|_| executing.is_none());
        let thread = if let Some(thread) = executing {
            thread
        } else {
            let repo = task.repo.clone().ok_or_else(|| format!("{id} has no repo to work in"))?;
            if !self.workspace.repos().contains(&repo) {
                return Err(format!("Add {} as a repo first", repo.display()));
            }
            ThreadRef { repo, id: new_thread_id(now_millis()) }
        };
        let is_new =
            !self.runners.contains_key(&thread.id) && self.workspace.thread(&thread.repo, &thread.id).is_none();
        let existing = if is_new {
            None
        } else {
            Some(
                self.load_runner(&thread.repo, &thread.id, cx)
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
            && let Some(runner) = self.load_runner(&left.repo, &left.id, cx)
        {
            // The thread it leaves stops waiting for its agent's limit; what it held stays for the user.
            runner.update(cx, ThreadRunner::cancel_pause);
        }
        let runner = if let Some(runner) = existing {
            runner
        } else {
            let runner = self.add_runner(&thread.repo, ThreadInit::new(thread.id.clone()), cx);
            let worktree = worktree.unwrap_or_else(|| supports_worktrees(kind));
            runner.update(cx, |runner, _| {
                runner.choose(kind, model, effort);
                runner.in_worktree = worktree;
            });
            runner
        };
        self.follow_task_party(&runner, cx);
        runner.update(cx, |runner, cx| runner.deliver_images(message, images, Origin::Task, cx));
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
        let caller = ThreadRef { repo: runner.read(cx).cwd().to_path_buf(), id: thread.to_owned() };
        // A bot's thread acts as the bot, and any other acts as its agent.
        let role = self.caller_role(&caller);
        // Other threads, reached directly.
        if tool.starts_with("thread_") || ar_tools::threads::SIDE_TOOLS.contains(&tool) {
            return self.thread_tool(&caller, tool, arguments, cx);
        }
        let folder = runner.read(cx).folder().read(cx).path().to_path_buf();
        // Processes it starts are the app's to run.
        if tool.starts_with("process_") {
            return Self::process_tool(thread, &folder, &role, tool, arguments, cx);
        }
        // Settings and integrations are the app's own, open to every agent.
        if ar_tools::settings::NAMES.contains(&tool) || ar_tools::integrations::NAMES.contains(&tool) {
            return self.app_tool(&caller, tool, arguments, cx);
        }
        // A bot's automations have tools of their own.
        if tool.starts_with("automation_") {
            let bot = self.bot_of_thread(thread).cloned().ok_or("Only bots have automations")?;
            return self.automation_tool(&bot, tool, arguments, cx);
        }
        // A key on a host, or one a ticket had, names the item by its stored id.
        let arguments = self
            .tasks
            .hub()
            .read(|read| Ok(task_tools::resolve_keys(read, tool, arguments)))
            .unwrap_or_else(|_| arguments.clone());
        let call = task_tools::parse(tool, &arguments).map_err(|err| format!("{err:#}"))?;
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
            Call::Review { new, target, branch } => {
                self.request_review(&role, &caller, *new, target.as_deref(), branch.as_deref(), cx)
            }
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
            .load_runner(&thread.repo, &thread.id, cx)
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
        Ok(format!("Resumed task {id}: its thread {} carries on where it left off.", thread.id))
    }

    /// Has the thread working on task `id`, moved into development, go on
    /// past a usage limit's pause if the limit is gone; `answer`, the tool's,
    /// says what came of it.
    fn go_on_with_task(&mut self, id: Option<TaskId>, answer: String, cx: &mut Context<Self>) -> String {
        let Some(thread) = id.and_then(|id| self.tasks.tasks().get(id)).and_then(|task| task.threads.executing.clone())
        else {
            return answer;
        };
        let Some(runner) = self.load_runner(&thread.repo, &thread.id, cx) else { return answer };
        match runner.update(cx, ThreadRunner::go_on_if_free).answer(now()) {
            Some(pause) => format!("{answer}\n\nIts thread {}: {pause}", thread.id),
            None => answer,
        }
    }

    /// Marks thread `id` of `repo`, which isn't running, done in its saved record.
    pub(crate) fn mark_meta_done(&mut self, repo: &Path, id: &str) {
        let Some(mut meta) = self.workspace.thread(repo, id).cloned() else { return };
        if self.bot_of_thread(id).is_some() || meta.state == ar_store::threads::ThreadState::Done {
            return;
        }
        meta.state = ar_store::threads::ThreadState::Done;
        meta.resume_on_start = false;
        let finished = now();
        meta.updated = finished;
        meta.finished_at = Some(finished);
        self.apply_thread(&ar_store::thread_data::ThreadAction::MarkDone { id: id.to_owned(), at: finished });
        self.workspace.save_thread(repo, meta);
    }

    /// A test hook for screenshots: `AR_TEST_TASK="title|purpose"` makes a
    /// task for the first agent in the open repo, starts it (in a worktree
    /// when `AR_TEST_WORKTREE=1`) and opens its thread.
    #[cfg(debug_assertions)]
    pub(crate) fn test_task(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let Ok(spec) = std::env::var("AR_TEST_TASK") else { return };
        let (Some(repo), Some(agent)) = (self.workspace.active().map(Path::to_path_buf), self.agents.first()) else {
            return;
        };
        let (title, purpose) = spec.split_once('|').unwrap_or((spec.as_str(), ""));
        let new = ar_tasks::NewTask {
            title: title.to_owned(),
            purpose: purpose.to_owned(),
            repo: Some(repo.clone()),
            agent: Some(ar_tasks::AgentSpec { kind: agent.kind, model: None, effort: None }),
            ready: true,
            ..ar_tasks::NewTask::default()
        };
        let created = self.apply_task(&Role::Operator, Op::Create(new), cx).ok().and_then(|applied| applied.created);
        let Some(id) = created else { return };
        let worktree = Some(std::env::var("AR_TEST_WORKTREE").is_ok_and(|value| value == "1"));
        match self.start_task(&Role::Operator, id, worktree, cx) {
            Ok(thread) => {
                self.add_chat(&thread.id, window, cx);
                self.open.insert(repo, thread.id);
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
    fn hub(&self) -> &ar_data::Hub {
        self.view.tasks.hub()
    }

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
pub(super) fn supports_worktrees(kind: AgentKind) -> bool {
    crate::agents::adapter(kind).is_some_and(ar_agents::Adapter::worktrees)
}
