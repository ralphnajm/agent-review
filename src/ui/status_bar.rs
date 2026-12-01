//! The thin bar along the bottom of the window: how much of each agent's
//! plan is used, with a tooltip of its windows and when they reset. Its
//! left side is the usage; other status (sync, agents at work) can join it.

use gpui::{
    AnyElement, App, Context, EventEmitter, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use crate::clock::now;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::usage::{UsageBook, clock_time, span};
use ar_agents::AgentKind;
use ar_agents::usage::UsageStatus;

/// The bar's height.
pub const HEIGHT: f32 = 28.;
/// From this share used, an agent's percent shows as a warning.
const WARN_AT: f64 = 80.;

/// The user clicked an agent's usage: show its detail in Settings > Agents.
#[derive(Debug, Clone, Copy)]
pub struct OpenUsage(pub AgentKind);

pub struct StatusBar;

impl EventEmitter<OpenUsage> for StatusBar {}

impl StatusBar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        if let Some(book) = UsageBook::global(cx) {
            cx.observe(&book, |_, _, cx| cx.notify()).detach();
        }
        Self
    }

    /// One agent: its logo and the share of its tightest window used.
    fn render_agent(kind: AgentKind, status: Option<&UsageStatus>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let now = now();
        let used = status.and_then(|status| status.used_percent(now));
        let color = used.map_or(theme.muted_foreground, |used| percent_color(used, cx));
        let tip = status.cloned();
        h_flex()
            .id(SharedString::from(format!("usage-{}", kind.name())))
            .h_full()
            .px_1p5()
            .gap_1()
            .rounded(theme.radius)
            .cursor_pointer()
            .hover(|this| this.bg(theme.secondary.opacity(0.6)))
            .child(agent_icon(kind).size(IconSize::Sm.px()))
            .child(
                div()
                    .text_color(color)
                    .font_weight(FontWeight::MEDIUM)
                    .child(SharedString::from(used.map_or_else(|| "–".to_owned(), |used| format!("{used:.0}%")))),
            )
            .tooltip(move |window, cx| {
                let tip = tip.clone();
                Tooltip::element(move |_, cx| render_tooltip(kind, tip.as_ref(), cx)).build(window, cx)
            })
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(OpenUsage(kind))))
            .into_any_element()
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let book = UsageBook::global(cx);
        let (kinds, statuses, reading): (Vec<AgentKind>, Vec<Option<UsageStatus>>, bool) =
            book.as_ref().map_or_default(|book| {
                let book = book.read(cx);
                let kinds: Vec<AgentKind> = book.agents().collect();
                let statuses = kinds.iter().map(|kind| book.status(*kind).cloned()).collect();
                (kinds, statuses, book.is_reading())
            });
        let agents: Vec<AnyElement> =
            kinds.iter().zip(&statuses).map(|(kind, status)| Self::render_agent(*kind, status.as_ref(), cx)).collect();
        h_flex()
            .id("status-bar")
            .relative()
            .w_full()
            .h(px(HEIGHT))
            .flex_none()
            .px_2()
            .gap_1()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .text(Text::Sm, cx)
            .text_color(theme.muted_foreground)
            .when(!agents.is_empty(), |this| {
                this.child(div().px_1().child("Used"))
                    .child(div().w(px(1.)).h(px(12.)).mx_1().bg(theme.border))
                    .children(agents)
                    .child(
                        Button::new("usage-refresh")
                            .icon(icon(IconName::RefreshCw, IconSize::Sm))
                            .ghost()
                            .small()
                            .disabled(reading)
                            .tooltip(if reading { "Reading the agents' usage…" } else { "Read the usage again" })
                            .on_click(|_, _, cx| {
                                if let Some(book) = UsageBook::global(cx) {
                                    book.update(cx, UsageBook::refresh);
                                }
                            }),
                    )
            })
            // Room for status on the right, later.
            .child(div().flex_1())
            .children(Self::test_tip(&kinds, &statuses, cx))
    }
}

impl StatusBar {
    /// A test hook for screenshots, which can't hover: `AR_TEST_USAGE_TIP=<agent>` pins
    /// that agent's tooltip above the bar.
    #[cfg(debug_assertions)]
    fn test_tip(kinds: &[AgentKind], statuses: &[Option<UsageStatus>], cx: &App) -> Option<AnyElement> {
        let name = std::env::var("AR_TEST_USAGE_TIP").ok()?.to_lowercase();
        let index = kinds.iter().position(|kind| kind.name().to_lowercase().starts_with(&name))?;
        let theme = cx.theme();
        Some(
            div()
                .absolute()
                .bottom(px(HEIGHT + 4.))
                .left(px(if index == 0 { 60. } else { 124. }))
                .px_2()
                .py_1p5()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .text_color(theme.popover_foreground)
                .shadow_md()
                .child(render_tooltip(kinds[index], statuses[index].as_ref(), cx))
                .into_any_element(),
        )
    }

