//! A review as one row of a list: its key, title, where it is and who asked
//! for it, its state, open threads and when it last moved. It holds no state
//! of the list showing it, so the Reviews screen and any other list (a
//! search) draw it the same; the caller adds what a click does.

use std::path::Path;

use gpui::{
    App, FontWeight, InteractiveElement as _, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::host_mark::host_mark;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_tasks::{CodeReview, Host, ReviewId, Tasks, review_activity};

/// Which section of the Reviews screen a review belongs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    WaitingOnYou,
    WaitingOnOthers,
}

/// What a row shows of a review.
#[derive(Debug, Clone)]
pub struct ReviewRow {
    pub id: ReviewId,
    /// What shows as its key: `CR-9`, or its key on its host (`agent-review#123`).
    pub key: String,
    pub title: String,
    /// Where the pull request lives, for one that isn't local; none for a local review.
    pub host: Option<Host>,
    /// The repo's folder name.
    pub repo: Option<String>,
    /// What shows of its ticket: its key on its host if it's hosted, else `AH-N`.
    pub ticket_key: Option<String>,
    /// Who asked for it: the thread's title, or the actor.
    pub requester: Option<String>,
    pub state_label: String,
    pub open_threads: usize,
    /// When it last moved, in Unix seconds.
    pub activity: i64,
}

impl ReviewRow {
    pub fn new(review: &CodeReview, tasks: &Tasks, requester: Option<String>) -> Self {
        Self {
            id: review.id,
            key: review.key(),
            title: review.title.clone(),
            host: review.remote.as_ref().map(|remote| remote.host),
            repo: review.repo.as_deref().map(folder_name),
            ticket_key: review.ticket().map(|ticket| tasks.key_of(ticket)),
            requester,
            state_label: review.state_label(),
            open_threads: review.request.open_threads().count(),
            activity: review_activity(review),
        }
    }

    /// Whether every word of `query` (lowercase) is in what the row shows.
    pub fn matches(&self, query: &str) -> bool {
        let ticket = self.ticket_key.clone().unwrap_or_default();
        let fields = [
            self.key.as_str(),
            self.title.as_str(),
            self.repo.as_deref().unwrap_or_default(),
            self.host.map_or("", Host::label),
            ticket.as_str(),
            self.requester.as_deref().unwrap_or_default(),
        ];
        crate::ui::sidebar::matches_query(query, &fields)
    }

    /// What the second line says: its key, when it last moved, then where, whose and how it stands.
    fn meta(&self, time: String) -> String {
        [
            Some(self.key.clone()),
            Some(time),
            self.repo.clone(),
            self.ticket_key.clone(),
            self.requester.clone(),
            Some(self.state_label.clone()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    }

    /// The row, for the caller to add its click to. `selected` marks the review open, `cursor` the
    /// one the keys are on; neither changes its size.
    pub fn render(&self, selected: bool, cursor: bool, now: i64, cx: &App) -> Stateful<gpui::Div> {
        let theme = cx.theme();
        let time = ar_store::threads::relative_time(now, self.activity);
        let threads = (self.open_threads > 0).then(|| {
            h_flex()
                .flex_none()
                .gap_1()
                .child(icon(IconName::MessageSquare, IconSize::Sm))
                .child(SharedString::from(self.open_threads.to_string()))
        });
        v_flex()
            .id(SharedString::from(format!("review-row-{}", self.id.0)))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(format!("{} {}", self.key, self.title)))
            .mx_1()
            .px_2()
            .py_1p5()
            .min_w_0()
            .rounded_md()
            .border_1()
            .border_color(if cursor { theme.ring } else { gpui::transparent_black() })
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .focus_visible(|style| style.border_color(theme.ring))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .when(selected, |title| title.font_weight(FontWeight::SEMIBOLD))
                    .child(SharedString::from(self.title.clone())),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .children(self.host.map(|host| div().flex_none().child(host_mark(host, cx))))
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(self.meta(time))))
                    .children(threads),
            )
    }
}

fn folder_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(repo: Option<&str>, ticket: Option<&str>, requester: Option<&str>) -> ReviewRow {
        ReviewRow {
            id: ReviewId(21),
            key: "CR-21".into(),
            title: "Review list rows".into(),
            host: None,
            repo: repo.map(Into::into),
            ticket_key: ticket.map(Into::into),
            requester: requester.map(Into::into),
            state_label: ar_tasks::model::ReviewState::WaitingOnReviewer.label(),
            open_threads: 0,
            activity: 0,
        }
    }

    #[test]
    fn second_line_leads_with_key_and_time() {
        let state = ar_tasks::model::ReviewState::WaitingOnReviewer.label();
        let full = row(Some("wg"), Some("AH-291"), Some("Do you have linear access?"));
        assert_eq!(
            full.meta("now".into()),
            format!("CR-21 · now · wg · AH-291 · Do you have linear access? · {state}")
        );
        assert_eq!(row(None, None, None).meta("2h ago".into()), format!("CR-21 · 2h ago · {state}"));
    }
}
