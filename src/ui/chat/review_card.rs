//! A review the agent asked for, as a card in its conversation: what it's
//! about, where it stands and how far the operator got. The whole card opens
//! the review's screen.

use super::ChatView;

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::icons::{IconName, icon};
use crate::ui::review::status_chip;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_tasks::ReviewRef;

/// The corner radius of a card.
const CARD_RADIUS: f32 = 10.;

/// The card of review `name`: by its id, or (in conversations from before
/// reviews had their own) the task id it had.
pub(super) fn render(name: ReviewRef, index: usize, cx: &App, view: &Entity<ChatView>) -> AnyElement {
    let theme = cx.theme();
    let chat = view.read(cx);
    let reviews = chat.runner.read(cx).reviews.read(cx);
    let Some(task) = reviews.named(name) else {
        return div().into_any_element();
    };
    let id = task.id;
    let request = reviews.request(id);
    let (reviewed, total) = reviews.progress(id);
    let threads = request.map_or(0, |request| request.open_threads().count());
    // Only a review that waits on the operator stands out.
    let waits_on_you = task.awaits_operator();
    let summary = request.map(|request| request.summary.lines().next().unwrap_or_default().to_owned());
    let mut facts = Vec::new();
    if total > 0 {
        facts.push(if waits_on_you {
            format!("{reviewed} of {total} files reviewed")
        } else {
            format!("{total} {}", if total == 1 { "file" } else { "files" })
        });
    }
    if threads > 0 {
        facts.push(format!("{threads} open {}", if threads == 1 { "thread" } else { "threads" }));
    }
    let open = view.clone();
    v_flex()
        .id(("review-card", index))
        .gap_1p5()
        .px_3()
        .py_2p5()
        .rounded(px(CARD_RADIUS))
        .border_1()
        .border_color(if waits_on_you { theme.primary.opacity(0.5) } else { theme.border })
        .bg(theme.secondary)
        .text(Text::Sm, cx)
        .cursor_pointer()
        .hover(|style| style.bg(theme.secondary_hover))
        .on_click(move |_, window, cx| ChatView::open_review(&open, id, window, cx))
        .child(
            h_flex()
                .gap_2()
                .child(icon(IconName::Eye, IconSize::Md).text_color(if waits_on_you {
                    theme.primary
                } else {
                    theme.muted_foreground
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(SharedString::from(task.title.clone())),
                )
                .child(
                    div()
                        .flex_none()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(id.to_string())),
                )
                .child(status_chip(task, cx)),
        )
        .when_some(summary.filter(|summary| !summary.trim().is_empty()), |this, summary| {
            this.child(div().min_w_0().truncate().text_color(theme.muted_foreground).child(SharedString::from(summary)))
        })
        .when(!facts.is_empty(), |this| {
            this.child(
                div()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(facts.join(" · "))),
            )
        })
        .into_any_element()
}
