//! A bot's panel, beside its thread: its workers (the tasks it made or
//! owns, and the threads working on them), its automations and its memory.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use super::board::{assignee_mark, status_icon};
use super::workspace::WorkspaceView;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::bots::{Bot, MEMORY_CAP};
use ar_tasks::{Actor, Assignee, Task};

const WIDTH: f32 = 360.;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BotTab {
    #[default]
    Workers,
    Automations,
    Memory,
}

impl WorkspaceView {
    /// The tasks the bot made or owns, open ones first.
    fn bot_tasks(&self, bot: &Bot) -> Vec<Task> {
        let actor = Actor::Bot { id: bot.id.clone() };
        let assignee = Assignee::Bot { id: bot.id.clone() };
        let mut tasks: Vec<Task> = self
            .tasks
            .tasks()
            .all()
            .filter(|task| task.created_by == actor || task.assignee == assignee)
            .cloned()
            .collect();
        tasks.sort_by_key(|task| (!task.is_open(), std::cmp::Reverse(task.updated)));
        tasks
    }

    pub(super) fn render_bot_panel(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let tab = |id: &'static str, label: &'static str, which: BotTab, cx: &mut Context<Self>| {
            Button::new(id).label(label).ghost().small().selected(self.bot_tab == which).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.bot_tab = which;
                    cx.notify();
                },
            ))
        };
        let body = match self.bot_tab {
            BotTab::Workers => self.render_bot_workers(bot, cx),
            BotTab::Automations => render_bot_automations(cx),
            BotTab::Memory => self.render_bot_memory(bot, cx),
        };
        v_flex()
            .w(px(WIDTH))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .child(tab("bot-workers", "Workers", BotTab::Workers, cx))
                    .child(tab("bot-automations", "Automations", BotTab::Automations, cx))
                    .child(tab("bot-memory", "Memory", BotTab::Memory, cx)),
            )
            .child(div().id("bot-panel").flex_1().min_h_0().overflow_y_scrollbar().child(body))
            .into_any_element()
    }

    fn render_bot_workers(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let tasks = self.bot_tasks(bot);
        let running = self.bot_workers(bot);
        let rows: Vec<AnyElement> = tasks
            .iter()
            .map(|task| {
                let (glyph, color) = status_icon(task.status, cx);
                let id = task.id;
                let working = task
                    .threads
                    .executing
                    .as_ref()
                    .and_then(|thread| self.runners.get(&thread.id))
                    .is_some_and(|runner| runner.read(cx).is_busy());
                h_flex()
                    .id(SharedString::from(format!("bot-task-{id}")))
                    .px_3()
                    .py_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.sidebar_accent))
                    .on_click(cx.listener(move |this, _, window, cx| this.select_task(id, window, cx)))
                    .child(icon(glyph, IconSize::Sm).text_color(color))
                    .child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(id.to_string())),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(task.title.clone())))
                    .when(working, |this| this.child(icon(IconName::Loader, IconSize::Sm).text_color(theme.primary)))
                    .children(
                        assignee_mark(&task.assignee).map(|mark| div().text_color(theme.muted_foreground).child(mark)),
                    )
                    .into_any_element()
            })
            .collect();
        v_flex()
            .p_2()
            .gap_0p5()
            .text(Text::Sm, cx)
            .child(
                div()
                    .px_3()
                    .pb_1()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(format!("{running} of {} running", bot.max_workers))),
            )
            .when(rows.is_empty(), |this| {
                this.child(div().px_3().py_2().text_color(theme.muted_foreground).child("No tasks yet"))
            })
            .children(rows)
            .into_any_element()
    }

    fn render_bot_memory(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let files = self.bot_store.memory_files(&bot.id);
        let (_, cut) = self.bot_store.memory_index(&bot.id);
        let folder = self.bot_store.memory_dir(&bot.id);
        v_flex()
            .p_2()
            .gap_0p5()
            .text(Text::Sm, cx)
            .when(cut, |this| {
                this.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .text_color(theme.warning)
                        .child(icon(IconName::TriangleAlert, IconSize::Sm))
                        .child(SharedString::from(format!(
                            "MEMORY.md is over {} KB; sessions see its start",
                            MEMORY_CAP / 1024
                        ))),
                )
            })
            .children(files.into_iter().enumerate().map(|(index, (name, size))| {
                let path = folder.join(&name);
                h_flex()
                    .id(("memory-file", index))
                    .px_3()
                    .py_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.sidebar_accent))
                    .on_click(move |_, _, cx| cx.open_with_system(&path))
                    .child(icon(IconName::File, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(name == "MEMORY.md", |this| this.font_weight(FontWeight::SEMIBOLD))
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(size_label(size))),
                    )
            }))
            .into_any_element()
    }
}

/// The bot's automations.
fn render_bot_automations(cx: &mut Context<WorkspaceView>) -> AnyElement {
    let theme = cx.theme().clone();
    v_flex()
        .p_2()
        .text(Text::Sm, cx)
        .child(div().px_3().py_2().text_color(theme.muted_foreground).child("No automations"))
        .into_any_element()
}

/// A file size the short way: 812 B, 4.2 KB.
fn size_label(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        _ => format!("{:.1} KB", f64::from(u32::try_from(bytes).unwrap_or(u32::MAX)) / 1024.),
    }
}
