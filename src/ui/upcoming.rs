//! A bot's Upcoming, beside its thread: the automations it has runs to come
//! from, the timed ones by their next run, then those waiting for an event,
//! and the paused ones muted below. Read live from the data (the `automation`
//! entities the workspace follows); pausing, resuming, running now and
//! deleting go through the bot's automation store, as its `automation_*`
//! tools do (from a row's context menu). A click on a row opens its details
//! in a popover: what it does, its schedule, its next run and its latest
//! runs (which the workspace follows too). With none to come there's no panel.

use std::cell::Cell;
use std::fmt::Write as _;

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, RenderOnce,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::popover::Popover;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Selectable, WindowExt as _, h_flex, v_flex};
use jiff::tz::TimeZone;

use super::chat::ChatView;
use super::repo_settings::badge;
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::icons::{IconName, icon};
use crate::ui::resize_handle::{Split, workspace_width};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::automations::{Action, Automation, Run, Trigger, Upcoming, event_words, schedule_words, upcoming_held};
use ar_store::bots::Bot;
use ar_store::threads::relative_time;
use ar_store::ui_state::Pane;

/// How many of an automation's latest runs its details list.
pub(super) const RECENT_RUNS: usize = 3;

impl WorkspaceView {
    /// What bot `bot` has coming, as its Upcoming lists it.
    fn upcoming_of(&self, bot: &str, cx: &App) -> Vec<Upcoming> {
        let all = self.automations.read(cx).get();
        let mine = all.iter().filter(|stored| stored.bot == bot).map(|stored| stored.automation.clone());
        let held = self.paused_bots.contains(bot);
        upcoming_held(mine, now(), &TimeZone::system(), held)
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
        let split = Split::panel(Pane::BotUpcoming, px(300.), workspace_width(window, cx), window, cx);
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

    /// One automation of the list: its name, when it runs and how many runs
    /// it has left. A click opens its details; its right-click menu acts on it.
    fn render_upcoming_row(&self, bot: &Bot, index: usize, item: &Upcoming, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let automation = &item.automation;
        let key = format!("{}/{}", bot.id, automation.id);
        let open = self.upcoming_popover.as_ref() == Some(&key);
        let paused = !automation.enabled;
        let (run, pause, delete) = (automation.clone(), automation.clone(), automation.clone());
        let (run_bot, pause_bot, delete_bot) = (bot.clone(), bot.clone(), bot.clone());
        let view = cx.weak_entity();
        let when = match automation.runs_left() {
            Some(1) => format!("{} · 1 run left", item.when),
            Some(left) => format!("{} · {left} runs left", item.when),
            None => item.when.clone(),
        };
        let row = v_flex()
            .id(("upcoming-row", index))
            .role(gpui::Role::ListItem)
            .w_full()
            .px_2()
            .py_1p5()
            .gap_0p5()
            .rounded(theme.radius)
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary))
            .when(open, |this| this.bg(theme.secondary))
            .when(paused, |this| this.opacity(0.6))
            .child(
                h_flex().gap_2().text(Text::Sm, cx).child(
                    div()
                        .id(("upcoming-name", index))
                        .role(gpui::Role::Label)
                        .aria_value(automation.name.clone())
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(SharedString::from(automation.name.clone())),
                ),
            )
            .when_some(automation.action.script_label(), |this, label| {
                this.child(
                    div()
                        .id(("upcoming-runs", index))
                        .role(gpui::Role::Label)
                        .aria_value(format!("Runs {label}"))
                        .truncate()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(format!("Runs {label}"))),
                )
            })
            .child(
                div()
                    .id(("upcoming-when", index))
                    .role(gpui::Role::Label)
                    .aria_value(when.clone())
                    // One line, as the name: a long day's words ("Tomorrow") mustn't move the rows.
                    .truncate()
                    .text(Text::Xs, cx)
                    .text_color(if item.missed { theme.warning } else { theme.muted_foreground })
                    .child(SharedString::from(when)),
            );
        let (toggled, details) = (cx.entity(), cx.entity());
        let (details_bot, details_id) = (bot.id.clone(), automation.id.clone());
        let popover = Popover::new(("upcoming-popover", index))
            .anchor(gpui::Anchor::TopRight)
            .open(open)
            .trigger_style(gpui::StyleRefinement::default().w_full())
            .on_open_change(move |opened, _, cx| {
                let key = key.clone();
                toggled.update(cx, |this, cx| {
                    if *opened {
                        this.upcoming_popover = Some(key);
                    } else if this.upcoming_popover.as_ref() == Some(&key) {
                        this.upcoming_popover = None;
                    }
                    cx.notify();
                });
            })
            .trigger(RowTrigger(row.into_any_element()))
            .content(move |_, window, cx| {
                details.read(cx).render_upcoming_details(&details_bot, &details_id, window, cx)
            });
        div()
            .id(("upcoming-item", index))
            .w_full()
            .child(popover)
            .context_menu(move |menu, _, _| {
                let (run, run_bot, view) = (run.clone(), run_bot.clone(), view.clone());
                let (pause, pause_bot, pause_view) = (pause.clone(), pause_bot.clone(), view.clone());
                let (delete, delete_bot, delete_view) = (delete.clone(), delete_bot.clone(), view.clone());
                menu.when(!paused, |menu| {
                    menu.item(PopupMenuItem::new("Run now").icon(icon(IconName::FastForward, IconSize::Sm)).on_click(
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.run_automation(&run_bot, &run, None, cx));
                        },
                    ))
                })
                .item(
                    PopupMenuItem::new(if paused { "Resume" } else { "Pause" })
                        .icon(icon(if paused { IconName::Play } else { IconName::Pause }, IconSize::Sm))
                        .on_click(move |_, _, cx| {
                            let _ = pause_view
                                .update(cx, |this, cx| this.pause_automation(&pause_bot, &pause.id, pause.enabled, cx));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Delete…").icon(icon(IconName::Trash, IconSize::Sm)).danger().on_click(
                        move |_, window, cx| {
                            // Let the menu dismiss and restore focus before opening the dialog.
                            let (view, bot, delete) = (delete_view.clone(), delete_bot.clone(), delete.clone());
                            window.defer(cx, move |window, cx| {
                                let _ =
                                    view.update(cx, |_, cx| Self::confirm_automation_delete(&bot, &delete, window, cx));
                            });
                        },
                    ),
                )
            })
            .into_any_element()
    }

    /// The details of automation `id` of bot `bot`, in its row's popover: what
    /// it does, its schedule, its next run, its runs so far and its latest ones.
    fn render_upcoming_details(&self, bot: &str, id: &str, window: &Window, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let Some(item) = self.upcoming_of(bot, cx).into_iter().find(|item| item.automation.id == id) else {
            return div().into_any_element();
        };
        let automation = &item.automation;
        let now = now();
        let runs = self.automation_runs.read(cx).get().get(&format!("{bot}/{id}")).cloned().unwrap_or_default();
        let (doing, what, purpose) = match &automation.action {
            Action::Message { text } => ("Sends the bot:", text.clone(), None),
            Action::CreateTask { title, purpose, .. } => {
                ("Makes a task:", title.clone(), Some(purpose.clone()).filter(|purpose| !purpose.is_empty()))
            }
            Action::RunScript { args, timeout_minutes, .. } => {
                let label = automation.action.script_label().unwrap_or_default();
                let command = std::iter::once(label).chain(args.iter().cloned()).collect::<Vec<_>>().join(" ");
                let limit = timeout_minutes.unwrap_or(ar_store::automations::DEFAULT_TIMEOUT);
                ("Runs the script:", command, Some(format!("Stopped and failed after {limit}m")))
            }
        };
        let schedule = match &automation.trigger {
            Trigger::On { event } => event_words(event),
            // A one-off reads `at 2026-12-14 17:20`, as written.
            Trigger::Once { .. } => {
                let words = schedule_words(&automation.trigger, &TimeZone::system());
                words.strip_prefix("at ").map_or(words.clone(), |at| format!("At {at}"))
            }
            trigger => schedule_words(trigger, &TimeZone::system()),
        };
        // A timed one that's on runs next as its row says; a paused one doesn't.
        let next = (automation.enabled && !matches!(automation.trigger, Trigger::On { .. }))
            .then(|| (item.when.clone(), item.missed));
        let mut so_far = format!("{} so far", automation.runs);
        if let Some(left) = automation.runs_left() {
            let _ = write!(so_far, " · {left} left");
        }
        if let Some(last) = automation.last_run {
            let _ = write!(so_far, " · last {}", ago(now, last));
        }
        let field = |name: &'static str, value: AnyElement| {
            v_flex()
                .gap_0p5()
                .child(
                    div()
                        .id(name)
                        .role(gpui::Role::Label)
                        .aria_value(name)
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(name),
                )
                .child(value)
                .into_any_element()
        };
        let value = |id: &'static str, text: String, color: gpui::Hsla| {
            div()
                .id(id)
                .role(gpui::Role::Label)
                .aria_value(text.clone())
                .text_color(color)
                .child(SharedString::from(text))
                .into_any_element()
        };
        let what = v_flex()
            .gap_0p5()
            .child(value("upcoming-detail-what", what, theme.foreground))
            .when_some(purpose, |this, purpose| {
                this.child(
                    div()
                        .id("upcoming-detail-purpose")
                        .role(gpui::Role::Label)
                        .aria_value(purpose.clone())
                        .line_clamp(4)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(purpose)),
                )
            })
            .into_any_element();
        let history: Vec<AnyElement> =
            runs.iter().enumerate().map(|(index, run)| render_run(index, run, now, cx)).collect();
        v_flex()
            .id("upcoming-details")
            .w(px(320.).min(window.viewport_size().width - px(32.)))
            .gap_3()
            .text(Text::Sm, cx)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .id("upcoming-detail-name")
                            .role(gpui::Role::Heading)
                            .aria_label(automation.name.clone())
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::MEDIUM)
                            .child(SharedString::from(automation.name.clone())),
                    )
                    .when(!automation.enabled, |this| this.child(badge("Paused", cx))),
            )
            .child(field(doing, what))
            .child(field("Schedule", value("upcoming-detail-schedule", schedule, theme.foreground)))
            .when_some(next, |this, (when, missed)| {
                let color = if missed { theme.warning } else { theme.foreground };
                this.child(field("Next run", value("upcoming-detail-next", when, color)))
            })
            .child(field("Runs", value("upcoming-detail-runs", so_far, theme.foreground)))
            .when(!history.is_empty(), |this| {
                this.child(field("Recent runs", v_flex().gap_0p5().children(history).into_any_element()))
            })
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

