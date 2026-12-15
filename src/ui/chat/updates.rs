//! Agent-facing updates have a compact, separately rendered transcript card.

use std::sync::LazyLock;

use gpui::{
    App, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _, div,
    prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::text::{SelectionFormat, TextView};
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use regex::Regex;

use super::ChatView;
use super::links::{chat_links, link_markdown};
use crate::ui::assets::agent_icon;
use crate::ui::hover_card::{Target, hover_link};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::delivery::{MessageCard, Origin};
use ar_tasks::{TaskId, ThreadRef};

pub(super) fn is_update(origin: Origin) -> bool {
    matches!(origin, Origin::Thread | Origin::Task | Origin::App | Origin::Worker | Origin::ReviewRound)
}

// IDs have a hexadecimal millisecond timestamp, process and counter. Match
// old envelopes as well as IDs quoted in new agent-facing bodies.
static THREAD_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[0-9a-f]{9,}-[0-9a-f]+-[0-9a-f]+\b").expect("thread id regex"));

/// Older transcript entries predate display cards. Recover the source from
/// the envelope when it still exists and omit the agent's routing preamble.
fn legacy_card(text: &str, origin: Origin, view: &Entity<ChatView>, cx: &App) -> MessageCard {
    let workspace = view.read(cx).workspace.as_ref().and_then(gpui::WeakEntity::upgrade);
    let workspace = workspace.as_ref().map(|workspace| workspace.read(cx));
    if matches!(origin, Origin::Thread | Origin::Worker) {
        let (header, body) = text.split_once("\n\n").unwrap_or((text, ""));
        let display = match header.split_whitespace().next() {
            Some("Message" | "Reply") if !body.is_empty() => body,
            _ => text,
        };
        let display = display
            .split_once("\n\nYour reply (what you say when this turn ends)")
            .or_else(|| display.split_once("\n\nIt doesn't wait for a reply; use thread_send"))
            .map_or(display, |(body, _)| body)
            .to_owned();
        if let Some(workspace) = workspace
            && let Some(thread) = THREAD_ID.find(header).and_then(|id| workspace.message_thread(id.as_str()))
        {
            return workspace.thread_card(&thread, display);
        }
        return MessageCard { title: "Thread update".into(), text: display, source: None };
    }
    if origin == Origin::Task {
        let id = text.split_whitespace().take(4).find_map(|word| TaskId::named(word.trim_end_matches(':')));
        if let (Some(workspace), Some(id)) = (workspace, id) {
            return workspace.task_card(id, text.to_owned());
        }
    }
    MessageCard { title: "Agent Hub".into(), text: text.to_owned(), source: None }
}

pub(super) fn render(
    cards: &[MessageCard],
    text: &str,
    origin: Origin,
    index: usize,
    view: &Entity<ChatView>,
    cx: &App,
) -> impl IntoElement + use<> {
    let fallback;
    let cards = if cards.is_empty() {
        fallback = legacy_card(text, origin, view, cx);
        std::slice::from_ref(&fallback)
    } else {
        cards
    };
    let theme = cx.theme();
    let chat = view.read(cx);
    let open = chat.toggled.contains(&index);
    let workspace = chat.workspace.clone();
    let view = view.clone();

    let updates = cards.iter().enumerate().map(|(number, card)| {
        let title = SharedString::from(THREAD_ID.replace_all(&card.title, "Thread").into_owned());
        let mark = card
            .source
            .as_ref()
            .map_or_else(|| icon(IconName::Sparkles, IconSize::Sm), |source| agent_icon(source.agent));
        let label = h_flex()
            .min_w_0()
            .gap_2()
            .child(mark.size(IconSize::Sm.px()).flex_none())
            .child(div().min_w_0().truncate().child(title.clone()));
        let header = if let (Some(source), Some(workspace)) = (&card.source, workspace.clone()) {
            let source = ThreadRef { repo: source.repo.clone(), id: source.thread.clone() };
            let target = Target::Thread(source.clone());
            let button = Button::new(("update-source", number))
                .link()
                .small()
                .h(gpui::px(28.))
                .max_w_full()
                .accessibility_label(title)
                .child(label)
                .on_click(move |_, window, cx| {
                    let _ =
                        workspace.update(cx, |workspace, cx| workspace.open_linked_thread(source.clone(), window, cx));
                });
            hover_link(("update-source-card", number), target, button).max_w_full().into_any_element()
        } else {
            label.max_w_full().min_h(gpui::px(28.)).text_color(theme.muted_foreground).into_any_element()
        };

        // Keep markdown intact when collapsed, including emphasis around
        // wrapped words, lists and code fences that span the preview.
        let body = THREAD_ID.replace_all(card.text.trim(), "the thread");
        let folder = chat.folder.read(cx);
        let body = link_markdown(&body, folder.path(), |_| false, &crate::tasks::hosted_keys(cx));
        let body = TextView::markdown(("update-body", number), SharedString::from(body));
        let markdown = chat_links(body.markdown_extensions(super::links::extensions()), &view)
            .selectable(open)
            .selection_format(SelectionFormat::Plain);
        v_flex().w_full().items_start().child(header).child(
            div()
                .w_full()
                .line_height(gpui::relative(1.4))
                .when(!open, |preview| preview.max_h(Text::Sm.px(cx) * 4.2).overflow_hidden())
                .child(markdown),
        )
    });
    v_flex()
        .id(("update", index))
        .w_full()
        .items_start()
        .gap_1()
        .px_3()
        .py_1()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text(Text::Sm, cx)
        .child(v_flex().w_full().gap_2().children(updates))
        .child(
            Button::new("update-more")
                .label(if open { "Show less" } else { "Show more" })
                .small()
                .h(gpui::px(28.))
                .ghost()
                .on_click(move |_, _, cx| view.update(cx, |chat, cx| chat.toggle(index, cx))),
        )
}
