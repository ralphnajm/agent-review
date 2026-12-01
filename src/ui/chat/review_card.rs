//! A review the agent asked for, as a card in its conversation: what it's
//! about, where it stands and how far the operator got. The whole card opens
//! the review in the file viewer, on its first item.

use super::ChatView;

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::icons::{IconName, icon};
use crate::ui::review::status_chip;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_tasks::TaskId;

/// The corner radius of a card.
const CARD_RADIUS: f32 = 10.;

pub(super) fn render(id: TaskId, index: usize, cx: &App, view: &Entity<ChatView>) -> AnyElement {
    let theme = cx.theme();
    let chat = view.read(cx);
    let reviews = chat.runner.read(cx).reviews.read(cx);
    let Some(task) = reviews.get(id) else {
        return div().into_any_element();
    };
    let request = reviews.request(id);
    let folder = chat.folder.read(cx).path().to_path_buf();
    let (reviewed, total) = reviews.progress(id, &folder);
    let comments = reviews.open_comments(id).len();
    let previous = reviews.previous(id).map(|previous| previous.title.clone());
    let summary = request.map(|request| request.summary.lines().next().unwrap_or_default().to_owned());
    let mut facts = Vec::new();
    if total > 0 {
        facts.push(if task.is_open() {
            format!("{reviewed} of {total} files reviewed")
        } else {
            format!("{total} {}", if total == 1 { "file" } else { "files" })
        });
    }
    if comments > 0 {
        facts.push(format!("{comments} {}", if comments == 1 { "comment" } else { "comments" }));
    }
    let open = view.clone();
    v_flex()
        .id(("review-card", index))
        .gap_1p5()
        .px_3()
        .py_2p5()
        .rounded(px(CARD_RADIUS))
        .border_1()
        .border_color(if task.is_open() { theme.primary.opacity(0.5) } else { theme.border })
        .bg(theme.secondary)
        .text(Text::Sm, cx)
        .cursor_pointer()
        .hover(|style| style.bg(theme.secondary_hover))
        .on_click(move |_, _, cx| {
            open.update(cx, |chat, cx| chat.open_review(id, crate::ui::settings::open_reviews_on_first_file(), cx));
        })
        .child(
            h_flex()
                .gap_2()
                .child(icon(IconName::Eye, IconSize::Md).text_color(theme.primary))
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
        .when_some(previous, |this, previous| {
            this.child(
                h_flex()
                    .gap_1p5()
                    .min_w_0()
                    .text_color(theme.muted_foreground)
                    .child(icon(IconName::CornerDownRight, IconSize::Sm))
                    .child(div().min_w_0().truncate().child(SharedString::from(format!("Follow-up of {previous}")))),
            )
        })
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
