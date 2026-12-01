//! The fixed navigation rail and the searchable, resizable section sidebar.

use std::collections::BTreeMap;

use gpui::{
    AnyElement, App, AppContext as _, Context, DragMoveEvent, Entity, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    img, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, v_flex};

use super::board::Rail;
use super::workspace::WorkspaceView;
use super::{OpenSettings, ToggleSidebar};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{
    IconSize, NAV_BUTTON_SIZE, NAV_RAIL_WIDTH, SIDEBAR_MAIN_MIN_WIDTH, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH,
    SIDEBAR_RESIZE_GRIP, SizeExt as _, Text,
};
use ar_profiles::{Avatar, Profile};
use ar_store::ui_state::{SidebarGroup, SidebarState};

pub(super) const DONE_PAGE_SIZE: usize = 32;

#[derive(Clone)]
struct SidebarResize;

pub(super) fn search_inputs(
    sidebar: &SidebarState,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) -> BTreeMap<Rail, Entity<InputState>> {
    [(Rail::Threads, "Search threads"), (Rail::Tasks, "Search tasks"), (Rail::Bots, "Search bots")]
        .into_iter()
        .map(|(section, placeholder)| {
            let query = sidebar.searches.get(&section).cloned().unwrap_or_default();
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(query));
            cx.subscribe(&input, move |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = input.read(cx).value().to_string();
                    this.sidebar.searches.insert(section, query);
                    this.done_limit = DONE_PAGE_SIZE;
                    this.save_settings();
                    cx.notify();
                }
            })
            .detach();
            (section, input)
        })
        .collect()
}

