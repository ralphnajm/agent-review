//! One terminal on screen: a shell the user opened, or a process an agent
//! started, attached. Its screen (`ar_pty::terminal`) is drawn cell by cell
//! in the theme's colours and monospace font, as Zed's terminal draws one:
//! the backgrounds as rectangles, the text in runs of one style shaped to
//! the cell width, then the cursor. Keys go to the program as a terminal
//! sends them (`ar_pty::keys`), and the view's size becomes the terminal's.
//! The mouse selects (double click a word, triple click a line), the wheel
//! scrolls the scrollback; Ctrl+Shift+C copies and Ctrl+Shift+V pastes.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, Bounds, ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, FontStyle, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, PaintQuad,
    ParentElement as _, Pixels, Point, Render, ScrollEvent, ShapedLine, SharedString, StatefulInteractiveElement as _,
    StrikethroughStyle, Styled as _, Task, TextAlign, TextRun, UnderlineStyle, Window, canvas, div, fill, outline,
    point, px, size,
};
use gpui_component::ActiveTheme as _;

use ar_pty::keys;
use ar_pty::session::{Output, Session, ShellSpec};
use ar_pty::terminal::{Cell, CursorLook, Found, Paint, Selecting, Size, Terminal};
use ar_store::processes;

use crate::ui::sizes::Text;

/// How many lines a shell's scrollback keeps, and a process's.
const SHELL_SCROLLBACK: usize = 10_000;
const PROCESS_SCROLLBACK: usize = 20_000;
/// How much of the end of a process's log an attached view starts from.
const START_FROM: u64 = 2 * 1024 * 1024;
/// How much of a process's log it reads at once.
const CHUNK: u64 = 512 * 1024;
/// How often it looks for more of a process's output.
const POLL: Duration = Duration::from_millis(40);
/// How long it can go undrawn before it's taken to be hidden, and stops
/// looking until it's drawn again (a running process's log redraws each second).
const HIDDEN: Duration = Duration::from_secs(3);
/// The room around the cells.
const PADDING: Pixels = px(8.);
/// Lines are this much taller than the text.
const LINE_HEIGHT: f32 = 1.35;

/// Where a terminal's output comes from and its keys go.
enum Source {
    /// A shell of the user's own.
    Shell(Session),
    /// Process `id` (`ar_store::processes`), its log followed as it grows.
    Process { id: String },
}

/// A shell started, for its view.
pub struct Shell {
    session: Session,
    received: async_channel::Receiver<Output>,
    folder: PathBuf,
}

/// Where the grid was drawn and how big its cells are, for the mouse.
#[derive(Debug, Clone, Copy)]
struct Grid {
    origin: Point<Pixels>,
    cell: gpui::Size<Pixels>,
}

/// A terminal on screen.
pub struct TerminalView {
    terminal: Terminal,
    source: Source,
    folder: PathBuf,
    focus: FocusHandle,
    grid: Option<Grid>,
    /// The mouse is down, selecting.
    selecting: bool,
    /// What a wheel turned that didn't make a whole line yet.
    wheel: Pixels,
    /// When it was last drawn, and what wakes its log reading when it is.
    drawn: Option<Instant>,
    wake: async_channel::Sender<()>,
    _io: Task<()>,
}

