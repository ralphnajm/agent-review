//! The Reviews screen: every review in the sidebar by who it waits on (you,
//! then others, then the ones done), the selected one beside it on its own
//! review screen. Screens stay alive as you switch, so each keeps its place
//! and what's being written; what's written is kept with the review's drafts.

use std::path::PathBuf;

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    div, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use super::board::Rail;
use super::empty::empty_state;
use super::review::{ReviewScreen, ScreenEvent};
use super::review_row::{ReviewRow, Section};
use super::sidebar::chevron;
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::ui_state::SidebarGroup;
use ar_tasks::ReviewId;

/// How many reviews' screens stay alive, the last ones shown.
const KEPT: usize = 8;

/// The Reviews screen's live state; what's selected and the repo it's
/// narrowed to are in the sidebar's saved state.
pub struct ReviewsPage {
    /// The review the keys are on in the list.
    cursor: Option<ReviewId>,
    /// The screens of the reviews shown lately, the latest first.
    screens: Vec<(ReviewId, Entity<ReviewScreen>, Subscription)>,
    /// What the list's keys go to.
    focus: FocusHandle,
    scroll: ScrollHandle,
}

impl ReviewsPage {
    pub fn new(cx: &mut App) -> Self {
        Self { cursor: None, screens: Vec::new(), focus: cx.focus_handle(), scroll: ScrollHandle::new() }
    }

    fn screen(&self, id: ReviewId) -> Option<&Entity<ReviewScreen>> {
        self.screens.iter().find(|(of, ..)| *of == id).map(|(_, screen, _)| screen)
    }
}

/// What the list shows, as filtered, in order.
struct Listing {
    sections: [(Section, Vec<ReviewRow>); 3],
    /// The repos reviews are of, by name, for the repo picker.
    repos: Vec<(PathBuf, String)>,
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

    fn review_listing(&self) -> Listing {
        let inbox = self.tasks.tasks().review_inbox();
        let query = self.section_query(Rail::Reviews);
        let repo = self.sidebar.review_repo.as_ref();
        let host = self.sidebar.review_host.as_deref();
        let mut repos: Vec<(PathBuf, String)> = Vec::new();
        for review in inbox.all() {
            if let Some(project) = &review.repo
                && !repos.iter().any(|(path, _)| path == project)
            {
                repos.push((project.clone(), super::sidebar::path_name(project)));
            }
        }
        repos.sort_by_key(|repo| repo.1.to_lowercase());
        let rows = |reviews: &[&ar_tasks::CodeReview], section| {
            reviews
                .iter()
                .filter(|review| repo.is_none_or(|repo| review.repo.as_ref() == Some(repo)))
                .filter(|review| {
                    host.is_none_or(|host| {
                        host == crate::ui::task_filters::host_key(review.remote.as_ref().map(|r| r.host))
                    })
                })
                .map(|review| ReviewRow::new(review, self.tasks.tasks(), section, Some(self.review_requester(review))))
                .filter(|row| query.is_empty() || row.matches(&query))
                .collect::<Vec<_>>()
        };
        Listing {
            sections: [
                (Section::WaitingOnYou, rows(&inbox.waiting_on_you, Section::WaitingOnYou)),
                (Section::WaitingOnOthers, rows(&inbox.waiting_on_others, Section::WaitingOnOthers)),
                (Section::Done, rows(&inbox.done, Section::Done)),
            ],
            repos,
        }
    }

    /// Whether the ended reviews show: opened by hand, or while searching.
    fn reviews_done_open(&self) -> bool {
        self.group_open(&SidebarGroup::ReviewsDone) || !self.section_query(Rail::Reviews).is_empty()
    }

