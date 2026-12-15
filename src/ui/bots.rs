//! The bots' side of Conversations: a form to make one, a bot's thread and
//! its task threads, and its settings (`bot_settings.rs`). The bots are
//! listed with the chats (`conversations.rs`).

use super::notifications::toast;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_component::notification::Notification;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use super::board::Rail;
use super::bot_routing::{Facts, SideState, Target, route};
use super::workspace::WorkspaceView;
use crate::clock::{now, now_millis};
use crate::runner::{BotLink, ContinueWith, SideOf, ThreadInit, ThreadRunner};
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::bot_side::{SideAction, SideThread};
use ar_store::bots::{Bot, NewBot, became_bot_prompt};
use ar_store::thread_data::ThreadAction;
use ar_store::threads::{Participant, new_thread_id};
use ar_store::ui_state::SidebarGroup;
use ar_tasks::{Assignee, Role, Status, Task, TaskId, ThreadRef};

/// A bot being made.
pub struct BotForm {
    name: Entity<InputState>,
    instructions: Entity<TextareaState>,
    /// The agent the bot runs as.
    agent: Option<ar_agents::AgentKind>,
    /// The chat the bot is made from: it becomes the bot's thread.
    from_chat: Option<ThreadRef>,
    error: Option<String>,
}

impl WorkspaceView {
    /// The bot `id`'s running tasks: those it owns that are in development,
    /// with a thread executing them; by id.
    pub(super) fn bot_running_tasks(&self, id: &str) -> Vec<&Task> {
        let assignee = Assignee::Bot { id: id.to_owned() };
        let mut tasks: Vec<&Task> = self
            .tasks
            .tasks()
            .all()
            .filter(|task| task.works_for() == assignee)
            .filter(|task| task.status == Status::InDevelopment && task.threads.executing.is_some())
            .collect();
        tasks.sort_by_key(|task| task.id);
        tasks
    }

    /// The bot that thread `thread` of `repo` works for.
    pub(super) fn bot_starting(&self, repo: &std::path::Path, thread: &str) -> Option<&Bot> {
        let id = self.thread_bot_id(repo, thread)?;
        self.bots.iter().find(|bot| bot.id == id)
    }

    /// The bot that owns the thread’s task, or its participant for other threads.
    pub(super) fn thread_bot_id(&self, repo: &std::path::Path, thread: &str) -> Option<&str> {
        let thread_ref = ThreadRef { repo: repo.into(), id: thread.into() };
        if let Some(task) = self.tasks.tasks().executed_by(&thread_ref) {
            return match task.works_for() {
                Assignee::Bot { id } => self.bots.iter().find(|bot| bot.id == id).map(|bot| bot.id.as_str()),
                _ => None,
            };
        }
        match self.workspace.thread(repo, thread)?.participants.starter()? {
            Participant::Bot(id) => Some(id),
            Participant::Operator => None,
        }
    }

    /// The bot whose main thread or side thread `thread` is.
    pub(crate) fn bot_of_any_thread(&self, thread: &str) -> Option<&Bot> {
        self.bot_of_thread(thread).or_else(|| {
            let side = self.side_threads.iter().find(|side| side.thread == thread)?;
            self.bots.iter().find(|bot| bot.id == side.bot)
        })
    }

    /// The side thread record of thread `thread`, if it's one.
    pub(crate) fn side_of_thread(&self, thread: &str) -> Option<&SideThread> {
        self.side_threads.iter().find(|side| side.thread == thread)
    }

    /// What a bot's side thread `thread` starts knowing it's for, from its record.
    pub(super) fn side_link(&self, thread: &str) -> Option<BotLink> {
        let side = self.side_of_thread(thread)?;
        let bot = self.bots.iter().find(|bot| bot.id == side.bot)?;
        let label = TaskId::named(&side.ticket).map_or_else(|| side.ticket.clone(), |id| id.to_string());
        Some(BotLink {
            store: self.bot_store.clone(),
            id: bot.id.clone(),
            side: Some(SideOf { ticket: side.ticket.clone(), label, main: bot.thread.clone() }),
        })
    }

    /// Writes `action` on side threads and reads them again.
    fn apply_side(&mut self, action: &SideAction) {
        let hub = crate::data::database();
        if let Err(err) = hub.apply(&ar_data::Actor::App, action) {
            tracing::error!("Could not change a bot's side thread: {err}");
        }
        self.side_threads = ar_store::bot_side::list(hub);
    }

