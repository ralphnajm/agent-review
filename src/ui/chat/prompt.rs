//! The plan the agent asks the user to approve before it starts, answered
//! in place on its tool call's card.

use gpui::{
    App, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::{ChatView, TOOL_RADIUS};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::{Prompt, PromptAnswer};
use ar_tasks::TaskId;

impl ChatView {
    fn answer_prompt(&mut self, index: usize, answer: &PromptAnswer, cx: &mut gpui::Context<Self>) {
        self.runner.update(cx, |runner, cx| runner.answer_prompt(index, answer, cx));
    }
}

/// The plan of the tool call at `index`, waiting for the user's approval.
/// (Questions are answered in the message box's place: see `questions`.)
pub(super) fn render_prompt(
    prompt: &Prompt,
    request: Option<&str>,
    index: usize,
    view: &Entity<ChatView>,
    cx: &App,
) -> Option<gpui::AnyElement> {
    match prompt {
        Prompt::Questions { .. } => None,
        Prompt::Plan { plan } => {
            let kept = request.and_then(|request| kept_as(view, request, cx));
            Some(render_plan(plan, kept, index, view, cx).into_any_element())
        }
    }
}

/// The ticket and version of its Plan that the plan of request `request` was kept as.
fn kept_as(view: &Entity<ChatView>, request: &str, cx: &App) -> Option<(TaskId, u32)> {
    let workspace = view.read(cx).workspace.as_ref()?.upgrade()?;
    let tasks = workspace.read(cx).tasks.tasks();
    let thread = view.read(cx).id.clone();
    let task = tasks.all().find(|task| task.threads.executing.as_ref().is_some_and(|run| run.id == thread))?;
    let version = tasks.plan(task.id)?.for_request(request)?;
    Some((task.id, version.n))
}

fn render_plan(
    plan: &str,
    kept: Option<(TaskId, u32)>,
    index: usize,
    view: &Entity<ChatView>,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let (approve_view, keep_view, open_view) = (view.clone(), view.clone(), view.clone());
    v_flex()
        .gap_2()
        // Kept on its ticket, as the ticket's Plan: a link to it there.
        .when_some(kept, |this, (task, version)| {
            this.child(
                h_flex()
                    .id(("plan-on-ticket", index))
                    .role(gpui::Role::Link)
                    .aria_label(SharedString::from(format!("Plan v{version} on {task}")))
                    .gap_1p5()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.foreground))
                    .on_click(move |_, window, cx| {
                        let Some(workspace) = open_view.read(cx).workspace.as_ref().and_then(gpui::WeakEntity::upgrade)
                        else {
                            return;
                        };
                        workspace.update(cx, |workspace, cx| workspace.select_task(task, window, cx));
                    })
                    .child(icon(IconName::FileText, IconSize::Sm))
                    .child(SharedString::from(format!("Plan v{version} on {task}"))),
            )
        })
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