    /// The reviews the list shows, in order, for the keys.
    fn visible_reviews(&self) -> Vec<ReviewId> {
        let done_open = self.reviews_done_open();
        self.review_listing()
            .sections
            .into_iter()
            .filter(|(section, _)| *section != Section::Done || done_open)
            .flat_map(|(_, rows)| rows.into_iter().map(|row| row.id))
            .collect()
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
        let listing = self.review_listing();
        let done_open = self.reviews_done_open();
        let mut child = 0;
        for (section, rows) in &listing.sections {
            if rows.is_empty() {
                continue;
            }
            child += 1;
            if *section == Section::Done && !done_open {
                continue;
            }
            if let Some(row) = rows.iter().position(|row| row.id == visible[to]) {
                self.reviews_page.scroll.scroll_to_item(child + row);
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

    /// The sidebar: search, the repo to narrow to, and the reviews by section.
    pub(super) fn render_reviews_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let listing = self.review_listing();
        let (now, selected) = (now(), self.sidebar.review.map(ReviewId));
        let cursor = self.reviews_page.cursor;
        let done_open = self.reviews_done_open();
        let total: usize = listing.sections.iter().map(|(_, rows)| rows.len()).sum();

        let mut list: Vec<AnyElement> = Vec::new();
        for (section, rows) in &listing.sections {
            if rows.is_empty() {
                continue;
            }
            let (label, done) = match section {
                Section::WaitingOnYou => ("Waiting on you", false),
                Section::WaitingOnOthers => ("Waiting on others", false),
                Section::Done => ("Done", true),
            };
            let heading = SharedString::from(format!("{label} · {}", rows.len()));
            let header = h_flex()
                .id(SharedString::from(format!("reviews-section-{label}")))
                .mx_1()
                .px_2()
                .h_7()
                .gap_1p5()
                .rounded_md()
                .text(Text::Xs, cx)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .role(if done { gpui::Role::Button } else { gpui::Role::Heading })
                .aria_label(heading.clone())
                .when(done, |header| {
                    header
                        .tab_index(0)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.sidebar_accent))
                        .child(icon(chevron(done_open), IconSize::Sm))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_group(&SidebarGroup::ReviewsDone, cx)))
                })
                .child(heading);
            list.push(header.into_any_element());
            if done && !done_open {
                continue;
            }
            for row in rows {
                let id = row.id;
                list.push(
                    row.render(selected == Some(id), cursor == Some(id), now, cx)
                        .on_click(cx.listener(move |this, _, window, cx| this.select_review(id, true, window, cx)))
                        .into_any_element(),
                );
            }
        }

        let repo_label = self.sidebar.review_repo.as_ref().map_or_else(
            || "All repos".to_owned(),
            |repo| {
                listing
                    .repos
                    .iter()
                    .find(|(path, _)| path == repo)
                    .map_or_else(|| super::sidebar::path_name(repo), |(_, name)| name.clone())
            },
        );
        let view = cx.weak_entity();
        let repos = listing.repos.clone();
        let picker = Button::new("reviews-repo")
            .icon(icon(IconName::Folder, IconSize::Sm))
            .label(repo_label)
            .ghost()
            .small()
            .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
                let all = view.clone();
                menu = menu.item(PopupMenuItem::new("All repos").on_click(move |_, _, cx| {
                    let _ = all.update(cx, |this, cx| this.set_review_repo(None, cx));
                }));
                for (path, name) in &repos {
                    let (view, path) = (view.clone(), path.clone());
                    menu = menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| this.set_review_repo(Some(path.clone()), cx));
                    }));
                }
                menu
            });

        let host_label = match self.sidebar.review_host.as_deref() {
            None => "All hosts".to_owned(),
            Some("local") => "Local".to_owned(),
            Some(key) => ar_tasks::Host::ALL
                .into_iter()
                .find(|host| host.key() == key)
                .map_or_else(|| key.to_owned(), |host| host.label().to_owned()),
        };
        let host_view = cx.weak_entity();
        let host_picker = Button::new("reviews-host")
            .icon(icon(IconName::CloudCheck, IconSize::Sm))
            .label(host_label)
            .ghost()
            .small()
            .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
                let choices = [("All hosts", None), ("Local", Some("local")), ("GitHub", Some("github"))];
                for (label, key) in choices {
                    let view = host_view.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| this.set_review_host(key, cx));
                    }));
                }
                menu
            });

        v_flex()
            .size_full()
            .gap_2()
            .child(
                v_flex()
                    .px_2()
                    .gap_1()
                    .child(
                        Input::new(&self.sidebar_search[&Rail::Reviews])
                            .small()
                            .cleanable(true)
                            .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                    )
                    .child(h_flex().gap_1().child(picker).child(host_picker)),
            )
            .child(
                v_flex()
                    .id("reviews-scroll")
                    .track_focus(&self.reviews_page.focus)
                    .on_key_down(cx.listener(Self::reviews_key))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap_0p5()
                    .overflow_y_scroll()
                    .track_scroll(&self.reviews_page.scroll)
                    .children(list)
                    .when(total == 0, |list| {
                        list.child(div().px_3().py_2().text_color(theme.muted_foreground).child("No reviews"))
                    }),
            )
            .into_any_element()
    }

    fn set_review_host(&mut self, host: Option<&str>, cx: &mut Context<Self>) {
        self.sidebar.review_host = host.map(str::to_owned);
        cx.notify();
    }

    fn set_review_repo(&mut self, repo: Option<PathBuf>, cx: &mut Context<Self>) {
        self.sidebar.review_repo = repo;
        cx.notify();
    }

    /// The top bar: the open review's, or the screen's name.
    pub(super) fn render_reviews_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let screen = self.sidebar.review.and_then(|id| self.reviews_page.screen(ReviewId(id)).cloned());
        match screen {
            Some(screen) => screen.update(cx, |screen, cx| screen.render_header(cx)),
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
