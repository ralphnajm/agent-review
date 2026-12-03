//! Quiet marks in the conversation: the agent's thinking (folded, opens to
//! its text when the agent shares it) and where the conversation was
//! compacted.

use super::ChatView;
use super::find::{self, Part};

use gpui::{
    App, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::transcript::tokens_label;

/// "Thought for 8s", folded; the whole row opens it when there's text.
pub(super) fn render_thinking(
    text: &str,
    seconds: Option<u64>,
    index: usize,
    cx: &App,
    view: &Entity<ChatView>,
) -> gpui::AnyElement {
    let theme = cx.theme();
    let label: SharedString = match seconds {
        None => "Thinking".into(),
        Some(0) => "Thought briefly".into(),
        Some(seconds) => format!("Thought for {}", duration(seconds)).into(),
    };
    let has_text = !text.trim().is_empty();
    let chat = view.read(cx);
    let open = has_text && (chat.is_open(index, false) || chat.find_item() == Some(index));
    let toggle = view.clone();
    v_flex()
        .gap_1()
        .text(Text::Sm, cx)
        .text_color(theme.muted_foreground)
        .child(
            h_flex()
                .id(("thinking", index))
                .gap_1p5()
                .when(has_text, |this| {
                    this.cursor_pointer()
                        .hover(|style| style.text_color(theme.foreground))
                        .on_click(move |_, _, cx| toggle.update(cx, |this, cx| this.toggle(index, cx)))
                })
                .child(icon(IconName::Brain, IconSize::Sm))
                .child(label)
                .when(has_text, |this| {
                    this.child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
                }),
        )
        .when(open, |this| {
            this.child(
                div().ml(IconSize::Sm.px() / 2.).pl_3().border_l_1().border_color(theme.border).child(find::text(
                    ("thinking-text", index),
                    text.trim(),
                    index,
                    Part::Text,
                    view,
                    cx,
                )),
            )
        })
        .into_any_element()
}

/// What the conversation says where a bot's session gave way to a fresh one.
pub(super) fn fresh_session_label(bot: &str) -> String {
    if bot.is_empty() {
        "Started a fresh session from memory".to_owned()
    } else {
        format!("{bot} started a fresh session from its memory")
    }
}

/// Where a bot's session gave way to a fresh one: one quiet line, which opens
/// to the handoff the bot wrote for the fresh session when it wrote one.
pub(super) fn render_fresh_session(
    bot: &str,
    handoff: Option<&str>,
    index: usize,
    cx: &App,
    view: &Entity<ChatView>,
) -> gpui::AnyElement {
    let theme = cx.theme();
    let handoff = handoff.map(str::trim).filter(|handoff| !handoff.is_empty());
    let chat = view.read(cx);
    let open = handoff.is_some() && (chat.is_open(index, false) || chat.find_item() == Some(index));
    let toggle = view.clone();
    v_flex()
        .gap_1()
        .text(Text::Sm, cx)
        .text_color(theme.muted_foreground)
        .child(
            h_flex()
                .id(("fresh-session", index))
                .gap_1p5()
                .when(handoff.is_some(), |this| {
                    this.cursor_pointer()
                        .hover(|style| style.text_color(theme.foreground))
                        .on_click(move |_, _, cx| toggle.update(cx, |this, cx| this.toggle(index, cx)))
                })
                .child(icon(IconName::Sunrise, IconSize::Sm))
                .child(SharedString::from(fresh_session_label(bot)))
                .when(handoff.is_some(), |this| {
                    this.child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
                }),
        )
        .when_some(handoff.filter(|_| open), |this, handoff| {
            this.child(
                div().ml(IconSize::Sm.px() / 2.).pl_3().border_l_1().border_color(theme.border).child(find::text(
                    ("handoff-text", index),
                    handoff,
                    index,
                    Part::Text,
                    view,
                    cx,
                )),
            )
        })
        .into_any_element()
}

/// A line across the conversation where it was compacted.
pub(super) fn render_compacted(manual: bool, before: Option<u64>, after: Option<u64>, cx: &App) -> gpui::AnyElement {
    let theme = cx.theme();
    let what = if manual { "Compacted" } else { "Compacted automatically" };
    let label = match (before, after) {
        (Some(before), Some(after)) => format!("{what} · {} → {} tokens", tokens_label(before), tokens_label(after)),
        _ => what.to_owned(),
    };
    let rule = || div().flex_1().h(gpui::px(1.)).bg(theme.border);
    h_flex()
        .gap_2()
        .text(Text::Xs, cx)
        .text_color(theme.muted_foreground)
        .child(rule())
        .child(icon(IconName::FoldVertical, IconSize::Sm))
        .child(SharedString::from(label))
        .child(rule())
        .into_any_element()
}

/// `seconds` the short way: 8s, 1m 20s.
fn duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        _ if seconds.is_multiple_of(60) => format!("{}m", seconds / 60),
        _ => format!("{}m {}s", seconds / 60, seconds % 60),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn durations_read_short() {
        assert_eq!(super::duration(8), "8s");
        assert_eq!(super::duration(120), "2m");
        assert_eq!(super::duration(80), "1m 20s");
    }
}