    /// Where a notice for `bot` about `ticket` goes, as its runner: the ticket's side thread,
    /// or its main thread (see `bot_routing`).
    pub(super) fn bot_notice_runner(
        &mut self,
        bot: &Bot,
        ticket: Option<TaskId>,
        first_assignment: bool,
        cx: &mut Context<Self>,
    ) -> Entity<ThreadRunner> {
        if let Some(ticket) = ticket {
            let key = ticket.key();
            let side = match self.side_threads.iter().find(|side| side.bot == bot.id && side.ticket == key) {
                None => SideState::None,
                Some(side) if side.ended.is_some() => SideState::Ended,
                Some(_) => SideState::Live,
            };
            let facts = Facts {
                enabled: bot.side_threads,
                ticket: true,
                side,
                ticket_done: self.tasks.tasks().get(ticket).is_some_and(|task| !task.is_open()),
                first_assignment,
            };
            if route(facts) == Target::Side {
                return self.side_runner(bot, ticket, cx);
            }
        }
        self.bot_runner(bot, cx)
    }

    /// The bot's side thread for `ticket`: made when it isn't yet, taken up again when
    /// the ticket was reopened; loaded when it isn't.
    pub(super) fn side_runner(&mut self, bot: &Bot, ticket: TaskId, cx: &mut Context<Self>) -> Entity<ThreadRunner> {
        let key = ticket.key();
        let home = self.bot_store.home(&bot.id);
        let known = self.side_threads.iter().find(|side| side.bot == bot.id && side.ticket == key).cloned();
        let thread = known.as_ref().map_or_else(|| new_thread_id(now_millis()), |side| side.thread.clone());
        if known.as_ref().is_none_or(|side| side.ended.is_some()) {
            self.apply_side(&SideAction::Open { bot: bot.id.clone(), ticket: key, thread: thread.clone() });
        }
        if let Some(runner) = self.runners.get(&thread) {
            return runner.clone();
        }
        if let Some(runner) = self.load_runner(&home, &thread, cx) {
            return runner;
        }
        let model = bot.side_model.clone().or_else(|| {
            crate::agents::ticket_model(&ar_tasks::AgentSpec { kind: bot.agent, model: None, effort: None }, false)
        });
        let runner = self.add_runner(&home, ThreadInit::new(thread), cx);
        let (agent, effort, id) = (bot.agent, bot.effort.clone(), bot.id.clone());
        let title = format!("{ticket} side thread");
        runner.update(cx, |runner, cx| {
            runner.choose(agent, model, effort);
            runner.set_title(&title, ar_store::threads::TitleSource::Agent);
            runner.join(Participant::Bot(id), cx);
        });
        runner
    }

    /// The ticket `task` is done or cancelled: the bot's side thread for it ends (it stays readable,
    /// and a reopened ticket gets it back).
    pub(super) fn end_side_threads(&mut self, bot: &str, task: TaskId) {
        let key = task.key();
        if self.side_threads.iter().any(|side| side.bot == bot && side.ticket == key && side.ended.is_none()) {
            self.apply_side(&SideAction::End { bot: bot.to_owned(), ticket: key, at: now() });
        }
    }

    /// The bot whose thread `thread` is, if it's one's.
    pub(crate) fn bot_of_thread(&self, thread: &str) -> Option<&Bot> {
        self.bots.iter().find(|bot| bot.thread == thread)
    }

    /// Whether Conversations shows a bot (its thread, a task thread of its,
    /// or its settings) or the bot form, in the operator's chat's place.
    pub(super) fn bot_side(&self) -> bool {
        self.bot_form.is_some() || self.bot_settings.is_some() || self.open_bot_id.is_some()
    }

    /// Shows the operator's chat again in place of the bot or the bot form.
    pub(super) fn leave_bots(&mut self, cx: &mut Context<Self>) {
        self.bot_form = None;
        self.close_bot_settings(cx);
        self.open_bot_id = None;
        self.open_worker = None;
    }

    /// Opens the bot `id`: its thread, with the bot's role and memory.
    pub(super) fn open_bot(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_worker = None;
        self.repo_settings = None;
        self.close_bot_settings(cx);
        self.restore_bot(id, window, cx);
        self.show_rail(Rail::Conversations, cx);
    }

