//! A bot's Upcoming, beside its thread: the automations it has runs to come
//! from, the timed ones by their next run, then those waiting for an event,
//! and the paused ones muted below. Read live from the data (the `automation`
//! entities the workspace follows); pausing, resuming, running now and
//! deleting go through the bot's automation store, as its `automation_*`
//! tools do. With none to come there's no panel.

use std::cell::Cell;

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use jiff::tz::TimeZone;

use super::chat::ChatView;
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::icons::{IconName, icon};
use crate::ui::resize_handle::{Split, workspace_width};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::automations::{Action, Automation, Trigger, Upcoming, upcoming};
use ar_store::bots::Bot;
use ar_store::ui_state::Pane;

impl WorkspaceView {
    /// What bot `bot` has coming, as its Upcoming lists it.
    fn upcoming_of(&self, bot: &str, cx: &App) -> Vec<Upcoming> {
        let all = self.automations.read(cx).get();
        let mine = all.iter().filter(|stored| stored.bot == bot).map(|stored| stored.automation.clone());
        upcoming(mine, now(), &TimeZone::system())
    }

    /// The bot's own thread, with its Upcoming beside it when it has
    /// automations to come, and the processes its thread started under it.
    pub(super) fn render_bot_thread(
        &self,
        bot: &Bot,
        chat: Entity<ChatView>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let list = self.upcoming_of(&bot.id, cx);
        let processes = chat.read(cx).processes().clone();
        let has_processes = !processes.read(cx).is_empty(cx);
        // A review beside the chat takes the right side, which the chat keeps to itself.
        let reading = chat.read(cx).review().is_some();
        let thread = div().flex_1().min_w_0().h_full().child(chat);
        if reading || (list.is_empty() && !has_processes) {
            return thread.into_any_element();
        }
        let theme = cx.theme().clone();
        let split = Split::panel(Pane::BotUpcoming, gpui::px(300.), workspace_width(window, cx), window, cx);
        let rows: Vec<AnyElement> =
            list.iter().enumerate().map(|(index, item)| self.render_upcoming_row(bot, index, item, cx)).collect();
        h_flex()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(thread)
            .child(
                v_flex()
                    .id("bot-upcoming")
                    .w(split.width)
                    .flex_none()
                    .h_full()
                    .p_2()
                    .gap_0p5()
                    .border_l_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .overflow_y_scrollbar()
                    .when(!list.is_empty(), |column| {
                        column.child(
                            h_flex()
                                .id("upcoming-heading")
                                .role(gpui::Role::Heading)
                                .aria_label("Upcoming")
                                .h_8()
                                .px_2()
                                .font_weight(FontWeight::MEDIUM)
                                .text(Text::Sm, cx)
                                .text_color(theme.muted_foreground)
                                .child("Upcoming"),
                        )
                    })
                    .children(rows)
                    .when(has_processes, |column| {
                        column.child(div().when(!list.is_empty(), gpui::Styled::pt_3).child(processes))
                    }),
            )
            .child(split.handle(window, cx, None))
            .into_any_element()
    }

