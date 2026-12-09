//! A PTY's output read into lines of styled text, as a terminal shows them:
//! ANSI colours and text attributes (SGR), a carriage return writing over
//! the line (progress bars), erasing the line, moving along it, tabs and
//! backspaces. What only a full screen has (moving up, clearing the screen,
//! titles and other OSC strings) is left out: a log keeps every line.

use std::collections::VecDeque;
use std::ops::Range;

/// A colour a program asked for: one of the 256 of the palette (the first 16
/// are the theme's), or an exact one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// How a run of text shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

impl Style {
    fn is_plain(&self) -> bool {
        *self == Self::default()
    }
}

/// A run of a line's text (a byte range of [`Line::text`]) and how it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub style: Style,
}

/// A line of output: its text, and the runs of it that aren't plain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub spans: Vec<Span>,
}

/// Where the parser is in an escape sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    Charset,
}

/// The longest a line grows before it's broken, so a program writing without
/// newlines doesn't make one line of everything.
const LONGEST: usize = 4096;

/// Output read so far: the lines it finished (the newest `cap` of them) and
/// the one being written.
#[derive(Debug, Clone)]
pub struct Screen {
    lines: VecDeque<Line>,
    cap: usize,
    /// How many lines were let go of at the front, past `cap`.
    dropped: usize,
    current: Vec<(char, Style)>,
    col: usize,
    style: Style,
    state: State,
    params: String,
    /// The start of a UTF-8 character the last bytes cut off.
    pending: Vec<u8>,
}

impl Screen {
    /// An empty screen keeping the last `cap` lines.
    pub fn new(cap: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            cap: cap.max(1),
            dropped: 0,
            current: Vec::new(),
            col: 0,
            style: Style::default(),
            state: State::Ground,
            params: String::new(),
            pending: Vec::new(),
        }
    }

    /// Reads `bytes` of output, which may end in the middle of a character or
    /// an escape sequence: the rest comes with the next.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(bytes);
        let mut rest = input.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    text.chars().for_each(|c| self.put(c));
                    break;
                }
                Err(err) => {
                    let (valid, after) = rest.split_at(err.valid_up_to());
                    // Valid by what `valid_up_to` says.
                    std::str::from_utf8(valid).unwrap_or_default().chars().for_each(|c| self.put(c));
                    let Some(bad) = err.error_len() else {
                        self.pending = after.to_vec();
                        break;
                    };
                    self.put(char::REPLACEMENT_CHARACTER);
                    rest = &after[bad..];
                }
            }
        }
    }

    /// The lines finished so far, the newest `cap` of them.
    pub fn lines(&self) -> &VecDeque<Line> {
        &self.lines
    }

    /// How many lines were let go of at the front.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// The line being written, if anything's on it.
    pub fn current(&self) -> Option<Line> {
        (!self.current.is_empty()).then(|| line_of(&self.current))
    }

    /// Every line kept, the one being written included.
    pub fn all(&self) -> Vec<Line> {
        self.lines.iter().cloned().chain(self.current()).collect()
    }

    /// Every line kept, as plain text.
    pub fn plain(&self) -> Vec<String> {
        self.lines.iter().map(|line| line.text.clone()).chain(self.current().map(|line| line.text)).collect()
    }

    fn put(&mut self, c: char) {
        match self.state {
            State::Ground => self.ground(c),
            State::Escape => {
                self.state = match c {
                    '[' => {
                        self.params.clear();
                        State::Csi
                    }
                    ']' => State::Osc,
                    '(' | ')' | '*' | '+' => State::Charset,
                    _ => State::Ground,
                };
            }
            State::Csi => {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    self.state = State::Ground;
                    self.csi(c);
                } else if self.params.len() < 64 {
                    self.params.push(c);
                }
            }
            State::Osc => match c {
                '\u{7}' => self.state = State::Ground,
                '\u{1b}' => self.state = State::OscEscape,
                _ => {}
            },
            State::OscEscape | State::Charset => self.state = State::Ground,
        }
    }

    fn ground(&mut self, c: char) {
        match c {
            '\u{1b}' => self.state = State::Escape,
            '\n' => self.finish(),
            '\r' => self.col = 0,
            '\u{8}' => self.col = self.col.saturating_sub(1),
            '\t' => self.col = (self.col / 8 + 1) * 8,
            c if c.is_control() => {}
            c => {
                if self.col >= LONGEST {
                    self.finish();
                }
                while self.current.len() < self.col {
                    self.current.push((' ', Style::default()));
                }
                if self.col < self.current.len() {
                    self.current[self.col] = (c, self.style);
                } else {
                    self.current.push((c, self.style));
                }
                self.col += 1;
            }
        }
    }

    /// Ends the line being written.
    fn finish(&mut self) {
        let line = line_of(&self.current);
        self.current.clear();
        self.col = 0;
        self.lines.push_back(line);
        while self.lines.len() > self.cap {
            self.lines.pop_front();
            self.dropped += 1;
        }
    }

    fn csi(&mut self, command: char) {
        let private = self.params.starts_with(['?', '>', '<', '=']);
        let numbers: Vec<u16> = self.params.split([';', ':']).map(|param| param.trim().parse().unwrap_or(0)).collect();
        let first = numbers.first().copied().unwrap_or(0);
        let count = usize::from(first.max(1));
        match command {
            'm' if !private => self.sgr(&numbers),
            'K' => match first {
                0 => self.current.truncate(self.col),
                1 => {
                    for cell in self.current.iter_mut().take(self.col + 1) {
                        *cell = (' ', Style::default());
                    }
                }
                _ => self.current.clear(),
            },
            'G' | '`' => self.col = count - 1,
            'C' => self.col += count,
            'D' => self.col = self.col.saturating_sub(count),
            _ => {}
        }
    }

    fn sgr(&mut self, numbers: &[u16]) {
        let mut codes = numbers.iter().copied();
        if numbers.is_empty() {
            self.style = Style::default();
        }
        while let Some(code) = codes.next() {
            match code {
                0 => self.style = Style::default(),
                1 => self.style.bold = true,
                2 => self.style.dim = true,
                3 => self.style.italic = true,
                4 => self.style.underline = true,
                7 => self.style.inverse = true,
                22 => (self.style.bold, self.style.dim) = (false, false),
                23 => self.style.italic = false,
                24 => self.style.underline = false,
                27 => self.style.inverse = false,
                30..=37 => self.style.fg = Some(Color::Indexed(index(code - 30))),
                38 => self.style.fg = extended(&mut codes),
                39 => self.style.fg = None,
                40..=47 => self.style.bg = Some(Color::Indexed(index(code - 40))),
                48 => self.style.bg = extended(&mut codes),
                49 => self.style.bg = None,
                90..=97 => self.style.fg = Some(Color::Indexed(index(code - 90 + 8))),
                100..=107 => self.style.bg = Some(Color::Indexed(index(code - 100 + 8))),
                _ => {}
            }
        }
    }
}

