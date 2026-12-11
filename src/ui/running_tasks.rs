//! The tasks a bot has in development, from its thread: a pill centered
//! above the message box that sums up what their threads are doing ("2
//! running · 1 paused") and opens a panel of them. Each row shows the task,
//! its agent, what its thread is doing and for how long, the working ones
//! first. Clicking a row or pressing Enter on the highlighted row opens its
//! thread.

use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::Button;
use gpui_component::popover::Popover;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, tooltip::Tooltip, v_flex};

use super::assets::agent_icon;
use super::conversations::state_mark;
use super::hover_card::{HoverCardExt as _, Target as Link};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::chat::activity_orb;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::AgentKind;
use ar_orbs::{OrbSize, OrbState};
use ar_store::threads::ThreadState;
use ar_tasks::{TaskId, ThreadRef};

/// The panel of a bot's running tasks: whether it's open, the row the keys
/// are on, and where they go while it's open.
pub(super) struct RunningPanel {
    open: bool,
    highlighted: usize,
    focus: FocusHandle,
}

impl RunningPanel {
    pub(super) fn new(cx: &mut gpui::App) -> Self {
        Self { open: false, highlighted: 0, focus: cx.focus_handle() }
    }
}

/// One running task as its row shows it.
struct Row {
    id: TaskId,
    /// What shows of it: its key on its host if it's hosted, else `AH-N`.
    key: String,
    title: String,
    thread: ThreadRef,
    agent: AgentKind,
    model: String,
    doing: Doing,
    /// When its thread started, in Unix seconds.
    since: i64,
}

/// What a running task's thread is doing now.
enum Doing {
    /// The agent works: the orb and the word for what it's at.
    Working(OrbState, &'static str),
    /// It waits on the bot, named, to answer what it asked.
    OnBot(String),
    /// It waits on the user: a question when `question`, else a permission.
    OnYou { question: bool },
    /// Anything else, such as paused by a usage limit.
    Other(ThreadState),
}

impl Doing {
    fn standing(&self) -> Standing {
        match self {
            Self::Working(..) | Self::Other(ThreadState::Running) => Standing::Running,
            Self::OnBot(_) | Self::OnYou { .. } => Standing::Waiting,
            Self::Other(ThreadState::Paused) => Standing::Paused,
            Self::Other(state) if state.needs_user() => Standing::Waiting,
            Self::Other(_) => Standing::Idle,
        }
    }
}

/// Where a task's thread stands, for the pill's summary and the panel's
/// order: the ones that matter most first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Standing {
    /// Its agent works.
    Running,
    /// It waits on someone: the user or a bot.
    Waiting,
    /// A usage limit paused it.
    Paused,
    /// Its agent is stopped and waits on nobody.
    Idle,
}

impl Standing {
    const ALL: [Self; 4] = [Self::Running, Self::Waiting, Self::Paused, Self::Idle];

    fn word(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Paused => "paused",
            Self::Idle => "idle",
        }
    }
}

/// The pill's label for tasks standing as `standings` (in any order): how
/// many run, then how many wait, are paused or idle; "All paused" when they
/// all stand alike and none runs.
fn summary(standings: &[Standing]) -> String {
    let counts: Vec<(Standing, usize)> = Standing::ALL
        .into_iter()
        .map(|kind| (kind, standings.iter().filter(|standing| **standing == kind).count()))
        .filter(|(_, count)| *count > 0)
        .collect();
    match counts.as_slice() {
        [] => String::new(),
        [(kind, 1)] => format!("1 task {}", kind.word()),
        [(Standing::Running, count)] => format!("{count} tasks running"),
        [(kind, _)] => format!("All {}", kind.word()),
        parts => parts.iter().map(|(kind, count)| format!("{count} {}", kind.word())).collect::<Vec<_>>().join(" · "),
    }
}