    pub(super) fn restore_bot(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bot) = self.bots.iter().find(|bot| bot.id == id).cloned() else { return };
        self.bot_form = None;
        self.open_bot_id = Some(bot.id.clone());
        self.bot_runner(&bot, cx);
        if !self.chats.contains_key(&bot.thread) {
            self.add_chat(&bot.thread, window, cx);
        }
        cx.notify();
    }

    /// The bot's thread, run as the bot: loaded, or made, when it isn't yet.
    pub(super) fn bot_runner(&mut self, bot: &Bot, cx: &mut Context<Self>) -> Entity<ThreadRunner> {
        if let Some(runner) = self.runners.get(&bot.thread) {
            return runner.clone();
        }
        let home = self.bot_store.home(&bot.id);
        // A bot made from a chat has the chat's record, kept in the bot's home now (an older
        // one still under the chat's repo, if that's listed).
        let chat_repo = [home.clone()]
            .into_iter()
            .chain(self.workspace.repos().iter().cloned())
            .chain([self.workspace.no_repo().to_path_buf()])
            .find(|repo| self.workspace.thread(repo, &bot.thread).is_some());
        let runner = self.load_runner(chat_repo.as_deref().unwrap_or(&home), &bot.thread, cx).unwrap_or_else(|| {
            let runner = self.add_runner(&home, ThreadInit::new(bot.thread.clone()), cx);
            runner.update(cx, |runner, _| {
                runner.choose(bot.agent, bot.model.clone(), bot.effort.clone());
            });
            runner
        });
        let link = BotLink { store: self.bot_store.clone(), id: bot.id.clone(), side: None };
        // The runner is the bot's from the start (`add_runner`), unless the bot is newer than
        // the list of them. The operator talks to the bot in its thread; the bot's own agent
        // is the other end.
        runner.update(cx, |runner, cx| {
            runner.bot = Some(link);
            runner.join(Participant::Operator, cx);
        });
        runner
    }

    pub(super) fn open_bot_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_bot_form_from(None, window, cx);
    }

    /// The bot form, made from the chat `from_chat` when there is one.
    pub(super) fn open_bot_form_from(
        &mut self,
        from_chat: Option<ThreadRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let instructions = cx
            .new(|cx| TextareaState::new(window, cx).auto_grow(6, 20).placeholder("Starting instructions (optional)"));
        name.update(cx, |name, cx| name.focus(window, cx));
        let chat_agent =
            from_chat.as_ref().and_then(|chat| self.workspace.thread(&chat.repo, &chat.id)).map(|meta| meta.agent);
        let agent = chat_agent.or_else(|| self.agents.first().map(|agent| agent.kind));
        self.bot_form = Some(BotForm { name, instructions, agent, from_chat, error: None });
        self.bot_settings = None;
        self.open_bot_id = None;
        self.open_worker = None;
        self.repo_settings = None;
        self.show_rail(Rail::Conversations, cx);
        self.save_settings();
        cx.notify();
    }

    /// The chat `chat` just became the bot `bot`, run by `agent`: the thread moves to the bot's
    /// home (its folder, whatever repo the chat was in, listed or not), where its next turn
    /// runs, and goes on with `agent` as when another agent is picked in the message box:
    /// a session of its own with the conversation handed over. Then its agent gets, out of the
    /// transcript's sight, what it has become.
    fn chat_became_bot(
        &mut self,
        bot: &Bot,
        chat: &ThreadRef,
        agent: ar_agents::AgentKind,
        instructions: &str,
        cx: &mut Context<Self>,
    ) {
        let home = self.bot_store.home(&bot.id);
        let Some(old) = self.load_runner(&chat.repo, &chat.id, cx) else { return };
        // What it has so far is kept, then the thread is let go of where it was.
        self.save_thread(&old, cx);
        self.subscriptions.remove(&chat.id);
        self.chats.remove(&chat.id);
        self.runners.remove(&chat.id);
        self.open.retain(|_, open| *open != chat.id);
        old.update(cx, ThreadRunner::stop_for_delete);
        let Some(mut meta) = self.workspace.thread(&chat.repo, &chat.id).cloned() else { return };
        // Its folder is the bot's; a session of the old agent's, or the chat's folder's, is not.
        meta.workspace = None;
        meta.session_folder = None;
        meta.branch = None;
        meta.session_id = None;
        meta.checkpoint = None;
        meta.model = None;
        meta.effort = None;
        self.apply_thread(&ThreadAction::Save { repo: home.clone(), meta: meta.clone() });
        self.workspace.remove_thread(&chat.repo, &chat.id);
        self.workspace.save_thread(&home, meta);
        let Some(runner) = self.load_runner(&home, &chat.id, cx) else { return };
        let link = BotLink { store: self.bot_store.clone(), id: bot.id.clone(), side: None };
        runner.update(cx, |runner, cx| {
            runner.bot = Some(link);
            runner.join(Participant::Operator, cx);
        });
        let to = ContinueWith { agent, model: None, effort: None, reason: Some("The chat became a bot".into()) };
        let thread = ThreadRef { repo: home.clone(), id: chat.id.clone() };
        if let Err(err) = self.continue_thread(&thread, &to, &Role::Operator, cx) {
            // A chat with nothing said yet has no conversation to hand over: it starts on the agent.
            tracing::info!(bot = %bot.id, "The chat goes on as the bot without a handover: {err}");
            runner.update(cx, |runner, _| {
                runner.choose(agent, None, None);
            });
        }
        let text = became_bot_prompt(&bot.name, &home, instructions);
        runner.update(cx, |runner, cx| runner.hand_over(text, cx));
    }

    fn create_bot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.bot_form else { return };
        let new = NewBot {
            name: form.name.read(cx).value().trim().to_owned(),
            instructions: form.instructions.read(cx).value().to_string(),
            agent: None,
        };
        if new.name.is_empty() {
            form.error = Some("A bot needs a name.".into());
            cx.notify();
            return;
        }
        let Some(agent) = form.agent.or_else(|| self.agents.first().map(|agent| agent.kind)) else {
            form.error = Some("Install an agent first.".into());
            cx.notify();
            return;
        };
        let from_chat = form.from_chat.clone();
        // A turn in progress can't be carried over to the bot's home: it ends first.
        if let Some(runner) = from_chat.as_ref().and_then(|chat| self.runners.get(&chat.id))
            && runner.read(cx).is_busy()
        {
            if let Some(form) = &mut self.bot_form {
                form.error = Some("The chat is in a turn: stop it, or wait for it to end.".into());
            }
            cx.notify();
            return;
        }
        let thread = from_chat.as_ref().map_or_else(|| new_thread_id(now_millis()), |chat| chat.id.clone());
        match self.bot_store.create(&new, agent, thread, now()) {
            Ok(bot) => {
                let id = bot.id.clone();
                self.bots = self.bot_store.list();
                if let Some(chat) = from_chat {
                    self.chat_became_bot(&bot, &chat, agent, &new.instructions, cx);
                }
                self.open_bot(&id, window, cx);
            }
            Err(err) => {
                toast(Notification::error(format!("Couldn't make the bot: {err}")), cx);
            }
        }
    }

    /// What a bot needs the operator for, as its row's tooltip says it: only
    /// a request its own thread asks them (a question, a plan or a
    /// permission). Its tasks never do: a ticket waiting on them shows in
    /// Tasks, and what its workers ask goes to the bot.
    pub(super) fn bot_asks(&self, bot: &Bot, cx: &App) -> Option<String> {
        let runner = self.runners.get(&bot.thread)?.read(cx);
        let (_, request) = runner.operator_request()?;
        Some(super::requests::asks_line(&bot.name, request))
    }

    /// What a bot's task thread needs the operator for, as its row's tooltip
    /// says it: a request that reaches them in a thread they take part in.
    pub(super) fn worker_asks(&self, thread: &ThreadRef, name: &str, cx: &App) -> Option<String> {
        let runner = self.runners.get(&thread.id)?.read(cx);
        let request = runner.operator_request().map(|(_, request)| request);
        let participants = self.thread_participants(&thread.repo, &thread.id, cx);
        super::requests::worker_asks(request, participants).map(|request| super::requests::asks_line(name, request))
    }

    pub(super) fn bots_needing_operator(&self, cx: &App) -> usize {
        self.bots.iter().filter(|bot| self.bot_asks(bot, cx).is_some()).count()
    }

    /// Shows the request `thread`'s chat waits on the operator for, if it
    /// has one open: scrolled to, and a questionnaire focused.
    pub(super) fn show_operator_request(&self, thread: &str, cx: &mut Context<Self>) {
        if let Some(chat) = self.chats.get(thread) {
            chat.update(cx, crate::ui::chat::ChatView::show_operator_request);
        }
    }

    pub(super) fn restore_worker(&mut self, thread: ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        if self.load_runner(&thread.repo, &thread.id, cx).is_none() {
            return;
        }
        if !self.chats.contains_key(&thread.id) {
            self.add_chat(&thread.id, window, cx);
        }
        self.open_worker = Some(thread);
        cx.notify();
    }

    pub(super) fn open_bot_worker(
        &mut self,
        bot: &str,
        thread: ThreadRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_bot_settings(cx);
        self.repo_settings = None;
        self.restore_bot(bot, window, cx);
        self.restore_worker(thread, window, cx);
        // Its row shows, under the bot, whichever way it was opened.
        self.sidebar.expanded.insert(SidebarGroup::Bot(bot.to_string()));
        self.show_rail(Rail::Conversations, cx);
        self.save_settings();
    }

    /// The bot side's part of the title bar.
    pub(super) fn render_bots_header(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(chat) = self.open_worker.as_ref().and_then(|thread| self.chats.get(&thread.id)).cloned() {
            return h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(chat.update(cx, crate::ui::chat::ChatView::render_header))
                .into_any_element();
        }
        let theme = cx.theme().clone();
        let bot = self.open_bot_id.as_ref().and_then(|id| self.bots.iter().find(|bot| &bot.id == id));
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .pr_2()
            .gap_2()
            .text(Text::Sm, cx)
            .child(icon(IconName::Bot, IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(bot.map_or_else(
                || if self.bot_form.is_some() { "New bot" } else { "Bots" }.to_owned(),
                |bot| bot.name.clone(),
            ))))
            .when(self.bot_settings.is_some(), |this| {
                this.child(icon(IconName::ChevronRight, IconSize::Sm).text_color(theme.muted_foreground))
                    .child("Settings")
            })
            .when_some(bot.filter(|bot| !bot.purpose.is_empty() && self.bot_settings.is_none()), |this, bot| {
                this.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(bot.purpose.clone())),
                )
            })
            .into_any_element()
    }

    /// The bot side's main area: the form, a bot's settings or thread, or a start.
    pub(super) fn render_bots_main(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if let Some(form) = &self.bot_form {
            return self.render_bot_form(form, cx);
        }
        if let Some(settings) = &self.bot_settings {
            return self.render_bot_settings(settings, cx);
        }
        let bot = self.open_bot_id.as_ref().and_then(|id| self.bots.iter().find(|bot| &bot.id == id));
        if let Some(bot) = bot
            && let Some(chat) = self.chats.get(self.open_worker.as_ref().map_or(&bot.thread, |thread| &thread.id))
        {
            if self.open_worker.is_some() {
                return div().flex_1().min_w_0().h_full().child(chat.clone()).into_any_element();
            }
            return self.render_bot_thread(bot, chat.clone(), window, cx);
        }
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(theme.background)
            .child(icon(IconName::Bot, IconSize::Xl).text_color(theme.muted_foreground))
            .child(div().text_color(theme.muted_foreground).child(if self.bots.is_empty() {
                "No bots"
            } else {
                "Pick a bot"
            }))
            .child(
                Button::new("first-bot")
                    .icon(icon(IconName::Plus, IconSize::Sm))
                    .label("New bot")
                    .primary()
                    .on_click(cx.listener(|this, _, window, cx| this.open_bot_form(window, cx))),
            )
            .into_any_element()
    }

    fn render_bot_form(&self, form: &BotForm, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let agents: Vec<AnyElement> = self
            .agents
            .iter()
            .enumerate()
            .map(|(index, agent)| {
                let kind = agent.kind;
                Button::new(("bot-agent", index))
                    .child(h_flex().gap_1p5().child(agent_icon(kind).size(IconSize::Sm.px())).child(kind.name()))
                    .small()
                    .ghost()
                    .selected(form.agent == Some(kind))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(form) = &mut this.bot_form {
                            form.agent = Some(kind);
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect();
        div()
            .id("bot-form")
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(640.))
                    .mx_auto()
                    .px_4()
                    .py_8()
                    .gap_4()
                    .text(Text::Sm, cx)
                    .child(div().text(Text::Xl, cx).font_weight(FontWeight::SEMIBOLD).child("New bot"))
                    .child(Input::new(&form.name))
                    .child(Textarea::new(&form.instructions))
                    .when(self.agents.len() > 1, |this| {
                        this.child(div().text_color(theme.muted_foreground).child("Agent"))
                            .child(h_flex().gap_1().children(agents))
                    })
                    .when_some(form.error.clone(), |this, error| {
                        this.child(div().text_color(theme.danger).child(SharedString::from(error)))
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("create-bot")
                                    .label("Make bot")
                                    .primary()
                                    .on_click(cx.listener(|this, _, window, cx| this.create_bot(window, cx))),
                            )
                            .child(Button::new("cancel-bot").label("Cancel").ghost().on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.bot_form = None;
                                    cx.notify();
                                },
                            ))),
                    ),
            )
            .into_any_element()
    }
}
