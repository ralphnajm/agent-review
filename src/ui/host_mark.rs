//! How a hosted item shows where it lives: its host's logo before its key on
//! rows, and a chip with the logo and key in the header of its page, which
//! opens it on the host. A local item has neither.

use gpui::{App, ElementId, IntoElement, SharedString, Styled as _};
use gpui_component::ActiveTheme as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, Sizable as _};

use crate::ui::assets::host_icon;
use crate::ui::sizes::IconSize;
use ar_tasks::{Host, Remote};

/// The host's logo at row size, muted, to put before a key.
pub fn host_mark(host: Host, cx: &App) -> gpui_component::Icon {
    host_icon(host).size(IconSize::Sm.px()).text_color(cx.theme().muted_foreground)
}

/// The header chip of a hosted item: its logo and key. Clicking opens its page on the host; an item
/// whose creation hasn't reached the host has no page yet, so the chip says so.
pub fn host_chip(id: ElementId, remote: &Remote, label: &str) -> impl IntoElement + use<> {
    let host = remote.host;
    let url = remote.url.clone();
    let label = label.to_owned();
    Button::new(id)
        .ghost()
        .small()
        .icon(host_icon(host).size(IconSize::Sm.px()))
        .label(SharedString::from(label))
        .tooltip(if url.is_some() {
            SharedString::from(format!("Open on {}", host.label()))
        } else {
            SharedString::from(format!("Not on {} yet", host.label()))
        })
        .disabled(url.is_none())
        .on_click(move |_, _, cx| {
            if let Some(url) = &url {
                cx.open_url(url);
            }
        })
}

/// A ticket's key as rows show it: its host's mark when it's hosted, then its key there (or `AH-N`).
/// It takes the text style of where it's put.
pub fn ticket_key(task: &ar_tasks::Task, cx: &App) -> impl IntoElement + use<> {
    use gpui::ParentElement as _;
    gpui_component::h_flex()
        .flex_none()
        .gap_1()
        .children(task.remote.as_ref().map(|remote| host_mark(remote.host, cx)))
        .child(SharedString::from(task.key()))
}