impl WorkspaceView {
    /// The tasks bot `bot` has in development, as the panel's rows show
    /// them: running first, then waiting on someone, paused and idle.
    fn running_rows(&self, bot: &str, cx: &gpui::App) -> Vec<Row> {
        let mut rows: Vec<Row> = self
            .bot_running_tasks(bot)
            .into_iter()
            .filter_map(|task| {
                let thread = task.threads.executing.clone()?;
                let meta = self.workspace.thread(&thread.repo, &thread.id);
                let runner = self.runners.get(&thread.id).map(|runner| runner.read(cx));
                let agent = runner.and_then(crate::runner::ThreadRunner::agent_kind).or(meta.map(|meta| meta.agent))?;
                let model = runner
                    .and_then(|runner| runner.current_model(cx))
                    .map(|model| model.name)
                    .or_else(|| meta.and_then(|meta| meta.model.clone()))
                    .unwrap_or_else(|| agent.name().into());
                // The thread's live state, as everywhere else shows it.
                let state = match (meta, runner) {
                    (Some(meta), _) => self.thread_state(meta, cx),
                    (None, Some(runner)) => runner.state(),
                    (None, None) => ThreadState::Idle,
                };
                let doing = match runner {
                    Some(runner) => {
                        let asking =
                            runner.transcript.requests().find(|request| runner.waiting_on(&request.id).is_none());
                        if let Some(request) = asking {
                            Doing::OnYou { question: request.prompt.is_some() }
                        } else if let Some(bot) = runner.waiting_on_bot() {
                            Doing::OnBot(bot.to_owned())
                        } else if state == ThreadState::Running {
                            let (orb, word) = runner.activity().map_or((OrbState::Working, "Working"), activity_orb);
                            Doing::Working(orb, word)
                        } else {
                            Doing::Other(state)
                        }
                    }
                    None => Doing::Other(state),
                };
                let since = meta.map_or(task.updated, |meta| meta.created);
                Some(Row {
                    id: task.id,
                    key: task.key(),
                    title: task.title.clone(),
                    thread,
                    agent,
                    model,
                    doing,
                    since,
                })
            })
            .collect();
        rows.sort_by_key(|row| row.doing.standing());
        rows
    }

    /// The pill above the message box of bot `bot`'s thread while it has
    /// tasks in development, summing up what they do and opening the panel
    /// of them.
    pub(super) fn render_running_tasks(&mut self, bot: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let standings: Vec<Standing> = self.running_rows(bot, cx).iter().map(|row| row.doing.standing()).collect();
        let Some(&first) = standings.iter().min() else {
            self.running.open = false;
            return None;
        };
        let theme = cx.theme().clone();
        let label = summary(&standings);
        // The running animation while any works, else the mark of the most pressing state.
        let mark = match first {
            Standing::Running => {
                orb("running-tasks-orb", OrbState::Working, OrbSize::Small).tint(theme.primary).into_any_element()
            }
            Standing::Waiting => icon(IconName::CircleAlert, IconSize::Sm).text_color(theme.warning).into_any_element(),
            Standing::Paused | Standing::Idle => {
                let state = if first == Standing::Paused { ThreadState::Paused } else { ThreadState::Idle };
                let (glyph, color, _) = state_mark(state, cx);
                icon(glyph, IconSize::Sm).text_color(color).into_any_element()
            }
        };
        let trigger = Button::new("running-tasks")
            .small()
            .outline()
            .rounded_full()
            .bg(theme.popover)
            .shadow_md()
            .accessibility_label(label.clone())
            .child(
                h_flex().gap_1p5().text(Text::Sm, cx).child(mark).child(SharedString::from(label)).child(
                    icon(if self.running.open { IconName::ChevronDown } else { IconName::ChevronUp }, IconSize::Sm)
                        .text_color(theme.muted_foreground),
                ),
            );
        let (view, changed) = (cx.entity(), cx.entity());
        let bot = bot.to_owned();
        Some(
            Popover::new("running-tasks-panel")
                .anchor(gpui::Anchor::BottomCenter)
                .p_1()
                .open(self.running.open)
                .track_focus(&self.running.focus)
                .on_open_change(move |open, _, cx| {
                    changed.update(cx, |this, cx| {
                        this.running.open = *open;
                        this.running.highlighted = 0;
                        cx.notify();
                    });
                })
                .trigger(trigger)
                .content(move |_, _, cx| view.update(cx, |this, cx| this.render_running_panel(&bot, cx)))
                .into_any_element(),
        )
    }