    /// One automation of the list: its mark and name, when it runs and how
    /// many runs it has left, with what it does once opened.
    fn render_upcoming_row(&self, bot: &Bot, index: usize, item: &Upcoming, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let automation = &item.automation;
        let key = format!("{}/{}", bot.id, automation.id);
        let open = self.upcoming_open.contains(&key);
        let paused = !automation.enabled;
        let group = SharedString::from(format!("upcoming-{index}"));
        let mark = match automation.trigger {
            Trigger::Once { .. } => IconName::CalendarClock,
            Trigger::Every { .. } | Trigger::Cron { .. } => IconName::Repeat,
            Trigger::On { .. } => IconName::Zap,
        };
        let action = |id: &'static str, glyph: IconName, tip: &'static str| {
            Button::new((id, index))
                .icon(icon(glyph, IconSize::Sm))
                .ghost()
                .small()
                .tooltip(tip)
                .accessibility_label(tip)
        };
        let (run, pause, delete) = (automation.clone(), automation.clone(), automation.clone());
        let (run_bot, pause_bot, delete_bot) = (bot.clone(), bot.clone(), bot.clone());
        let actions = h_flex()
            .gap_0p5()
            .flex_none()
            .when(!open, |this| this.opacity(0.).group_hover(group.clone(), |style| style.opacity(1.)))
            .when(!paused, |this| {
                this.child(action("upcoming-run", IconName::FastForward, "Run now").on_click(cx.listener(
                    move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.run_automation(&run_bot, &run, None, cx);
                    },
                )))
            })
            .child(
                action(
                    "upcoming-pause",
                    if paused { IconName::Play } else { IconName::Pause },
                    if paused { "Resume" } else { "Pause" },
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.pause_automation(&pause_bot, &pause.id, pause.enabled, cx);
                })),
            )
            .child(action("upcoming-delete", IconName::Trash, "Delete").on_click(cx.listener(
                move |_, _, window, cx| {
                    cx.stop_propagation();
                    Self::confirm_automation_delete(&delete_bot, &delete, window, cx);
                },
            )));
        let when = match automation.runs_left() {
            Some(1) => format!("{} · 1 run left", item.when),
            Some(left) => format!("{} · {left} runs left", item.when),
            None => item.when.clone(),
        };
        let what = open.then(|| render_what(automation, cx));
        let toggled = key.clone();
        v_flex()
            .id(("upcoming-row", index))
            .role(gpui::Role::ListItem)
            .group(group)
            .px_2()
            .py_1p5()
            .gap_0p5()
            .rounded(theme.radius)
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary))
            .when(open, |this| this.bg(theme.secondary))
            .when(paused, |this| this.opacity(0.6))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.upcoming_open.remove(&toggled) {
                    this.upcoming_open.insert(toggled.clone());
                }
                cx.notify();
            }))
            .child(
                h_flex()
                    .gap_2()
                    .text(Text::Sm, cx)
                    .child(icon(mark, IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                    .child(
                        div()
                            .id(("upcoming-name", index))
                            .role(gpui::Role::Label)
                            .aria_value(automation.name.clone())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(SharedString::from(automation.name.clone())),
                    )
                    .child(actions),
            )
            .child(
                div()
                    .id(("upcoming-when", index))
                    .role(gpui::Role::Label)
                    .aria_value(when.clone())
                    // One line, as the name: a long day's words ("Tomorrow") mustn't move the rows.
                    .truncate()
                    .pl_6()
                    .text(Text::Xs, cx)
                    .text_color(if item.missed { theme.warning } else { theme.muted_foreground })
                    .child(SharedString::from(when)),
            )
            .children(what)
            .into_any_element()
    }

    /// Pauses automation `id` of `bot`, or resumes it, as `automation_pause` does.
    fn pause_automation(&mut self, bot: &Bot, id: &str, pause: bool, cx: &mut Context<Self>) {
        if let Err(err) = self.automations_of(bot).update(id, |automation| automation.enabled = !pause) {
            tracing::error!("Could not change the automation {id}: {err}");
        }
        cx.notify();
    }

    /// Asks before deleting `automation` of `bot`, as `automation_delete` does.
    fn confirm_automation_delete(bot: &Bot, automation: &Automation, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.weak_entity();
        let (bot, id, name) = (bot.clone(), automation.id.clone(), SharedString::from(automation.name.clone()));
        let cancel_focus = cx.focus_handle();
        let first_render = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first_render.replace(false) {
                cancel_focus.focus(window, cx);
            }
            let (view, bot, id) = (view.clone(), bot.clone(), id.clone());
            dialog
                .title("Delete automation?")
                .centered()
                .close_button(false)
                .on_ok(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| {
                        if let Err(err) = this.automations_of(&bot).remove(&id) {
                            tracing::error!("Could not delete the automation {id}: {err}");
                        }
                        cx.notify();
                    });
                    true
                })
                .child(
                    v_flex()
                        .gap_2()
                        .text(Text::Sm, cx)
                        .child(div().text(Text::Base, cx).font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                        .child(div().text_color(cx.theme().muted_foreground).child("It won't run again.")),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("cancel-delete-automation")
                                .label("Cancel")
                                .track_focus(&cancel_focus)
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(Button::new("confirm-delete-automation").label("Delete").danger().on_click(
                            |_, window, cx| {
                                window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                            },
                        )),
                )
        });
    }
}

/// What a run of `automation` does: the message it sends the bot, or the task it makes.
fn render_what(automation: &Automation, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (label, text) = match &automation.action {
        Action::Message { text } => ("Message", text.clone()),
        Action::CreateTask { title, purpose, .. } if purpose.is_empty() => ("Task", title.clone()),
        Action::CreateTask { title, purpose, .. } => ("Task", format!("{title}\n\n{purpose}")),
    };
    v_flex()
        .pl_6()
        .pt_1()
        .gap_0p5()
        .text(Text::Sm, cx)
        .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(label))
        .child(
            div()
                .id("upcoming-what")
                .role(gpui::Role::Label)
                .aria_value(text.clone())
                .text_color(theme.foreground)
                .child(SharedString::from(text)),
        )
        .into_any_element()
}