fn index(code: u16) -> u8 {
    u8::try_from(code).unwrap_or(u8::MAX)
}

/// A 256-colour (`5;n`) or exact (`2;r;g;b`) colour after a 38 or 48.
fn extended(codes: &mut impl Iterator<Item = u16>) -> Option<Color> {
    match codes.next()? {
        5 => Some(Color::Indexed(index(codes.next()?))),
        2 => Some(Color::Rgb(index(codes.next()?), index(codes.next()?), index(codes.next()?))),
        _ => None,
    }
}

/// `cells` as a line: its text, with the runs of the same style that aren't plain.
fn line_of(cells: &[(char, Style)]) -> Line {
    let mut line = Line::default();
    for (c, style) in cells {
        let start = line.text.len();
        line.text.push(*c);
        let end = line.text.len();
        if style.is_plain() {
            continue;
        }
        match line.spans.last_mut() {
            Some(last) if last.style == *style && last.range.end == start => last.range.end = end,
            _ => line.spans.push(Span { range: start..end, style: *style }),
        }
    }
    line
}

/// `bytes` of output as plain lines, without their styles.
pub fn plain(bytes: &[u8]) -> Vec<String> {
    let mut screen = Screen::new(usize::MAX);
    screen.feed(bytes);
    screen.plain()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_and_attributes_become_spans() {
        let mut screen = Screen::new(100);
        screen.feed(b"\x1b[1;32mready\x1b[0m in \x1b[38;5;208m12\x1b[39m ms\r\n");
        let line = &screen.lines()[0];
        assert_eq!(line.text, "ready in 12 ms");
        let green = Style { fg: Some(Color::Indexed(2)), bold: true, ..Style::default() };
        let orange = Style { fg: Some(Color::Indexed(208)), ..Style::default() };
        assert_eq!(line.spans, [Span { range: 0..5, style: green }, Span { range: 9..11, style: orange }]);
        screen.feed(b"\x1b[38;2;10;20;30mrgb\x1b[m plain\n");
        assert_eq!(screen.lines()[1].spans[0].style.fg, Some(Color::Rgb(10, 20, 30)));
        assert_eq!(screen.lines()[1].spans.len(), 1);
    }

    #[test]
    fn a_carriage_return_writes_over_the_line_and_erasing_clears_it() {
        let mut screen = Screen::new(100);
        screen.feed(b"Building 10%\rBuilding 100%\n");
        screen.feed(b"old text\r\x1b[2Knew\n");
        screen.feed(b"abcdef\x1b[3D\x1b[Kxy\n");
        screen.feed(b"a\tb\n");
        assert_eq!(screen.plain(), ["Building 100%", "new", "abcxy", "a       b"]);
    }

    #[test]
    fn sequences_and_characters_cut_between_reads_come_together() {
        let mut screen = Screen::new(100);
        let bytes = "\x1b]0;title\x07caf\u{e9} \x1b[31mred\x1b[0m\n".as_bytes();
        for chunk in bytes.chunks(3) {
            screen.feed(chunk);
        }
        assert_eq!(screen.plain(), ["café red"]);
        assert_eq!(screen.lines()[0].spans[0].range, 6..9);
    }

    #[test]
    fn keeps_the_newest_lines_and_the_one_being_written() {
        let mut screen = Screen::new(2);
        screen.feed(b"one\ntwo\nthree\nfour");
        assert_eq!(screen.plain(), ["two", "three", "four"]);
        assert_eq!(screen.dropped(), 1);
        assert_eq!(screen.current().unwrap().text, "four");
    }
}
