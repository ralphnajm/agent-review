//! The Reviews screen: every open review in the sidebar by who it waits on (you,
//! then others), the selected one beside it on its own review screen. The done
//! ones are in the history page the sidebar's link opens. Screens stay alive as you switch, so each keeps its place
//! and what's being written; what's written is kept with the review's drafts.

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    div, point, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, WindowExt as _, h_flex, v_flex};

use super::board::Rail;
use super::conversation_history::{history_empty, history_header, history_link, history_page};
use super::empty::empty_state;
use super::review::{ReviewScreen, ScreenEvent};
use super::review_row::{ReviewRow, Section};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_tasks::ReviewId;

/// How many reviews' screens stay alive, the last ones shown.
const KEPT: usize = 8;

/// The Reviews screen's live state; what's selected and the history's search
/// are in the sidebar's saved state.
pub struct ReviewsPage {
    /// The review the keys are on in the list.
    cursor: Option<ReviewId>,
    /// The screens of the reviews shown lately, the latest first.
    screens: Vec<(ReviewId, Entity<ReviewScreen>, Subscription)>,
    /// What the list's keys go to.
    focus: FocusHandle,
    /// The history page's search, and how far its results are scrolled.
    history_input: Entity<InputState>,
    history_scroll: ScrollHandle,
}

impl ReviewsPage {
    pub fn new(query: &str, window: &mut Window, cx: &mut Context<WorkspaceView>) -> Self {
        let history_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search review history").default_value(query));
        cx.subscribe(&history_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.sidebar.review_history_query = input.read(cx).value().to_string();
                this.reviews_page.history_scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        })
        .detach();
        let history_scroll = ScrollHandle::new();
        if let Some(anchor) = super::places::store().anchor("review-history") {
            history_scroll.set_offset(point(px(0.), px(-anchor.offset)));
        }
        Self { cursor: None, screens: Vec::new(), focus: cx.focus_handle(), history_input, history_scroll }
    }

    fn screen(&self, id: ReviewId) -> Option<&Entity<ReviewScreen>> {
        self.screens.iter().find(|(of, ..)| *of == id).map(|(_, screen, _)| screen)
    }
}

/// What the list shows, in order.
struct Listing {
    sections: [(Section, Vec<ReviewRow>); 2],
}

impl WorkspaceView {
    /// The reviews that wait on the operator, for the rail's badge.
    pub(super) fn reviews_waiting_on_me(&self) -> usize {
        self.tasks.tasks().review_inbox().waiting_on_you.len()
    }

    fn review_requester(&self, review: &ar_tasks::CodeReview) -> String {
        review
            .requester
            .as_ref()
            .and_then(|thread| self.workspace.thread(&thread.repo, &thread.id))
            .map_or_else(|| self.actor_name(&review.created_by), |meta| meta.title.clone())
    }

    fn listed_review(&self, review: &ar_tasks::CodeReview, section: Section) -> ReviewRow {
        ReviewRow::new(review, self.tasks.tasks(), section, Some(self.review_requester(review)))
    }

    /// The open reviews, by who they wait on.
    fn review_listing(&self) -> Listing {
        let inbox = self.tasks.tasks().review_inbox();
        let rows = |reviews: &[&ar_tasks::CodeReview], section| {
            reviews.iter().map(|review| self.listed_review(review, section)).collect::<Vec<_>>()
        };
        Listing {
            sections: [
                (Section::WaitingOnYou, rows(&inbox.waiting_on_you, Section::WaitingOnYou)),
                (Section::WaitingOnOthers, rows(&inbox.waiting_on_others, Section::WaitingOnOthers)),
            ],
        }
    }

    /// The done reviews, newest first, those matching the history's search.
    fn done_reviews(&self) -> Vec<ReviewRow> {
        let query = self.sidebar.review_history_query.trim().to_lowercase();
        let inbox = self.tasks.tasks().review_inbox();
        inbox
            .done
            .iter()
            .map(|review| self.listed_review(review, Section::Done))
            .filter(|row| query.is_empty() || row.matches(&query))
            .collect()
    }

    /// The reviews the list shows, in order, for the keys.
    fn visible_reviews(&self) -> Vec<ReviewId> {
        self.review_listing().sections.into_iter().flat_map(|(_, rows)| rows.into_iter().map(|row| row.id)).collect()
    }

    /// Whether the history page is in the main area.
    pub(super) fn review_history_showing(&self) -> bool {
        self.rail() == Rail::Reviews && self.sidebar.review_history_open && self.sidebar.review.is_none()
    }

    pub(super) fn focus_reviews(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.reviews_page.focus.focus(window, cx);
    }

    /// Whether the keys are in the review shown beside the list.
    pub(super) fn reviews_screen_focused(&self, window: &Window, cx: &App) -> bool {
        self.rail() == Rail::Reviews
            && self.sidebar.review.is_some_and(|id| {
                self.reviews_page.screen(ReviewId(id)).is_some_and(|screen| screen.read(cx).has_focus(window, cx))
            })
    }

