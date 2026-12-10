//! A thread's processes, beside its conversation: the Processes section of
//! the right panel (a row each, with where it stands, how long it has run,
//! the local address it showed, Stop and Restart) and a process's output in
//! the conversation's place: a terminal attached to it, with copy and
//! search. Both follow the `process` entities (`ar_store::processes`); the
//! output is read from the log file as it grows.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, Focusable as _, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, div, prelude::FluentBuilder as _, px, rgb,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use ar_data::Actor;
use ar_pty::screen::Color;
use ar_store::processes::{self, Process, ProcessAction, Status};

use crate::clock::now;
use crate::data::{self, Live};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::terminal::{TerminalEvent, TerminalView};

/// The Processes section of a thread's right panel.
pub struct ProcessesSection {
    live: Entity<Live<Vec<Process>>>,
    /// It stands in a bot's column, under its Upcoming, rather than under a
    /// thread's files.
    in_column: bool,
    _live: Subscription,
    _tick: Task<()>,
}

/// What the section asks of the conversation beside it.
pub enum SectionEvent {
    /// Show process `id`'s log.
    Open(String),
}

impl EventEmitter<SectionEvent> for ProcessesSection {}

impl ProcessesSection {
    /// Thread `thread`'s processes; `in_column` for a bot's thread, whose
    /// column beside it lists them under its Upcoming.
    pub fn new(thread: String, in_column: bool, cx: &mut Context<Self>) -> Self {
        let live = Live::new(processes::KINDS, move |read| processes::of_thread(read, &thread), cx);
        let observed = cx.observe(&live, |_, _, cx| cx.notify());
        let running = |this: &Self, cx: &App| this.live.read(cx).get().iter().any(|p| p.status == Status::Running);
        Self { live, in_column, _live: observed, _tick: tick(running, cx) }
    }

    /// The processes as the data says, to follow; it changes only when they do.
    pub fn live(&self) -> &Entity<Live<Vec<Process>>> {
        &self.live
    }

    /// Whether the thread has no processes to list.
    pub fn is_empty(&self, cx: &App) -> bool {
        self.live.read(cx).get().is_empty()
    }

    fn render_row(process: &Process, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let id = process.id.clone();
        let label_text = SharedString::from(process.label());
        let state = match process.status {
            Status::Running => processes::short_duration(process.uptime(now())),
            _ => process.state(now()),
        };
        let url = process.url.clone().filter(|_| process.status == Status::Running);
        let action = if process.status.is_live() {
            let id = id.clone();
            Button::new(SharedString::from(format!("stop-{id}")))
                .icon(icon(IconName::Square, IconSize::Sm))
                .ghost()
                .small()
                .tooltip("Stop")
                .accessibility_label(format!("Stop {label_text}"))
                .disabled(process.status == Status::Stopping)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    data::apply(Actor::Operator, ProcessAction::Stop { id: id.clone() }, cx);
                }))
        } else {
            let id = id.clone();
            Button::new(SharedString::from(format!("restart-{id}")))
                .icon(icon(IconName::RotateCcw, IconSize::Sm))
                .ghost()
                .small()
                .tooltip("Restart")
                .accessibility_label(format!("Restart {label_text}"))
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    data::apply(Actor::Operator, ProcessAction::Restart { id: id.clone() }, cx);
                }))
        };
        h_flex()
            .id(SharedString::from(format!("process-{id}")))
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(format!("Show the output of {label_text}")))
            .px_2()
            .py_1()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .hover(|style| style.bg(theme.accent))
            .on_click({
                let id = id.clone();
                cx.listener(move |_, _, _, cx| cx.emit(SectionEvent::Open(id.clone())))
            })
            .child(dot(process, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(label(format!("process-name-{id}"), label_text.clone()).truncate())
                    .child(
                        h_flex()
                            .gap_1p5()
                            .min_w_0()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(label(format!("process-state-{id}"), state).flex_none())
                            .when_some(url, |line, url| line.child(link(url, cx))),
                    ),
            )
            .child(action)
    }
}

impl Render for ProcessesSection {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let listed = self.live.read(cx).get().clone();
        if listed.is_empty() {
            return div().into_any_element();
        }
        let rows: Vec<_> =
            listed.iter().rev().map(|process| Self::render_row(process, cx).into_any_element()).collect();
        let heading = SharedString::from(format!("Processes ({})", listed.len()));
        let title = div()
            .id("processes-title")
            .role(gpui::Role::Heading)
            .aria_label(heading.clone())
            .child(heading)
            .px_2()
            .text_color(theme.muted_foreground);
        if self.in_column {
            // As the column's Upcoming heads its list.
            return v_flex()
                .flex_none()
                .gap_0p5()
                .text(Text::Sm, cx)
                .child(title.h_8().flex().items_center().font_weight(FontWeight::MEDIUM))
                .children(rows)
                .into_any_element();
        }
        v_flex()
            .flex_none()
            .max_h(px(260.))
            .p_2()
            .gap_1()
            .text(Text::Sm, cx)
            .bg(theme.sidebar)
            .border_l_1()
            .border_t_1()
            .border_color(theme.sidebar_border)
            .child(title)
            .child(v_flex().id("processes").flex_1().min_h_0().gap_0p5().overflow_y_scroll().children(rows))
            .into_any_element()
    }
}

