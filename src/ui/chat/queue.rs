//! The messages waiting for the agent, above the message box: queued while
//! a turn runs, or held after one failed or was stopped. Each can be taken
//! back to edit or removed before it goes; held ones can be resumed.

use gpui::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
    div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use super::{ChatView, TOOL_RADIUS};
use crate::runner::ThreadRunner;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::delivery::{Origin, Queued};

impl ChatView {
    /// Puts the waiting message `id` back in the message box, to edit it and
    /// send it again; only when the box is empty, so nothing is lost.
    fn edit_waiting(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.box_is_empty(cx) {
            return;
        }
        let Some(message) = self.runner.update(cx, |runner, cx| runner.take_waiting(id, cx)) else { return };
        self.restore_message(message, window, cx);
    }

    /// Puts `message` in the message box, with its files and images.
    pub(super) fn restore_message(&mut self, message: Queued, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_value(message.text, window, cx);
            input.focus(window, cx);
        });
        self.attach_paths(message.attachments.into_iter().chain(message.images), cx);
    }

    pub(super) fn box_is_empty(&self, cx: &gpui::App) -> bool {
        self.input.read(cx).value().trim().is_empty() && self.attachments.is_empty()
    }

    /// The messages waiting for the agent, while there are any.
    pub(super) fn render_waiting(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let thread = self.thread(cx);
        let waiting: Vec<Queued> = thread.waiting().cloned().collect();
        if waiting.is_empty() {
            return None;
        }
        let held = thread.is_held();
        let can_edit = self.box_is_empty(cx);
        let theme = cx.theme().clone();
        let header = h_flex()
            .gap_2()
            .text(Text::Sm, cx)
            .child(
                icon(if held { IconName::Pause } else { IconName::Clock }, IconSize::Sm)
                    .text_color(theme.muted_foreground),
            )
            .child(div().font_weight(FontWeight::MEDIUM).child(if held { "Held" } else { "Queued" }))
            .child(div().text_color(theme.muted_foreground).child(SharedString::from(waiting.len().to_string())))
            .child(div().flex_1())
            .when(held, |this| {
                this.child(
                    Button::new("resume")
                        .icon(icon(IconName::Play, IconSize::Sm))
                        .label("Resume")
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.runner.update(cx, ThreadRunner::resume))),
                )
            });
        let rows = waiting.into_iter().enumerate().map(|(index, message)| {
            let (edit_id, remove_id) = (message.id.clone(), message.id.clone());
            let from = match message.origin {
                Origin::User => None,
                Origin::Review => Some("Review"),
                Origin::Task => Some("Task"),
                Origin::Worker => Some("Worker"),
                Origin::Thread => Some("Another thread"),
                Origin::App => Some("Agent Hub"),
            };
            let attached = message.attachments.len() + message.images.len();
            h_flex()
                .id(("waiting", index))
                .gap_2()
                .min_h(px(28.))
                .text(Text::Sm, cx)
                .when_some(from, |this, from| {
                    this.child(div().flex_none().text_color(theme.muted_foreground).child(from))
                })
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(first_line(&message.text))))
                .when(attached > 0, |this| {
                    this.child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .text_color(theme.muted_foreground)
                            .child(icon(IconName::Paperclip, IconSize::Sm))
                            .child(SharedString::from(attached.to_string())),
                    )
                })
                .when(message.origin == Origin::User, |this| {
                    this.child(
                        Button::new(("edit-waiting", index))
                            .icon(icon(IconName::SquarePen, IconSize::Sm))
                            .ghost()
                            .small()
                            .disabled(!can_edit)
                            .tooltip(if can_edit { "Edit" } else { "Send or clear the message box first" })
                            .on_click(cx.listener(move |this, _, window, cx| this.edit_waiting(&edit_id, window, cx))),
                    )
                })
                .child(
                    Button::new(("remove-waiting", index))
                        .icon(icon(IconName::X, IconSize::Sm))
                        .ghost()
                        .small()
                        .tooltip("Remove")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.runner.update(cx, |runner, cx| runner.take_waiting(&remove_id, cx));
                        })),
                )
        });
        Some(
            v_flex()
                .gap_1()
                .px_3()
                .py_2()
                .rounded(px(TOOL_RADIUS))
                .border_1()
                .border_color(if held { theme.warning } else { theme.border })
                .child(header)
                .children(rows),
        )
    }
}

impl ChatView {
    /// The usage limit that holds the thread, while one does: when it goes on, and a way to go on now.
    pub(super) fn render_paused(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let thread = self.thread(cx);
        let pause = thread.pause()?;
        let agent = thread.agent_kind().map_or("The agent", |kind| kind.name());
        let theme = cx.theme().clone();
        let now = crate::clock::now();
        let when: SharedString = match pause.until {
            Some(until) => format!(
                "{agent}'s usage limit · resumes at {} (in {})",
                crate::usage::clock_time(until, now),
                crate::usage::span(until - now)
            )
            .into(),
            None => format!("{agent}'s usage limit · resumes when it resets").into(),
        };
        Some(
            h_flex()
                .id("paused")
                .gap_2()
                .px_3()
                .min_h(px(36.))
                .rounded(px(TOOL_RADIUS))
                .border_1()
                .border_color(theme.warning)
                .text(Text::Sm, cx)
                .child(icon(IconName::Pause, IconSize::Sm).text_color(theme.warning))
                .child(div().font_weight(FontWeight::MEDIUM).child("Paused"))
                .child(div().flex_1().min_w_0().truncate().text_color(theme.muted_foreground).child(when))
                .child(
                    Button::new("resume-now")
                        .icon(icon(IconName::Play, IconSize::Sm))
                        .label("Resume now")
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.runner.update(cx, ThreadRunner::resume))),
                ),
        )
    }
}

/// The first line of `text`, to show a message on one row.
fn first_line(text: &str) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty()).unwrap_or_default().trim();
    if text.trim().lines().nth(1).is_some() { format!("{line}…") } else { line.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_first_line() {
        assert_eq!(first_line("Fix it"), "Fix it");
        assert_eq!(first_line("\nFix it\nand test it"), "Fix it…");
    }
}
