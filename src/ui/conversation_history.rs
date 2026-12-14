//! The Conversations history page and the sidebar's link to it.

use std::{ops::Range, time::Duration};

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, HighlightStyle, InteractiveElement as _,
    IntoElement, ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledText, Task, Window, accesskit::Role, div, point, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use jiff::{Timestamp, tz::TimeZone};

use ar_data::history::{self, Hit};
use ar_tasks::ThreadRef;

use super::{
    board::Rail,
    empty::empty_state,
    icons::{IconName, icon},
    sidebar::path_name,
    sizes::{IconSize, SizeExt as _, Text},
    workspace::WorkspaceView,
};

type Query = (String, Vec<(String, String)>);

#[derive(Default)]
struct Search {
    query: Option<Query>,
    hits: Option<Result<Vec<Hit>, ar_data::Error>>,
    task: Option<Task<()>>,
}

impl Search {
    fn request(&mut self, query: Query, cx: &Context<WorkspaceView>) {
        if self.query.as_ref() == Some(&query) {
            return;
        }
        self.query = Some(query.clone());
        self.hits = None;
        self.task = Some(cx.spawn(async move |view, cx| {
            let (query, threads) = query;
            // Pasting or typing several letters should only start one database read.
            if !query.is_empty() {
                cx.background_executor().timer(Duration::from_millis(80)).await;
            }
            let hub = crate::data::database().clone();
            let hits =
                cx.background_spawn(async move { hub.read(|read| history::search(read, &threads, &query)) }).await;
            if let Err(err) = &hits {
                tracing::error!("Could not search conversation history: {err}");
            }
            let _ = view.update(cx, |view, cx| {
                view.history.page.hits = Some(hits);
                cx.notify();
            });
        }));
    }
}

pub(super) struct History {
    input: Entity<InputState>,
    scroll: ScrollHandle,
    threads: Vec<(ThreadRef, String)>,
    page: Search,
}

impl History {
    pub(super) fn new(query: &str, window: &mut Window, cx: &mut Context<WorkspaceView>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search history").default_value(query));
        cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.sidebar.history_query = input.read(cx).value().to_string();
                this.history.scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        })
        .detach();
        let scroll = ScrollHandle::new();
        if let Some(anchor) = super::places::store().anchor("conversation-history") {
            scroll.set_offset(point(px(0.), px(-anchor.offset)));
        }
        Self { input, scroll, threads: Vec::new(), page: Search::default() }
    }
}

impl WorkspaceView {
    pub(super) fn prepare_history(&mut self, cx: &Context<Self>) {
        if self.rail() != Rail::Conversations {
            return;
        }
        self.history.threads = self.done_conversations(cx);
        let threads =
            || self.history.threads.iter().map(|(thread, title)| (thread.id.clone(), title.clone())).collect();
        if self.sidebar.history_open && !self.history.threads.is_empty() {
            let query = (self.sidebar.history_query.trim().to_owned(), threads());
            self.history.page.request(query, cx);
        } else {
            self.history.page = Search::default();
        }
        if self.sidebar.history_open && self.history.page.hits.is_some() {
            super::places::store().scrolled(
                "conversation-history".to_owned(),
                ar_store::ui_state::Anchor { item: 0, offset: -f32::from(self.history.scroll.offset().y) },
            );
        }
    }

    pub(super) fn focus_history(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.history.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_review(window, cx);
        self.show_rail(Rail::Conversations, cx);
        self.sidebar.history_open = true;
        self.focus_history(window, cx);
        cx.notify();
    }

    pub(super) fn render_history_link(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let count = self.history.threads.len();
        history_link("conversation-history", self.sidebar.history_open, count, cx, Self::open_history)
    }

    pub(super) fn render_history_header(cx: &App) -> AnyElement {
        history_header("Conversation history", cx)
    }

    pub(super) fn render_history(&self, cx: &mut Context<Self>) -> AnyElement {
        let has_results =
            self.history.page.hits.as_ref().is_some_and(|hits| hits.as_ref().is_ok_and(|hits| !hits.is_empty()));
        let body =
            if self.history.threads.is_empty() {
                history_empty(
                    IconName::Archive,
                    "No conversations in history",
                    "Conversations appear here when marked done.",
                    cx,
                )
            } else {
                match &self.history.page.hits {
                    Some(Ok(hits)) if hits.is_empty() => {
                        history_empty(IconName::Search, "No matching conversations", "Try different words.", cx)
                    }
                    Some(Ok(hits)) => {
                        let threads: std::collections::HashMap<_, _> =
                            self.history.threads.iter().map(|(thread, _)| (thread.id.as_str(), thread)).collect();
                        v_flex()
                            .w_full()
                            .gap_1()
                            .pb_4()
                            .children(hits.iter().filter_map(|hit| {
                                Some(self.render_history_row(threads.get(hit.id.as_str())?, hit, cx))
                            }))
                            .into_any_element()
                    }
                    Some(Err(_)) => history_empty(
                        IconName::Archive,
                        "Couldn't load conversation history",
                        "Change the search to try again.",
                        cx,
                    ),
                    None => div().into_any_element(),
                }
            };
        history_page(&self.history.input, "conversation-history-results", &self.history.scroll, has_results, body, cx)
    }

