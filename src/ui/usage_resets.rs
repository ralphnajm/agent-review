//! Banked resets in the usage popover and Settings: a card per agent that has
//! some, offering the one that expires soonest.

use std::cell::Cell;

use ar_agents::AgentKind;
use ar_agents::usage::{LimitReset, LimitResets, ResetRequest, UsageStatus};
use ar_data::Actor;
use ar_data::usage::UsageAction;
use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, Stateful, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::notification::Notification;
use gpui_component::notification::NotificationType;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::data;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::usage::UsageBook;

const TWO_DAYS: i64 = 48 * 3600;
/// How close an expiry is before it also says how long is left.
const A_WEEK: i64 = 7 * 86_400;
const CLAUDE_USAGE_SETTINGS: &str = "https://claude.ai/settings/usage";

/// The card offering `agent`'s banked resets, the one that expires soonest first.
pub(super) fn section(agent: AgentKind, status: Option<&UsageStatus>, now: i64, cx: &App) -> Option<AnyElement> {
    let book = UsageBook::global(cx)?;
    let state = book.read(cx);
    // Offered only once a limit is reached: before that, applying one wastes it.
    let at_limit = status.is_some_and(|status| {
        status.limited.is_some() || status.windows.iter().any(|window| window.used_at(now) >= 100.0)
    });
    let summary = status.filter(|_| at_limit).and_then(|status| status.limit_resets.as_ref());
    let pending = state.reset_attempt(agent).is_some_and(|attempt| attempt.result.is_none());
    let count = summary.map_or(0, |summary| summary.remaining(now));
    let theme = cx.theme();
    let read_failed = state.error(agent).is_some();
    let summary = summary.filter(|_| count > 0)?;
    let expanded = state.resets_expanded(agent);
    let apply_disabled = pending || read_failed;
    let mut resets: Vec<_> = summary.available(now).collect();
    resets.sort_by_key(|reset| reset.expires_at.unwrap_or(i64::MAX));
    let soonest = resets.first().copied();
    let unlisted = count.saturating_sub(resets.iter().map(|reset| reset.count).sum());
    let others = resets.get(1..).unwrap_or_default();
    let has_more = soonest.is_some() && (!others.is_empty() || unlisted > 0);
    let expiry_color = |expiry: Option<i64>| {
        if expiry.is_some_and(|at| at.saturating_sub(now) <= TWO_DAYS) { theme.warning } else { theme.muted_foreground }
    };
    // Claude can't apply a reset from here: its card links to its settings instead.
    let in_app = agent != AgentKind::Claude;
    let apply = |id: (&'static str, usize), reset: Option<&LimitReset>| {
        let confirmation = ResetConfirmation::new(agent, summary, reset, now).filter(|_| in_app)?;
        Some(
            Button::new(id)
                .small()
                .label("Apply")
                .loading(pending)
                .disabled(apply_disabled)
                .on_click(move |_, window, cx| show_confirmation(confirmation.clone(), window, cx)),
        )
    };
    let title = if count == 1 { "Limit reset available".to_owned() } else { format!("{count} limit resets available") };
    let primary_action = if in_app {
        apply(("apply-limit-reset", 0), soonest).map(ButtonVariants::primary)
    } else {
        Some(
            Button::new("claude-reset-settings")
                .small()
                .primary()
                .icon(icon(IconName::ExternalLink, IconSize::Sm))
                .label("Apply in Claude settings")
                .on_click(|_, _, cx| cx.open_url(CLAUDE_USAGE_SETTINGS)),
        )
    };
    let see_more = has_more.then(|| {
        Button::new(("see-more-resets", agent as usize))
            .small()
            .ghost()
            .label("See more resets")
            .icon(icon(if expanded { IconName::ChevronUp } else { IconName::ChevronDown }, IconSize::Sm))
            .aria_expanded(expanded)
            .on_click(move |_, _, cx| book.update(cx, |book, cx| book.toggle_resets(agent, cx)))
    });
    let next = soonest.map_or_else(|| "Usage limits".to_owned(), |reset| describe(reset, now));
    let mut card = v_flex()
        .id(("limit-reset-card", agent as usize))
        .role(Role::Group)
        .aria_label(title.clone())
        .gap_2()
        .p_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.primary.opacity(0.4))
        .bg(theme.primary.opacity(0.1))
        .child(
            h_flex()
                .gap_2()
                .child(icon(IconName::TimerReset, IconSize::Md).text_color(theme.primary))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().flex_1())
                .when(read_failed, |row| {
                    row.child(
                        div()
                            .id(("limit-reset-stale", agent as usize))
                            .role(Role::Status)
                            .aria_label("Couldn't refresh limit resets.")
                            .tooltip(|window, cx| Tooltip::new("Couldn't refresh limit resets.").build(window, cx))
                            .child(icon(IconName::TriangleAlert, IconSize::Sm).text_color(theme.warning)),
                    )
                }),
        )
        .child(
            div().text(Text::Xs, cx).text_color(expiry_color(soonest.and_then(|reset| reset.expires_at))).child(next),
        )
        .when(primary_action.is_some() || see_more.is_some(), |card| {
            card.child(h_flex().gap_2().children(primary_action).child(div().flex_1()).children(see_more))
        });
    if expanded && has_more {
        let mut list = v_flex().border_t_1().border_color(theme.border);
        for (index, reset) in others.iter().enumerate() {
            let row = reset_row(("limit-reset", index), describe(reset, now), expiry_color(reset.expires_at), cx);
            list = list.child(row.children(apply(("apply-limit-reset", index + 1), Some(reset))));
        }
        if unlisted > 0 {
            let noun = if unlisted == 1 { "reset" } else { "resets" };
            let text = format!("{unlisted} more {noun} without details");
            let row = reset_row(("limit-reset", usize::MAX), text, theme.muted_foreground, cx);
            list = list.child(row.children(apply(("apply-limit-reset", usize::MAX), None)));
        }
        card = card.child(list);
    }
    Some(card.into_any_element())
}

