//! Quiet marks in the conversation: the agent's thinking (folded, opens to
//! its text when the agent shares it), where the conversation was
//! compacted, where the thread went on with another agent, where a chat used
//! to receive a task status prompt, and where the app had the agent go on.

use super::ChatView;
use super::find::{self, Part};

use gpui::{
    App, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::runner::AppPrompt;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::delivery::Origin;
use ar_agents::transcript::{Continued, Item, tokens_label};
use ar_tasks::TaskId;

/// "Thought for 8s", folded; the whole row opens it when there's text.
pub(super) fn render_thinking(
    text: &str,
    seconds: Option<u64>,
    index: usize,
    cx: &App,
    view: &Entity<ChatView>,
) -> gpui::AnyElement {
    let theme = cx.theme();
    let label: SharedString = match seconds {
        None => "Thinking".into(),
        Some(0) => "Thought briefly".into(),
        Some(seconds) => format!("Thought for {}", duration(seconds)).into(),
    };
    let has_text = !text.trim().is_empty();
    let chat = view.read(cx);
    let open = has_text && (chat.is_open(index, false) || chat.find_item() == Some(index));
    let toggle = view.clone();
    v_flex()
        .gap_1()
        .text(Text::Sm, cx)
        .text_color(theme.muted_foreground)
        .child(
            h_flex()
                .id(("thinking", index))
                .gap_1p5()
                .when(has_text, |this| {
                    this.cursor_pointer()
                        .hover(|style| style.text_color(theme.foreground))
                        .on_click(move |_, _, cx| toggle.update(cx, |this, cx| this.toggle(index, cx)))
                })
                .child(icon(IconName::Brain, IconSize::Sm))
                .child(label)
                .when(has_text, |this| {
                    this.child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
                }),
        )
        .when(open, |this| {
            this.child(
                div().ml(IconSize::Sm.px() / 2.).pl_3().border_l_1().border_color(theme.border).child(find::text(
                    ("thinking-text", index),
                    text.trim(),
                    index,
                    Part::Text,
                    view,
                    cx,
                )),
            )
        })
        .into_any_element()
}

/// Where the thread went on with another agent or model: one quiet line that
/// says with whom and why, and opens to what the app told that agent (the
/// handoff its session started with).
pub(super) fn render_continued(
    continued: &Continued,
    handoff: Option<&str>,
    index: usize,
    cx: &App,
    view: &Entity<ChatView>,
) -> gpui::AnyElement {
    let theme = cx.theme();
    let handoff = handoff.map(str::trim).filter(|handoff| !handoff.is_empty());
    let chat = view.read(cx);
    let open = handoff.is_some() && (chat.is_open(index, false) || chat.find_item() == Some(index));
    let toggle = view.clone();
    v_flex()
        .gap_1()
        .text(Text::Sm, cx)
        .text_color(theme.muted_foreground)
        .child(
            h_flex()
                .id(("fresh-session", index))
                .gap_1p5()
                .when(handoff.is_some(), |this| {
                    this.cursor_pointer()
                        .hover(|style| style.text_color(theme.foreground))
                        .on_click(move |_, _, cx| toggle.update(cx, |this, cx| this.toggle(index, cx)))
                })
                .child(icon(IconName::CornerDownRight, IconSize::Sm))
                .child(SharedString::from(continued.label()))
                .when(handoff.is_some(), |this| {
                    this.child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
                }),
        )
        .when_some(handoff.filter(|_| open), |this, handoff| {
            this.child(
                div().ml(IconSize::Sm.px() / 2.).pl_3().border_l_1().border_color(theme.border).child(find::text(
                    ("handoff-text", index),
                    handoff,
                    index,
                    Part::Text,
                    view,
                    cx,
                )),
            )
        })
        .into_any_element()
}

/// A line across the conversation where it was compacted.
pub(super) fn render_compacted(manual: bool, before: Option<u64>, after: Option<u64>, cx: &App) -> gpui::AnyElement {
    let what = if manual { "Compacted" } else { "Compacted automatically" };
    let label = match (before, after) {
        (Some(before), Some(after)) => format!("{what} · {} → {} tokens", tokens_label(before), tokens_label(after)),
        _ => what.to_owned(),
    };
    render_mark(IconName::FoldVertical, label, cx)
}

/// Older task status prompts can be recognized by their origin and generated
/// wording. An App message needs a matching task card as well.
pub(super) fn old_task_status(item: &Item) -> Option<String> {
    let Item::User { text, origin, cards, attachments, images, .. } = item else { return None };
    if !attachments.is_empty() || !images.is_empty() {
        return None;
    }
    let (id, rest) = text.split_once(" (")?;
    let id: TaskId = TaskId(id.strip_prefix('t')?.parse().ok()?);
    let status = match (origin, cards.as_slice()) {
        (Origin::Task, []) => rest.rsplit_once(") ")?.1,
        (Origin::Task | Origin::App, [card]) if card.text == *text => {
            let (card_id, title) = card.title.split_once(" · ")?;
            if card_id != id.to_string() {
                return None;
            }
            rest.strip_prefix(title)?.strip_prefix(") ")?
        }
        _ => return None,
    };
    let label = match status.split_once(": ").map_or(status, |(label, _)| label) {
        "was cancelled" => "was cancelled",
        "is in review" => "is in review",
        "is done" => "is done",
        _ => return None,
    };
    Some(format!("{id} {label}"))
}

pub(super) fn render_old_task_status(label: String, cx: &App) -> gpui::AnyElement {
    render_mark(IconName::ListChecks, label, cx)
}

fn render_mark(mark: IconName, label: String, cx: &App) -> gpui::AnyElement {
    let theme = cx.theme();
    let rule = || div().flex_1().h(gpui::px(1.)).bg(theme.border);
    h_flex()
        .gap_2()
        .text(Text::Xs, cx)
        .text_color(theme.muted_foreground)
        .child(rule())
        .child(icon(mark, IconSize::Sm))
        .child(SharedString::from(label))
        .child(rule())
        .into_any_element()
}

/// A line across the conversation where the app told the agent to go on for
/// the user, such as after a usage limit reset: when, rather than what it said.
pub(super) fn render_app_prompt(prompt: AppPrompt, at: Option<i64>, cx: &App) -> gpui::AnyElement {
    let mark = if prompt == AppPrompt::Restarted { IconName::RotateCcw } else { IconName::Play };
    render_mark(mark, app_prompt_label(prompt, at, crate::clock::now()), cx)
}

/// "Usage limit reset · went on at 13:00", in the user's time zone; without
/// the time for older threads, which didn't keep it.
pub(super) fn app_prompt_label(prompt: AppPrompt, at: Option<i64>, now: i64) -> String {
    match at {
        Some(at) => format!("{} · went on at {}", prompt.label(), crate::usage::clock_time(at, now)),
        None => format!("{} · went on", prompt.label()),
    }
}

/// `seconds` the short way: 8s, 1m 20s.
pub(super) fn duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        _ if seconds.is_multiple_of(60) => format!("{}m", seconds / 60),
        _ => format!("{}m {}s", seconds / 60, seconds % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::{AppPrompt, Item, Origin, app_prompt_label, old_task_status};

    #[test]
    fn app_prompts_read_as_what_happened_and_when() {
        let label = app_prompt_label(AppPrompt::LimitReset, Some(1_796_385_615), 1_796_385_700);
        assert!(label.starts_with("Usage limit reset · went on at "), "{label}");
        assert_eq!(label.len(), "Usage limit reset · went on at 12:00".len());
        assert_eq!(app_prompt_label(AppPrompt::Restarted, None, 0), "Agent Hub restarted · went on");
    }

    #[test]
    fn durations_read_short() {
        assert_eq!(super::duration(8), "8s");
        assert_eq!(super::duration(120), "2m");
        assert_eq!(super::duration(80), "1m 20s");
    }

    #[test]
    fn old_task_statuses_need_a_task_origin_or_a_matching_card() {
        let text = "t31 (Queued messages) was cancelled";
        let message = |origin, cards| Item::User {
            text: text.into(),
            attachments: vec![],
            images: vec![],
            rewind: None,
            origin,
            cards,
            at: None,
        };
        let expected = Some("t31 was cancelled".to_owned());
        assert_eq!(old_task_status(&message(Origin::Task, vec![])), expected);
        assert_eq!(old_task_status(&message(Origin::User, vec![])), None);
        assert_eq!(old_task_status(&message(Origin::App, vec![])), None);
        let card =
            ar_agents::delivery::MessageCard {
                title: "t31 · Queued messages".into(), text: text.into(), source: None
            };
        assert_eq!(old_task_status(&message(Origin::App, vec![card])), expected);
    }
}
