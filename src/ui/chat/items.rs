//! The conversation's items: messages, notices, errors, and what the agent is doing.

use super::links::{self, link_markdown, linked_text, parse_url};
use super::marks::{render_compacted, render_thinking};
use super::tool::render_tool;
use super::{COLUMN, ChatView, TOOL_RADIUS};
use std::path::Path;

use gpui::{
    App, Entity, IntoElement, ParentElement as _, SharedString, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::ToolKind;
use ar_agents::transcript::{Activity, Item};
use ar_orbs::{OrbSize, OrbState};

/// A message of the user's, its references to files as links.
fn user_text(text: &str, index: usize, cx: &App, view: &Entity<ChatView>) -> gpui::AnyElement {
    let folder = view.read(cx).folder.read(cx);
    let found = links::find(text, folder.path(), |path| folder.has_file(path));
    if found.is_empty() {
        return SharedString::from(text.to_owned()).into_any_element();
    }
    linked_text(("user-text", index), text, found, view, cx).into_any_element()
}

pub(super) fn render_item(
    item: &Item,
    index: usize,
    cwd: &Path,
    cx: &App,
    view: &Entity<ChatView>,
) -> gpui::AnyElement {
    let theme = cx.theme();
    // The conversation reads at the size of the message box.
    let row = div().w_full().max_w(px(COLUMN)).mx_auto().px_4().py_1p5().text(Text::Base, cx);
    match item {
        Item::User { text, attachments } => row
            .child(
                v_flex()
                    .items_end()
                    .gap_1p5()
                    .when(!attachments.is_empty(), |this| {
                        this.child(h_flex().flex_wrap().justify_end().gap_1p5().children(attachments.iter().map(
                            |label| {
                                h_flex()
                                    .gap_1()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border)
                                    .text(Text::Sm, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(icon(IconName::Paperclip, IconSize::Sm))
                                    .child(SharedString::from(label.clone()))
                            },
                        )))
                    })
                    .when(!text.is_empty(), |this| {
                        this.child(
                            div()
                                .max_w(px(600.))
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(theme.secondary)
                                .text_color(theme.secondary_foreground)
                                .child(user_text(text, index, cx, view)),
                        )
                    }),
            )
            .into_any_element(),
        Item::Agent { text } => {
            let folder = view.read(cx).folder.read(cx);
            let text = link_markdown(text, folder.path(), |path| folder.has_file(path));
            let view = view.clone();
            let markdown =
                TextView::markdown(("agent", index), SharedString::from(text)).on_link_click(move |url, _, _, cx| {
                    match parse_url(url) {
                        Some((path, line)) => view.update(cx, |this, cx| this.reveal(path, line, cx)),
                        None => cx.open_url(url),
                    }
                });
            row.child(markdown).into_any_element()
        }
        Item::Tool(tool) => row.child(render_tool(tool, index, cwd, cx, view)).into_any_element(),
        Item::Thinking { text, seconds } => {
            row.child(render_thinking(text, *seconds, index, cx, view)).into_any_element()
        }
        Item::Compacted { manual, tokens_before, tokens_after } => {
            row.py_3().child(render_compacted(*manual, *tokens_before, *tokens_after, cx)).into_any_element()
        }
        Item::Notice { text } => row
            .child(
                h_flex()
                    .gap_1p5()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child(icon(IconName::Square, IconSize::Sm))
                    .child(SharedString::from(text.clone())),
            )
            .into_any_element(),
        Item::Error { text: error, hint } => row
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(TOOL_RADIUS))
                    .border_1()
                    .border_color(theme.danger.opacity(0.5))
                    .text(Text::Sm, cx)
                    .child(div().pt_0p5().child(icon(IconName::CircleAlert, IconSize::Md).text_color(theme.danger)))
                    .child(v_flex().min_w_0().gap_1().child(SharedString::from(error.clone())).when_some(
                        hint.clone(),
                        |this, hint| {
                            this.child(div().text_color(theme.muted_foreground).child(SharedString::from(hint)))
                        },
                    )),
            )
            .into_any_element(),
    }
}

/// What the agent is doing, where its reply's text will appear.
pub(super) fn render_activity(activity: Option<Activity>, cx: &App) -> gpui::AnyElement {
    let Some(activity) = activity else { return div().into_any_element() };
    let (state, label) = activity_orb(activity);
    h_flex()
        .w_full()
        .max_w(px(COLUMN))
        .mx_auto()
        .px_4()
        .py_1p5()
        .gap_2()
        .text_color(cx.theme().muted_foreground)
        .child(orb("activity-orb", state, OrbSize::Small).tint(cx.theme().primary))
        .child(label)
        .into_any_element()
}

/// The orb and the word for what the agent is doing.
pub fn activity_orb(activity: Activity) -> (OrbState, &'static str) {
    match activity {
        Activity::Starting => (OrbState::Connecting, "Starting"),
        Activity::Thinking => (OrbState::Solving, "Thinking"),
        Activity::Writing => (OrbState::Composing, "Writing"),
        Activity::Waiting => (OrbState::Breathing, "Waiting for you"),
        Activity::Tool(ToolKind::Read) => (OrbState::Searching, "Reading"),
        Activity::Tool(ToolKind::Search) => (OrbState::Searching, "Searching"),
        Activity::Tool(ToolKind::Edit) => (OrbState::Shaping, "Editing"),
        Activity::Tool(ToolKind::Run) => (OrbState::Working, "Running"),
        Activity::Tool(ToolKind::Delegate) => (OrbState::Weaving, "Delegating"),
        Activity::Tool(ToolKind::Skill) => (OrbState::Solving, "Using a skill"),
        Activity::Tool(ToolKind::Other) => (OrbState::Working, "Working"),
    }
}
