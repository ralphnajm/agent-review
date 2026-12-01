//! The fixed navigation rail and the searchable, resizable section sidebar.

use std::collections::BTreeMap;

use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use super::board::Rail;
use super::resize_handle::Split;
use super::workspace::WorkspaceView;
use super::{OpenSettings, ToggleSidebar};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, NAV_BUTTON_SIZE, NAV_RAIL_WIDTH, SizeExt as _, Text};
use ar_store::ui_state::{SidebarGroup, SidebarState, TASKS_SIDEBAR};

pub(super) const DONE_PAGE_SIZE: usize = 32;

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

    pub(super) fn navigation_width(&self, window: &Window, cx: &App) -> Pixels {
        NAV_RAIL_WIDTH + if self.sidebar_visible() { Split::section(window, cx).width } else { Pixels::ZERO }
    }

    pub(super) fn render_sidebar_handle(window: &Window, cx: &Context<Self>) -> impl IntoElement + use<> {
        // The handle is laid out in the workspace row, which also includes the navigation rail.
        Split::section(window, cx).handle_at(NAV_RAIL_WIDTH, window, cx, Some(Self::toggle_sidebar))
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
                    .child(crate::ui::avatar::avatar(
                        self.operator.as_ref().map(|(_, profile)| profile),
                        IconSize::Xl,
                        cx,
                    ))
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
        let width = Split::section(window, cx).width;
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
                h_flex()
                    .px_2()
                    .gap_1()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&input)
                                .small()
                                .cleanable(true)
                                .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                        ),
                    )
                    .when(section == Rail::Tasks, |row| {
                        row.children(self.render_filter_button(TASKS_SIDEBAR, gpui::Anchor::TopLeft, cx))
                    }),
            )
            .child(v_flex().id("section-scroll").min_h_0().flex_1().w_full().overflow_y_scroll().child(body))
    }
}
