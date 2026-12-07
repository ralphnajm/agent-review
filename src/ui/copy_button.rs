//! Clipboard buttons that briefly confirm which text was copied.

use std::time::Duration;

use gpui::{
    App, AppContext as _, ClipboardItem, Context, Div, ElementId, Entity, ParentElement as _, Styled as _, Task,
    anchored, deferred, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Sizable as _};

use super::icons::{IconName, icon};
use super::sizes::{IconSize, SizeExt as _, Text};
use ar_tasks::TaskId;

#[derive(Default)]
pub(super) struct CopyFeedback {
    copied: Option<(ElementId, Task<()>)>,
}

impl CopyFeedback {
    pub fn new<T: 'static>(cx: &mut Context<T>) -> Entity<Self> {
        let feedback = cx.new(|_| Self::default());
        cx.observe(&feedback, |_, _, cx| cx.notify()).detach();
        feedback
    }

    pub fn is_copied(&self, id: &ElementId) -> bool {
        self.copied.as_ref().is_some_and(|(copied, _)| copied == id)
    }

    pub fn button(feedback: &Entity<Self>, id: ElementId, text: String, cx: &App) -> Div {
        let button = Button::new(id.clone()).accessibility_label("Copy");
        Self::render(feedback, button, id, text, cx)
    }

    pub fn ticket_button(feedback: &Entity<Self>, location: &'static str, ticket: TaskId, cx: &App) -> Div {
        let id = ElementId::from((location, ticket.0));
        let button = Button::new(id.clone())
            .accessibility_label("Copy ticket ID")
            .size_7()
            .rounded_full()
            .text_color(cx.theme().muted_foreground);
        Self::render(feedback, button, id, ticket.to_string(), cx)
    }

    fn render(feedback: &Entity<Self>, button: Button, id: ElementId, text: String, cx: &App) -> Div {
        let copied = feedback.read(cx).is_copied(&id);
        let feedback = feedback.downgrade();
        let theme = cx.theme();
        div()
            .relative()
            .flex_none()
            .child(
                button
                    .icon(icon(if copied { IconName::Check } else { IconName::Copy }, IconSize::Sm))
                    .ghost()
                    .small()
                    .when(copied, |button| button.accessibility_label("Copied"))
                    .when(!copied, |button| button.tooltip("Copy"))
                    .on_click(move |_, _, cx| {
                        let _ = feedback.update(cx, |this, cx| this.copy(id.clone(), text.clone(), cx));
                    }),
            )
            .when(copied, |this| {
                this.child(
                    div().absolute().left_0().top_full().child(deferred(
                        anchored().snap_to_window_with_margin(px(8.)).child(
                            div()
                                .whitespace_nowrap()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.popover)
                                .text_color(theme.popover_foreground)
                                .text(Text::Sm, cx)
                                .px_2()
                                .py_0p5()
                                .child("Copied"),
                        ),
                    )),
                )
            })
    }

    fn copy(&mut self, id: ElementId, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let reset = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            let _ = this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            });
        });
        self.copied = Some((id, reset));
        cx.notify();
    }
}