    #[cfg(not(debug_assertions))]
    fn test_tip(_: &[AgentKind], _: &[Option<UsageStatus>], _: &App) -> Option<AnyElement> {
        None
    }
}

/// The color of a share used: plain below [`WARN_AT`], a warning up to full, an error when full.
fn percent_color(used: f64, cx: &App) -> Hsla {
    let theme = cx.theme();
    match level(used) {
        Level::Normal => theme.foreground,
        Level::Warning => theme.warning,
        Level::Full => theme.danger,
    }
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
    } else if used >= WARN_AT {
        Level::Warning
    } else {
        Level::Normal
    }
}

/// The lines of an agent's tooltip: a title, then label and value pairs.
fn tooltip_lines(kind: AgentKind, status: Option<&UsageStatus>, now: i64) -> (String, Vec<(String, String)>) {
    let Some(status) = status else {
        return (kind.name().to_owned(), vec![("Not read yet".to_owned(), String::new())]);
    };
    let title = match &status.plan {
        Some(plan) => format!("{} · {plan}", kind.name()),
        None => kind.name().to_owned(),
    };
    let mut lines = Vec::new();
    if status.is_limited(now) {
        let until = status.limited_until(now).map_or_else(
            || "Limited until it resets".to_owned(),
            |until| format!("Limited until {}", clock_time(until, now)),
        );
        lines.push((until, String::new()));
    }
    for window in &status.windows {
        let resets = window
            .resets_at
            .filter(|at| *at > now)
            .map_or_else(String::new, |at| format!("resets in {} · {}", span(at - now), clock_time(at, now)));
        lines.push((format!("{} {:.0}%", window.label, window.used_at(now)), resets));
    }
    if let Some(credits) = status.credits.as_ref().filter(|credits| credits.enabled) {
        let spent = match (credits.used, credits.limit) {
            (Some(used), Some(limit)) => {
                format!("{used:.2} of {limit:.2} {}", credits.currency.as_deref().unwrap_or(""))
            }
            _ => credits.balance.map_or_else(|| "On".to_owned(), |balance| format!("{balance:.2} left")),
        };
        lines.push(("Credits".to_owned(), spent.trim().to_owned()));
    }
    (title, lines)
}

fn render_tooltip(kind: AgentKind, status: Option<&UsageStatus>, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let now = now();
    let (title, lines) = tooltip_lines(kind, status, now);
    let stale = status.is_some_and(|status| now - status.read_at > 15 * 60);
    v_flex()
        .gap_1()
        .py_0p5()
        .text(Text::Sm, cx)
        .child(div().text(Text::Sm, cx).font_weight(FontWeight::MEDIUM).child(title))
        .children(lines.into_iter().map(|(label, value)| {
            h_flex()
                .gap_3()
                .justify_between()
                .child(div().text_color(theme.foreground).child(label))
                .child(div().text_color(theme.muted_foreground).child(value))
        }))
        .when_some(status.filter(|_| stale), |this, status| {
            this.child(
                div().text_color(theme.muted_foreground).child(format!("Read {} ago", span(now - status.read_at))),
            )
        })
}

#[cfg(test)]
mod tests {
    use ar_agents::usage::{UsageUpdate, UsageWindow};

    use super::*;

    #[test]
    fn colors_by_share_used() {
        assert_eq!(level(79.9), Level::Normal);
        assert_eq!(level(80.), Level::Warning);
        assert_eq!(level(99.), Level::Warning);
        assert_eq!(level(100.), Level::Full);
    }

    #[test]
    fn the_tooltip_lists_each_window_and_the_limit() {
        let now = 1_796_131_652;
        let status = UsageStatus::from_update(
            AgentKind::Codex,
            UsageUpdate {
                plan: Some("team".into()),
                windows: vec![
                    UsageWindow {
                        id: "primary".into(),
                        label: "5-hour".into(),
                        used_percent: 100.,
                        resets_at: Some(now + 2 * 3600 + 10 * 60),
                    },
                    UsageWindow { id: "secondary".into(), label: "Weekly".into(), used_percent: 26., resets_at: None },
                ],
                complete: true,
                limited: Some(true),
                ..UsageUpdate::default()
            },
            now,
        );
        let (title, lines) = tooltip_lines(AgentKind::Codex, Some(&status), now);
        assert_eq!(title, "Codex · team");
        assert!(lines[0].0.starts_with("Limited until "));
        assert_eq!(lines[1].0, "5-hour 100%");
        assert!(lines[1].1.starts_with("resets in 2h 10m · "));
        assert_eq!(lines[2], ("Weekly 26%".to_owned(), String::new()));
    }
}
