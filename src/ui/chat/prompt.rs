//! The plan the agent asks the user to approve before it starts, answered
//! in place on its tool call's card.

use gpui::{App, Entity, IntoElement, ParentElement as _, SharedString, Styled as _, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::{ChatView, TOOL_RADIUS};
use crate::ui::sizes::{SizeExt as _, Text};
use ar_agents::{Prompt, PromptAnswer};

impl ChatView {
    fn answer_prompt(&mut self, index: usize, answer: &PromptAnswer, cx: &mut gpui::Context<Self>) {
        self.runner.update(cx, |runner, cx| runner.answer_prompt(index, answer, cx));
    }
}

/// The plan of the tool call at `index`, waiting for the user's approval.
/// (Questions are answered in the message box's place: see `questions`.)
pub(super) fn render_prompt(
    prompt: &Prompt,
    index: usize,
    view: &Entity<ChatView>,
    cx: &App,
) -> Option<gpui::AnyElement> {
    match prompt {
        Prompt::Questions { .. } => None,
        Prompt::Plan { plan } => Some(render_plan(plan, index, view, cx).into_any_element()),
    }
}

fn render_plan(plan: &str, index: usize, view: &Entity<ChatView>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (approve_view, keep_view) = (view.clone(), view.clone());
    v_flex()
        .gap_2()
        .child(
            div()
                .px_3()
                .py_2()
                .rounded(px(TOOL_RADIUS))
                .border_1()
                .border_color(theme.border)
                .text(Text::Base, cx)
                .child(TextView::markdown(("plan", index), SharedString::from(plan.to_owned())).selectable(true)),
        )
        .child(
            h_flex()
                .gap_2()
                .child(Button::new(("approve", index)).label("Approve").primary().small().on_click(move |_, _, cx| {
                    approve_view.update(cx, |this, cx| this.answer_prompt(index, &PromptAnswer::Approve, cx));
                }))
                .child(Button::new(("keep-planning", index)).label("Keep planning").ghost().small().on_click(
                    move |_, _, cx| {
                        keep_view.update(cx, |this, cx| this.answer_prompt(index, &PromptAnswer::KeepPlanning, cx));
                    },
                )),
        )
}
