//! The side view of a chat: a review, a ticket or a document read (and, for the last two,
//! edited) beside the conversation, in the files panel's place, with Open full and Close.

use gpui::{
    App, AppContext as _, Context, Entity, EntityId, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Render, SharedString, Styled as _, Subscription, WeakEntity, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::ChatView;
use crate::ui::board::PageHost;
use crate::ui::documents::DocPane;
use crate::ui::icons::{IconName, icon};
use crate::ui::review::{ReviewScreen, ScreenEvent};
use crate::ui::sizes::IconSize;
use crate::ui::workspace::WorkspaceView;
use ar_tasks::TaskId;
use ar_tasks::documents::DocId;

/// What's read beside a chat.
pub(super) enum Side {
    /// A review, and its events.
    Review { screen: Entity<ReviewScreen>, _events: Subscription },
    /// A ticket's page, its state kept by the workspace under this chat.
    Ticket(Entity<TicketSide>),
    /// A document, edited in place.
    Document(Entity<DocPane>),
}

/// What a side view opens in full.
enum Full {
    Ticket(TaskId),
    Document(DocId),
}

/// A ticket's page beside a chat. The page is the workspace's: it draws it for this chat's
/// [`PageHost`], with the state it keeps for it.
pub(super) struct TicketSide {
    workspace: WeakEntity<WorkspaceView>,
    chat: EntityId,
    id: TaskId,
    focus: FocusHandle,
}

impl Render for TicketSide {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (host, id) = (PageHost::Side(self.chat), self.id);
        let page =
            self.workspace.update(cx, |workspace, cx| workspace.render_task_page(host, id, window, cx)).ok().flatten();
        div().id("ticket-side").track_focus(&self.focus).size_full().min_w_0().children(page)
    }
}

impl Side {
    /// Saves what's typed in it, as it goes.
    pub(super) fn flush(&self, cx: &mut App) {
        if let Self::Document(pane) = self {
            pane.update(cx, DocPane::flush);
        }
    }
}

impl ChatView {
    /// Shows `side` beside the chat, in place of what was there.
    fn show_side(&mut self, side: Side, cx: &mut Context<Self>) {
        let ticket = matches!(side, Side::Ticket(_));
        if let Some(old) = self.side.replace(side) {
            old.flush(cx);
            if !ticket {
                self.drop_ticket_page(&old, cx);
            }
        }
        cx.notify();
    }

    /// Whether the keys are in a ticket or a document beside the chat (the review keeps its own).
    pub fn typing_beside(&self, window: &Window, cx: &App) -> bool {
        matches!(self.side, Some(Side::Ticket(_) | Side::Document(_))) && self.side_focus.contains_focused(window, cx)
    }

    /// Closes what's beside the chat, saving what was typed in it.
    pub(super) fn close_side(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.side.take() {
            old.flush(cx);
            self.drop_ticket_page(&old, cx);
            cx.notify();
        }
    }

    /// The workspace forgets the state of a ticket page that was beside this chat.
    fn drop_ticket_page(&self, old: &Side, cx: &mut Context<Self>) {
        if let (Side::Ticket(_), Some(workspace)) = (old, self.workspace.as_ref().and_then(WeakEntity::upgrade)) {
            let chat = cx.entity_id();
            cx.defer(move |cx| {
                workspace.update(cx, |workspace, _| {
                    workspace.side_pages.remove(&chat);
                });
            });
        }
    }

    /// The review shown beside the chat, if any.
    pub fn review(&self) -> Option<&Entity<ReviewScreen>> {
        match &self.side {
            Some(Side::Review { screen, .. }) => Some(screen),
            _ => None,
        }
    }

    /// Opens review `name` beside the chat, where it's read while the chat
    /// goes on; another review opened meanwhile takes its place.
    pub fn open_review(this: &Entity<Self>, name: impl Into<ar_tasks::ReviewRef>, window: &mut Window, cx: &mut App) {
        let Some(workspace) = this.read(cx).workspace.as_ref().and_then(WeakEntity::upgrade) else { return };
        let Some(screen) = workspace.update(cx, |workspace, cx| workspace.new_review_screen(name, window, cx)) else {
            return;
        };
        let shown = this.read(cx).review().cloned();
        if let Some(shown) = shown.filter(|shown| shown.read(cx).id == screen.read(cx).id) {
            shown.update(cx, |shown, cx| shown.focus(window, cx));
            return;
        }
        screen.update(cx, ReviewScreen::set_pane);
        this.update(cx, |chat, cx| {
            let events = cx.subscribe_in(&screen, window, |chat, _, event: &ScreenEvent, window, cx| {
                chat.review_event(event, window, cx);
            });
            screen.update(cx, |screen, cx| screen.focus(window, cx));
            chat.show_side(Side::Review { screen, _events: events }, cx);
        });
    }

