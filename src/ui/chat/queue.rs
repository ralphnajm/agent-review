//! The operator's queued messages; what the app delivers itself waits out of sight.
//! Up takes back the operator's message for editing. A held queue can resume.

use gpui::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::{ChatView, TOOL_RADIUS};
use crate::runner::{ContinueWith, ThreadRunner};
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
        self.set_message(message.text, &message.attachments, &message.images, window, cx);
        self.input.update(cx, |input, cx| input.focus(window, cx));
        self.draft_changed(cx);
    }

    /// Whether nothing is written: what's attached is in the text.
    pub(super) fn box_is_empty(&self, cx: &gpui::App) -> bool {
        self.input.read(cx).value().trim().is_empty()
    }

    /// The messages the user queued for the agent, a line each, while there
    /// are any. What the app delivers itself waits out of sight.
    pub(super) fn render_waiting(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let thread = self.thread(cx);
        let waiting = thread.queued();
        if waiting.is_empty() {
            return None;
        }
        let held = thread.is_held();
        let theme = cx.theme().clone();
        let resume = |id| {
            Button::new(id)
                .icon(icon(IconName::Play, IconSize::Sm))
                .label("Resume")
                .ghost()
                .small()
                .on_click(cx.listener(|this, _, _, cx| this.runner.update(cx, ThreadRunner::resume)))
        };
        let view = cx.entity();
        let scratch = thread.scratch();
        let rows = waiting.into_iter().enumerate().map(|(index, message)| {
            // Its images show as chips where its text refers to them, as when it's sent.
            let text = one_line(&message.text);
            let links = super::items::message_links(&text, &message.images, self.folder.read(cx));
            let referenced: Vec<usize> =
                super::attached::references(&text).into_iter().map(|(_, number)| number).collect();
            let unreferenced = (1..=message.images.len()).filter(|number| !referenced.contains(number)).count();
            let attached = message.attachments.len() + unreferenced;
            let shown = if links.is_empty() {
                div().flex_1().min_w_0().truncate().child(SharedString::from(text)).into_any_element()
            } else {
                let gallery = super::attached::gallery(&message.images, &scratch).into();
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        super::links::selectable_links(("waiting-text", index), &text, &links, &[], gallery, &view)
                            .max_lines(1),
                    )
                    .into_any_element()
            };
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
                .when(!user, |this| this.child(div().flex_none().font_weight(FontWeight::MEDIUM).child("Review")))
                .child(shown)
                .when(attached > 0, |this| {
                    this.child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(icon(IconName::Paperclip, IconSize::Sm))
                            .child(SharedString::from(attached.to_string())),
                    )
                })
                .when(held && index == 0, |this| this.child(resume("resume")))
                .child(
                    Button::new(("remove-waiting", index))
                        .icon(icon(IconName::X, IconSize::Sm))
                        .ghost()
                        .small()
                        .accessibility_label("Remove queued message")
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
    /// The usage limit that holds the thread, while one does: why its agent
    /// is out and until when, and the ways to go on now: with another agent
    /// that has room by routing's rules (named when there's one, else the
    /// picker), or trying the same again. Nothing moves until someone asks.
    /// Someone's pause says who paused it and why, with Resume.
    pub(super) fn render_paused(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let thread = self.thread(cx);
        let pause = thread.pause()?.clone();
        let agent = thread.agent_kind().map_or("The agent", |kind| kind.name());
        let theme = cx.theme().clone();
        let now = crate::clock::now();
        // When the limit resets: as the pause has it, or as the agent's usage said since.
        let until = pause.until.or_else(|| {
            let (book, kind) =
                (crate::usage::UsageBook::global(cx).filter(|_| pause.is_limit())?, thread.agent_kind()?);
            book.read(cx).status(kind)?.limited_until(now)
        });
        let thread_ref = ar_tasks::ThreadRef { project: self.cwd.clone(), id: self.id.clone() };
        let limit = self
            .workspace
            .as_ref()
            .and_then(gpui::WeakEntity::upgrade)
            .and_then(|workspace| workspace.read(cx).limit_pause(&thread_ref, cx));
        let when: SharedString = match (&pause.by, until) {
            (None, _) if limit.is_some() => {
                let reason = limit.as_ref().map_or_default(|limit| limit.reason.clone());
                format!("{reason}.").into()
            }
            (Some(by), until) => {
                let why = by.reason.as_ref().map_or_default(|reason| format!(": {reason}"));
                let until = until.map_or_default(|until| format!(" · until {}", crate::usage::clock_time(until, now)));
                format!("by {}{why}{until}", by.name).into()
            }
            (None, Some(until)) => format!(
                "{agent} is out until {} (in {})",
                crate::usage::clock_time(until, now),
                crate::usage::span(until - now)
            )
            .into(),
            (None, None) => format!("{agent} is out until its usage limit resets").into(),
        };
        // Another agent that takes work now by routing's rules, with the model it would start with.
        let other = limit.as_ref().and_then(|limit| limit.to);
        let continue_label: SharedString = match other {
            Some(kind) => {
                let model = thread.model_of(kind, None, cx).ok().flatten();
                format!("Continue with {}", crate::agents::label(kind, model.as_ref())).into()
            }
            None => "Continue with…".into(),
        };
        let continue_with = self.workspace.clone().filter(|_| pause.is_limit()).map(|workspace| {
            let thread = thread_ref.clone();
            Button::new("continue-with")
                .icon(icon(IconName::CornerDownRight, IconSize::Sm))
                .label(continue_label)
                .ghost()
                .small()
                .on_click(move |_, window, cx| {
                    let (workspace, thread) = (workspace.clone(), thread.clone());
                    // After this click: the workspace draws this chat again as the thread changes hands.
                    window.defer(cx, move |window, cx| {
                        let _ = workspace.update(cx, |workspace, cx| match other {
                            Some(agent) => {
                                let to = ContinueWith { agent, model: None, effort: None, reason: None };
                                workspace.continue_now(&thread, &to, window, cx);
                            }
                            None => workspace.pick_continuation(&thread, None, window, cx),
                        });
                    });
                })
        });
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
                .child(
                    div()
                        .id("paused-why")
                        .role(gpui::Role::Status)
                        .aria_label(when.clone())
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(when),
                )
                .children(continue_with)
                .child(
                    Button::new("resume-now")
                        .icon(icon(IconName::Play, IconSize::Sm))
                        .label(if pause.is_limit() { "Resume now" } else { "Resume" })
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
