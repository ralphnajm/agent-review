//! The bots' side of Conversations: a form to make one, a bot's thread and
//! its task threads, and its settings (`bot_settings.rs`). The bots are
//! listed with the chats (`conversations.rs`).

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use super::board::Rail;
use super::workspace::WorkspaceView;
use crate::clock::{now, now_millis};
use crate::runner::{BotLink, ThreadInit, ThreadRunner};
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::bots::{Access, Bot, NewBot};
use ar_store::threads::{Participant, new_thread_id};
use ar_store::ui_state::SidebarGroup;
use ar_tasks::{Assignee, Status, Task, ThreadRef};

/// A bot being made.
pub struct BotForm {
    name: Entity<InputState>,
    purpose: Entity<InputState>,
    instructions: Entity<TextareaState>,
    /// The agent the bot runs as.
    agent: Option<ar_agents::AgentKind>,
    /// The projects it may work in.
    access: Access,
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
            .filter(|task| task.assignee == assignee)
            .filter(|task| task.status == Status::InDevelopment && task.threads.executing.is_some())
            .collect();
        tasks.sort_by_key(|task| task.id);
        tasks
    }

    /// The bot that thread `thread` of `project` works for.
    pub(super) fn bot_starting(&self, project: &std::path::Path, thread: &str) -> Option<&Bot> {
        let id = self.thread_bot_id(project, thread)?;
        self.bots.iter().find(|bot| bot.id == id)
    }

    /// The bot that owns the thread’s task, or its participant for other threads.
    pub(super) fn thread_bot_id(&self, project: &std::path::Path, thread: &str) -> Option<&str> {
        let thread_ref = ThreadRef { project: project.into(), id: thread.into() };
        if let Some(task) = self.tasks.tasks().executed_by(&thread_ref) {
            return match &task.assignee {
                Assignee::Bot { id } => Some(id),
                _ => None,
            };
        }
        match self.workspace.thread(project, thread)?.participants.starter()? {
            Participant::Bot(id) => Some(id),
            Participant::Operator => None,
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
        self.project_settings = None;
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
        let runner = self.load_runner(&home, &bot.thread, cx).unwrap_or_else(|| {
            let runner = self.add_runner(&home, ThreadInit::new(bot.thread.clone()), cx);
            runner.update(cx, |runner, _| {
                runner.choose(bot.agent, bot.model.clone(), bot.effort.clone());
            });
            runner
        });
        let link = BotLink { store: self.bot_store.clone(), id: bot.id.clone() };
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
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let purpose = cx.new(|cx| InputState::new(window, cx).placeholder("What it's for, in a line"));
        let instructions = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(6, 20).placeholder("Its instructions: what to look after, and how")
        });
        name.update(cx, |name, cx| name.focus(window, cx));
        let agent = self.agents.first().map(|agent| agent.kind);
        self.bot_form = Some(BotForm { name, purpose, instructions, agent, access: Access::All, error: None });
        self.bot_settings = None;
        self.open_bot_id = None;
        self.open_worker = None;
        self.project_settings = None;
        self.show_rail(Rail::Conversations, cx);
        self.save_settings();
        cx.notify();
    }

    fn create_bot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.bot_form else { return };
        let new = NewBot {
            name: form.name.read(cx).value().trim().to_owned(),
            purpose: form.purpose.read(cx).value().trim().to_owned(),
            instructions: form.instructions.read(cx).value().to_string(),
            agent: None,
            access: form.access.clone(),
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
        match self.bot_store.create(&new, agent, new_thread_id(now_millis()), now()) {
            Ok(bot) => {
                let id = bot.id.clone();
                self.bots = self.bot_store.list();
                self.open_bot(&id, window, cx);
            }
            Err(err) => {
                form.error = Some(format!("Couldn't make the bot: {err}"));
                cx.notify();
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
        let participants = self.thread_participants(&thread.project, &thread.id, cx);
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
        if self.load_runner(&thread.project, &thread.id, cx).is_none() {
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
        self.project_settings = None;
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
            .child(div().flex_1())
            .when_some(bot, |this, bot| {
                this.child(
                    h_flex()
                        .gap_1p5()
                        .text_color(theme.muted_foreground)
                        .child(agent_icon(bot.agent).size(IconSize::Md.px()))
                        .child(bot.agent.name()),
                )
            })
            .into_any_element()
    }

    /// The bot side's main area: the form, a bot's settings or thread, or a start.
    pub(super) fn render_bots_main(&self, cx: &mut Context<Self>) -> AnyElement {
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
            return div().flex_1().min_w_0().h_full().child(chat.clone()).into_any_element();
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
        let access = self.render_access(
            "bot-form",
            &form.access,
            |this, access| {
                if let Some(form) = &mut this.bot_form {
                    form.access = access;
                }
            },
            cx,
        );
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
                    .child(Input::new(&form.purpose))
                    .child(Textarea::new(&form.instructions))
                    .when(self.agents.len() > 1, |this| {
                        this.child(div().text_color(theme.muted_foreground).child("Agent"))
                            .child(h_flex().gap_1().children(agents))
                    })
                    .child(div().text_color(theme.muted_foreground).child("Works in"))
                    .child(access)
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

impl WorkspaceView {
    /// Which projects a bot may work in: all of them (new ones too), or the
    /// ones picked. `set` takes the new choice.
    pub(super) fn render_access(
        &self,
        id: &'static str,
        access: &Access,
        set: impl Fn(&mut Self, Access) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let all = matches!(access, Access::All);
        let set_all = set.clone();
        let mut row = h_flex().flex_wrap().gap_1().child(
            Button::new((id, usize::MAX))
                .label("All projects")
                .small()
                .ghost()
                .selected(all)
                .tooltip("New projects too")
                .on_click(cx.listener(move |this, _, _, cx| {
                    set_all(this, Access::All);
                    cx.notify();
                })),
        );
        for (index, project) in self.workspace.projects().iter().enumerate() {
            let chosen = matches!(access, Access::Chosen(projects) if projects.contains(project));
            let name = project
                .file_name()
                .map_or_else(|| project.display().to_string(), |name| name.to_string_lossy().into_owned());
            let (toggled, current, set) = (project.clone(), access.clone(), set.clone());
            row = row.child(
                Button::new((id, index))
                    .icon(icon(IconName::Folder, IconSize::Sm))
                    .label(SharedString::from(name))
                    .small()
                    .ghost()
                    .selected(chosen)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let mut projects = match &current {
                            Access::All => Vec::new(),
                            Access::Chosen(projects) => projects.clone(),
                        };
                        if let Some(at) = projects.iter().position(|project| *project == toggled) {
                            projects.remove(at);
                        } else {
                            projects.push(toggled.clone());
                        }
                        set(this, Access::Chosen(projects));
                        cx.notify();
                    })),
            );
        }
        row.into_any_element()
    }
}