/// `text`, as a label screen readers (and the UI checks) read.
fn label(id: impl Into<SharedString>, text: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    let (id, text) = (id.into(), text.into());
    div().id(id).role(gpui::Role::Label).aria_value(text.clone()).child(text)
}

/// Redraws a view each second while `running` says one of its processes
/// runs, for how long it has.
fn tick<V: 'static>(running: fn(&V, &App) -> bool, cx: &mut Context<V>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let ticked = this.update(cx, |this, cx| {
                if running(this, cx) {
                    cx.notify();
                }
            });
            if ticked.is_err() {
                break;
            }
        }
    })
}

/// The dot that says where `process` stands: running, ended, or failed.
fn dot(process: &Process, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let color = match process.status {
        Status::Running => theme.success,
        Status::Starting | Status::Stopping => theme.warning,
        Status::Failed => theme.danger,
        Status::Exited if process.stopped.is_none() && process.exit_code.is_some_and(|code| code != 0) => theme.danger,
        Status::Exited => theme.muted_foreground,
    };
    div().flex_none().size(px(8.)).rounded_full().bg(color)
}

/// `url`, opening in the browser.
fn link(url: String, cx: &App) -> impl IntoElement + use<> {
    let shown = url.trim_start_matches("http://").trim_start_matches("https://").trim_end_matches('/').to_owned();
    div()
        .id(SharedString::from(format!("url-{url}")))
        .min_w_0()
        .truncate()
        .text_color(cx.theme().link)
        .cursor_pointer()
        .hover(gpui::Styled::underline)
        .role(gpui::Role::Link)
        .aria_value(SharedString::from(shown.clone()))
        .child(SharedString::from(shown))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cx.open_url(&url);
        })
}

/// A process's output, in the conversation's place: a terminal attached to
/// it (`TerminalView`), live while it runs, which takes what's typed (Ctrl+C
/// stops it), under its name, state, command and folder, Stop or Restart,
/// copying and searching its output.
pub struct ProcessLog {
    id: String,
    live: Entity<Live<Option<Process>>>,
    terminal: Entity<TerminalView>,
    search: Entity<InputState>,
    copied: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    _tick: Task<()>,
}

/// What the log view asks of the conversation it stands in for.
pub enum LogEvent {
    /// Back to the conversation.
    Close,
}

impl EventEmitter<LogEvent> for ProcessLog {}

impl ProcessLog {
    pub fn new(id: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let wanted = id.clone();
        let live = Live::new(processes::KINDS, move |read| processes::get(read, &wanted), cx);
        let folder = live.read(cx).get().as_ref().map_or_else(PathBuf::new, |process| process.folder.clone());
        let terminal = cx.new(|cx| TerminalView::process(id.clone(), folder, cx));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search the output"));
        let subscriptions = vec![
            cx.observe(&live, |_, _, cx| cx.notify()),
            cx.subscribe(&terminal, |_, _, event, cx| {
                if *event == TerminalEvent::Changed {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&search, window, |this, _, event, _, cx| match event {
                InputEvent::Change => this.search_again(cx),
                InputEvent::PressEnter { secondary: false, .. } => this.step(1, cx),
                _ => {}
            }),
        ];
        // The keys go to the process, as in a terminal.
        window.focus(&terminal.focus_handle(cx), cx);
        Self {
            id,
            live,
            terminal,
            search,
            copied: None,
            _subscriptions: subscriptions,
            _tick: tick(
                |this: &Self, cx: &App| {
                    this.live.read(cx).get().as_ref().is_some_and(|process| process.status == Status::Running)
                },
                cx,
            ),
        }
    }

    /// The process it shows.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Finds the search's text in the output again, going to the last match.
    fn search_again(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_owned();
        self.terminal.update(cx, |terminal, cx| terminal.find(&query, cx));
        cx.notify();
    }

    /// Goes `by` matches on (or back), around.
    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, cx| terminal.step_match(by, cx));
        cx.notify();
    }

    /// Back to the newest output.
    fn follow(&mut self, cx: &mut Context<Self>) {
        self.terminal.update(cx, TerminalView::scroll_to_end);
        cx.notify();
    }