    fn render_history_row(&self, thread: &ThreadRef, hit: &Hit, cx: &mut Context<Self>) -> AnyElement {
        let Some(meta) = self.workspace.thread(&thread.repo, &thread.id) else { return div().into_any_element() };
        let theme = cx.theme().clone();
        let repo = if thread.repo == self.workspace.no_repo() { "No repo".into() } else { path_name(&thread.repo) };
        let date = Timestamp::from_second(meta.finished_at())
            .ok()
            .map_or_else(String::new, |at| at.to_zoned_datetime(TimeZone::system()).strftime("%b %-d, %Y").to_string());
        let (open, reopen, delete) = (thread.clone(), thread.clone(), thread.clone());
        let title = marked(&meta.title, &hit.title_matches, cx);
        let snippet = marked(&hit.excerpt.text, &hit.excerpt.matches, cx);
        h_flex()
            .id(SharedString::from(format!("history-{}", thread.id)))
            .role(Role::Button)
            .aria_label(meta.title.clone())
            .tab_index(0)
            .w_full()
            .p_2()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .hover(|row| row.bg(theme.sidebar_accent))
            .focus_visible(|row| row.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, window, cx| this.open_thread(&open.repo, &open.id, window, cx)))
            .child(super::assets::agent_icon(meta.agent).size(IconSize::Lg.px()).flex_none())
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_1()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text(Text::Sm, cx)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .max_w(px(160.))
                                    .min_w_0()
                                    .truncate()
                                    .px_1()
                                    .rounded_md()
                                    .bg(theme.muted)
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(gpui::text!(repo)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(gpui::text!(date)),
                            ),
                    )
                    .child(
                        div()
                            .id("history-message")
                            .role(Role::Label)
                            .aria_value(hit.excerpt.text.clone())
                            .min_w_0()
                            .truncate()
                            .text(Text::Sm, cx)
                            .text_color(theme.muted_foreground)
                            .child(snippet),
                    ),
            )
            .child(Button::new("history-reopen").ghost().small().label("Reopen").on_click(cx.listener(
                move |this, _, window, cx| {
                    cx.stop_propagation();
                    if let Some(runner) = this.load_runner(&reopen.repo, &reopen.id, cx) {
                        runner.update(cx, crate::runner::ThreadRunner::reopen);
                        this.open_thread(&reopen.repo, &reopen.id, window, cx);
                        if let Some(chat) = this.active_chat().cloned() {
                            chat.update(cx, |chat, cx| chat.focus_input(window, cx));
                        }
                    }
                },
            )))
            .when(self.can_delete_chat(thread), |row| {
                row.child(
                    Button::new("history-delete")
                        .ghost()
                        .small()
                        .icon(icon(IconName::Trash, IconSize::Sm))
                        .accessibility_label("Delete forever")
                        .tooltip("Delete forever")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.confirm_chat_delete(delete.clone(), window, cx);
                        })),
                )
            })
            .into_any_element()
    }
}

pub(super) fn history_empty(glyph: IconName, title: &'static str, hint: &'static str, cx: &App) -> AnyElement {
    div()
        .id("history-empty")
        .role(Role::Label)
        .aria_value(title)
        .aria_description(hint)
        .size_full()
        .child(empty_state(glyph, title, hint, None, cx))
        .into_any_element()
}

fn marked(text: &str, ranges: &[Range<usize>], cx: &App) -> StyledText {
    let style = HighlightStyle {
        color: Some(cx.theme().primary),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    StyledText::new(text.to_owned()).with_highlights(ranges.iter().cloned().map(|range| (range, style)))
}

/// The sidebar's link to a history page, at the foot of its section: a border above, the
/// Archive icon, "History" and how many are in it.
pub(super) fn history_link(
    id: &'static str,
    selected: bool,
    count: usize,
    cx: &mut Context<WorkspaceView>,
    open: fn(&mut WorkspaceView, &mut Window, &mut Context<WorkspaceView>),
) -> impl IntoElement + use<> {
    let theme = cx.theme().clone();
    let count = count.to_string();
    div().flex_none().px_1().pt_1().border_t_1().border_color(theme.sidebar_border).child(
        Button::new(id)
            .ghost()
            .w_full()
            .h_8()
            .gap_2()
            .selected(selected)
            .accessibility_label(format!("History, {count}"))
            .toggled(selected)
            .child(icon(IconName::Archive, IconSize::Md).text_color(theme.muted_foreground))
            .child(div().flex_1().text_left().text(Text::Sm, cx).child("History"))
            .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(count))
            .on_click(cx.listener(move |this, _, window, cx| open(this, window, cx))),
    )
}

/// The top bar of a history page.
pub(super) fn history_header(title: &'static str, cx: &App) -> AnyElement {
    h_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .pl_4()
        .gap_2()
        .text(Text::Sm, cx)
        .child(icon(IconName::Archive, IconSize::Sm).text_color(cx.theme().muted_foreground))
        .child(div().font_weight(FontWeight::SEMIBOLD).child(gpui::text!(title)))
        .into_any_element()
}

/// A history page: the search box above the results, which scroll once there are some.
pub(super) fn history_page(
    input: &Entity<InputState>,
    results_id: &'static str,
    scroll: &ScrollHandle,
    has_results: bool,
    body: AnyElement,
    cx: &App,
) -> AnyElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .max_w(px(720.))
        .mx_auto()
        .px_4()
        .pt_4()
        .gap_3()
        .child(
            Input::new(input)
                .cleanable(true)
                .prefix(icon(IconName::Search, IconSize::Md).text_color(cx.theme().muted_foreground)),
        )
        .child(
            div()
                .id(results_id)
                .w_full()
                .flex_1()
                .min_h_0()
                .when(has_results, |list| list.overflow_y_scroll().track_scroll(scroll))
                .child(body),
        )
        .into_any_element()
}
