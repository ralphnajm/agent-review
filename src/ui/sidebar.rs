//! The fixed navigation rail and the resizable section sidebar.

use std::collections::BTreeMap;

use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, point,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, v_flex};

use super::board::Rail;
use super::resize_handle::Split;
use super::workspace::WorkspaceView;
use super::{OpenSettings, ToggleSidebar};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, NAV_BUTTON_SIZE, NAV_RAIL_WIDTH, SizeExt as _, TITLE_BAR_CONTROL_SIZE, Text};
use ar_store::settings::schema::Tab;
use ar_store::ui_state::{SidebarGroup, SidebarState};

/// The searches of the sections that have one: Tasks, on its board.
pub(super) fn search_inputs(
    sidebar: &SidebarState,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) -> BTreeMap<Rail, Entity<InputState>> {
    [(Rail::Tasks, "Search tasks")]
        .into_iter()
        .map(|(section, placeholder)| {
            let query = sidebar.searches.get(&section).cloned().unwrap_or_default();
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(query));
            cx.subscribe(&input, move |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = input.read(cx).value().to_string();
                    this.sidebar.searches.insert(section, query);
                    cx.notify();
                }
            })
            .detach();
            (section, input)
        })
        .collect()
}

pub(super) fn scroll_handles() -> BTreeMap<Rail, ScrollHandle> {
    [Rail::Conversations, Rail::Tasks, Rail::Projects, Rail::Reviews, Rail::Repos, Rail::Documents, Rail::Settings]
        .into_iter()
        .map(|section| {
            let handle = ScrollHandle::new();
            if let Some(anchor) = super::places::store().anchor(section.scroll_key()) {
                handle.set_offset(point(px(0.), px(-anchor.offset)));
            }
            (section, handle)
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
        if self.sidebar.section == Rail::Documents && rail != Rail::Documents {
            // What was typed in a document is saved on leaving it.
            self.documents.update(cx, super::documents::Documents::flush);
        }
        self.sidebar.section = rail;
        self.sidebar.history_open = false;
        if rail != Rail::Settings {
            self.app_settings = None;
            self.app_settings_events = None;
        }
        cx.notify();
    }

    /// Shows document `key` in Documents.
    pub(super) fn show_document(&mut self, key: ar_tasks::documents::DocId, cx: &mut Context<Self>) {
        self.show_rail(Rail::Documents, cx);
        self.documents.update(cx, |documents, cx| documents.open_document(key, cx));
    }

    pub(super) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar.visible = !self.sidebar.visible;
        cx.notify();
    }

    pub(super) fn section_query(&self, section: Rail) -> String {
        self.sidebar.searches.get(&section).map_or_else(String::new, |query| query.trim().to_lowercase())
    }

    pub(super) fn group_open(&self, group: &SidebarGroup) -> bool {
        self.sidebar.expanded.contains(group)
    }

    pub(super) fn toggle_group(&mut self, group: &SidebarGroup, cx: &mut Context<Self>) {
        if !self.sidebar.expanded.remove(group) {
            self.sidebar.expanded.insert(group.clone());
        }
        self.save_settings();
        cx.notify();
    }

    pub(super) fn sidebar_visible(&self) -> bool {
        self.sidebar.visible
    }

    /// Whether the section's sidebar is beside the main area: not for Tasks, whose views are tabs.
    pub(super) fn shows_sidebar(&self) -> bool {
        self.sidebar_visible() && self.rail() != Rail::Tasks
    }

    pub(super) fn navigation_width(&self, window: &Window, cx: &App) -> Pixels {
        NAV_RAIL_WIDTH + if self.shows_sidebar() { Split::section(window, cx).width } else { Pixels::ZERO }
    }

    pub(super) fn render_sidebar_handle(window: &Window, cx: &Context<Self>) -> impl IntoElement + use<> {
        // The handle is laid out in the workspace row, which also includes the navigation rail.
        Split::section(window, cx).handle_at(NAV_RAIL_WIDTH, window, cx, Some(Self::toggle_sidebar))
    }

    /// Hides the section sidebar from its header, or shows it from the rail's top.
    pub(super) fn sidebar_toggle(cx: &Context<Self>, expanded: bool) -> Button {
        let (glyph, label) = if expanded {
            (IconName::PanelLeftClose, "Hide sidebar")
        } else {
            (IconName::PanelLeftOpen, "Show sidebar")
        };
        Button::new("sidebar-toggle")
            .ghost()
            .with_size(TITLE_BAR_CONTROL_SIZE)
            .size(TITLE_BAR_CONTROL_SIZE)
            .p_0()
            .child(icon(glyph, IconSize::Md))
            .accessibility_label(label)
            .tooltip_with_action(label, &ToggleSidebar, None)
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_sidebar(cx);
            }))
    }

    pub(super) fn render_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        // The avatar opens the settings, the user's profile first.
        let settings_label: SharedString = self
            .operator
            .as_ref()
            .map_or_else(|| "Settings".into(), |(_, profile)| format!("{} · Settings", profile.name).into());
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
                        .selected(self.rail() == section)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_review(window, cx);
                            this.show_rail(section, cx);
                            // The board's keys (N, F, Delete…) work at once, nothing else having focus.
                            if section == Rail::Tasks {
                                this.focus_board(window, cx);
                            } else if section == Rail::Reviews {
                                this.focus_reviews(window, cx);
                            }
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
            .child(entry(
                "rail-conversations",
                IconName::MessagesSquare,
                "Conversations",
                Rail::Conversations,
                self.conversation_rail_count(cx),
                cx,
            ))
            .child(entry("rail-tasks", IconName::SquareKanban, "Tasks", Rail::Tasks, self.waiting_on_me(cx).len(), cx))
            .child(entry("rail-projects", IconName::Boxes, "Projects", Rail::Projects, 0, cx))
            .child(entry(
                "rail-reviews",
                IconName::GitPullRequest,
                "Reviews",
                Rail::Reviews,
                self.reviews_waiting_on_me(),
                cx,
            ))
            .child(entry("rail-repos", IconName::FolderGit2, "Repos", Rail::Repos, 0, cx))
            .child(entry("rail-documents", IconName::FileText, "Documents", Rail::Documents, 0, cx))
            .child(div().flex_1())
            .child(
                Button::new("rail-profile")
                    .ghost()
                    .with_size(NAV_BUTTON_SIZE)
                    .size(NAV_BUTTON_SIZE)
                    .p_0()
                    .accessibility_label(settings_label.clone())
                    .tooltip_with_action(settings_label, &OpenSettings, None)
                    .selected(self.rail() == Rail::Settings)
                    .child(crate::ui::avatar::avatar(
                        self.operator.as_ref().map(|(_, profile)| profile),
                        IconSize::Xl,
                        cx,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_app_settings(window, cx);
                        if let Some(page) = &this.app_settings {
                            page.update(cx, |page, cx| page.open_tab(Tab::General, window, cx));
                        }
                    })),
            )
    }

    pub(super) fn render_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let section = self.rail();
        let width = Split::section(window, cx).width;
        let input = match section {
            Rail::Settings => self.app_settings.as_ref().map(|page| page.read(cx).search_input().clone()),
            Rail::Conversations | Rail::Tasks | Rail::Projects | Rail::Reviews | Rail::Repos | Rail::Documents => None,
        };
        let body = match section {
            Rail::Conversations => self.render_conversations(cx),
            Rail::Tasks => div().into_any_element(),
            Rail::Projects => self.render_projects_sidebar(cx),
            Rail::Reviews => self.render_reviews_sidebar(cx),
            Rail::Repos => self.render_repos_sidebar(cx),
            Rail::Documents => self.documents.update(cx, |documents, cx| documents.render_tree(cx)),
            Rail::Settings => self.app_settings.as_ref().map_or_else(
                || div().into_any_element(),
                |page| page.update(cx, |page, cx| page.render_categories(cx)),
            ),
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
            .when_some(input, |sidebar, input| {
                sidebar.child(
                    div().px_2().child(
                        Input::new(&input)
                            .small()
                            .cleanable(true)
                            .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                    ),
                )
            })
            .when(section == Rail::Repos, |sidebar| sidebar.child(Self::render_repos_bar(cx)))
            .when(section == Rail::Documents, |sidebar| {
                sidebar.child(self.documents.update(cx, |documents, cx| documents.render_bar(cx)))
            })
            .child(
                v_flex()
                    .id("section-scroll")
                    .min_h_0()
                    .flex_1()
                    .w_full()
                    .when(!matches!(section, Rail::Conversations | Rail::Reviews), |scroll| {
                        scroll.overflow_y_scroll().track_scroll(&self.sidebar_scroll[&section])
                    })
                    .child(body),
            )
            .when(section == Rail::Conversations, |sidebar| sidebar.child(self.render_history_link(cx)))
            .when(section == Rail::Reviews, |sidebar| sidebar.child(self.render_review_history_link(cx)))
    }
}