    /// Copies the output, as plain text.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let text = self.terminal.read(cx).text();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            let _ = this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn render_header(&self, process: Option<&Process>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let back = Button::new("process-log-back")
            .icon(icon(IconName::ArrowLeft, IconSize::Md))
            .ghost()
            .small()
            .tooltip("Back to the conversation")
            .accessibility_label("Back to the conversation")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(LogEvent::Close)));
        let Some(process) = process else {
            return v_flex().child(h_flex().gap_2().child(back).child(format!("{} is gone", self.id)));
        };
        let id = process.id.clone();
        let action = if process.status.is_live() {
            Button::new("process-log-stop")
                .label("Stop")
                .icon(icon(IconName::Square, IconSize::Sm))
                .small()
                .disabled(process.status == Status::Stopping)
                .on_click(cx.listener(move |_, _, _, cx| {
                    data::apply(Actor::Operator, ProcessAction::Stop { id: id.clone() }, cx);
                }))
        } else {
            Button::new("process-log-restart")
                .label("Restart")
                .icon(icon(IconName::RotateCcw, IconSize::Sm))
                .small()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.follow(cx);
                    window.focus(&this.terminal.focus_handle(cx), cx);
                    data::apply(Actor::Operator, ProcessAction::Restart { id: id.clone() }, cx);
                }))
        };
        let copied = self.copied.is_some();
        let copy = Button::new("process-log-copy")
            .icon(icon(if copied { IconName::Check } else { IconName::Copy }, IconSize::Sm))
            .ghost()
            .small()
            .tooltip(if copied { "Copied" } else { "Copy the output" })
            .accessibility_label(if copied { "Copied" } else { "Copy the output" })
            .on_click(cx.listener(|this, _, _, cx| this.copy(cx)));
        let url = process.url.clone().filter(|_| process.status == Status::Running);
        let (found, current) = self.terminal.read(cx).matches();
        let count = if found == 0 { String::new() } else { format!("{}/{found}", current + 1) };
        let following = !self.terminal.read(cx).is_scrolled_up();
        let step = |id: &'static str, glyph, tip: &'static str, by: isize, cx: &mut Context<Self>| {
            Button::new(id)
                .icon(icon(glyph, IconSize::Sm))
                .ghost()
                .small()
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, _, cx| this.step(by, cx)))
        };
        v_flex()
            .flex_none()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(back)
                    .child(dot(process, cx))
                    .child(label("process-log-name", process.label()).font_weight(FontWeight::SEMIBOLD))
                    .child(
                        label("process-log-state", process.state(now()))
                            .text(Text::Sm, cx)
                            .text_color(theme.muted_foreground),
                    )
                    .when_some(url, |row, url| row.child(div().text(Text::Sm, cx).child(link(url, cx))))
                    .child(div().flex_1())
                    .child(copy)
                    .child(action),
            )
            .child(
                v_flex()
                    .pl(px(36.))
                    .min_w_0()
                    .text_color(theme.muted_foreground)
                    .child(
                        label("process-log-command", format!("$ {}", process.command))
                            .text(Text::Sm, cx)
                            .font_family(theme.mono_font_family.clone()),
                    )
                    .child(
                        label("process-log-folder", format!("in {}", process.folder.display()))
                            .text(Text::Xs, cx)
                            .truncate(),
                    ),
            )
            .child(
                h_flex()
                    .pl(px(36.))
                    .gap_1()
                    .child(
                        div().w(px(280.)).child(
                            Input::new(&self.search)
                                .small()
                                .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                        ),
                    )
                    .child(
                        div()
                            .px_1()
                            .text(Text::Sm, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(count)),
                    )
                    .child(step("process-log-previous", IconName::ChevronUp, "Previous match", -1, cx))
                    .child(step("process-log-next", IconName::ChevronDown, "Next match (Enter)", 1, cx))
                    .when(!following, |row| {
                        row.child(div().flex_1()).child(
                            Button::new("process-log-follow")
                                .label("Follow output")
                                .icon(icon(IconName::ChevronDown, IconSize::Sm))
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.follow(cx))),
                        )
                    }),
            )
    }
}

impl Render for ProcessLog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let process = self.live.read(cx).get().clone();
        let header = self.render_header(process.as_ref(), cx);
        v_flex()
            .id("process-log")
            .size_full()
            .p_3()
            .gap_2()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(header)
            .child(div().id("process-log-output").flex_1().min_h_0().child(self.terminal.clone()))
    }
}

/// A terminal colour: the first 16 from the theme, the rest as the palette
/// (or the program) says.
pub(crate) fn color_of(color: Color, cx: &App) -> Hsla {
    let theme = cx.theme();
    match color {
        Color::Indexed(index) => match index {
            0 | 8 => theme.muted_foreground,
            1 => theme.red,
            2 => theme.green,
            3 => theme.yellow,
            4 => theme.blue,
            5 => theme.magenta,
            6 => theme.cyan,
            7 | 15 => theme.foreground,
            9 => theme.red_light,
            10 => theme.green_light,
            11 => theme.yellow_light,
            12 => theme.blue_light,
            13 => theme.magenta_light,
            14 => theme.cyan_light,
            16..=231 => {
                let step = |value: u8| if value == 0 { 0 } else { 55 + u32::from(value) * 40 };
                let index = index - 16;
                rgb((step(index / 36) << 16) | (step(index / 6 % 6) << 8) | step(index % 6)).into()
            }
            _ => {
                let level = 8 + u32::from(index - 232) * 10;
                rgb((level << 16) | (level << 8) | level).into()
            }
        },
        Color::Rgb(r, g, b) => rgb((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)).into(),
    }
}