    /// Makes sure the selected review has its screen, and that only it follows its branch.
    pub(super) fn prepare_reviews(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let showing = self.rail() == Rail::Reviews && self.review_screen.is_none();
        let selected = self.sidebar.review.map(ReviewId);
        if showing
            && let Some(id) = selected
            && self.reviews_page.screen(id).is_none()
            && !self.add_review_screen(id, window, cx)
        {
            // The review is gone (its ticket was deleted).
            self.sidebar.review = None;
        }
        for (id, screen, _) in &self.reviews_page.screens {
            let shown = showing && Some(*id) == selected;
            screen.update(cx, |screen, cx| screen.set_shown(shown, cx));
        }
    }

    /// Builds review `id`'s screen and keeps it; false when there's no such review.
    fn add_review_screen(&mut self, id: ReviewId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(screen) = self.new_review_screen(id, window, cx) else { return false };
        let subscription = cx.subscribe_in(&screen, window, |this, _, event: &ScreenEvent, window, cx| match event {
            ScreenEvent::Close | ScreenEvent::OpenFull => this.deselect_review(window, cx),
            event => this.follow_review_event(event, window, cx),
        });
        self.reviews_page.screens.insert(0, (id, screen, subscription));
        self.reviews_page.screens.truncate(KEPT);
        true
    }

    /// Opens review `id` beside the list; `focus` gives it the keys.
    pub(super) fn select_review(&mut self, id: ReviewId, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.reviews_page.cursor = Some(id);
        self.sidebar.review = Some(id.0);
        self.sidebar.review_history_open = false;
        if self.reviews_page.screen(id).is_none() && !self.add_review_screen(id, window, cx) {
            self.sidebar.review = None;
            cx.notify();
            return;
        }
        // The latest shown stays the longest.
        if let Some(at) = self.reviews_page.screens.iter().position(|(of, ..)| *of == id) {
            let kept = self.reviews_page.screens.remove(at);
            self.reviews_page.screens.insert(0, kept);
        }
        if focus && let Some(screen) = self.reviews_page.screen(id) {
            screen.update(cx, |screen, cx| screen.focus(window, cx));
        }
        cx.notify();
    }

