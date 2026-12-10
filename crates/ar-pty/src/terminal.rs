//! A terminal's screen: the output of a program in a pseudo-terminal parsed
//! as a terminal would (`alacritty_terminal`'s parser and grid: colours,
//! cursor movement, the alternate screen, a scrollback), with what a view
//! needs of it: its cells to draw, scrolling, selecting and copying, finding
//! text, and its recent lines as plain text.
//!
//! It only keeps the screen: what the program writes is fed to it, and what
//! it answers (a cursor position asked for, say) is handed back to be
//! written to the program.

use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, PoisonError};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Cell as GridCell, Flags};
use alacritty_terminal::term::search::{RegexIter, RegexSearch};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor};

/// The most matches a search marks.
const MOST_MATCHES: usize = 10_000;

/// A colour as the program asked for it, for the view to take from its theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paint {
    /// The terminal's text colour.
    Foreground,
    /// The terminal's background.
    Background,
    /// One of the 256 colours: the 16 named ones, the colour cube, the greys.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// How a cell's text is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Look {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub dim: bool,
}

/// Whether a cell is in a match of the search.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Found {
    #[default]
    No,
    Match,
    /// In the match the search is at.
    Current,
}

/// One cell of the screen, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    /// Its character and those combined with it; empty for the second half
    /// of a wide character, and for what's hidden.
    pub text: String,
    pub fg: Paint,
    pub bg: Paint,
    pub look: Look,
    /// It's a wide character, taking this cell and the next.
    pub wide: bool,
    pub selected: bool,
    pub found: Found,
}

/// How the cursor is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorLook {
    Block,
    Underline,
    Beam,
    HollowBlock,
}

/// Where the cursor is on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub row: usize,
    pub column: usize,
    pub look: CursorLook,
    /// It's on a wide character.
    pub wide: bool,
}

/// What's on the screen, as a view draws it: its rows of cells, top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub rows: Vec<Vec<Cell>>,
    /// Where the cursor is, unless it's hidden or scrolled out of sight.
    pub cursor: Option<Cursor>,
    /// How many lines up the scrollback it's scrolled (0 at the end).
    pub scrolled: usize,
    /// How many lines the scrollback holds.
    pub history: usize,
}

/// What feeding output to the terminal gave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fed {
    /// The terminal's answers to the program's questions, to write to it.
    pub reply: Vec<u8>,
    /// Text the program asked to copy to the clipboard.
    pub copy: Option<String>,
    /// Whether its title changed.
    pub titled: bool,
}

/// A size in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub columns: usize,
    pub rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// What the terminal tells, collected as it parses.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<Event>>>);

impl EventListener for Events {
    fn send_event(&self, event: Event) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(event);
    }
}

/// How a selection grows from where it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selecting {
    /// Character by character.
    Characters,
    /// Word by word (a double click).
    Words,
    /// Line by line (a triple click).
    Lines,
}

/// A terminal's screen and scrollback.
pub struct Terminal {
    term: Term<Events>,
    parser: Processor,
    events: Events,
    size: Size,
    title: Option<String>,
    /// The search's matches, in order, and which one it's at.
    matches: Vec<RangeInclusive<Point>>,
    current: usize,
}

impl std::fmt::Debug for Terminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Terminal").field("size", &self.size).field("title", &self.title).finish_non_exhaustive()
    }
}

impl Terminal {
    /// An empty terminal of `size`, keeping `scrollback` lines that scroll off it.
    pub fn new(size: Size, scrollback: usize) -> Self {
        let size = Size { columns: size.columns.max(2), rows: size.rows.max(1) };
        let events = Events::default();
        let config = Config { scrolling_history: scrollback, ..Config::default() };
        Self {
            term: Term::new(config, &size, events.clone()),
            parser: Processor::new(),
            events,
            size,
            title: None,
            matches: Vec::new(),
            current: 0,
        }
    }

