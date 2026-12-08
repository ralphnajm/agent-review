//! Banked resets in the usage popover and Settings.

use std::cell::Cell;

use ar_agents::AgentKind;
use ar_agents::usage::{LimitReset, LimitResets, ResetRequest, UsageStatus};
use ar_data::Actor;
use ar_data::usage::UsageAction;
use gpui::{
    AnyElement, App, AppContext as _, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::data;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::usage::UsageBook;

const TWO_DAYS: i64 = 48 * 3600;

pub(super) fn section(agent: AgentKind, status: Option<&UsageStatus>, now: i64, cx: &App) -> Option<AnyElement> {
    let book = UsageBook::global(cx)?;
    let state = book.read(cx);
    let summary = status.and_then(|status| status.limit_resets.as_ref());
    let attempt = state.reset_attempt(agent).filter(|attempt| attempt.result.is_none() || now - attempt.at < 180);
    let count = summary.map_or(0, |summary| summary.remaining(now));
    if count == 0 && attempt.is_none() {
        return None;
    }
    let expanded = state.resets_expanded(agent);
    let theme = cx.theme();
    let mut resets: Vec<_> = summary.into_iter().flat_map(|summary| summary.available(now)).collect();
    resets.sort_by_key(|reset| reset.expires_at.unwrap_or(i64::MAX));
    let next = resets.first().and_then(|reset| reset.expires_at);
    let expiry_color = |expiry: Option<i64>| {
        if expiry.is_some_and(|at| at.saturating_sub(now) <= TWO_DAYS) { theme.warning } else { theme.muted_foreground }
    };
    let next_text = next
        .map_or_else(|| format!("{count} left"), |at| format!("{count} left · next expires {}", date(at, "%b %-d")));
    let color = expiry_color(next);
    let pending = attempt.is_some_and(|attempt| attempt.result.is_none());
    let read_failed = state.error(agent).is_some();
    let apply_disabled = pending || read_failed;
    let toggle = Button::new(("limit-resets", agent as usize))
        .ghost()
        .with_size(px(28.))
        .w_full()
        .px_1()
        .accessibility_label("Limit resets")
        .aria_expanded(expanded)
        .child(
            h_flex()
                .w_full()
                .gap_1()
                .text(Text::Sm, cx)
                .child(icon(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm))
                .child("Limit resets")
                .child(div().flex_1())
                .child(div().text(Text::Xs, cx).text_color(color).child(next_text)),
        )
        .on_click(move |_, _, cx| book.update(cx, |book, cx| book.toggle_resets(agent, cx)));
    let mut section = v_flex().gap_1().child(toggle);
    if expanded && let Some(summary) = summary {
        let apply = |index, details: Option<&LimitReset>| {
            let confirmation = ResetConfirmation::new(agent, summary, details, now)?;
            Some(
                Button::new(("apply-limit-reset", index))
                    .small()
                    .ghost()
                    .label("Apply")
                    .disabled(apply_disabled)
                    .on_click(move |_, window, cx| show_confirmation(confirmation.clone(), window, cx)),
            )
        };
        let details_count = resets.iter().map(|reset| reset.count).sum::<u64>();
        for (index, reset) in resets.into_iter().enumerate() {
            let name = window_name(reset);
            let name = if reset.count > 1 { format!("{name} ×{}", reset.count) } else { name };
            let expiry = reset
                .expires_at
                .map_or_else(|| "No expiry".into(), |at| format!("Expires {}", date(at, "%b %-d, %H:%M")));
            section = section.child(
                h_flex()
                    .id(("limit-reset", index))
                    .role(Role::Group)
                    .aria_label(name.clone())
                    .aria_description(expiry.clone())
                    .pl_5()
                    .pr_1()
                    .min_h(px(28.))
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .child(div().child(name))
                            .child(div().text(Text::Xs, cx).text_color(expiry_color(reset.expires_at)).child(expiry)),
                    )
                    .children(apply(index, Some(reset))),
            );
        }
        if details_count < count {
            section = section.child(
                h_flex()
                    .pl_5()
                    .pr_1()
                    .gap_2()
                    .child(
                        div().flex_1().text_color(theme.muted_foreground).child("Some reset details are unavailable"),
                    )
                    .children(apply(usize::MAX, None)),
            );
        }
        if agent == AgentKind::Claude && count > 0 {
            section = section.child(
                Button::new("claude-reset-settings")
                    .small()
                    .ghost()
                    .label("Open Claude usage settings")
                    .on_click(|_, _, cx| cx.open_url("https://claude.ai/settings/usage")),
            );
        }
    }
    if let Some(attempt) = attempt {
        let (message, color) = match &attempt.result {
            None => ("Applying limit reset…".to_owned(), theme.muted_foreground),
            Some(Ok(())) if read_failed => {
                ("Limit reset applied. Couldn't refresh usage yet.".to_owned(), theme.warning)
            }
            Some(Ok(())) => ("Limit reset applied".to_owned(), theme.success),
            Some(Err(message)) => (message.clone(), theme.danger),
        };
        section = section.child(
            div()
                .id("limit-reset-outcome")
                .role(Role::Status)
                .aria_label(message.clone())
                .px_1()
                .text(Text::Sm, cx)
                .text_color(color)
                .child(message),
        );
    } else if count > 0 && read_failed {
        section = section
            .child(div().px_1().text(Text::Sm, cx).text_color(theme.warning).child("Couldn't refresh limit resets."));
    }
    Some(section.into_any_element())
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
                let action = selection.confirm(uuid::Uuid::new_v4().to_string());
                let hub = data::hub(cx);
                window
                    .spawn(cx, async move |cx| {
                        let result = cx.background_spawn(async move { hub.apply(&Actor::Operator, &action) }).await;
                        if let Err(err) = result {
                            let _ = cx.update(|window, cx| {
                                window.push_notification(Notification::error(err.to_string()), cx);
                            });
                        }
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