    /// Opens ticket `id` beside the chat, its page as on its own but in one column; another thing
    /// opened meanwhile takes its place.
    pub fn open_ticket(this: &Entity<Self>, id: TaskId, window: &mut Window, cx: &mut App) {
        let Some(workspace) = this.read(cx).workspace.as_ref().and_then(WeakEntity::upgrade) else { return };
        let shown = match &this.read(cx).side {
            Some(Side::Ticket(ticket)) => Some(ticket.clone()),
            _ => None,
        };
        if !workspace.update(cx, |workspace, cx| workspace.open_side_ticket(this, id, window, cx)) {
            return;
        }
        let ticket = if let Some(ticket) = shown {
            ticket.update(cx, |ticket, cx| {
                ticket.id = id;
                cx.notify();
            });
            ticket
        } else {
            let (weak, chat) = (workspace.downgrade(), this.entity_id());
            cx.new(|cx| TicketSide { workspace: weak, chat, id, focus: cx.focus_handle() })
        };
        this.update(cx, |chat, cx| {
            if !matches!(&chat.side, Some(Side::Ticket(shown)) if *shown == ticket) {
                chat.show_side(Side::Ticket(ticket.clone()), cx);
            }
            cx.notify();
        });
        let focus = ticket.read(cx).focus.clone();
        focus.focus(window, cx);
    }

    /// Opens document `key` beside the chat, edited in place; another thing opened meanwhile takes its place.
    pub fn open_document(this: &Entity<Self>, key: DocId, window: &mut Window, cx: &mut App) {
        let Some(workspace) = this.read(cx).workspace.as_ref().and_then(WeakEntity::upgrade) else { return };
        let shown = match &this.read(cx).side {
            Some(Side::Document(pane)) => Some(pane.clone()),
            _ => None,
        };
        let pane = shown.unwrap_or_else(|| {
            let pane = cx.new(DocPane::new);
            workspace.update(cx, |_, cx| {
                WorkspaceView::watch_doc_pane(&pane, window, cx);
            });
            pane
        });
        pane.update(cx, |pane, cx| pane.open(key, cx));
        if pane.read(cx).key != Some(key) {
            // It isn't there: leave what was beside the chat.
            return;
        }
        pane.update(cx, DocPane::focus);
        this.update(cx, |chat, cx| {
            if matches!(&chat.side, Some(Side::Document(shown)) if *shown == pane) {
                cx.notify();
            } else {
                chat.show_side(Side::Document(pane), cx);
            }
        });
    }

    /// Opens the full page of what's beside the chat, closing it here.
    fn open_side_full(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) else { return };
        let full = match &self.side {
            Some(Side::Ticket(ticket)) => Full::Ticket(ticket.read(cx).id),
            Some(Side::Document(pane)) => match pane.read(cx).key {
                Some(key) => Full::Document(key),
                None => return,
            },
            _ => return,
        };
        self.close_side(cx);
        let window_handle = window.window_handle();
        // After this update: the workspace is drawing the chat.
        cx.defer(move |cx| {
            let _ = window_handle.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| match full {
                    Full::Ticket(id) => workspace.select_task(id, window, cx),
                    Full::Document(key) => workspace.show_document(key, cx),
                });
            });
        });
    }

    /// The side view's column: its header, and what's read.
    pub(super) fn render_side(&self, side: &Side, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let (mark, key, noun, body) = match side {
            Side::Review { screen, .. } => return screen.clone().into_any_element(),
            Side::Ticket(ticket) => (
                IconName::SquareKanban,
                {
                    let id = ticket.read(cx).id;
                    self.workspace
                        .as_ref()
                        .and_then(WeakEntity::upgrade)
                        .map_or_else(|| id.to_string(), |workspace| workspace.read(cx).tasks.tasks().key_of(id))
                },
                "ticket",
                div().flex_1().min_h_0().child(ticket.clone()).into_any_element(),
            ),
            Side::Document(pane) => (
                IconName::FileText,
                pane.read(cx).key.map_or_default(DocId::key),
                "document",
                div().flex_1().min_h_0().flex().child(pane.clone()).into_any_element(),
            ),
        };
        v_flex()
            .id("chat-side")
            .track_focus(&self.side_focus)
            .size_full()
            .min_w_0()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.close_side(cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                h_flex()
                    .flex_none()
                    .h(px(40.))
                    .pl_3()
                    .pr_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(icon(mark, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(key)),
                    )
                    .child(
                        Button::new("side-open-full")
                            .icon(icon(IconName::Maximize2, IconSize::Md))
                            .label("Open full")
                            .ghost()
                            .small()
                            .tooltip("Open on its own page")
                            .on_click(cx.listener(|this, _, window, cx| this.open_side_full(window, cx))),
                    )
                    .child(
                        Button::new("side-close")
                            .icon(icon(IconName::X, IconSize::Md))
                            .ghost()
                            .small()
                            .accessibility_label(format!("Close {noun}"))
                            .tooltip("Close (Esc)")
                            .on_click(cx.listener(|this, _, _, cx| this.close_side(cx))),
                    ),
            )
            .child(body)
            .into_any_element()
    }
}