/// One of an automation's latest runs: how long ago, and what happened.
fn render_run(index: usize, run: &Run, now: i64, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let when = ago(now, run.at);
    let failed = run.outcome.starts_with("Failed");
    let outcome = div()
        .flex_1()
        .min_w_0()
        .text_color(if failed { theme.danger } else { theme.foreground })
        .child(SharedString::from(run.outcome.clone()));
    // What a script wrote last, under how it went.
    let output = run.output.iter().enumerate().map(|(line, text)| {
        div()
            .id(("upcoming-detail-output", index * 100 + line))
            .role(gpui::Role::Label)
            .aria_value(text.clone())
            .text(Text::Xs, cx)
            .text_color(theme.muted_foreground)
            .truncate()
            .child(SharedString::from(text.clone()))
    });
    v_flex()
        .id(("upcoming-detail-run", index))
        .role(gpui::Role::Label)
        .aria_value(format!("{when}: {}", run.outcome))
        .child(
            h_flex()
                .gap_2()
                .child(div().w(px(64.)).flex_none().text_color(theme.muted_foreground).child(SharedString::from(when)))
                .child(outcome),
        )
        .when(!run.output.is_empty(), |this| this.child(v_flex().pl(px(72.)).children(output)))
        .into_any_element()
}

/// How long ago `then` was: `now`, `5m ago`.
fn ago(now: i64, then: i64) -> String {
    match relative_time(now, then) {
        just if just == "now" => just,
        ago => format!("{ago} ago"),
    }
}

/// A row as a popover's trigger: the row shows itself open, so the
/// popover's open mark on its trigger changes nothing.
#[derive(IntoElement)]
struct RowTrigger(AnyElement);

impl RenderOnce for RowTrigger {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.0
    }
}

impl Selectable for RowTrigger {
    fn selected(self, _: bool) -> Self {
        self
    }

    fn is_selected(&self) -> bool {
        false
    }
}
