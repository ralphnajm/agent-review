//! Settings > Agents' usage section: each agent's windows, how much of each
//! is used and when it resets, its credits, and whether it's limited; read
//! from the app's local copy ([`UsageBook`]).

use gpui::{
    AnyElement, App, Context, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _, div,
    prelude::FluentBuilder as _, px, relative,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use super::page::{COLUMN, SettingsPage};
use crate::clock::now;
use crate::ui::assets::agent_icon;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::usage::{UsageBook, clock_time, span};
use ar_agents::AgentKind;
use ar_agents::usage::UsageStatus;

impl SettingsPage {
    /// The agents' usage: a title, then a card per agent.
    pub(super) fn render_usage(cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let book = UsageBook::global(cx);
        let agents: Vec<(AgentKind, Option<UsageStatus>, Option<String>, bool)> =
            book.as_ref().map_or_default(|book| {
                let book = book.read(cx);
                book.agents()
                    .map(|kind| {
                        (
                            kind,
                            book.status(kind).cloned(),
                            book.error(kind).map(str::to_owned),
                            book.is_unsupported(kind),
                        )
                    })
                    .collect()
            });
        let row = || div().w_full().max_w(px(COLUMN)).mx_auto().px_6();
        let mut children = vec![
            row()
                .pt_2()
                .pb_1()
                .child(
                    h_flex()
                        .gap_2()
                        .text(Text::Base, cx)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Usage")
                        .child(div().flex_1().h(px(1.)).ml_2().bg(theme.border)),
                )
                .when(agents.is_empty(), |this| {
                    this.child(div().text(Text::Sm, cx).text_color(theme.muted_foreground).child("No agents enabled"))
                })
                .into_any_element(),
        ];
        children.extend(agents.into_iter().map(|(kind, status, error, unsupported)| {
            row().py_1().child(render_agent(kind, status.as_ref(), error, unsupported, cx)).into_any_element()
        }));
        children
    }
}

/// One agent's card: its windows as bars, then its credits and when it was read.
fn render_agent(
    kind: AgentKind,
    status: Option<&UsageStatus>,
    error: Option<String>,
    unsupported: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let now = now();
    let mut card =
        v_flex().gap_2().p_3().rounded(theme.radius_lg).border_1().border_color(theme.border).text(Text::Sm, cx).child(
            h_flex()
                .gap_2()
                .child(agent_icon(kind).size(IconSize::Md.px()))
                .child(div().font_weight(FontWeight::MEDIUM).child(kind.name()))
                .when_some(status.and_then(|status| status.plan.clone()), |this, plan| {
                    this.child(div().text_color(theme.muted_foreground).child(SharedString::from(plan)))
                })
                .child(div().flex_1())
                .when_some(status.filter(|status| status.is_limited(now)), |this, status| {
                    let until = status.limited_until(now).map_or_else(
                        || "Limited until it resets".to_owned(),
                        |until| format!("Limited until {}", clock_time(until, now)),
                    );
                    this.child(div().text_color(theme.danger).child(until))
                }),
        );
    match status {
        _ if unsupported => {
            card =
                card.child(div().text_color(theme.muted_foreground).child("Usage not available for this CLI version"));
        }
        None => {
            card = card.child(div().text_color(theme.muted_foreground).child("Not read yet"));
        }
        Some(status) if status.windows.is_empty() => {
            card = card.child(div().text_color(theme.muted_foreground).child("No plan limits reported"));
        }
        Some(status) => {
            for window in &status.windows {
                let used = window.used_at(now);
                let color = if used >= 100. {
                    theme.danger
                } else if used >= 80. {
                    theme.warning
                } else {
                    theme.primary
                };
                let resets = window
                    .resets_at
                    .filter(|at| *at > now)
                    .map_or_else(String::new, |at| format!("resets in {} · {}", span(at - now), clock_time(at, now)));
                card = card.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().child(SharedString::from(window.label.clone())))
                                .child(div().font_weight(FontWeight::MEDIUM).child(format!("{used:.0}%")))
                                .child(div().flex_1())
                                .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(resets)),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(4.))
                                .rounded_full()
                                .bg(theme.secondary)
                                .child(div().h_full().rounded_full().bg(color).w(relative(fraction(used)))),
                        ),
                );
            }
        }
    }
    let credits = status.and_then(|status| status.credits.clone()).filter(|credits| credits.enabled);
    let footer = [
        credits.map(|credits| match (credits.used, credits.limit) {
            (Some(used), Some(limit)) => {
                format!("Credits {used:.2} of {limit:.2} {}", credits.currency.unwrap_or_default()).trim().to_owned()
            }
            _ => {
                credits.balance.map_or_else(|| "Credits on".to_owned(), |balance| format!("Credits {balance:.2} left"))
            }
        }),
        status.filter(|status| status.read_at > 0).map(|status| format!("Read {} ago", span(now - status.read_at))),
        error.map(|error| format!("Couldn't read: {error}")),
    ];
    card.children(crate::ui::usage_resets::section(kind, status, now, cx))
        .child(
            h_flex()
                .gap_3()
                .text(Text::Xs, cx)
                .text_color(theme.muted_foreground)
                .children(footer.into_iter().flatten().map(|text| div().child(text))),
        )
        .into_any_element()
}

/// A share used, 0 to 100, as a bar's fraction.
#[expect(clippy::cast_possible_truncation, reason = "a fraction between 0 and 1 fits an f32")]
fn fraction(used: f64) -> f32 {
    (used / 100.).clamp(0., 1.) as f32
}
