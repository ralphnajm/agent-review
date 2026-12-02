//! The Bots side of the app: the bots in the sidebar, a form to make one,
//! a bot's thread, and its settings (`bot_settings.rs`).

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use super::board::{Rail, status_icon};
use super::sidebar::{chevron, matches_query, path_name};
use super::workspace::WorkspaceView;
use crate::clock::{now, now_millis};
use crate::runner::{BotLink, ThreadInit, ThreadRunner};
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::transcript::Activity;
use ar_orbs::{OrbSize, OrbState};
use ar_store::bots::{Access, Bot, NewBot};
use ar_store::threads::{new_thread_id, relative_time};
use ar_store::ui_state::SidebarGroup;
use ar_tasks::{Actor, Status, TaskId, ThreadRef};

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
    /// The bots' running tasks: those they made that a thread works on now.
    pub(super) fn bot_workers(&self, bot: &Bot) -> usize {
        self.tasks
            .tasks()
            .all()
            .filter(|task| task.created_by == Actor::Bot { id: bot.id.clone() })
            .filter(|task| task.status == Status::InProgress && task.threads.executing.is_some())
            .count()
    }

    /// The bot whose task thread `thread` of `project` works on: the bot that started it.
    pub(super) fn bot_starting(&self, project: &std::path::Path, thread: &str) -> Option<&Bot> {
        let task = self.tasks.tasks().all().find(|task| {
            task.threads
                .executing
                .as_ref()
                .is_some_and(|executing| executing.id == thread && executing.project == project)
        })?;
        let Actor::Bot { id } = &task.created_by else { return None };
        self.bots.iter().find(|bot| bot.id == *id)
    }

    /// The bots with work running in `project` now.
    pub(super) fn bots_working_in(&self, project: &std::path::Path) -> Vec<&Bot> {
        self.bots
            .iter()
            .filter(|bot| {
                self.tasks.tasks().all().any(|task| {
                    task.created_by == Actor::Bot { id: bot.id.clone() }
                        && task.status == Status::InProgress
                        && task.threads.executing.as_ref().is_some_and(|thread| thread.project == project)
                })
            })
            .collect()
    }

    /// The bot whose thread `thread` is, if it's one's.
    pub(crate) fn bot_of_thread(&self, thread: &str) -> Option<&Bot> {
        self.bots.iter().find(|bot| bot.thread == thread)
    }

    /// Opens the bot `id`: its thread, with the bot's role and memory.
    pub(super) fn open_bot(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_worker = None;
        self.close_bot_settings(cx);
        self.restore_bot(id, window, cx);
        self.show_rail(Rail::Bots, cx);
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
        if !self.workspace.has_threads_of(&home) {
            let threads = self.store.list(&home);
            self.workspace.set_threads(&home, threads);
        }
        let runner = self.load_runner(&home, &bot.thread, cx).unwrap_or_else(|| {
            let runner =
                self.add_runner(&home, ThreadInit { id: bot.thread.clone(), meta: None, items: Vec::new() }, cx);
            runner.update(cx, |runner, _| {
                runner.choose(bot.agent, bot.model.clone(), bot.effort.clone());
            });
            runner
        });
        let link = BotLink { store: self.bot_store.clone(), id: bot.id.clone() };
        runner.update(cx, |runner, _| runner.bot = Some(link));
        runner
    }

    fn open_bot_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let purpose = cx.new(|cx| InputState::new(window, cx).placeholder("What it's for, in a line"));
        let instructions = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(6, 20).placeholder("Its instructions: what to look after, and how")
        });
        name.update(cx, |name, cx| name.focus(window, cx));
        // The agent the settings give new bots, if it's enabled; else the first.
        let preferred = crate::ui::settings::store().read(|settings| settings.bots.agent);
        let agent = preferred
            .filter(|kind| self.agents.iter().any(|agent| agent.kind == *kind))
            .or_else(|| self.agents.first().map(|agent| agent.kind));
        self.bot_form = Some(BotForm { name, purpose, instructions, agent, access: Access::All, error: None });
        self.bot_settings = None;
        self.open_bot_id = None;
        self.open_worker = None;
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
            Ok(mut bot) => {
                // What the settings give new bots: the model (for its agent) and how many tasks at once.
                let defaults = crate::ui::settings::store().read(|settings| settings.bots.clone());
                let agent_matches = defaults.agent.is_none_or(|kind| kind == bot.agent);
                bot.model = defaults.model.filter(|_| agent_matches);
                bot.max_workers = usize::try_from(defaults.max_workers.max(1)).unwrap_or(1);
                if let Err(err) = self.bot_store.save(&bot) {
                    tracing::error!("Could not save {}'s defaults: {err}", bot.name);
                }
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

    pub(super) fn load_bot_homes(&mut self) {
        for bot in &self.bots {
            let home = self.bot_store.home(&bot.id);
            if !self.workspace.has_threads_of(&home) {
                self.workspace.set_threads(&home, self.store.list(&home));
            }
        }
    }

    fn home_needs_operator(&self, bot: &Bot, cx: &App) -> bool {
        let home = self.bot_store.home(&bot.id);
        self.runners.get(&bot.thread).map_or_else(
            || self.workspace.thread(&home, &bot.thread).is_some_and(|thread| thread.state.needs_user()),
            |runner| {
                let runner = runner.read(cx);
                runner.state().needs_user() || runner.activity() == Some(Activity::Waiting)
            },
        )
    }

    fn bot_needs_operator(&self, bot: &Bot, waiting: &[TaskId], cx: &App) -> bool {
        self.home_needs_operator(bot, cx)
            || self.bot_tasks(bot).iter().any(|task| {
                waiting.contains(&task.id)
                    || task.threads.executing.as_ref().is_some_and(|thread| {
                        let runner = self.runners.get(&thread.id).map(|runner| runner.read(cx));
                        runner.is_some_and(|runner| runner.activity() == Some(Activity::Waiting))
                    })
            })
    }

    pub(super) fn bots_needing_operator(&self, cx: &App) -> usize {
        let waiting = self.waiting_on_me(cx);
        self.bots.iter().filter(|bot| self.bot_needs_operator(bot, &waiting, cx)).count()
    }

    pub(super) fn restore_worker(&mut self, thread: ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        if !self.workspace.has_threads_of(&thread.project) {
            self.workspace.set_threads(&thread.project, self.store.list(&thread.project));
        }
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
        self.restore_bot(bot, window, cx);
        self.restore_worker(thread, window, cx);
        self.save_settings();
    }

    /// The bots and their threads, in the sidebar.
    pub(super) fn render_bot_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let query = self.sidebar_query();
        let waiting = self.waiting_on_me(cx);
        let rows: Vec<_> = self
            .bots
            .iter()
            .filter_map(|bot| {
                let needs_user = self.bot_needs_operator(bot, &waiting, cx);
                self.render_bot_row(bot, &query, needs_user, cx)
            })
            .collect();
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .pl_3()
                    .pr_2()
                    .justify_between()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Bots"))
                    .child(
                        Button::new("new-bot")
                            .icon(icon(IconName::Plus, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("New bot")
                            .on_click(cx.listener(|this, _, window, cx| this.open_bot_form(window, cx))),
                    ),
            )
            .when(rows.is_empty(), |panel| {
                panel.child(div().px_3().py_2().text_color(theme.muted_foreground).child(if query.is_empty() {
                    "No bots"
                } else {
                    "No matching bots"
                }))
            })
            .children(rows)
            .into_any_element()
    }

    fn render_bot_row(&self, bot: &Bot, query: &str, needs_user: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let home = self.bot_store.home(&bot.id);
        let meta = self.workspace.thread(&home, &bot.thread);
        let busy = self.runners.get(&bot.thread).is_some_and(|runner| runner.read(cx).is_busy());
        let status = if needs_user {
            "Needs you".into()
        } else if busy {
            "Working".into()
        } else if let Some(meta) = meta {
            format!("Active {}", relative_time(now(), meta.updated))
        } else {
            "No activity yet".into()
        };
        let matching_bot = matches_query(query, &[&bot.name, &bot.purpose, &status, "Home thread"]);
        let tasks = self.bot_tasks(bot);
        let mut seen = std::collections::HashSet::new();
        let workers: Vec<_> = tasks
            .iter()
            .filter_map(|task| {
                let thread = task.threads.executing.as_ref()?;
                if !seen.insert((&thread.project, &thread.id)) {
                    return None;
                }
                let meta = self.workspace.thread(&thread.project, &thread.id);
                let name = meta.map_or(task.title.as_str(), |meta| &meta.title);
                if !matching_bot && !matches_query(query, &[&bot.name, name, &task.title, &path_name(&thread.project)])
                {
                    return None;
                }
                let selected = self.open_worker.as_ref() == Some(thread);
                let unread = super::notifications::thread_unread(&thread.project, &thread.id);
                let (glyph, color) = status_icon(task.status, cx);
                let id = bot.id.clone();
                let thread = thread.clone();
                Some(
                    h_flex()
                        .id(SharedString::from(format!("worker-{}", thread.id)))
                        .mx_1()
                        .pl_8()
                        .pr_2()
                        .h_8()
                        .gap_2()
                        .rounded_md()
                        .tab_index(0)
                        .cursor_pointer()
                        .when(selected, |row| row.bg(theme.sidebar_accent))
                        .hover(|style| style.bg(theme.sidebar_accent))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_bot_worker(&id, thread.clone(), window, cx);
                        }))
                        .child(icon(glyph, IconSize::Sm).text_color(color))
                        .child(div().flex_1().min_w_0().truncate().child(SharedString::from(name.to_owned())))
                        .when(unread, |row| row.child(super::notifications::unread_dot(cx))),
                )
            })
            .collect();
        if !matching_bot && workers.is_empty() {
            return None;
        }
        let selected = self.open_bot_id.as_deref() == Some(bot.id.as_str());
        let group = SidebarGroup::Bot(bot.id.clone());
        let open = self.group_open(&group);
        let bot_id = bot.id.clone();
        let home_id = bot.id.clone();
        let running = self.bot_workers(bot);
        let settings_open = self.bot_settings.as_ref().is_some_and(|settings| settings.bot() == bot.id);
        let (settings_id, menu_id, view) = (bot.id.clone(), bot.id.clone(), cx.weak_entity());
        Some(
            v_flex()
                .id(SharedString::from(format!("bot-{}", bot.id)))
                .gap_0p5()
                .child(
                    h_flex()
                        .mx_1()
                        .min_w_0()
                        .gap_1()
                        .rounded_md()
                        .when(selected && !open, |row| row.bg(theme.sidebar_accent))
                        .child(
                            Button::new("bot-threads-toggle")
                                .icon(icon(chevron(open), IconSize::Sm))
                                .ghost()
                                .small()
                                .tooltip(if open { "Collapse bot threads" } else { "Expand bot threads" })
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&group, cx))),
                        )
                        .child(
                            h_flex()
                                .id("open-bot")
                                .tab_index(0)
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .py_1()
                                .pr_2()
                                .rounded_md()
                                .cursor_pointer()
                                .hover(|style| style.bg(theme.sidebar_accent))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_bot(&bot_id, window, cx);
                                    this.bot_focus.focus(window, cx);
                                }))
                                .child(
                                    div()
                                        .flex_none()
                                        .size(IconSize::Xl.px())
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_md()
                                        .bg(theme.sidebar_accent)
                                        .text_color(theme.sidebar_accent_foreground)
                                        .child(icon(IconName::Bot, IconSize::Md)),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .truncate()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(SharedString::from(bot.name.clone())),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text(Text::Sm, cx)
                                                .text_color(if needs_user {
                                                    theme.warning
                                                } else {
                                                    theme.muted_foreground
                                                })
                                                .child(SharedString::from(status)),
                                        ),
                                )
                                .when(busy, |row| {
                                    row.child(orb("bot-running", OrbState::Working, OrbSize::Small).tint(theme.primary))
                                })
                                .child(
                                    div()
                                        .flex_none()
                                        .text(Text::Xs, cx)
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(format!("{running} running"))),
                                ),
                        )
                        .child(
                            Button::new("bot-settings")
                                .icon(icon(IconName::Settings, IconSize::Sm))
                                .ghost()
                                .small()
                                .selected(settings_open)
                                .tooltip("Bot settings")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_bot_settings(&settings_id, window, cx);
                                })),
                        )
                        .context_menu(move |menu, _, _| {
                            let (view, id) = (view.clone(), menu_id.clone());
                            let (delete_view, delete_id) = (view.clone(), id.clone());
                            menu.item(
                                PopupMenuItem::new("Settings").icon(icon(IconName::Settings, IconSize::Sm)).on_click(
                                    move |_, window, cx| {
                                        let _ = view.update(cx, |this, cx| this.open_bot_settings(&id, window, cx));
                                    },
                                ),
                            )
                            .separator()
                            .item(
                                PopupMenuItem::new("Delete")
                                    .icon(icon(IconName::Trash, IconSize::Sm))
                                    .danger()
                                    .on_click(move |_, window, cx| {
                                        // Let the menu dismiss and restore focus before opening the dialog.
                                        let (view, id) = (delete_view.clone(), delete_id.clone());
                                        window.defer(cx, move |window, cx| {
                                            let _ =
                                                view.update(cx, |this, cx| this.confirm_bot_delete(&id, window, cx));
                                        });
                                    }),
                            )
                        }),
                )
                .when(open, |panel| {
                    panel
                        .child(
                            h_flex()
                                .id("bot-home")
                                .mx_1()
                                .pl_8()
                                .pr_2()
                                .h_8()
                                .gap_2()
                                .rounded_md()
                                .tab_index(0)
                                .cursor_pointer()
                                .when(selected && self.open_worker.is_none() && !settings_open, |row| {
                                    row.bg(theme.sidebar_accent)
                                })
                                .hover(|style| style.bg(theme.sidebar_accent))
                                .on_click(cx.listener(move |this, _, window, cx| this.open_bot(&home_id, window, cx)))
                                .when(super::notifications::thread_unread(&home, &bot.thread), |row| {
                                    row.child(super::notifications::unread_dot(cx))
                                })
                                .child(icon(IconName::House, IconSize::Sm).text_color(theme.muted_foreground))
                                .child("Home thread"),
                        )
                        .children(workers)
                })
                .into_any_element(),
        )
    }

    /// The Bots side's part of the title bar.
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

    /// The Bots side's main area: the form, a bot's settings or thread, or a start.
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
