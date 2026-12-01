//! The empty state of a panel or list: a muted icon, what's missing, and a
//! line on what will show up there. The same everywhere, centred in its space.

use gpui::{
    App, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _, div, prelude::FluentBuilder as _,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};

/// `title`, with `hint` below it and, if given, the branch it's about.
pub fn empty_state(
    glyph: IconName,
    title: &'static str,
    hint: &'static str,
    branch: Option<String>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .px_6()
        .text_center()
        .text_color(theme.muted_foreground)
        .child(icon(glyph, IconSize::Xl))
        .child(
            div().pt_1().text(Text::Base, cx).font_weight(FontWeight::MEDIUM).text_color(theme.foreground).child(title),
        )
        .child(div().text(Text::Sm, cx).child(hint))
        .when_some(branch, |this, branch| {
            this.child(
                h_flex()
                    .gap_1()
                    .text(Text::Sm, cx)
                    .child(icon(IconName::GitBranch, IconSize::Sm))
                    .child(SharedString::from(branch)),
            )
        })
}
