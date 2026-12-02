//! The window's one top bar: the navigation brand, the active view's header,
//! then the window's controls (minimize, maximize,
//! close). Dragging it moves the window, double-clicking it maximizes or
//! restores the window, and right-clicking it opens the window menu.
//!
//! macOS keeps its own traffic lights, on the left; elsewhere the app draws
//! the window's decorations itself.

use gpui::{
    AnyElement, App, Decorations, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement, Pixels,
    RenderOnce, StatefulInteractiveElement as _, Styled as _, Window, WindowControlArea, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{ActiveTheme as _, InteractiveElementExt as _, h_flex, tooltip::Tooltip, window_corner_radii};

use crate::config;
use crate::ui::assets::app_mark;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, TITLE_BAR_CONTROL_SIZE, TITLE_BAR_HEIGHT, Text};

/// Room for macOS's traffic lights.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS: Pixels = px(80.);

/// Whether a press on the bar may still turn into a window move.
#[derive(Default)]
struct Pressed(bool);

#[derive(IntoElement)]
pub struct TitleBar {
    children: Vec<AnyElement>,
}

impl TitleBar {
    pub fn new() -> Self {
        Self { children: Vec::new() }
    }
}

impl Default for TitleBar {
    fn default() -> Self {
        Self::new()
    }
}

impl ParentElement for TitleBar {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for TitleBar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let pressed = window.use_keyed_state("title-bar-press", cx, |_, _| Pressed::default());
        let client_decorated = matches!(window.window_decorations(), Decorations::Client { .. });
        let radii = window_corner_radii(window, cx);
        let theme = cx.theme();
        h_flex()
            .id("title-bar")
            .flex_none()
            .h(TITLE_BAR_HEIGHT)
            .w_full()
            .rounded_tl(radii.top_left)
            .rounded_tr(radii.top_right)
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.title_bar_border)
            .map(|this| {
                #[cfg(target_os = "macos")]
                if !window.is_fullscreen() {
                    return this.pl(TRAFFIC_LIGHTS);
                }
                this
            })
            .window_control_area(WindowControlArea::Drag)
            // Windows maximizes on a double click in the drag area itself.
            .when(!cfg!(target_os = "windows"), |this| {
                this.on_double_click(|_, window, _| {
                    if window.window_controls().maximize {
                        window.zoom_window();
                    }
                })
            })
            .on_mouse_down(MouseButton::Left, {
                let pressed = pressed.clone();
                // A button that took the press prevents the default; its click
                // must not move the window.
                move |_, window, cx| pressed.update(cx, |pressed, _| pressed.0 = !window.default_prevented())
            })
            .on_mouse_up(MouseButton::Left, {
                let pressed = pressed.clone();
                move |_, _, cx| pressed.update(cx, |pressed, _| pressed.0 = false)
            })
            .on_mouse_down_out({
                let pressed = pressed.clone();
                move |_, _, cx| pressed.update(cx, |pressed, _| pressed.0 = false)
            })
            .on_mouse_move(move |event, window, cx| {
                let moving = pressed.update(cx, |pressed, _| std::mem::take(&mut pressed.0));
                if moving && event.pressed_button == Some(MouseButton::Left) {
                    window.start_window_move();
                }
            })
            .when(client_decorated, |this| {
                this.on_mouse_down(MouseButton::Right, |event, window, _| window.show_window_menu(event.position))
            })
            .child(h_flex().flex_1().min_w_0().h_full().children(self.children))
            .when(!cfg!(target_os = "macos"), |this| this.child(window_controls(window, cx)))
    }
}

/// A window control: a whole-height button on the right of the bar.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Minimize,
    Maximize,
    Close,
}

impl Control {
    fn id(self) -> &'static str {
        match self {
            Self::Minimize => "window-minimize",
            Self::Maximize => "window-maximize",
            Self::Close => "window-close",
        }
    }
}

/// Minimize, maximize or restore, and close, where the window can do them.
fn window_controls(window: &Window, cx: &App) -> impl IntoElement {
    let can = window.window_controls();
    h_flex()
        .h_full()
        .flex_none()
        .gap_1()
        .pr_1()
        .child(div().h(IconSize::Md.px()).border_l_1().border_color(cx.theme().sidebar_border))
        .when(can.minimize, |this| this.child(control(Control::Minimize, IconName::Minus, "Minimize", cx)))
        .when(can.maximize, |this| {
            let (glyph, tip) = if window.is_maximized() {
                (IconName::Minimize2, "Restore")
            } else {
                (IconName::Maximize2, "Maximize")
            };
            this.child(control(Control::Maximize, glyph, tip, cx))
        })
        .child(control(Control::Close, IconName::X, "Close", cx))
}

fn control(which: Control, glyph: IconName, tip: &'static str, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (hovered, hovered_text, pressed) = if which == Control::Close {
        (theme.danger, theme.danger_foreground, theme.danger_active)
    } else {
        (theme.secondary_hover, theme.secondary_foreground, theme.secondary_active)
    };
    div()
        .id(which.id())
        .flex()
        .items_center()
        .justify_center()
        .size(TITLE_BAR_CONTROL_SIZE)
        .rounded_md()
        .tab_index(0)
        .text_color(theme.muted_foreground)
        .hover(|style| style.bg(hovered).text_color(hovered_text))
        .focus_visible(|style| style.bg(hovered).text_color(hovered_text))
        .active(|style| style.bg(pressed).text_color(hovered_text))
        // Windows handles its own minimize and close areas; full screen is the app's.
        .when(cfg!(target_os = "windows"), |this| match which {
            Control::Minimize => this.window_control_area(WindowControlArea::Min),
            Control::Close => this.window_control_area(WindowControlArea::Close),
            Control::Maximize => this.window_control_area(WindowControlArea::Max),
        })
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            match which {
                _ if cfg!(target_os = "windows") && !cfg!(target_os = "macos") => {}
                Control::Maximize => window.zoom_window(),
                Control::Minimize => window.minimize_window(),
                Control::Close => window.remove_window(),
            }
        })
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .child(icon(glyph, IconSize::Md))
}

/// The app's mark and name, where the bar starts.
pub fn brand(cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .id("title-brand")
        .flex_none()
        .gap_2()
        .text(Text::Sm, cx)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(app_mark().size(IconSize::Md.px()).text_color(theme.foreground))
        .child(config::APP_NAME)
        .tooltip(|window, cx| Tooltip::new(format!("{} {}", config::APP_NAME, config::BUILD)).build(window, cx))
}

/// The bar's left part above the sidebar, as wide as it.
pub fn leading(width: Pixels, cx: &App) -> gpui::Div {
    h_flex().w(width).flex_none().h_full().px_3().gap_2().border_r_1().border_color(cx.theme().sidebar_border)
}

/// The options of a window drawn with this bar: its own decorations, on
/// Linux too, and the traffic lights centred in the bar on macOS.
pub fn window_options() -> gpui::WindowOptions {
    gpui::WindowOptions {
        titlebar: Some(gpui::TitlebarOptions {
            title: None,
            appears_transparent: true,
            traffic_light_position: Some(gpui::point(px(12.), px(13.))),
        }),
        // The bar moves the window itself.
        app_owns_titlebar_drag: true,
        window_decorations: Some(gpui::WindowDecorations::Client),
        ..Default::default()
    }
}