    /// Back from the review to the list, the cursor where it was.
    fn deselect_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar.review = None;
        self.focus_reviews(window, cx);
        cx.notify();
    }

    /// The next review waiting on the operator after the one open, from anywhere.
    pub(super) fn next_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let waiting: Vec<ReviewId> =
            self.tasks.tasks().review_inbox().waiting_on_you.iter().map(|review| review.id).collect();
        let current = self.sidebar.review.map(ReviewId).filter(|_| self.rail() == Rail::Reviews);
        let next = match current.and_then(|id| waiting.iter().position(|of| *of == id)) {
            Some(at) => waiting.get((at + 1) % waiting.len()).copied(),
            None => waiting.first().copied(),
        };
        let Some(next) = next else {
            window.push_notification(Notification::info("Nothing waiting on you"), cx);
            return;
        };
        self.close_review(window, cx);
        self.show_rail(Rail::Reviews, cx);
        self.select_review(next, true, window, cx);
    }

    fn move_review_cursor(&mut self, step: isize, cx: &mut Context<Self>) {
        let visible = self.visible_reviews();
        if visible.is_empty() {
            return;
        }
        let from = self.reviews_page.cursor.or_else(|| self.sidebar.review.map(ReviewId));
        let at = from.and_then(|id| visible.iter().position(|of| *of == id));
        let to = match at {
            Some(at) => at.saturating_add_signed(step).min(visible.len() - 1),
            None if step > 0 => 0,
            None => visible.len() - 1,
        };
        self.reviews_page.cursor = Some(visible[to]);
        // The row's place among what the list draws: a header before each section shown, then its rows.
        let mut child = 0;
        for (_, rows) in &self.review_listing().sections {
            if rows.is_empty() {
                continue;
            }
            child += 1;
            if let Some(row) = rows.iter().position(|row| row.id == visible[to]) {
                self.sidebar_scroll[&Rail::Reviews].scroll_to_item(child + row);
                break;
            }
            child += rows.len();
        }
        cx.notify();
    }

    fn reviews_key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.modified() || window.has_focused_input(cx) || window.has_active_dialog(cx) {
            return;
        }
        match event.keystroke.key.as_str() {
            "j" | "down" => self.move_review_cursor(1, cx),
            "k" | "up" => self.move_review_cursor(-1, cx),
            "enter" if !event.is_held => {
                let Some(id) = self.reviews_page.cursor.or_else(|| self.sidebar.review.map(ReviewId)) else {
                    return;
                };
                self.select_review(id, true, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The sidebar: the open reviews by section, and the link to the history of the done ones.
    pub(super) fn render_reviews_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let listing = self.review_listing();
        let (now, selected) = (now(), self.sidebar.review.map(ReviewId));
        let cursor = self.reviews_page.cursor;
        let total: usize = listing.sections.iter().map(|(_, rows)| rows.len()).sum();

        let mut list: Vec<AnyElement> = Vec::new();
        for (section, rows) in &listing.sections {
            if rows.is_empty() {
                continue;
            }
            let label = match section {
                Section::WaitingOnYou => "Waiting on you",
                Section::WaitingOnOthers | Section::Done => "Waiting on others",
            };
            let heading = SharedString::from(format!("{label} · {}", rows.len()));
            list.push(
                h_flex()
                    .id(SharedString::from(format!("reviews-section-{label}")))
                    .mx_1()
                    .px_2()
                    .h_7()
                    .gap_1p5()
                    .rounded_md()
                    .text(Text::Xs, cx)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .role(gpui::Role::Heading)
                    .aria_label(heading.clone())
                    .child(heading)
                    .into_any_element(),
            );
            for row in rows {
                let id = row.id;
                list.push(
                    row.render(selected == Some(id), cursor == Some(id), now, cx)
                        .on_click(cx.listener(move |this, _, window, cx| this.select_review(id, true, window, cx)))
                        .into_any_element(),
                );
            }
        }

        v_flex()
            .size_full()
            .child(
                v_flex()
                    .id("reviews-scroll")
                    .track_focus(&self.reviews_page.focus)
                    .on_key_down(cx.listener(Self::reviews_key))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pt_2()
                    .gap_0p5()
                    .overflow_y_scroll()
                    .track_scroll(&self.sidebar_scroll[&Rail::Reviews])
                    .children(list)
                    .when(total == 0, |list| {
                        list.child(div().px_3().py_2().text_color(theme.muted_foreground).child("No open reviews"))
                    }),
            )
            .into_any_element()
    }

    pub(super) fn render_review_history_link(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let count = self.tasks.tasks().review_inbox().done.len();
        history_link("review-history", self.sidebar.review_history_open, count, cx, Self::open_review_history)
    }

    /// Opens the history page of the done reviews, its search focused.
    fn open_review_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_review(window, cx);
        self.show_rail(Rail::Reviews, cx);
        self.sidebar.review = None;
        self.sidebar.review_history_open = true;
        self.focus_review_history(window, cx);
        cx.notify();
    }

    pub(super) fn focus_review_history(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.reviews_page.history_input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn render_review_history(&self, cx: &mut Context<Self>) -> AnyElement {
        let (rows, now) = (self.done_reviews(), now());
        let done = self.tasks.tasks().review_inbox().done.len();
        let page = &self.reviews_page;
        if done > 0 {
            super::places::store().scrolled(
                "review-history".to_owned(),
                ar_store::ui_state::Anchor { item: 0, offset: -f32::from(page.history_scroll.offset().y) },
            );
        }
        let has_results = !rows.is_empty();
        let body = if done == 0 {
            history_empty(IconName::Archive, "No reviews in history", "Reviews appear here when they're done.", cx)
        } else if rows.is_empty() {
            history_empty(IconName::Search, "No matching reviews", "Try different words.", cx)
        } else {
            v_flex()
                .w_full()
                .gap_1()
                .pb_4()
                .children(rows.into_iter().map(|row| {
                    let id = row.id;
                    row.render(false, false, now, cx)
                        .on_click(cx.listener(move |this, _, window, cx| this.select_review(id, true, window, cx)))
                }))
                .into_any_element()
        };
        history_page(&page.history_input, "review-history-results", &page.history_scroll, has_results, body, cx)
    }

    /// The top bar: the open review's, or the screen's name.
    pub(super) fn render_reviews_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let screen = self.sidebar.review.and_then(|id| self.reviews_page.screen(ReviewId(id)).cloned());
        match screen {
            Some(screen) => screen.update(cx, |screen, cx| screen.render_header(cx)),
            None if self.review_history_showing() => history_header("Review history", cx),
            None => h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .pl_4()
                .gap_2()
                .text(Text::Sm, cx)
                .child(icon(IconName::GitPullRequest, IconSize::Sm).text_color(cx.theme().muted_foreground))
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Reviews"))
                .into_any_element(),
        }
    }

    /// The open review, or a prompt to open one.
    pub(super) fn render_reviews_main(&self, cx: &mut Context<Self>) -> AnyElement {
        let screen = self.sidebar.review.and_then(|id| self.reviews_page.screen(ReviewId(id)).cloned());
        let body = match screen {
            Some(screen) => div().size_full().child(screen).into_any_element(),
            None if self.review_history_showing() => return self.render_review_history(cx),
            None => empty_state(
                IconName::GitPullRequest,
                "No review open",
                "Pick a review from the list, or press Enter on one.",
                None,
                cx,
            )
            .into_any_element(),
        };
        div().flex_1().min_w_0().h_full().child(body).into_any_element()
    }
}
