//! The terminals' panel below the main area: a tab for each shell the user
//! opened (named by its title and folder, with its close button), a button
//! for another, and the active terminal under them. Its top edge resizes
//! it; its height is kept with the UI state. A shell that ends closes its
//! tab, and the panel hides with its last one.

use std::path::Path;

use gpui::{
    AppContext as _, Context, DragMoveEvent, Entity, FocusHandle, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use super::view::{TerminalEvent, TerminalView};
use crate::ui::icons::{IconName, icon};
use crate::ui::places;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};

/// How tall the panel is until the user resizes it, and its bounds.
const HEIGHT: Pixels = px(300.);
const MIN_HEIGHT: Pixels = px(120.);
/// The room the panel leaves above it.
const ROOM_ABOVE: Pixels = px(220.);

/// A drag of the panel's top edge.
#[derive(Debug, Clone, Copy)]
struct Resize;

struct Tab {
    view: Entity<TerminalView>,
    _events: Subscription,
}

/// What the panel tells the view it's in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelEvent {
    /// It hid while it had the keys, which want a place to go.
    Left,
}

impl gpui::EventEmitter<PanelEvent> for TerminalPanel {}

/// The terminals' panel.
pub struct TerminalPanel {
    tabs: Vec<Tab>,
    active: usize,
    open: bool,
    height: Pixels,
    /// Holds the keys in the panel itself.
    focus: FocusHandle,
}

