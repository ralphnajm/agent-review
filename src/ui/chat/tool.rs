//! A tool call's card, with the permission prompt when it waits for the user.

use super::items::activity_orb;
use super::links::{self, linked_text};
use super::{ChatView, TOOL_RADIUS};
use std::path::Path;

use gpui::{
    App, Entity, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use crate::ui::beam::beam;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::transcript::{Activity, Tool, ToolStatus, relative_paths};
use ar_orbs::OrbSize;

pub(super) fn render_tool(
    tool: &Tool,
    index: usize,
    cwd: &Path,
    cx: &App,
    view: &Entity<ChatView>,
) -> impl IntoElement {
    let theme = cx.theme();
    let (glyph, status, color) = match &tool.status {
        ToolStatus::Asking(_) => (IconName::TriangleAlert, "Asks to run", theme.warning),
        ToolStatus::Running => (IconName::Check, "Running", theme.muted_foreground),
        ToolStatus::Done => (IconName::Check, "Ran", theme.muted_foreground),
        ToolStatus::Failed => (IconName::CircleX, "Failed", theme.danger),
        ToolStatus::Denied => (IconName::Ban, "Denied", theme.muted_foreground),
        ToolStatus::Interrupted => (IconName::CircleX, "Stopped", theme.muted_foreground),
    };
    let asking = matches!(tool.status, ToolStatus::Asking(_));
    let mark = if tool.status == ToolStatus::Running {
        orb(("tool-orb", index), activity_orb(Activity::Tool(tool.kind)).0, OrbSize::Small)
            .tint(theme.primary)
            .into_any_element()
    } else {
        icon(glyph, IconSize::Md).text_color(color).into_any_element()
    };
    v_flex()
        .relative()
        .gap_1p5()
        .px_3()
        .py_2()
        .rounded(px(TOOL_RADIUS))
        .border_1()
        .border_color(if asking { theme.warning } else { theme.border })
        .text(Text::Sm, cx)
        .child(
            h_flex()
                .gap_2()
                .min_w_0()
                .child(mark)
                .child(div().flex_none().text_color(color).child(status))
                .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(tool.name.clone())))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .child(summary(tool, index, cwd, cx, view)),
                ),
        )
        .when(asking, |this| {
            let (allow_view, deny_view) = (view.clone(), view.clone());
            this.child(
                h_flex()
                    .gap_2()
                    .child(Button::new(("allow", index)).label("Allow").primary().small().on_click(move |_, _, cx| {
                        allow_view.update(cx, |this, cx| this.answer(index, true, cx));
                    }))
                    .child(Button::new(("deny", index)).label("Deny").ghost().small().on_click(move |_, _, cx| {
                        deny_view.update(cx, |this, cx| this.answer(index, false, cx));
                    })),
            )
        })
        // The beam draws the eye to a call waiting for the user.
        .child(beam(("tool-beam", index), px(TOOL_RADIUS), asking))
}

/// What a tool call is about, its files as links.
fn summary(tool: &Tool, index: usize, cwd: &Path, cx: &App, view: &Entity<ChatView>) -> gpui::AnyElement {
    let text = relative_paths(&tool.summary, cwd);
    let folder = view.read(cx).folder.read(cx);
    let found = links::find(&text, folder.path(), |path| folder.has_file(path));
    if found.is_empty() {
        return SharedString::from(text).into_any_element();
    }
    linked_text(("tool-summary", index), &text, found, view, cx).into_any_element()
}
