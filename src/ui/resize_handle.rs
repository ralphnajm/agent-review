//! Shared horizontal split handle and window-size-specific pane widths.

use std::rc::Rc;

use gpui::{
    App, AppContext as _, DragMoveEvent, Global, InteractiveElement as _, MouseButton, MouseUpEvent,
    ParentElement as _, Pixels, StatefulInteractiveElement as _, Styled as _, Window, WindowId, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _};

use super::icons::{IconName, icon};
use super::places;
use super::sizes::{IconSize, NAV_RAIL_WIDTH, TITLE_BAR_CONTROL_SIZE};
use ar_store::ui_state::{Pane, WindowSizeClass};

const HIT_WIDTH: Pixels = px(6.);
const MAIN_MIN: Pixels = px(400.);
const PANEL_MIN: Pixels = px(240.);
const SIDEBAR_MIN: Pixels = px(200.);
const SIDEBAR_MAX: Pixels = px(480.);

// Keep one main pane, the navigation, and a right-side pane usable at the minimum window width.
pub(super) const WINDOW_MIN: Pixels = px(892.);

#[derive(Clone, Copy)]
pub(super) enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy)]
pub(super) struct Split {
    pane: Pane,
    class: WindowSizeClass,
    side: Side,
    pub width: Pixels,
    min: Pixels,
    max: Pixels,
}

#[derive(Clone, Copy)]
struct Drag {
    window: WindowId,
    pane: Pane,
    class: WindowSizeClass,
    origin: Pixels,
    width: Pixels,
}

#[derive(Default)]
struct Preview(Option<(Drag, Pixels)>);

impl Global for Preview {}

pub(super) fn pane_visible(pane: Pane) -> bool {
    places::store().read(|state| !state.hidden_panes.contains(&pane))
}

pub(super) fn show_pane(pane: Pane) {
    places::store().update(|state| {
        state.hidden_panes.remove(&pane);
    });
}

fn hide_pane(pane: Pane) {
    places::store().update(|state| {
        state.hidden_panes.insert(pane);
    });
}

pub(super) fn pane_toggle(pane: Pane, side: Side, label: &'static str) -> Button {
    let visible = pane_visible(pane);
    let glyph = match (side, visible) {
        (Side::Left, true) => IconName::PanelLeftClose,
        (Side::Left, false) => IconName::PanelLeftOpen,
        (Side::Right, _) => IconName::PanelRight,
    };
    let tip = if visible { format!("Hide {label}") } else { format!("Show {label}") };
    Button::new(("toggle-pane", pane as usize))
        .ghost()
        .with_size(TITLE_BAR_CONTROL_SIZE)
        .size(TITLE_BAR_CONTROL_SIZE)
        .p_0()
        .child(icon(glyph, IconSize::Md))
        .accessibility_label(tip.clone())
        .tooltip(tip)
        .selected(visible)
        .on_click(move |_, window, _| {
            if visible {
                hide_pane(pane);
            } else {
                show_pane(pane);
            }
            window.refresh();
        })
}

fn size_class(width: Pixels) -> WindowSizeClass {
    if width < px(1100.) {
        WindowSizeClass::Compact
    } else if width > px(1800.) {
        WindowSizeClass::Wide
    } else {
        WindowSizeClass::Regular
    }
}

impl Split {
    /// The section sidebar leaves space for the main area and any inner pane.
    pub fn section(window: &Window, cx: &App) -> Self {
        Self::new(
            Pane::SectionSidebar,
            Side::Left,
            px(320.),
            SIDEBAR_MIN,
            SIDEBAR_MAX.min(window.viewport_size().width - NAV_RAIL_WIDTH - MAIN_MIN - PANEL_MIN),
            window,
            cx,
        )
    }

    pub fn settings(available: Pixels, window: &Window, cx: &App) -> Self {
        Self::new(
            Pane::SettingsTabs,
            Side::Left,
            px(232.),
            SIDEBAR_MIN,
            SIDEBAR_MAX.min(available - MAIN_MIN),
            window,
            cx,
        )
    }

    pub fn panel(pane: Pane, default: Pixels, available: Pixels, window: &Window, cx: &App) -> Self {
        Self::new(
            pane,
            Side::Right,
            default,
            PANEL_MIN,
            (window.viewport_size().width / 2.).min(available - MAIN_MIN),
            window,
            cx,
        )
    }

    pub fn bot_panel(available: Pixels, chat_panel_open: bool, window: &Window, cx: &App) -> Option<Self> {
        let available = if chat_panel_open { available - PANEL_MIN } else { available };
        (available >= MAIN_MIN + PANEL_MIN).then(|| Self::panel(Pane::BotPanel, px(360.), available, window, cx))
    }

    pub fn diff(available: Pixels, window: &Window, cx: &App) -> Self {
        let half = available / 2.;
        let min = SIDEBAR_MIN.min(half);
        Self::new(Pane::DiffColumns, Side::Left, half, min, available - min, window, cx)
    }

    fn new(pane: Pane, side: Side, default: Pixels, min: Pixels, max: Pixels, window: &Window, cx: &App) -> Self {
        let class = size_class(window.viewport_size().width);
        let max = max.max(Pixels::ZERO);
        let min = min.min(max);
        let width = active_preview(pane, class, window, cx).unwrap_or_else(|| {
            places::store().read(|state| state.pane_widths.get(&class)?.get(&pane).copied()).map_or(default, px)
        });
        Self { pane, class, side, width: width.clamp(min, max), min, max }
    }

