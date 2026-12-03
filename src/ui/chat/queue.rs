//! The messages waiting for the agent, above the message box: sent while a
//! turn runs and not taken in yet, or held after a turn failed or was
//! stopped. Each shows on one line, the user's joined into one, and can be
//! removed before it goes; Up in an empty message box takes the user's back
//! to edit. Held ones can be resumed.

use gpui::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::{ChatView, TOOL_RADIUS};
use crate::runner::ThreadRunner;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::delivery::{Origin, Queued};

impl ChatView {
    /// Puts the user's waiting message back in the message box, to edit it
    /// and send it again; only when the box is empty, so nothing is lost.
    /// False when there's none.
    pub(super) fn edit_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.box_is_empty(cx) {
            return false;
        }
        let Some(message) = self.runner.update(cx, ThreadRunner::take_user_waiting) else { return false };
        self.restore_message(message, window, cx);
        true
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

    /// The messages waiting for the agent, a line each, while there are any.
    pub(super) fn render_waiting(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let thread = self.thread(cx);
        let waiting = thread.waiting();
        if waiting.is_empty() {
            return None;
        }
        let held = thread.is_held();
        let theme = cx.theme().clone();
        let rows = waiting.into_iter().enumerate().map(|(index, message)| {
            let from = match message.origin {
                Origin::User => None,
                Origin::Review => Some("Review"),
                Origin::Task => Some("Task"),
                Origin::Worker => Some("Worker"),
                Origin::Thread => Some("Another thread"),
                Origin::App | Origin::Handoff => Some("Agent Hub"),
            };
            let attached = message.attachments.len() + message.images.len();
            let user = message.origin == Origin::User;
            let id = message.id.clone();
            h_flex()
                .id(("waiting", index))
                .gap_2()
                .pl_3()
                .min_h(px(28.))
                .text(Text::Sm, cx)
                .text_color(theme.muted_foreground)
                .when(user, |this| this.tooltip(|window, cx| Tooltip::new("Up to edit").build(window, cx)))
                // Held after a failed or stopped turn: they wait for the user to go on.
                .when(held && index == 0, |this| {
                    this.child(icon(IconName::Pause, IconSize::Sm).flex_none().text_color(theme.warning))
                })
                .when_some(from, |this, from| this.child(div().flex_none().font_weight(FontWeight::MEDIUM).child(from)))
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(one_line(&message.text))))
                .when(attached > 0, |this| {
                    this.child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(icon(IconName::Paperclip, IconSize::Sm))
                            .child(SharedString::from(attached.to_string())),
                    )
                })
                .when(held && index == 0, |this| {
                    this.child(
                        Button::new("resume")
                            .icon(icon(IconName::Play, IconSize::Sm))
                            .label("Resume")
                            .ghost()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.runner.update(cx, ThreadRunner::resume))),
                    )
                })
                .child(
                    Button::new(("remove-waiting", index))
                        .icon(icon(IconName::X, IconSize::Sm))
                        .ghost()
                        .small()
                        .tooltip("Remove")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.runner.update(cx, |runner, cx| {
                                if user {
                                    runner.take_user_waiting(cx);
                                } else {
                                    runner.take_waiting(&id, cx);
                                }
                            });
                        })),
                )
        });
        Some(v_flex().children(rows))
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

/// `text` on one line, its lines one after the other, to show a message in a row.
fn one_line(text: &str) -> String {
    text.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_a_message_on_one_line() {
        assert_eq!(one_line("Fix it"), "Fix it");
        assert_eq!(one_line("\nFix it\n\nand test it "), "Fix it and test it");
    }
}