/// What a terminal tells the view it stands in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalEvent {
    /// Its shell ended.
    Ended,
    /// Its program changed its title.
    Titled,
    /// What it shows changed: its output, scroll or selection.
    Changed,
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalView {
    /// Starts a shell in `folder`, for a view to show.
    pub fn start_shell(folder: PathBuf) -> anyhow::Result<Shell> {
        let spec = ShellSpec { program: None, folder: folder.clone(), columns: 80, rows: 24, env: Vec::new() };
        let (sender, received) = async_channel::unbounded();
        let session = Session::start(&spec, move |output| {
            let _ = sender.send_blocking(output);
        })?;
        tracing::info!(pid = session.pid(), folder = %folder.display(), "Opened a terminal");
        Ok(Shell { session, received, folder })
    }

    /// A view of the shell `started`.
    pub fn shell(started: Shell, cx: &mut Context<Self>) -> Self {
        let Shell { session, received, folder } = started;
        let io = cx.spawn(async move |this, cx| {
            while let Ok(first) = received.recv().await {
                let mut batch = vec![first];
                while batch.len() < 256
                    && let Ok(more) = received.try_recv()
                {
                    batch.push(more);
                }
                if this.update(cx, |this, cx| this.take(batch, cx)).is_err() {
                    break;
                }
            }
        });
        let terminal = Terminal::new(Size { columns: 80, rows: 24 }, SHELL_SCROLLBACK);
        Self::with(terminal, Source::Shell(session), folder, io, async_channel::bounded(1).0, cx)
    }

    /// Process `id`, attached: its log so far, then what it writes as it
    /// writes it; what's typed goes to it while it runs.
    pub fn process(id: String, folder: PathBuf, cx: &mut Context<Self>) -> Self {
        let path = processes::log_file(&id);
        let (wake, woken) = async_channel::bounded(1);
        let log_id = id.clone();
        let io = cx.spawn(async move |this, cx| {
            // Read at the view's size, once it's laid out, so the lines don't rewrap.
            while this.read_with(cx, |this, _| this.grid.is_none()).unwrap_or(false) {
                if woken.recv().await.is_err() {
                    return;
                }
            }
            let mut from = ar_pty::log::size(&path).saturating_sub(START_FROM);
            // Its answers to what the log asked before the view attached went long ago.
            let mut caught_up = false;
            loop {
                // Sampled before reading, so what it wrote last is read.
                let ended = ar_pty::run::running(&log_id).is_none();
                let reading = path.clone();
                let (bytes, end) = cx
                    .background_spawn(async move { ar_pty::log::bytes_from(&reading, from, CHUNK).unwrap_or_default() })
                    .await;
                let more = end < ar_pty::log::size(&path);
                if !bytes.is_empty() {
                    let live = caught_up;
                    let fed = this.update(cx, |this, cx| this.feed(&bytes, live, cx));
                    if fed.is_err() {
                        break;
                    }
                }
                from = end;
                caught_up |= !more;
                if !more {
                    let hidden = this.read_with(cx, |this, _| this.drawn.is_none_or(|at| at.elapsed() > HIDDEN));
                    match hidden {
                        Err(_) => break,
                        // Nothing more to come, or nobody looking: until it's drawn again.
                        Ok(hidden) if hidden || ended => {
                            if woken.recv().await.is_err() {
                                break;
                            }
                        }
                        Ok(_) => cx.background_executor().timer(POLL).await,
                    }
                }
                if this.upgrade().is_none() {
                    break;
                }
            }
        });
        let source = Source::Process { id };
        let terminal = Terminal::new(Size { columns: 200, rows: 50 }, PROCESS_SCROLLBACK);
        Self::with(terminal, source, folder, io, wake, cx)
    }

    fn with(
        terminal: Terminal,
        source: Source,
        folder: PathBuf,
        io: Task<()>,
        wake: async_channel::Sender<()>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            terminal,
            source,
            folder,
            focus: cx.focus_handle(),
            grid: None,
            drawn: None,
            wake,
            selecting: false,
            wheel: Pixels::ZERO,
            _io: io,
        }
    }

    /// The folder it opened in.
    pub fn folder(&self) -> &std::path::Path {
        &self.folder
    }

    /// What to call it: the title its program gave it, or its shell's name.
    pub fn title(&self) -> String {
        if let Some(title) = self.terminal.title().map(str::trim).filter(|title| !title.is_empty()) {
            return title.to_owned();
        }
        match &self.source {
            Source::Shell(session) => session.program().to_owned(),
            Source::Process { id } => id.clone(),
        }
    }

    /// All of its output, as plain text.
    pub fn text(&self) -> String {
        self.terminal.text()
    }

    /// Finds `query` in it (the scrollback too), marking the matches; how many.
    pub fn find(&mut self, query: &str, cx: &mut Context<Self>) -> usize {
        let found = self.terminal.find(query);
        if found > 0 {
            self.terminal.show_match();
        }
        cx.notify();
        found
    }

    /// How many matches the search has, and which it's at.
    pub fn matches(&self) -> (usize, usize) {
        self.terminal.matches()
    }

    /// Goes `by` matches on or back.
    pub fn step_match(&mut self, by: isize, cx: &mut Context<Self>) {
        self.terminal.step_match(by);
        cx.emit(TerminalEvent::Changed);
        cx.notify();
    }

    /// Whether it's scrolled up from the newest output.
    pub fn is_scrolled_up(&self) -> bool {
        self.terminal.scrolled() > 0
    }

    /// Back to the newest output.
    pub fn scroll_to_end(&mut self, cx: &mut Context<Self>) {
        self.terminal.scroll_to_end();
        cx.emit(TerminalEvent::Changed);
        cx.notify();
    }

    /// What the shell did, in a batch.
    fn take(&mut self, batch: Vec<Output>, cx: &mut Context<Self>) {
        for output in batch {
            match output {
                Output::Bytes(bytes) => self.feed(&bytes, true, cx),
                Output::Exited(code) => {
                    tracing::info!(code, "A terminal's shell ended");
                    cx.emit(TerminalEvent::Ended);
                }
            }
        }
    }

    /// Parses what the program wrote; `live` answers what it asks.
    fn feed(&mut self, bytes: &[u8], live: bool, cx: &mut Context<Self>) {
        let fed = self.terminal.feed(bytes);
        if live && !fed.reply.is_empty() {
            self.write(fed.reply);
        }
        if let Some(text) = fed.copy {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        if fed.titled {
            cx.emit(TerminalEvent::Titled);
        }
        cx.emit(TerminalEvent::Changed);
        cx.notify();
    }

    /// Sends `bytes` to the program, as typed.
    fn write(&self, bytes: Vec<u8>) {
        match &self.source {
            Source::Shell(session) => session.write(bytes),
            Source::Process { id } => {
                ar_pty::run::write(id, bytes);
            }
        }
    }

    /// The terminal takes the view's size: `bounds`, in cells of `cell`.
    fn fit(&mut self, bounds: Bounds<Pixels>, cell: gpui::Size<Pixels>) {
        if cell.width <= Pixels::ZERO || cell.height <= Pixels::ZERO {
            return;
        }
        let inner = bounds.size - size(PADDING * 2., PADDING * 2.);
        let count = |length: Pixels, of: Pixels| (f32::from(length) / f32::from(of)).floor().max(1.);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let wanted =
            Size { columns: count(inner.width, cell.width) as usize, rows: count(inner.height, cell.height) as usize };
        if !self.terminal.resize(wanted) {
            return;
        }
        let size = self.terminal.size();
        let (columns, rows) =
            (u16::try_from(size.columns).unwrap_or(u16::MAX), u16::try_from(size.rows).unwrap_or(u16::MAX));
        match &self.source {
            Source::Shell(session) => session.resize(columns, rows),
            Source::Process { id } => ar_pty::run::resize(id, columns, rows),
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let held = keystroke.modifiers;
        let key = keystroke.key.as_str();
        // Copying and pasting: Ctrl+Shift+C and V (⌘C and ⌘V on macOS), Shift+Insert.
        let clipboard_keys = if cfg!(target_os = "macos") {
            held.platform && !held.control && !held.alt
        } else {
            held.control && held.shift && !held.alt && !held.platform
        };
        if (clipboard_keys && key == "c") || (held.control && !held.shift && key == "insert") {
            if let Some(text) = self.terminal.selected_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            cx.stop_propagation();
            return;
        }
        if (clipboard_keys && key == "v") || (held.shift && !held.control && key == "insert") {
            self.paste(cx);
            cx.stop_propagation();
            return;
        }
        if clipboard_keys && key == "a" {
            self.terminal.select_all();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        // Shift+Page Up and Down page through the scrollback.
        if held.shift && !held.control && matches!(key, "pageup" | "pagedown") {
            let page = i32::try_from(self.terminal.size().rows.saturating_sub(1).max(1)).unwrap_or(1);
            self.terminal.scroll(if key == "pageup" { page } else { -page });
            cx.stop_propagation();
            cx.emit(TerminalEvent::Changed);
            cx.notify();
            return;
        }
        let modifiers =
            keys::Modifiers { control: held.control, alt: held.alt, shift: held.shift, platform: held.platform };
        let Some(bytes) = keys::bytes(key, keystroke.key_char.as_deref(), modifiers, self.terminal.app_cursor()) else {
            return;
        };
        cx.stop_propagation();
        window.prevent_default();
        self.terminal.clear_selection();
        self.terminal.scroll_to_end();
        self.write(bytes);
        cx.notify();
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else { return };
        self.terminal.scroll_to_end();
        self.write(keys::paste(&text, self.terminal.bracketed_paste()));
        cx.notify();
    }

    /// The cell at `position`, and whether it's on its right half.
    fn cell_at(&self, position: Point<Pixels>) -> Option<(usize, usize, bool)> {
        let grid = self.grid?;
        let x = f32::from(position.x - grid.origin.x) / f32::from(grid.cell.width);
        let y = f32::from(position.y - grid.origin.y) / f32::from(grid.cell.height);
        let size = self.terminal.size();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
        let (column, row) =
            ((x.max(0.).floor() as usize).min(size.columns - 1), (y.max(0.).floor() as usize).min(size.rows - 1));
        Some((column, row, x.fract() > 0.5))
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let Some((column, row, right)) = self.cell_at(event.position) else { return };
        if event.modifiers.shift && self.terminal.selected_text().is_some() {
            self.terminal.extend_selection(column, row, right);
        } else {
            let how = match event.click_count {
                2 => Selecting::Words,
                3.. => Selecting::Lines,
                _ => Selecting::Characters,
            };
            self.terminal.select(column, row, right, how);
        }
        self.selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if let Some((column, row, right)) = self.cell_at(event.position) {
            // Past the top or bottom, it scrolls on.
            if let Some(grid) = self.grid {
                if event.position.y < grid.origin.y {
                    self.terminal.scroll(1);
                } else if event.position.y > grid.origin.y + grid.cell.height * cells(self.terminal.size().rows) {
                    self.terminal.scroll(-1);
                }
            }
            self.terminal.extend_selection(column, row, right);
            cx.notify();
        }
    }

    fn mouse_up(&mut self, _: &gpui::MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.selecting = false;
        // A click without a drag selects nothing.
        if self.terminal.selected_text().is_none() {
            self.terminal.clear_selection();
        } else if let Some(text) = self.terminal.selected_text() {
            cx.write_to_primary(ClipboardItem::new_string(text));
        }
        cx.notify();
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(grid) = self.grid else { return };
        self.wheel += event.delta.pixel_delta(grid.cell.height).y;
        #[allow(clippy::cast_possible_truncation)]
        let lines = (f32::from(self.wheel) / f32::from(grid.cell.height)).trunc() as i32;
        if lines == 0 {
            return;
        }
        self.wheel -= grid.cell.height * f32::from(i16::try_from(lines).unwrap_or(i16::MAX));
        cx.stop_propagation();
        if self.terminal.wheel_as_arrows() {
            let arrow = if lines > 0 { "up" } else { "down" };
            let app_cursor = self.terminal.app_cursor();
            let bytes = keys::bytes(arrow, None, keys::Modifiers::default(), app_cursor).unwrap_or_default();
            self.write(bytes.repeat(lines.unsigned_abs() as usize));
        } else {
            self.terminal.scroll(lines);
            cx.emit(TerminalEvent::Changed);
        }
        cx.notify();
    }

    /// Lays out what's on the screen in `bounds`, fitting the terminal to it first.
    fn layout(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> Frame {
        let theme = cx.theme().clone();
        let font_size = Text::Sm.px(cx);
        let font = gpui::font(theme.mono_font_family.clone());
        let font_id = window.text_system().resolve_font(&font);
        let width = window.text_system().advance(font_id, font_size, 'm').map_or(font_size * 0.6, |size| size.width);
        let cell = size(width, px((f32::from(font_size) * LINE_HEIGHT).round()));
        self.fit(bounds, cell);
        let origin = bounds.origin + point(PADDING, PADDING);
        self.grid = Some(Grid { origin, cell });
        self.drawn = Some(Instant::now());
        let _ = self.wake.try_send(());
        let focused = self.focus.is_focused(window);
        let screen = self.terminal.screen(focused);
        let color = |paint: Paint| paint_color(paint, cx);
        let mut frame = Frame { line_height: cell.height, ..Frame::default() };
        for (index, row) in screen.rows.iter().enumerate() {
            let y = origin.y + cell.height * cells(index);
            let at = |column: usize| point(origin.x + cell.width * cells(column), y);
            // The backgrounds, a rectangle for each run of one colour.
            let mut column = 0;
            while column < row.len() {
                let start = column;
                let background = background_of(&row[column], cx);
                while column < row.len() && background_of(&row[column], cx) == background {
                    column += 1;
                }
                if let Some(background) = background {
                    let bounds = Bounds::new(at(start), size(cell.width * cells(column - start), cell.height));
                    frame.backgrounds.push(fill(bounds, background));
                }
            }
            // The text, in runs of one look; a wide character on its own.
            let mut line = Line::default();
            let mut skip_to = 0;
            for (column, cell_at) in row.iter().enumerate() {
                if column < skip_to {
                    continue;
                }
                if cell_at.wide {
                    line.shape(at(line.start), Some(cell.width), font_size, window, &mut frame);
                    let mut wide = Line { start: column, ..Line::default() };
                    wide.push(&cell_at.text, text_run(cell_at, &font, color(cell_at.fg)));
                    wide.shape(at(column), None, font_size, window, &mut frame);
                    skip_to = column + 2;
                    line = Line { start: skip_to, ..Line::default() };
                    continue;
                }
                let text = if cell_at.text.is_empty() { " " } else { cell_at.text.as_str() };
                line.push(text, text_run(cell_at, &font, color(cell_at.fg)));
            }
            line.shape(at(line.start), Some(cell.width), font_size, window, &mut frame);
        }
        if let Some(cursor) = screen.cursor {
            let width = if cursor.wide { cell.width * 2. } else { cell.width };
            let at = point(origin.x + cell.width * cells(cursor.column), origin.y + cell.height * cells(cursor.row));
            let caret = theme.foreground;
            frame.cursor = Some(match cursor.look {
                CursorLook::Block => {
                    let under = &screen.rows[cursor.row][cursor.column];
                    if !under.text.is_empty() {
                        let mut glyph = Line::default();
                        glyph.push(&under.text, text_run(under, &font, theme.background));
                        let shaped = window.text_system().shape_line(
                            SharedString::from(glyph.text),
                            font_size,
                            &glyph.runs,
                            None,
                        );
                        frame.cursor_glyph = Some((at, shaped));
                    }
                    fill(Bounds::new(at, size(width, cell.height)), caret)
                }
                CursorLook::Beam => fill(Bounds::new(at, size(px(2.), cell.height)), caret),
                CursorLook::Underline => {
                    fill(Bounds::new(at + point(Pixels::ZERO, cell.height - px(2.)), size(width, px(2.))), caret)
                }
                CursorLook::HollowBlock => {
                    outline(Bounds::new(at, size(width, cell.height)), caret, gpui::BorderStyle::default())
                }
            });
        }
        frame
    }
}

/// `count` cells, as a factor of a cell's size.
#[allow(clippy::cast_precision_loss)]
fn cells(count: usize) -> f32 {
    count as f32
}

/// What's laid out to paint.
#[derive(Default)]
struct Frame {
    backgrounds: Vec<PaintQuad>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    cursor: Option<PaintQuad>,
    cursor_glyph: Option<(Point<Pixels>, ShapedLine)>,
    line_height: Pixels,
}

impl Frame {
    fn paint(self, window: &mut Window, cx: &mut App) {
        for background in self.backgrounds {
            window.paint_quad(background);
        }
        let solid = self.cursor_glyph.is_some();
        if solid && let Some(cursor) = self.cursor.clone() {
            window.paint_quad(cursor);
        }
        for (origin, line) in &self.lines {
            let _ = line.paint(*origin, self.line_height, TextAlign::Left, None, window, cx);
        }
        if let Some((origin, glyph)) = &self.cursor_glyph {
            let _ = glyph.paint(*origin, self.line_height, TextAlign::Left, None, window, cx);
        }
        if !solid && let Some(cursor) = self.cursor {
            window.paint_quad(cursor);
        }
    }
}

/// A run of cells' text being gathered, with its styles.
#[derive(Default)]
struct Line {
    start: usize,
    text: String,
    runs: Vec<TextRun>,
}

impl Line {
    fn push(&mut self, text: &str, run: TextRun) {
        self.text.push_str(text);
        match self.runs.last_mut() {
            Some(last) if same_look(last, &run) => last.len += text.len(),
            _ => self.runs.push(TextRun { len: text.len(), ..run }),
        }
    }

    /// Shapes it at `origin` (each glyph `cell` wide) into `frame`, unless
    /// it's all blank.
    fn shape(
        &mut self,
        origin: Point<Pixels>,
        cell: Option<Pixels>,
        font_size: Pixels,
        window: &Window,
        frame: &mut Frame,
    ) {
        let line = std::mem::take(self);
        // Trailing blanks draw nothing (and carry no underline worth a shape).
        let kept = line.text.trim_end_matches(' ').len();
        if kept == 0 {
            return;
        }
        let mut runs = Vec::with_capacity(line.runs.len());
        let mut left = kept;
        for run in line.runs {
            if left == 0 {
                break;
            }
            let len = run.len.min(left);
            left -= len;
            runs.push(TextRun { len, ..run });
        }
        let text = SharedString::from(line.text[..kept].to_owned());
        frame.lines.push((origin, window.text_system().shape_line(text, font_size, &runs, cell)));
    }
}

fn same_look(a: &TextRun, b: &TextRun) -> bool {
    a.font == b.font && a.color == b.color && a.underline == b.underline && a.strikethrough == b.strikethrough
}

/// How `cell`'s text is drawn, in `color`.
fn text_run(cell: &Cell, font: &gpui::Font, color: Hsla) -> TextRun {
    let color = if cell.look.dim { color.opacity(0.6) } else { color };
    let mut font = font.clone();
    if cell.look.bold {
        font.weight = FontWeight::BOLD;
    }
    if cell.look.italic {
        font.style = FontStyle::Italic;
    }
    TextRun {
        len: 0,
        font,
        color,
        background_color: None,
        underline: cell.look.underline.then_some(UnderlineStyle { thickness: px(1.), color: Some(color), wavy: false }),
        strikethrough: cell.look.strike.then_some(StrikethroughStyle { thickness: px(1.), color: Some(color) }),
    }
}

/// What's behind `cell`: the selection, a match of the search, or its own
/// colour; nothing where it's the terminal's background.
fn background_of(cell: &Cell, cx: &App) -> Option<Hsla> {
    let theme = cx.theme();
    if cell.selected {
        return Some(theme.selection);
    }
    match cell.found {
        Found::Current => return Some(theme.warning.opacity(0.45)),
        Found::Match => return Some(theme.warning.opacity(0.2)),
        Found::No => {}
    }
    (cell.bg != Paint::Background).then(|| paint_color(cell.bg, cx))
}

/// A terminal colour in the theme's.
fn paint_color(paint: Paint, cx: &App) -> Hsla {
    let theme = cx.theme();
    match paint {
        Paint::Foreground => theme.foreground,
        Paint::Background => theme.background,
        Paint::Indexed(index) => crate::ui::processes::color_of(ar_pty::screen::Color::Indexed(index), cx),
        Paint::Rgb(r, g, b) => crate::ui::processes::color_of(ar_pty::screen::Color::Rgb(r, g, b), cx),
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let view = cx.entity();
        // Its lines for screen readers (and the UI checks), each where it shows.
        let line_height = self.grid.map_or(px(19.), |grid| grid.cell.height);
        let lines = self.terminal.visible_lines().into_iter().enumerate().filter(|(_, line)| !line.trim().is_empty());
        let labels = lines.map(|(row, line)| {
            div()
                .id(("terminal-line", row))
                .absolute()
                .left(PADDING)
                .right(PADDING)
                .top(PADDING + line_height * cells(row))
                .h(line_height)
                .role(gpui::Role::Label)
                .aria_value(SharedString::from(line))
        });
        div()
            .id("terminal")
            .key_context("Terminal")
            .track_focus(&self.focus)
            .role(gpui::Role::Terminal)
            .aria_label("Terminal")
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(theme.background)
            .cursor_text()
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_scroll(cx.listener(Self::scroll_wheel))
            .child(
                canvas(
                    move |bounds, window, cx| view.update(cx, |this, cx| this.layout(bounds, window, cx)),
                    |_, frame, window, cx| frame.paint(window, cx),
                )
                .size_full(),
            )
            .children(labels)
    }
}
