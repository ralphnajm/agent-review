//! A thread's processes, beside its conversation: the Processes section of
//! the right panel (a row each, with where it stands, how long it has run,
//! the local address it showed, Stop and Restart) and a process's log in the
//! conversation's place (its output with its colours, following the end,
//! with copy and search). Both follow the `process` entities
//! (`ar_store::processes`); the output is read from the log file as it grows.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FontStyle, FontWeight, HighlightStyle, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, UnderlineStyle, UniformListScrollHandle, Window,
    div, prelude::FluentBuilder as _, px, rgb, uniform_list,
};
use gpui_base::SelectableText;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use ar_data::Actor;
use ar_pty::screen::{Color, Line, Screen, Style};
use ar_store::processes::{self, Process, ProcessAction, Status};

use crate::clock::now;
use crate::data::{self, Live};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};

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

/// How many lines the log view keeps.
const KEPT_LINES: usize = 20_000;
/// How much of the end of a log the view starts from.
const START_FROM: u64 = 2 * 1024 * 1024;
/// How much it reads at once.
const CHUNK: u64 = 512 * 1024;
/// How often it looks for more output.
const POLL: Duration = Duration::from_millis(300);
const ROW_HEIGHT: f32 = 20.;

/// A process's log, in the conversation's place.
pub struct ProcessLog {
    id: String,
    live: Entity<Live<Option<Process>>>,
    /// The output read so far; away while a read goes on.
    screen: Option<Screen>,
    /// Its lines as last read, for drawing.
    lines: Arc<Vec<Line>>,
    /// How far the log file is read.
    read_to: u64,
    scroll: UniformListScrollHandle,
    /// Whether the view keeps the newest output in sight.
    following: bool,
    search: Entity<InputState>,
    /// The lines with the search's text, and which of them is the current.
    matches: Vec<usize>,
    current: usize,
    copied: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    _poll: Task<()>,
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
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search the output"));
        let subscriptions = vec![
            cx.observe(&live, |_, _, cx| cx.notify()),
            cx.subscribe_in(&search, window, |this, _, event, _, cx| match event {
                InputEvent::Change => this.search_again(true, cx),
                InputEvent::PressEnter { secondary: false, .. } => this.step(1, cx),
                _ => {}
            }),
        ];
        let path = processes::log_file(&id);
        let read_to = ar_pty::log::size(&path).saturating_sub(START_FROM);
        Self {
            id,
            live,
            screen: Some(Screen::new(KEPT_LINES)),
            lines: Arc::default(),
            read_to,
            scroll: UniformListScrollHandle::new(),
            following: true,
            search,
            matches: Vec::new(),
            current: 0,
            copied: None,
            _subscriptions: subscriptions,
            _poll: Self::poll(path, cx),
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

    /// Reads what the log gained, as it grows, off the UI thread.
    fn poll(path: PathBuf, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let taken = this.update(cx, |this, _| this.screen.take().map(|screen| (screen, this.read_to)));
                let Ok(Some((mut screen, from))) = taken else { break };
                let path = path.clone();
                let (screen, read_to, lines, more) = cx
                    .background_spawn(async move {
                        let (bytes, end) = ar_pty::log::bytes_from(&path, from, CHUNK).unwrap_or_default();
                        if bytes.is_empty() {
                            return (screen, from, None, false);
                        }
                        screen.feed(&bytes);
                        let lines = screen.all();
                        (screen, end, Some(lines), ar_pty::log::size(&path) > end)
                    })
                    .await;
                let kept = this.update(cx, |this, cx| {
                    this.screen = Some(screen);
                    this.read_to = read_to;
                    if let Some(lines) = lines {
                        this.lines = Arc::new(lines);
                        this.search_again(false, cx);
                        if this.following {
                            this.scroll.scroll_to_item(this.lines.len().saturating_sub(1), ScrollStrategy::Bottom);
                        }
                        cx.notify();
                    }
                });
                if kept.is_err() {
                    break;
                }
                if !more {
                    cx.background_executor().timer(POLL).await;
                }
            }
        })
    }

    /// Finds the search's text in the lines again; `jump` brings the match
    /// nearest the end into view, as the text changed.
    fn search_again(&mut self, jump: bool, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_lowercase();
        self.matches = if query.is_empty() {
            Vec::new()
        } else {
            let found = self.lines.iter().enumerate().filter(|(_, line)| line.text.to_lowercase().contains(&query));
            found.map(|(index, _)| index).collect()
        };
        if jump {
            self.current = self.matches.len().saturating_sub(1);
            self.show_current();
        }
        self.current = self.current.min(self.matches.len().saturating_sub(1));
        cx.notify();
    }

    /// Goes `by` matches on (or back), around.
    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let count = self.matches.len().cast_signed();
        self.current = (self.current.cast_signed() + by).rem_euclid(count).cast_unsigned();
        self.show_current();
        cx.notify();
    }

    fn show_current(&mut self) {
        if let Some(line) = self.matches.get(self.current) {
            self.following = false;
            self.scroll.scroll_to_item(*line, ScrollStrategy::Center);
        }
    }

    /// Back to the newest output, following it.
    fn follow(&mut self, cx: &mut Context<Self>) {
        self.following = true;
        self.scroll.scroll_to_item(self.lines.len().saturating_sub(1), ScrollStrategy::Bottom);
        cx.notify();
    }

    /// Copies the output, as plain text.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let text = self.lines.iter().map(|line| line.text.trim_end()).collect::<Vec<_>>().join("\n");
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
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.following = true;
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
        let count = if self.matches.is_empty() {
            String::new()
        } else {
            format!("{}/{}", self.current + 1, self.matches.len())
        };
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
                    .when(!self.following, |row| {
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
        let lines = self.lines.clone();
        let current = self.matches.get(self.current).copied();
        let matches: Arc<Vec<usize>> = Arc::new(self.matches.clone());
        let body = if lines.is_empty() {
            div()
                .p_3()
                .text_color(theme.muted_foreground)
                .child(if process.as_ref().is_some_and(|process| process.status.is_live()) {
                    "No output yet."
                } else {
                    "It wrote nothing."
                })
                .into_any_element()
        } else {
            uniform_list("process-log-lines", lines.len(), move |range, _, cx| {
                range
                    .map(|index| {
                        let theme = cx.theme();
                        let found = matches.binary_search(&index).is_ok();
                        let background = match (current == Some(index), found) {
                            (true, _) => Some(theme.warning.opacity(0.4)),
                            (false, true) => Some(theme.warning.opacity(0.16)),
                            (false, false) => None,
                        };
                        let line = &lines[index];
                        div()
                            .h(px(ROW_HEIGHT))
                            .px_3()
                            .whitespace_nowrap()
                            .when_some(background, gpui::Styled::bg)
                            .child(
                                SelectableText::new(("process-line", index), line.text.clone())
                                    .highlights(styles(line, cx)),
                            )
                            .into_any_element()
                    })
                    .collect()
            })
            .track_scroll(&self.scroll)
            .size_full()
            .into_any_element()
        };
        v_flex()
            .id("process-log")
            .size_full()
            .p_3()
            .gap_2()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(header)
            .child(
                div()
                    .id("process-log-output")
                    .flex_1()
                    .min_h_0()
                    .text(Text::Sm, cx)
                    .font_family(theme.mono_font_family.clone())
                    // Scrolled up, it stays put; scrolled back to the end, it follows again.
                    .on_scroll(cx.listener(|this, _, _, cx| {
                        let at_end = this.scroll.is_scrolled_to_end().unwrap_or(true);
                        if this.following != at_end {
                            this.following = at_end;
                            cx.notify();
                        }
                    }))
                    .child(body),
            )
    }
}

/// How `line`'s runs show, in the theme's colours.
fn styles(line: &Line, cx: &App) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    line.spans.iter().map(|span| (span.range.clone(), highlight(&span.style, cx))).collect()
}

fn highlight(style: &Style, cx: &App) -> HighlightStyle {
    let (mut fg, mut bg) = (style.fg.map(|color| color_of(color, cx)), style.bg.map(|color| color_of(color, cx)));
    if style.inverse {
        let theme = cx.theme();
        (fg, bg) = (Some(bg.unwrap_or(theme.background)), Some(fg.unwrap_or(theme.foreground)));
    }
    HighlightStyle {
        color: fg,
        background_color: bg,
        font_weight: style.bold.then_some(FontWeight::BOLD),
        font_style: style.italic.then_some(FontStyle::Italic),
        underline: style.underline.then(|| UnderlineStyle { thickness: px(1.), ..UnderlineStyle::default() }),
        fade_out: style.dim.then_some(0.4),
        ..HighlightStyle::default()
    }
}

/// A terminal colour: the first 16 from the theme, the rest as the palette
/// (or the program) says.
fn color_of(color: Color, cx: &App) -> Hsla {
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
