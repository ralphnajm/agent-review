//! A subagent's work inside the card of the call that started it: its
//! calls, one line each, and what it answered.

use gpui::{App, IntoElement, ParentElement as _, SharedString, Styled as _, div, prelude::FluentBuilder as _};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::transcript::{SubagentRun, Tool, ToolStatus};

/// "3 tools", beside the card's row; nothing before the first call.
pub(super) fn render_count(run: &SubagentRun, cx: &App) -> Option<impl IntoElement + use<>> {
    let count = run.calls.len();
    (count > 0).then(|| {
        div()
            .flex_none()
            .text(Text::Sm, cx)
            .text_color(cx.theme().muted_foreground)
            .child(SharedString::from(if count == 1 { "1 tool".to_owned() } else { format!("{count} tools") }))
    })
}

/// What the subagent is doing, under the row of a closed card while it works.
pub(super) fn render_progress(run: &SubagentRun, cx: &App) -> Option<impl IntoElement + use<>> {
    let progress = run.progress.clone().filter(|_| !run.finished)?;
    Some(
        div()
            .pl(IconSize::Md.px() + gpui::px(8.))
            .truncate()
            .text_color(cx.theme().muted_foreground)
            .child(SharedString::from(progress)),
    )
}

/// The subagent's calls, one line each, and then `answer`, its reply.
pub(super) fn render_run(run: &SubagentRun, answer: Option<gpui::AnyElement>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .gap_1p5()
        .child(
            v_flex()
                .ml(IconSize::Md.px() / 2.)
                .pl_3()
                .gap_1()
                .border_l_1()
                .border_color(theme.border)
                .children(run.calls.iter().map(|call| render_call(call, cx)))
                .when(run.calls.is_empty(), |this| {
                    this.child(div().text_color(theme.muted_foreground).child("No tool calls"))
                }),
        )
        .when_some(run.error.clone(), |this, error| {
            this.child(div().text_color(theme.danger).child(SharedString::from(error)))
        })
        .children(answer)
}

fn render_call(call: &Tool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (glyph, color) = match call.status {
        ToolStatus::Failed => (IconName::CircleX, theme.danger),
        ToolStatus::Running | ToolStatus::Asking(_) => (IconName::Loader, theme.muted_foreground),
        ToolStatus::Interrupted | ToolStatus::Denied | ToolStatus::Held(_) => (IconName::Ban, theme.muted_foreground),
        ToolStatus::Done => (IconName::Check, theme.muted_foreground),
    };
    h_flex()
        .gap_2()
        .min_w_0()
        .child(icon(glyph, IconSize::Sm).text_color(color))
        .child(div().flex_none().child(SharedString::from(call.label().to_owned())))
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.muted_foreground)
                .child(SharedString::from(call.summary.clone())),
        )
}