/// One of the other resets in the expanded card: what it clears and when it expires.
fn reset_row(id: (&'static str, usize), text: String, color: Hsla, cx: &App) -> Stateful<Div> {
    h_flex()
        .id(id)
        .role(Role::Group)
        .aria_label(text.clone())
        .min_h(px(36.))
        .pt_2()
        .gap_2()
        .child(div().flex_1().min_w_0().text(Text::Xs, cx).text_color(color).child(text))
}

/// What a reset clears and when it expires, such as `Full reset (Weekly + 5
/// hr) · expires Dec 12, 23:37 · in 4 days`.
fn describe(reset: &LimitReset, now: i64) -> String {
    let name = window_name(reset);
    let name = if reset.count > 1 { format!("{name} ×{}", reset.count) } else { name };
    let Some(at) = reset.expires_at else {
        return format!("{name} · no expiry");
    };
    let expiry = format!("{name} · expires {}", date(at, "%b %-d, %H:%M"));
    relative(at - now).map_or_else(|| expiry.clone(), |hint| format!("{expiry} · {hint}"))
}

/// How long until an expiry within a week, such as `in 4 days`.
fn relative(seconds: i64) -> Option<String> {
    let plural = |count: i64, unit: &str| format!("in {count} {unit}{}", if count == 1 { "" } else { "s" });
    if !(1..A_WEEK).contains(&seconds) {
        None
    } else if seconds < 3600 {
        Some(plural((seconds / 60).max(1), "minute"))
    } else if seconds < TWO_DAYS {
        Some(plural(seconds / 3600, "hour"))
    } else {
        Some(plural(seconds / 86_400, "day"))
    }
}

fn date(at: i64, format: &str) -> String {
    jiff::Timestamp::from_second(at).map_or_else(
        |_| "at an unknown time".into(),
        |stamp| stamp.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime(format).to_string(),
    )
}

fn window_name(reset: &LimitReset) -> String {
    if reset.windows.is_empty() { "Usage limits".into() } else { reset.windows.join(" and ") }
}

/// How an Apply ended: its result, and whether usage couldn't be read after it.
#[derive(Debug, PartialEq)]
struct Outcome {
    result: Result<(), String>,
    read_failed: bool,
}

fn reset_note(outcome: &Outcome) -> (NotificationType, String) {
    match (&outcome.result, outcome.read_failed) {
        (Ok(()), false) => (NotificationType::Success, "Limit reset applied".into()),
        (Ok(()), true) => (NotificationType::Warning, "Limit reset applied. Couldn't refresh usage yet.".into()),
        (Err(message), _) => (NotificationType::Error, message.clone()),
    }
}

fn reset_toast(outcome: &Outcome) -> Notification {
    Notification::from(reset_note(outcome))
}

/// Waits for the attempt `key` of `agent` to finish; `None` if the book or the window is gone.
async fn attempt_finished(agent: AgentKind, key: String, cx: &mut AsyncWindowContext) -> Option<Outcome> {
    let (sender, receiver) = async_channel::bounded(1);
    let _watch = cx
        .update(|_, cx| {
            let book = UsageBook::global(cx)?;
            let check = move |book: &UsageBook| {
                let attempt = book.reset_attempt(agent).filter(|attempt| attempt.idempotency_key == key)?;
                Some(Outcome { result: attempt.result.clone()?, read_failed: book.error(agent).is_some() })
            };
            // It may have finished already.
            if let Some(outcome) = check(book.read(cx)) {
                let _ = sender.try_send(outcome);
            }
            Some(cx.observe(&book, move |book, cx| {
                if let Some(outcome) = check(book.read(cx)) {
                    let _ = sender.try_send(outcome);
                }
            }))
        })
        .ok()??;
    receiver.recv().await.ok()
}

#[derive(Clone, Debug)]
struct ResetConfirmation {
    agent: AgentKind,
    account_id: Option<String>,
    credit_id: Option<String>,
    count: u64,
    title: String,
    /// What the reset clears, as the agent names it.
    reset: Option<String>,
}

impl ResetConfirmation {
    fn new(agent: AgentKind, summary: &LimitResets, reset: Option<&LimitReset>, now: i64) -> Option<Self> {
        let id = reset.and_then(|reset| reset.id.as_deref());
        let count = summary.remaining(now);
        if count == 0 || !summary.can_apply(id, now) || (reset.is_some() && id.is_none()) {
            return None;
        }
        Some(Self {
            agent,
            account_id: summary.account_id.clone(),
            credit_id: id.map(str::to_owned),
            count,
            title: format!("Reset {}'s limits now?", agent.name()),
            reset: reset.map(window_name),
        })
    }

    fn detail(&self) -> String {
        let left = self.count - 1;
        let noun = if left == 1 { "reset" } else { "resets" };
        let what = self.reset.as_ref().map_or_else(String::new, |reset| format!("{reset}. "));
        format!("{what}{left} {noun} left after this. A reset can't be undone.")
    }

    fn confirm(&self, idempotency_key: String) -> UsageAction {
        UsageAction::ApplyReset {
            agent: self.agent,
            expected_count: self.count,
            request: ResetRequest {
                account_id: self.account_id.clone(),
                credit_id: self.credit_id.clone(),
                idempotency_key,
            },
        }
    }
}

fn show_confirmation(confirmation: ResetConfirmation, window: &mut Window, cx: &mut App) {
    let cancel = cx.focus_handle();
    let first_render = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first_render.replace(false) {
            cancel.focus(window, cx);
        }
        let selection = confirmation.clone();
        dialog
            .title(confirmation.title.clone())
            .centered()
            .close_button(false)
            .overlay_closable(false)
            .child(div().text(Text::Sm, cx).child(confirmation.detail()))
            .on_ok(move |_, window, cx| {
                let key = uuid::Uuid::new_v4().to_string();
                let agent = selection.agent;
                let action = selection.confirm(key.clone());
                let hub = data::hub(cx);
                window
                    .spawn(cx, async move |cx| {
                        let result = cx.background_spawn(async move { hub.apply(&Actor::Operator, &action) }).await;
                        if let Err(err) = result {
                            let _ = cx.update(|window, cx| {
                                window.push_notification(Notification::error(err.to_string()), cx);
                            });
                            return;
                        }
                        // The window that asked says how it went, once, whichever other windows show the card.
                        let Some(outcome) = attempt_finished(agent, key, cx).await else { return };
                        tracing::info!("Limit reset: {}", reset_note(&outcome).1);
                        let _ = cx.update(|window, cx| window.push_notification(reset_toast(&outcome), cx));
                    })
                    .detach();
                true
            })
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("cancel-limit-reset")
                            .label("Cancel")
                            .track_focus(&cancel)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("confirm-limit-reset").label("Apply reset").danger().on_click(
                        |_, window, cx| {
                            window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                        },
                    )),
            )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outcome_of_an_apply_is_a_toast() {
        let note = |result, read_failed| reset_note(&Outcome { result, read_failed });
        assert!(matches!(note(Ok(()), false), (NotificationType::Success, text) if text == "Limit reset applied"));
        assert!(matches!(note(Ok(()), true), (NotificationType::Warning, _)));
        assert!(matches!(note(Err("no".into()), false), (NotificationType::Error, text) if text == "no"));
    }

    #[test]
    fn a_close_expiry_says_how_long_is_left() {
        assert_eq!(relative(-5), None);
        assert_eq!(relative(30), Some("in 1 minute".into()));
        assert_eq!(relative(45 * 60), Some("in 45 minutes".into()));
        assert_eq!(relative(3600), Some("in 1 hour".into()));
        assert_eq!(relative(30 * 3600), Some("in 30 hours".into()));
        assert_eq!(relative(4 * 86_400 + 600), Some("in 4 days".into()));
        assert_eq!(relative(A_WEEK), None);
    }

    #[test]
    fn a_reset_reads_as_its_windows_and_expiry() {
        let reset = |expires_at, count| LimitReset {
            id: None,
            windows: vec!["Full reset (Weekly + 5 hr)".into()],
            count,
            expires_at,
            can_apply: true,
        };
        assert_eq!(describe(&reset(None, 1), 0), "Full reset (Weekly + 5 hr) · no expiry");
        assert_eq!(describe(&reset(None, 2), 0), "Full reset (Weekly + 5 hr) ×2 · no expiry");
        let now = 1_800_000_000;
        let soon = describe(&reset(Some(now + 4 * 86_400 + 60), 1), now);
        assert!(soon.starts_with("Full reset (Weekly + 5 hr) · expires "), "{soon}");
        assert!(soon.ends_with(" · in 4 days"), "{soon}");
        let later = describe(&reset(Some(now + 20 * 86_400), 1), now);
        assert!(!later.contains(" in "), "{later}");
    }

    #[test]
    fn confirmation_matches_one_available_credit_and_what_it_will_spend() {
        let credit = LimitReset {
            id: Some("example".into()),
            windows: vec!["Full reset (Weekly + 5 hr)".into()],
            count: 1,
            expires_at: Some(200),
            can_apply: true,
        };
        let summary = LimitResets {
            available_count: 2,
            resets: vec![credit.clone()],
            account_id: Some("demo".into()),
            apply_next: false,
        };
        let confirmation = ResetConfirmation::new(AgentKind::Codex, &summary, Some(&credit), 100).unwrap();
        assert_eq!(confirmation.title, "Reset Codex's limits now?");
        assert_eq!(
            confirmation.detail(),
            "Full reset (Weekly + 5 hr). 1 reset left after this. A reset can't be undone."
        );
        assert!(ResetConfirmation::new(AgentKind::Codex, &summary, Some(&credit), 200).is_none());
        assert!(ResetConfirmation::new(AgentKind::Codex, &summary, None, 100).is_none());
        assert_eq!(
            confirmation.confirm("attempt-key".into()),
            UsageAction::ApplyReset {
                agent: AgentKind::Codex,
                expected_count: 2,
                request: ResetRequest {
                    account_id: Some("demo".into()),
                    credit_id: Some("example".into()),
                    idempotency_key: "attempt-key".into(),
                },
            },
        );
    }
}