pub(super) fn path_name(path: &std::path::Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

pub(super) fn matches_query(query: &str, fields: &[&str]) -> bool {
    query.split_whitespace().all(|word| fields.iter().any(|field| field.to_lowercase().contains(word)))
}

pub(super) fn chevron(open: bool) -> IconName {
    if open { IconName::ChevronDown } else { IconName::ChevronRight }
}

/// The operator's avatar: their picture, or their initials on a color of the theme's.
fn profile_avatar(profile: Option<&Profile>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let size = IconSize::Xl.px();
    let (text, color_index) = match profile.map(|profile| &profile.avatar) {
        Some(Avatar::Image(path)) => {
            return img(path.clone()).size(size).rounded_full().flex_none().into_any_element();
        }
        Some(Avatar::Initials { text, color_index }) => (text.clone(), usize::from(*color_index)),
        None => (String::new(), 0),
    };
    let palette = [
        theme.chart_1,
        theme.chart_2,
        theme.chart_3,
        theme.chart_4,
        theme.chart_5,
        theme.blue,
        theme.cyan,
        theme.green,
        theme.magenta,
        theme.red,
        theme.yellow,
        theme.primary,
    ];
    let (background, foreground) = if text.is_empty() {
        (theme.sidebar_accent, theme.sidebar_accent_foreground)
    } else {
        (palette[color_index % palette.len()], theme.background)
    };
    div()
        .size(size)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(background)
        .text_color(foreground)
        .text(Text::Xs, cx)
        .font_weight(FontWeight::SEMIBOLD)
        .map(|avatar| {
            if text.is_empty() {
                avatar.child(icon(IconName::CircleUser, IconSize::Md))
            } else {
                avatar.child(SharedString::from(text))
            }
        })
        .into_any_element()
}

fn count_badge(count: usize, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .absolute()
        .top_0()
        .right_0()
        .min_w(IconSize::Md.px())
        .h(IconSize::Md.px())
        .px_1()
        .rounded_full()
        .bg(theme.warning)
        .text_color(theme.background)
        .text(Text::Xs, cx)
        .flex()
        .items_center()
        .justify_center()
        .child(SharedString::from(if count > 99 { "99+".into() } else { count.to_string() }))
}

impl WorkspaceView {
    pub(super) fn rail(&self) -> Rail {
        self.sidebar.section
    }

    pub(super) fn show_rail(&mut self, rail: Rail, cx: &mut Context<Self>) {
        self.sidebar.section = rail;
        self.app_settings = None;
        if rail == Rail::Tasks {
            self.project_settings = None;
        }
        self.save_settings();
        cx.notify();
    }

    pub(super) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar.visible = !self.sidebar.visible;
        self.save_settings();
        cx.notify();
    }

    pub(super) fn sidebar_query(&self) -> String {
        self.sidebar.searches.get(&self.rail()).map_or_else(String::new, |query| query.trim().to_lowercase())
    }

    pub(super) fn group_open(&self, group: &SidebarGroup) -> bool {
        !self.sidebar.collapsed.contains(group) || !self.sidebar_query().is_empty()
    }

    pub(super) fn toggle_group(&mut self, group: &SidebarGroup, cx: &mut Context<Self>) {
        if !self.sidebar_query().is_empty() {
            return;
        }
        if !self.sidebar.collapsed.remove(group) {
            self.sidebar.collapsed.insert(group.clone());
        }
        self.save_settings();
        cx.notify();
    }

    pub(super) fn sidebar_visible(&self) -> bool {
        self.sidebar.visible
    }

    fn max_sidebar_width(window: &Window) -> i32 {
        let available = (window.viewport_size().width - NAV_RAIL_WIDTH - SIDEBAR_MAIN_MIN_WIDTH).round();
        i32::try_from(u32::from(available)).unwrap_or(SIDEBAR_MAX_WIDTH).clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
    }

    fn sidebar_width(&self, window: &Window) -> Pixels {
        let width = self.sidebar.width.clamp(SIDEBAR_MIN_WIDTH, Self::max_sidebar_width(window));
        Pixels::from(width.cast_unsigned())
    }

    pub(super) fn navigation_width(&self, window: &Window) -> Pixels {
        NAV_RAIL_WIDTH + if self.sidebar_visible() { self.sidebar_width(window) } else { Pixels::ZERO }
    }

    pub(super) fn render_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let profile_name: SharedString =
            self.operator.as_ref().map_or_else(|| "Profile".into(), |(_, profile)| profile.name.clone().into());
        let entry = |id, glyph, label, section, count, cx: &mut Context<Self>| {
            div()
                .relative()
                .child(
                    Button::new(id)
                        .ghost()
                        .with_size(NAV_BUTTON_SIZE)
                        .size(NAV_BUTTON_SIZE)
                        .p_0()
                        .child(icon(glyph, IconSize::Lg))
                        .accessibility_label(label)
                        .tooltip(label)
                        .selected(self.app_settings.is_none() && self.rail() == section)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.show_rail(section, cx);
                        })),
                )
                .when(count > 0, |row| row.child(count_badge(count, cx)))
        };
        v_flex()
            .id("navigation-rail")
            .w(NAV_RAIL_WIDTH)
            .h_full()
            .flex_none()
            .items_center()
            .py_2()
            .gap_1()
            .bg(theme.title_bar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .text_color(theme.sidebar_foreground)
            .child(entry("rail-threads", IconName::MessagesSquare, "Threads", Rail::Threads, 0, cx))
            .child(entry("rail-tasks", IconName::SquareKanban, "Tasks", Rail::Tasks, self.waiting_on_me(cx).len(), cx))
            .child(entry("rail-bots", IconName::Bot, "Bots", Rail::Bots, self.bots_needing_operator(cx), cx))
            .child(
                Button::new("sidebar-toggle")
                    .ghost()
                    .with_size(NAV_BUTTON_SIZE)
                    .size(NAV_BUTTON_SIZE)
                    .p_0()
                    .child(icon(
                        if self.sidebar_visible() { IconName::PanelLeftClose } else { IconName::PanelLeftOpen },
                        IconSize::Lg,
                    ))
                    .accessibility_label("Toggle sidebar")
                    .tooltip_with_action(
                        if self.sidebar_visible() { "Hide sidebar" } else { "Show sidebar" },
                        &ToggleSidebar,
                        None,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("rail-profile")
                    .ghost()
                    .with_size(NAV_BUTTON_SIZE)
                    .size(NAV_BUTTON_SIZE)
                    .p_0()
                    .accessibility_label(profile_name.clone())
                    .tooltip(profile_name)
                    .child(profile_avatar(self.operator.as_ref().map(|(_, profile)| profile), cx))
                    .on_click(cx.listener(|this, _, window, cx| this.open_app_settings(window, cx))),
            )
            .child(
                Button::new("rail-settings")
                    .ghost()
                    .with_size(NAV_BUTTON_SIZE)
                    .size(NAV_BUTTON_SIZE)
                    .p_0()
                    .child(icon(IconName::Settings, IconSize::Lg))
                    .accessibility_label("Settings")
                    .tooltip_with_action("Settings", &OpenSettings, None)
                    .selected(self.app_settings.is_some())
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_app_settings(window, cx))),
            )
    }

    pub(super) fn render_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let section = self.rail();
        let width = self.sidebar_width(window);
        let input = self.sidebar_search[&section].clone();
        let body = match section {
            Rail::Threads => self.render_projects(cx),
            Rail::Tasks => self.render_task_sidebar(cx),
            Rail::Bots => self.render_bot_list(cx),
        };
        v_flex()
            .relative()
            .id(("section-sidebar", section as usize))
            .w(width)
            .h_full()
            .flex_none()
            .py_2()
            .gap_2()
            .text(Text::Sm, cx)
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                div().px_2().child(
                    Input::new(&input)
                        .small()
                        .cleanable(true)
                        .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                ),
            )
            .child(v_flex().id("section-scroll").min_h_0().flex_1().w_full().overflow_y_scroll().child(body))
            .child(
                div()
                    .id("sidebar-resize")
                    .absolute()
                    .right_0()
                    .top_0()
                    .h_full()
                    .w(SIDEBAR_RESIZE_GRIP)
                    .cursor_col_resize()
                    .hover(|style| style.bg(theme.sidebar_border))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, _| {
                            this.sidebar_resize_origin = Some((event.position.x, width));
                        }),
                    )
                    .on_drag(SidebarResize, |_, _, _, cx| cx.new(|_| gpui::Empty {}))
                    .on_drag_move(cx.listener(|this, event: &DragMoveEvent<SidebarResize>, window, cx| {
                        if let Some((origin, start_width)) = this.sidebar_resize_origin {
                            let pixels = (start_width + event.event.position.x - origin).round();
                            let width = i32::try_from(u32::from(pixels)).unwrap_or(SIDEBAR_MAX_WIDTH);
                            this.sidebar.width = width.clamp(SIDEBAR_MIN_WIDTH, Self::max_sidebar_width(window));
                            cx.notify();
                        }
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.finish_sidebar_resize()))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, _| this.finish_sidebar_resize())),
            )
    }

    fn finish_sidebar_resize(&mut self) {
        if self.sidebar_resize_origin.take().is_some() {
            self.save_settings();
        }
    }
}