    /// Parses what the program wrote.
    pub fn feed(&mut self, bytes: &[u8]) -> Fed {
        self.parser.advance(&mut self.term, bytes);
        let events = std::mem::take(&mut *self.events.0.lock().unwrap_or_else(PoisonError::into_inner));
        let mut fed = Fed::default();
        for event in events {
            match event {
                Event::PtyWrite(text) => fed.reply.extend_from_slice(text.as_bytes()),
                Event::Title(title) => {
                    fed.titled |= self.title.as_ref() != Some(&title);
                    self.title = Some(title);
                }
                Event::ResetTitle => fed.titled |= self.title.take().is_some(),
                Event::ClipboardStore(_, text) => fed.copy = Some(text),
                Event::TextAreaSizeRequest(answer) => {
                    let size = alacritty_terminal::event::WindowSize {
                        num_lines: u16::try_from(self.size.rows).unwrap_or(u16::MAX),
                        num_cols: u16::try_from(self.size.columns).unwrap_or(u16::MAX),
                        cell_width: 8,
                        cell_height: 16,
                    };
                    fed.reply.extend_from_slice(answer(size).as_bytes());
                }
                // Reading the clipboard or the palette isn't offered to programs.
                _ => {}
            }
        }
        fed
    }

    /// The title the program gave the terminal, if it did.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn size(&self) -> Size {
        self.size
    }

    /// Makes it `size`, rewrapping its lines; whether it changed.
    pub fn resize(&mut self, size: Size) -> bool {
        let size = Size { columns: size.columns.max(2), rows: size.rows.max(1) };
        if size == self.size {
            return false;
        }
        self.size = size;
        self.term.resize(size);
        self.matches.clear();
        true
    }

    /// Whether the program asked for application cursor keys.
    pub fn app_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    /// Whether the program wants pastes in brackets.
    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Whether the wheel should move the program's cursor rather than the
    /// scrollback: a full-screen program on the alternate screen, which has none.
    pub fn wheel_as_arrows(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
    }

    /// Scrolls the view `lines` up the scrollback (down with fewer than 0).
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    /// Back to the end of the output.
    pub fn scroll_to_end(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    /// How many lines up the scrollback the view is.
    pub fn scrolled(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// The point at `column` of `row` on the screen as it's scrolled.
    fn point(&self, column: usize, row: usize) -> Point {
        let row = i32::try_from(row.min(self.size.rows - 1)).unwrap_or(0);
        let offset = i32::try_from(self.scrolled()).unwrap_or(0);
        Point::new(Line(row - offset), Column(column.min(self.size.columns - 1)))
    }

    /// Starts a selection at `column` of `row`, on the right half of the
    /// cell when `right`.
    pub fn select(&mut self, column: usize, row: usize, right: bool, how: Selecting) {
        let kind = match how {
            Selecting::Characters => SelectionType::Simple,
            Selecting::Words => SelectionType::Semantic,
            Selecting::Lines => SelectionType::Lines,
        };
        let side = if right { Side::Right } else { Side::Left };
        self.term.selection = Some(Selection::new(kind, self.point(column, row), side));
    }

    /// Takes the selection to `column` of `row`.
    pub fn extend_selection(&mut self, column: usize, row: usize, right: bool) {
        let point = self.point(column, row);
        let side = if right { Side::Right } else { Side::Left };
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side);
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    /// Selects everything, the scrollback too.
    pub fn select_all(&mut self) {
        let start = Point::new(self.term.topmost_line(), Column(0));
        let end = Point::new(self.term.bottommost_line(), self.term.last_column());
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        self.term.selection = Some(selection);
    }

    /// The selected text, if anything's selected.
    pub fn selected_text(&self) -> Option<String> {
        let text = self.term.selection_to_string()?;
        let text = text.trim_end_matches('\n');
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// Finds `query` (as typed, not a pattern; case doesn't count unless it
    /// has capitals), marking its matches, and goes to the last; how many.
    pub fn find(&mut self, query: &str) -> usize {
        self.matches.clear();
        if query.is_empty() {
            return 0;
        }
        let Ok(mut regex) = RegexSearch::new(&escape(query)) else { return 0 };
        let start = Point::new(self.term.topmost_line(), Column(0));
        let end = Point::new(self.term.bottommost_line(), self.term.last_column());
        self.matches =
            RegexIter::new(start, end, Direction::Right, &self.term, &mut regex).take(MOST_MATCHES).collect();
        self.current = self.matches.len().saturating_sub(1);
        self.matches.len()
    }

    /// How many matches the search found, and which it's at.
    pub fn matches(&self) -> (usize, usize) {
        (self.matches.len(), self.current)
    }

    /// Goes `by` matches on (or back), around, bringing it into view.
    pub fn step_match(&mut self, by: isize) {
        if self.matches.is_empty() {
            return;
        }
        let count = self.matches.len().cast_signed();
        self.current = (self.current.cast_signed() + by).rem_euclid(count).cast_unsigned();
        self.show_match();
    }

    /// Brings the match the search is at into view.
    pub fn show_match(&mut self) {
        if let Some(found) = self.matches.get(self.current) {
            self.term.scroll_to_point(*found.start());
        }
    }

    /// What's on the screen, as scrolled; `focused` draws the cursor solid.
    pub fn screen(&self, focused: bool) -> Screen {
        let grid = self.term.grid();
        let colors = self.term.colors();
        let offset = grid.display_offset();
        let selection = self.term.selection.as_ref().and_then(|selection| selection.to_range(&self.term));
        let top = Line(-i32::try_from(offset).unwrap_or(0));
        let bottom = top + self.size.rows - 1;
        // The matches in sight, by where they start.
        let visible: Vec<(usize, &RangeInclusive<Point>)> = self
            .matches
            .iter()
            .enumerate()
            .filter(|(_, found)| found.end().line >= top && found.start().line <= bottom)
            .collect();
        let resolve = |color: Color| match color {
            Color::Spec(rgb) => Paint::Rgb(rgb.r, rgb.g, rgb.b),
            Color::Indexed(index) => match colors[usize::from(index)] {
                Some(rgb) => Paint::Rgb(rgb.r, rgb.g, rgb.b),
                None => Paint::Indexed(index),
            },
            Color::Named(named) => match colors[named as usize] {
                Some(rgb) => Paint::Rgb(rgb.r, rgb.g, rgb.b),
                None => named_paint(named),
            },
        };
        let mut rows = Vec::with_capacity(self.size.rows);
        for row in 0..self.size.rows {
            let line = top + row;
            let cells = &grid[line];
            let mut drawn = Vec::with_capacity(self.size.columns);
            for column in 0..self.size.columns {
                let point = Point::new(line, Column(column));
                let cell: &GridCell = &cells[Column(column)];
                let flags = cell.flags;
                let (mut fg, mut bg) = (resolve(cell.fg), resolve(cell.bg));
                if flags.contains(Flags::BOLD) && matches!(fg, Paint::Indexed(index) if index < 8) {
                    // Bold text in one of the eight colours shows in its bright one, as in xterm.
                    if let Paint::Indexed(index) = fg {
                        fg = Paint::Indexed(index + 8);
                    }
                }
                if flags.contains(Flags::INVERSE) {
                    (fg, bg) = (bg, fg);
                }
                let hidden =
                    flags.intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
                let mut text = String::new();
                if !hidden && cell.c != ' ' {
                    text.push(cell.c);
                    text.extend(cell.zerowidth().into_iter().flatten());
                }
                let found = match visible.iter().find(|(_, found)| found.contains(&point)) {
                    Some((index, _)) if *index == self.current => Found::Current,
                    Some(_) => Found::Match,
                    None => Found::No,
                };
                drawn.push(Cell {
                    text,
                    fg,
                    bg,
                    look: Look {
                        bold: flags.contains(Flags::BOLD),
                        italic: flags.contains(Flags::ITALIC),
                        underline: flags.intersects(Flags::ALL_UNDERLINES),
                        strike: flags.contains(Flags::STRIKEOUT),
                        dim: flags.contains(Flags::DIM),
                    },
                    wide: flags.contains(Flags::WIDE_CHAR),
                    selected: selection.as_ref().is_some_and(|range| range.contains(point)),
                    found,
                });
            }
            rows.push(drawn);
        }
        let cursor = self.cursor(focused, top, bottom);
        Screen { rows, cursor, scrolled: offset, history: grid.history_size() }
    }

    fn cursor(&self, focused: bool, top: Line, bottom: Line) -> Option<Cursor> {
        if !self.term.mode().contains(TermMode::SHOW_CURSOR) {
            return None;
        }
        let grid = self.term.grid();
        let mut point = grid.cursor.point;
        if grid[point].flags.contains(Flags::WIDE_CHAR_SPACER) {
            point.column -= 1;
        }
        if point.line < top || point.line > bottom {
            return None;
        }
        let look = match self.term.cursor_style().shape {
            CursorShape::Hidden => return None,
            _ if !focused => CursorLook::HollowBlock,
            CursorShape::Block => CursorLook::Block,
            CursorShape::Underline => CursorLook::Underline,
            CursorShape::Beam => CursorLook::Beam,
            CursorShape::HollowBlock => CursorLook::HollowBlock,
        };
        Some(Cursor {
            row: usize::try_from((point.line - top.0).0).unwrap_or(0),
            column: point.column.0,
            look,
            wide: grid[point].flags.contains(Flags::WIDE_CHAR),
        })
    }

    /// Its last `count` lines (scrollback first), as plain text: wrapped
    /// lines joined, trailing spaces and the empty lines at the end left out.
    pub fn lines(&self, count: usize) -> Vec<String> {
        let mut lines = self.all_lines();
        let skip = lines.len().saturating_sub(count);
        lines.split_off(skip)
    }

    /// The lines on the screen as scrolled, top to bottom, as plain text
    /// with trailing spaces left out.
    pub fn visible_lines(&self) -> Vec<String> {
        let grid = self.term.grid();
        let top = -i32::try_from(grid.display_offset()).unwrap_or(0);
        (0..self.size.rows)
            .map(|row| {
                let cells = &grid[Line(top) + row];
                let mut text = String::new();
                for column in 0..self.size.columns {
                    let cell = &cells[Column(column)];
                    if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                        text.push(cell.c);
                    }
                }
                text.truncate(text.trim_end().len());
                text
            })
            .collect()
    }

    /// Everything in it, scrollback first, as plain text.
    pub fn text(&self) -> String {
        self.all_lines().join("\n")
    }

    fn all_lines(&self) -> Vec<String> {
        let grid = self.term.grid();
        let mut lines: Vec<String> = Vec::new();
        let mut joining = false;
        let mut line = self.term.topmost_line();
        while line <= self.term.bottommost_line() {
            let row = &grid[line];
            let mut text = String::new();
            for column in 0..self.size.columns {
                let cell = &row[Column(column)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                text.push(cell.c);
                text.extend(cell.zerowidth().into_iter().flatten());
            }
            let wraps = row[self.term.last_column()].flags.contains(Flags::WRAPLINE);
            match lines.last_mut() {
                Some(last) if joining => last.push_str(&text),
                _ => lines.push(text),
            }
            if !wraps && let Some(last) = lines.last_mut() {
                last.truncate(last.trim_end().len());
            }
            joining = wraps;
            line += 1;
        }
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines
    }
}

/// A named colour as a [`Paint`]: the first sixteen by number, the dim ones
/// as their colour, the rest as the terminal's text or background.
fn named_paint(named: NamedColor) -> Paint {
    let index = named as usize;
    if let Ok(index @ 0..16) = u8::try_from(index) {
        return Paint::Indexed(index);
    }
    match named {
        NamedColor::Background => Paint::Background,
        NamedColor::DimBlack
        | NamedColor::DimRed
        | NamedColor::DimGreen
        | NamedColor::DimYellow
        | NamedColor::DimBlue
        | NamedColor::DimMagenta
        | NamedColor::DimCyan
        | NamedColor::DimWhite => Paint::Indexed(u8::try_from(index - NamedColor::DimBlack as usize).unwrap_or(7)),
        _ => Paint::Foreground,
    }
}

/// `text` as a pattern that matches it literally.
fn escape(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len());
    for ch in text.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(ch) {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal(output: &str) -> Terminal {
        let mut terminal = Terminal::new(Size { columns: 20, rows: 4 }, 100);
        terminal.feed(output.as_bytes());
        terminal
    }

    #[test]
    fn keeps_colours_and_styles() {
        let terminal = terminal("\x1b[31mred\x1b[0m \x1b[1;38;2;1;2;3mrgb\x1b[0m\r\n\x1b[7mrev\x1b[0m");
        let screen = terminal.screen(true);
        let first = &screen.rows[0];
        assert_eq!(first[0].text, "r");
        assert_eq!(first[0].fg, Paint::Indexed(1));
        assert_eq!(first[3].fg, Paint::Foreground);
        assert_eq!(first[4].fg, Paint::Rgb(1, 2, 3));
        assert!(first[4].look.bold);
        let second = &screen.rows[1];
        assert_eq!((second[0].fg, second[0].bg), (Paint::Background, Paint::Foreground));
        let cursor = screen.cursor.unwrap();
        assert_eq!((cursor.row, cursor.column, cursor.look), (1, 3, CursorLook::Block));
        assert_eq!(terminal.screen(false).cursor.unwrap().look, CursorLook::HollowBlock);
    }

    #[test]
    fn carriage_returns_and_erasing_overwrite() {
        let terminal = terminal("50%\r100%\r\nabc\x1b[2K\rdone");
        assert_eq!(terminal.lines(10), ["100%", "done"]);
    }

    #[test]
    fn scrolls_back_and_keeps_wrapped_lines_whole() {
        let mut terminal = terminal("");
        for number in 1..=10 {
            terminal.feed(format!("line {number}\r\n").as_bytes());
        }
        terminal.feed(b"a long line that wraps around the screen");
        assert_eq!(terminal.lines(2), ["line 10", "a long line that wraps around the screen"]);
        assert_eq!(terminal.screen(true).scrolled, 0);
        terminal.scroll(3);
        assert_eq!(terminal.visible_lines(), ["line 6", "line 7", "line 8", "line 9"]);
        let screen = terminal.screen(true);
        assert_eq!(screen.scrolled, 3);
        assert_eq!(screen.rows[0][5].text, "6");
        assert!(screen.cursor.is_none(), "the cursor is out of sight");
        terminal.scroll_to_end();
        assert_eq!(terminal.scrolled(), 0);
    }

    #[test]
    fn answers_questions_and_takes_titles() {
        let mut terminal = terminal("abc");
        let fed = terminal.feed(b"\x1b[6n\x1b]0;my title\x07");
        assert_eq!(fed.reply, b"\x1b[1;4R");
        assert!(fed.titled);
        assert_eq!(terminal.title(), Some("my title"));
    }

    #[test]
    fn selects_and_copies() {
        let mut terminal = terminal("hello world\r\nsecond line");
        terminal.select(6, 0, false, Selecting::Characters);
        terminal.extend_selection(5, 1, true);
        assert_eq!(terminal.selected_text().as_deref(), Some("world\nsecond"));
        assert!(terminal.screen(true).rows[0][6].selected);
        terminal.select(1, 1, false, Selecting::Words);
        assert_eq!(terminal.selected_text().as_deref(), Some("second"));
        terminal.select_all();
        assert_eq!(terminal.selected_text().as_deref(), Some("hello world\nsecond line"));
        terminal.clear_selection();
        assert_eq!(terminal.selected_text(), None);
    }

    #[test]
    fn finds_text_literally() {
        let mut terminal = terminal("a.b axb\r\nA.B");
        assert_eq!(terminal.find("a.b"), 2);
        assert_eq!(terminal.matches(), (2, 1));
        let screen = terminal.screen(true);
        assert_eq!(screen.rows[0][0].found, Found::Match);
        assert_eq!(screen.rows[0][4].found, Found::No);
        assert_eq!(screen.rows[1][0].found, Found::Current);
        terminal.step_match(1);
        assert_eq!(terminal.matches(), (2, 0));
        assert_eq!(terminal.find("A.B"), 1);
        assert_eq!(terminal.find(""), 0);
    }

    #[test]
    fn resizing_rewraps() {
        let mut terminal = terminal("0123456789abcdefghij");
        assert!(terminal.resize(Size { columns: 10, rows: 4 }));
        assert!(!terminal.resize(Size { columns: 10, rows: 4 }));
        let rows: Vec<String> =
            terminal.screen(true).rows.iter().map(|row| row.iter().map(|cell| cell.text.as_str()).collect()).collect();
        // The cursor's line stays where it was; what it pushed up is in the scrollback.
        assert_eq!(rows, ["abcdefghij", "", "", ""]);
        assert_eq!(terminal.lines(5), ["0123456789abcdefghij"]);
    }
}