    /// The panel of bot `bot`'s running tasks, a row each.
    fn render_running_panel(&mut self, bot: &str, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.running_rows(bot, cx);
        self.running.highlighted = self.running.highlighted.min(rows.len().saturating_sub(1));
        let elements: Vec<AnyElement> =
            rows.into_iter().enumerate().map(|(index, row)| self.render_running_row(bot, index, row, cx)).collect();
        let bot = bot.to_owned();
        v_flex()
            .id("running-tasks-list")
            .track_focus(&self.running.focus)
            .w(px(420.))
            .max_h(px(360.))
            .overflow_y_scroll()
            .gap_0p5()
            .text(Text::Sm, cx)
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if this.running_key(&bot, event, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .children(elements)
            .into_any_element()
    }

    /// Up and Down move between the rows, Enter opens the highlighted one's thread.
    fn running_key(&mut self, bot: &str, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if event.keystroke.modifiers != gpui::Modifiers::default() {
            return false;
        }
        let count = self.running_rows(bot, cx).len();
        match event.keystroke.key.as_str() {
            "up" => self.running.highlighted = self.running.highlighted.saturating_sub(1),
            "down" => self.running.highlighted = (self.running.highlighted + 1).min(count.saturating_sub(1)),
            "enter" => {
                let thread = self.running_rows(bot, cx).into_iter().nth(self.running.highlighted).map(|row| row.thread);
                if let Some(thread) = thread {
                    self.open_running_thread(bot, thread, window, cx);
                }
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    fn open_running_thread(&mut self, bot: &str, thread: ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        self.running.open = false;
        self.open_bot_worker(bot, thread, window, cx);
    }

    fn render_running_row(&self, bot: &str, index: usize, row: Row, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (mark, word, color): (AnyElement, SharedString, Hsla) = match row.doing {
            Doing::Working(state, word) => (
                orb(SharedString::from(format!("running-orb-{}", row.id)), state, OrbSize::Small)
                    .tint(theme.primary)
                    .into_any_element(),
                word.into(),
                theme.muted_foreground,
            ),
            Doing::OnBot(name) => (
                icon(IconName::Bot, IconSize::Sm).text_color(theme.muted_foreground).into_any_element(),
                format!("Waiting on {name}").into(),
                theme.muted_foreground,
            ),
            Doing::OnYou { question } => (
                icon(IconName::CircleAlert, IconSize::Sm).text_color(theme.warning).into_any_element(),
                if question { "Asks you" } else { "Asks your permission" }.into(),
                theme.warning,
            ),
            Doing::Other(state) => {
                let (glyph, color, word) = state_mark(state, cx);
                let meta = self.workspace.thread(&row.thread.repo, &row.thread.id);
                let word: SharedString = match self.thread_pause(meta, &row.thread.id, cx) {
                    Some(pause) if state == ThreadState::Paused => pause.label().into(),
                    _ => word.into(),
                };
                (icon(glyph, IconSize::Sm).text_color(color).into_any_element(), word, color)
            }
        };
        let (bot, thread) = (bot.to_owned(), row.thread);
        let highlighted = index == self.running.highlighted;
        h_flex()
            .id(("running-task", index))
            .role(gpui::Role::Button)
            .aria_label(format!("Open task thread {} · {}", row.key, row.title))
            .hover_card(Link::Thread(thread.clone()))
            .px_2()
            .py_1p5()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .tooltip(|window, cx| Tooltip::new("Open thread").build(window, cx))
            .when(highlighted, |row| row.bg(theme.accent))
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.running.highlighted != index {
                    this.running.highlighted = index;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_running_thread(&bot, thread.clone(), window, cx);
            }))
            .child(div().flex_none().w(IconSize::Md.px()).flex().justify_center().child(mark))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex_none()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(row.key.clone())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(SharedString::from(row.title)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(running_for(now() - row.since))),
                            ),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(agent_icon(row.agent).size(IconSize::Sm.px()).flex_none())
                            .child(div().min_w_0().truncate().child(SharedString::from(row.model)))
                            .child(div().flex_none().child("·"))
                            .child(div().flex_none().text_color(color).child(word)),
                    ),
            )
            .into_any_element()
    }
}

/// How long something has been running, `seconds` of it, the short way:
/// under a minute, minutes, then hours and days with the next unit down.
fn running_for(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    match minutes {
        0 => "<1m".to_owned(),
        1..60 => format!("{minutes}m"),
        60..1_440 if minutes % 60 == 0 => format!("{}h", minutes / 60),
        60..1_440 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ if minutes / 60 % 24 == 0 => format!("{}d", minutes / 1_440),
        _ => format!("{}d {}h", minutes / 1_440, minutes / 60 % 24),
    }
}

#[cfg(test)]
mod tests {
    use super::{Standing, running_for, summary};

    #[test]
    fn the_summary_counts_what_the_threads_do() {
        use Standing::{Idle, Paused, Running, Waiting};
        assert_eq!(summary(&[Running]), "1 task running");
        assert_eq!(summary(&[Running, Running]), "2 tasks running");
        assert_eq!(summary(&[Paused, Running, Running]), "2 running · 1 paused");
        assert_eq!(summary(&[Idle, Paused, Waiting, Running]), "1 running · 1 waiting · 1 paused · 1 idle");
        assert_eq!(summary(&[Paused, Paused, Paused]), "All paused");
        assert_eq!(summary(&[Idle, Idle, Idle]), "All idle");
        assert_eq!(summary(&[Paused]), "1 task paused");
        assert_eq!(summary(&[Idle, Paused, Paused, Idle, Paused, Paused]), "4 paused · 2 idle");
    }

    #[test]
    fn running_time_reads_short() {
        assert_eq!(running_for(-5), "<1m");
        assert_eq!(running_for(59), "<1m");
        assert_eq!(running_for(60), "1m");
        assert_eq!(running_for(59 * 60 + 59), "59m");
        assert_eq!(running_for(3_600), "1h");
        assert_eq!(running_for(3_600 + 5 * 60), "1h 5m");
        assert_eq!(running_for(86_400), "1d");
        assert_eq!(running_for(2 * 86_400 + 3 * 3_600 + 59), "2d 3h");
    }
}