impl TerminalPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::with_height(places::store().read(|state| state.terminal_height).map_or(HEIGHT, px), cx)
    }

    fn with_height(height: Pixels, cx: &mut Context<Self>) -> Self {
        Self { tabs: Vec::new(), active: 0, open: false, height, focus: cx.focus_handle() }
    }

    /// Whether the panel shows.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Whether the keys are in it.
    pub fn has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.focus.contains_focused(window, cx)
            || self.tabs.iter().any(|tab| tab.view.focus_handle(cx).contains_focused(window, cx))
    }

    /// Opens a shell in `folder` in a new tab, shows it and gives it the keys.
    /// A shell that can't start is a notification.
    pub fn open_shell(&mut self, folder: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(message) = self.try_open_shell(folder, window, cx) {
            window.push_notification(Notification::error(message), cx);
        }
    }

    /// [`Self::open_shell`], giving why the shell couldn't start instead of saying so.
    /// With no terminal to show, the panel hides and the keys go back to the screen.
    fn try_open_shell(&mut self, folder: &Path, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        match TerminalView::start_shell(folder.to_path_buf()) {
            Ok(started) => {
                let view = cx.new(|cx| TerminalView::shell(started, cx));
                self.add(view, window, cx);
                Ok(())
            }
            Err(err) => {
                tracing::warn!(folder = %folder.display(), "Couldn't open a terminal: {err:#}");
                if self.tabs.is_empty() {
                    self.open = false;
                    cx.emit(PanelEvent::Left);
                } else {
                    self.open = true;
                    self.focus_active(window, cx);
                }
                cx.notify();
                Err(format!("Couldn't open a terminal: {err:#}"))
            }
        }
    }

    /// Shows the panel and gives it the keys (opening a shell in `folder`
    /// when it has none), or hides it when it has them.
    pub fn toggle(&mut self, folder: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if self.open && self.has_focus(window, cx) {
            self.open = false;
            cx.emit(PanelEvent::Left);
            cx.notify();
            return;
        }
        if self.tabs.is_empty() {
            self.open_shell(folder, window, cx);
            return;
        }
        self.open = true;
        self.focus_active(window, cx);
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active) {
            window.focus(&tab.view.focus_handle(cx), cx);
        }
    }

    /// Closes tab `index`, hanging its shell up.
    fn close(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        let had_keys = self.has_focus(window, cx);
        // Dropping the view drops its shell's session, which hangs it up.
        self.tabs.remove(index);
        if self.active >= index && self.active > 0 {
            self.active -= 1;
        }
        if self.tabs.is_empty() {
            self.open = false;
            if had_keys {
                cx.emit(PanelEvent::Left);
            }
        } else {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = index.min(self.tabs.len().saturating_sub(1));
        self.focus_active(window, cx);
        cx.notify();
    }

    fn render_tab(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let view = self.tabs[index].view.read(cx);
        let title = view.title();
        let folder = view
            .folder()
            .file_name()
            .map_or_else(|| view.folder().display().to_string(), |name| name.to_string_lossy().into_owned());
        let active = index == self.active;
        let label = SharedString::from(format!("{title} in {folder}"));
        h_flex()
            .id(("terminal-tab", index))
            .role(gpui::Role::Tab)
            .aria_label(label.clone())
            .h(px(28.))
            .pl_2()
            .pr_0p5()
            .gap_1p5()
            .rounded_md()
            .cursor_pointer()
            .text(Text::Sm, cx)
            .text_color(if active { theme.foreground } else { theme.muted_foreground })
            .when(active, |tab| tab.bg(theme.accent))
            .hover(|tab| tab.bg(theme.accent))
            .on_click(cx.listener(move |this, _, window, cx| this.select(index, window, cx)))
            .child(icon(IconName::Terminal, IconSize::Sm))
            .child(div().max_w(px(220.)).truncate().child(SharedString::from(title.clone())))
            .child(
                div().max_w(px(160.)).truncate().text_color(theme.muted_foreground).child(SharedString::from(folder)),
            )
            .child(
                Button::new(("close-terminal", index))
                    .icon(icon(IconName::X, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Close")
                    .accessibility_label(format!("Close {label}"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close(index, window, cx);
                    })),
            )
    }
}

impl TerminalPanel {
    /// Adds the shell `view` as the active tab, with the keys.
    fn add(&mut self, view: Entity<TerminalView>, window: &mut Window, cx: &mut Context<Self>) {
        let events = cx.subscribe_in(&view, window, |this, view, event, window, cx| match event {
            TerminalEvent::Ended => {
                if let Some(index) = this.tabs.iter().position(|tab| tab.view == *view) {
                    this.close(index, window, cx);
                }
            }
            TerminalEvent::Titled => cx.notify(),
            TerminalEvent::Changed => {}
        });
        self.tabs.push(Tab { view, _events: events });
        self.active = self.tabs.len() - 1;
        self.open = true;
        self.focus_active(window, cx);
        cx.notify();
    }
}

impl Render for TerminalPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let most = (window.viewport_size().height - ROOM_ABOVE).max(MIN_HEIGHT);
        let height = self.height.clamp(MIN_HEIGHT, most);
        let tabs: Vec<_> = (0..self.tabs.len()).map(|index| self.render_tab(index, cx).into_any_element()).collect();
        let folder = self.tabs.get(self.active).map(|tab| tab.view.read(cx).folder().to_path_buf());
        let new = Button::new("new-terminal")
            .icon(icon(IconName::Plus, IconSize::Sm))
            .ghost()
            .small()
            .tooltip("New terminal")
            .accessibility_label("New terminal")
            .when(folder.is_none(), gpui::Styled::invisible)
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(folder) = folder.clone() {
                    this.open_shell(&folder, window, cx);
                }
            }));
        let hide = Button::new("hide-terminals")
            .icon(icon(IconName::ChevronDown, IconSize::Sm))
            .ghost()
            .small()
            .tooltip("Hide terminals")
            .accessibility_label("Hide terminals")
            .on_click(cx.listener(|this, _, window, cx| {
                let had_keys = this.has_focus(window, cx);
                this.open = false;
                if had_keys {
                    cx.emit(PanelEvent::Left);
                }
                cx.notify();
            }));
        let tab = self.tabs.get(self.active);
        let body = v_flex()
            .size_full()
            .when_some(tab, |body, tab| body.child(div().flex_1().min_h_0().child(tab.view.clone())));
        v_flex()
            .id("terminals")
            .track_focus(&self.focus)
            .relative()
            .flex_none()
            .h(height)
            .w_full()
            .bg(theme.background)
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(36.))
                    .px_2()
                    .gap_1()
                    .children(tabs)
                    .child(new)
                    .child(div().flex_1())
                    .child(hide),
            )
            .child(div().flex_1().min_h_0().child(body))
            .child(
                // The top edge, which resizes it.
                div()
                    .id("terminals-resize")
                    .absolute()
                    .top(px(-3.))
                    .left_0()
                    .w_full()
                    .h(px(6.))
                    .cursor_row_resize()
                    .on_drag(Resize, |_, _, _, cx| cx.new(|_| gpui::Empty))
                    .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<Resize>, window, cx| {
                        let most = (window.viewport_size().height - ROOM_ABOVE).max(MIN_HEIGHT);
                        let top = event.bounds.top() + px(3.);
                        this.height = (this.height + top - event.event.position.y).clamp(MIN_HEIGHT, most);
                        let height = f32::from(this.height);
                        places::store().update_debounced(move |state| state.terminal_height = Some(height));
                        cx.notify();
                    })),
            )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_shell_that_cant_start_keeps_the_working_tabs() {
        let mut cx = gpui::TestAppContext::single();
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let panel = cx.new(|cx| TerminalPanel::with_height(HEIGHT, cx));
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            let ok = panel.update(cx, |panel, cx| panel.try_open_shell(dir.path(), window, cx));
            assert!(ok.is_ok());
            assert_eq!(panel.read(cx).tabs.len(), 1);
            let missing = dir.path().join("missing");
            let err = panel.update(cx, |panel, cx| panel.try_open_shell(&missing, window, cx));
            assert!(err.is_err_and(|message| message.contains("missing")));
            let panel = panel.read(cx);
            assert_eq!(panel.tabs.len(), 1, "the working tab stays");
            assert!(panel.is_open());
        });
    }

    #[test]
    fn a_shell_that_cant_start_in_an_empty_panel_hides_it_and_frees_the_keys() {
        let mut cx = gpui::TestAppContext::single();
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let panel = cx.new(|cx| TerminalPanel::with_height(HEIGHT, cx));
        let left = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = left.clone();
        cx.update(|cx| cx.subscribe(&panel, move |_, _: &PanelEvent, _| seen.set(true)).detach());
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            let missing = dir.path().join("missing");
            panel.update(cx, |panel, cx| {
                panel.open = true;
                assert!(panel.try_open_shell(&missing, window, cx).is_err());
            });
            assert!(!panel.read(cx).is_open(), "no blank panel");
        });
        assert!(left.get(), "the screen gets the keys back");
    }
}