    /// Place this last in the split's relative row so it receives input on both
    /// sides of the divider. The side is the pane whose width this handle controls.
    pub fn handle<V: 'static>(
        self,
        window: &Window,
        cx: &gpui::Context<V>,
        collapse: Option<fn(&mut V, &mut gpui::Context<V>)>,
    ) -> impl gpui::IntoElement + use<V> {
        self.handle_at(Pixels::ZERO, window, cx, collapse)
    }

    pub fn handle_at<V: 'static>(
        self,
        inset: Pixels,
        window: &Window,
        cx: &gpui::Context<V>,
        collapse: Option<fn(&mut V, &mut gpui::Context<V>)>,
    ) -> impl gpui::IntoElement + use<V> {
        let finish = Rc::new(cx.listener(move |view, _: &MouseUpEvent, window, cx| {
            let Some(width) = active_preview(self.pane, self.class, window, cx) else { return };
            cx.default_global::<Preview>().0 = None;
            if let Some(collapse) = collapse.filter(|_| width < self.min) {
                collapse(view, cx);
            } else if width < self.min
                && matches!(self.pane, Pane::BotPanel | Pane::TaskProperties | Pane::SettingsTabs)
            {
                hide_pane(self.pane);
            } else {
                self.save(Some(width.clamp(self.min, self.max)));
            }
            window.refresh();
        }));
        let finish_outside = finish.clone();
        let active = active_preview(self.pane, self.class, window, cx).is_some();
        let accent = cx.theme().primary;
        div()
            .id(("pane-resize", self.pane as usize))
            .absolute()
            .top_0()
            .h_full()
            .w(HIT_WIDTH)
            .when(matches!(self.side, Side::Left), |handle| handle.left(self.width + inset - HIT_WIDTH / 2.))
            .when(matches!(self.side, Side::Right), |handle| handle.right(self.width + inset - HIT_WIDTH / 2.))
            .occlude()
            .cursor_col_resize()
            .tab_index(0)
            .focus_visible(move |style| style.bg(accent.opacity(0.35)))
            .child(div().h_full().w(px(1.)).ml(HIT_WIDTH / 2.).when(active, |line| line.bg(accent)))
            .on_key_down(move |event, window, cx| {
                let key = &event.keystroke.key;
                if event.keystroke.modifiers == gpui::Modifiers::default() && matches!(key.as_str(), "left" | "right") {
                    let delta = if key == "left" { -px(16.) } else { px(16.) };
                    self.save(Some(self.move_by(self.width, delta).clamp(self.min, self.max)));
                    window.refresh();
                    cx.stop_propagation();
                }
            })
            .on_click(move |event, window, _| {
                if event.is_keyboard() || event.click_count() == 2 {
                    self.save(None);
                    window.refresh();
                }
            })
            .on_drag(self.pane, move |_, offset, window, cx| {
                let pointer = window.mouse_position().x;
                let drag = Drag {
                    window: window.window_handle().window_id(),
                    pane: self.pane,
                    class: self.class,
                    origin: pointer - offset.x + HIT_WIDTH / 2.,
                    width: self.width,
                };
                cx.default_global::<Preview>().0 = Some((drag, self.move_by(drag.width, pointer - drag.origin)));
                cx.new(|_| gpui::Empty)
            })
            .on_drag_move(move |event: &DragMoveEvent<Pane>, window, cx| {
                let Some((drag, _)) = cx.try_global::<Preview>().and_then(|preview| preview.0) else { return };
                if !drag.matches(self.pane, self.class, window) {
                    return;
                }
                let width = self.move_by(drag.width, event.event.position.x - drag.origin);
                cx.default_global::<Preview>().0 = Some((drag, width));
                window.refresh();
            })
            .on_mouse_up(MouseButton::Left, move |event, window, cx| finish(event, window, cx))
            .on_mouse_up_out(MouseButton::Left, move |event, window, cx| finish_outside(event, window, cx))
    }

    fn move_by(self, width: Pixels, delta: Pixels) -> Pixels {
        match self.side {
            Side::Left => width + delta,
            Side::Right => width - delta,
        }
    }

    fn save(self, width: Option<Pixels>) {
        places::store().update(|state| {
            if let Some(width) = width {
                state.pane_widths.entry(self.class).or_default().insert(self.pane, width.into());
            } else if let Some(widths) = state.pane_widths.get_mut(&self.class) {
                widths.remove(&self.pane);
            }
        });
    }
}

impl Drag {
    fn matches(self, pane: Pane, class: WindowSizeClass, window: &Window) -> bool {
        self.window == window.window_handle().window_id() && self.pane == pane && self.class == class
    }
}

fn active_preview(pane: Pane, class: WindowSizeClass, window: &Window, cx: &App) -> Option<Pixels> {
    let (drag, width) = cx.try_global::<Preview>()?.0?;
    (cx.has_active_drag() && drag.matches(pane, class, window)).then_some(width)
}

/// The width inside the navigation rail and section sidebar.
pub(super) fn workspace_width(window: &Window, cx: &App) -> Pixels {
    let visible = places::store().read(|state| state.sidebar.visible);
    let sidebar = if visible { Split::section(window, cx).width } else { Pixels::ZERO };
    window.viewport_size().width - NAV_RAIL_WIDTH - sidebar
}
