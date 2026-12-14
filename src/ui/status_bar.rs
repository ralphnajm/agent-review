//! The bottom bar shows software updates and the agents' usage.

use gpui::{
    Anchor, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Window, accesskit::Role, div,
    prelude::FluentBuilder as _, px, relative, rems,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::popover::Popover;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use crate::clock::now;
use crate::ui::assets::agent_icon;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::usage::{UsageBook, clock_time, span};
use ar_agents::AgentKind;
use ar_agents::usage::{UsageStatus, UsageWindow};

/// The bar's height.
pub const HEIGHT: f32 = 28.;

pub struct StatusBar {
    updates: Entity<super::software_updates::SoftwareUpdates>,
}

impl StatusBar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        if let Some(book) = UsageBook::global(cx) {
            cx.observe(&book, |_, _, cx| cx.notify()).detach();
        }
        let updates = cx.new(super::software_updates::SoftwareUpdates::new);
        cx.observe(&updates, |_, _, cx| cx.notify()).detach();
        Self { updates }
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let book = UsageBook::global(cx);
        h_flex()
            .id("status-bar")
            .w_full()
            .h(px(HEIGHT))
            .flex_none()
            .justify_end()
            .px_2()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .children(super::software_updates::SoftwareUpdates::trigger(&self.updates, cx))
            .when_some(
                book.as_ref().map(|book| book.read(cx)).filter(|book| book.agents().next().is_some()),
                |bar, book| {
                    bar.child(
                        Popover::new("agent-usage-popover")
                            .anchor(Anchor::BottomRight)
                            .p_0()
                            .trigger(
                                Button::new("agent-usage")
                                    .ghost()
                                    .with_size(px(HEIGHT))
                                    .h_full()
                                    .px_2()
                                    .accessibility_label("Agent usage")
                                    .tooltip("Agent usage")
                                    .child(
                                        h_flex()
                                            .gap_3()
                                            .text(Text::Sm, cx)
                                            .children(book.agents().map(|kind| summary(kind, book.status(kind), cx))),
                                    ),
                            )
                            .content(|_, window, cx| {
                                v_flex()
                                    .id("agent-usage-preview")
                                    .w(px(332.).min(window.viewport_size().width - px(16.)))
                                    .max_h(px(500.).min(window.viewport_size().height - px(48.)))
                                    .overflow_y_scroll()
                                    .text(Text::Sm, cx)
                                    .children(UsageBook::global(cx).into_iter().flat_map(|book| {
                                        let book = book.read(cx);
                                        book.agents()
                                            .enumerate()
                                            .map(|(index, kind)| {
                                                preview(
                                                    kind,
                                                    book.status(kind),
                                                    book.is_unsupported(kind),
                                                    index > 0,
                                                    cx,
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                    }))
                            }),
                    )
                },
            )
    }
}

/// The share used in the tightest window at the last reading.
fn summary(kind: AgentKind, status: Option<&UsageStatus>, cx: &App) -> impl IntoElement + use<> {
    let used = status.and_then(|status| {
        if status.is_limited(status.read_at) {
            Some(100.)
        } else {
            status.windows.iter().map(|window| window.used_percent).max_by(f64::total_cmp)
        }
    });
    let color = match used.map(level) {
        Some(Level::Full) => cx.theme().danger,
        Some(Level::Warning) => cx.theme().warning,
        Some(Level::Normal) => cx.theme().foreground,
        None => cx.theme().muted_foreground,
    };
    // The number sits against its logo, in a box as wide as "100%" so the
    // chip keeps its width as the values change; the slack falls between pairs.
    h_flex().gap_1().child(agent_icon(kind).size(IconSize::Sm.px())).child(
        div()
            .w(rems(2.75))
            .text_left()
            .text_color(color)
            .font_weight(FontWeight::MEDIUM)
            .child(used.map_or_else(|| "–".to_owned(), |used| format!("{used:.0}%"))),
    )
}

fn preview(
    kind: AgentKind,
    status: Option<&UsageStatus>,
    unsupported: bool,
    divided: bool,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let now = now();
    let windows = status.map_or(&[][..], |status| status.windows.as_slice());
    v_flex()
        .id(kind.name())
        .role(Role::Group)
        .aria_label(kind.name())
        .gap_3()
        .p_3()
        .when(divided, |section| section.border_t_1().border_color(theme.border))
        .child(
            h_flex()
                .gap_2()
                .child(agent_icon(kind).size(IconSize::Md.px()))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(kind.name()))
                .when_some(status.and_then(|status| status.plan.clone()), |header, plan| {
                    header.child(div().text_color(theme.muted_foreground).child(plan))
                }),
        )
        .when_some(status.filter(|status| status.is_limited(now)), |section, status| {
            let until = status.limited_until(now).map_or_else(
                || "Limited until it resets".to_owned(),
                |until| format!("Limited until {}", clock_time(until, now)),
            );
            section.child(div().text_color(theme.danger).child(until))
        })
        .when(windows.is_empty(), |section| {
            let empty = if unsupported {
                "Usage unavailable for this CLI version"
            } else if status.is_some_and(|status| status.read_at > 0) {
                "No plan limits reported"
            } else {
                "No usage data yet"
            };
            section.child(div().text_color(theme.muted_foreground).child(empty))
        })
        .children(windows.iter().map(|window| limit_window(window, now, cx)))
        .children(super::usage_resets::section(kind, status, now, cx))
}

#[expect(clippy::cast_possible_truncation, reason = "the bar's fraction is between zero and one")]
fn limit_window(window: &UsageWindow, now: i64, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let used = window.used_percent;
    let remaining = (100. - used).clamp(0., 100.);
    let fill = match level(used) {
        Level::Normal => theme.primary,
        Level::Warning => theme.warning,
        Level::Full => theme.danger,
    };
    let reset = match window.resets_at {
        Some(at) if at > now => format!("Resets in {} · {}", span(at - now), clock_time(at, now)),
        Some(at) => format!("Reset due · {}", clock_time(at, now)),
        None => "Reset time unavailable".to_owned(),
    };
    let usage = format!("{used:.0}% used · {remaining:.0}% left");
    v_flex()
        .id(window.id.clone())
        .role(Role::ProgressIndicator)
        .aria_label(window.label.clone())
        .aria_min_numeric_value(0.)
        .aria_max_numeric_value(100.)
        .aria_numeric_value(used.clamp(0., 100.))
        .aria_value(usage.clone())
        .aria_description(reset.clone())
        .gap_1()
        .child(
            h_flex()
                .gap_2()
                .justify_between()
                .child(div().font_weight(FontWeight::MEDIUM).child(window.label.clone()))
                .child(div().flex_none().text_color(theme.muted_foreground).child(usage)),
        )
        .child(
            div()
                .w_full()
                .h(px(4.))
                .rounded_full()
                .bg(theme.secondary)
                .child(div().h_full().rounded_full().bg(fill).w(relative((used / 100.).clamp(0., 1.) as f32))),
        )
        .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(reset))
}

#[derive(Debug, PartialEq, Eq)]
enum Level {
    Normal,
    Warning,
    Full,
}

fn level(used: f64) -> Level {
    if used >= 100. {
        Level::Full
    } else if used >= 80. {
        Level::Warning
    } else {
        Level::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_by_share_used() {
        assert_eq!(level(79.9), Level::Normal);
        assert_eq!(level(80.), Level::Warning);
        assert_eq!(level(99.), Level::Warning);
        assert_eq!(level(100.), Level::Full);
    }
}
