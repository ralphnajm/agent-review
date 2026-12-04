//! The lines of a diff, highlighted: each side of each hunk parsed as one
//! text, so a string or comment that spans lines colors right, while one in
//! one hunk can't run into the next.

use std::ops::Range;

use crate::Language;
use crate::highlight::{Span, Tag, cached, highlight};

/// A row of a diff, as far as highlighting goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row<'a> {
    /// A line of the version before only (removed).
    Old(&'a str),
    /// A line of the version now only (added).
    New(&'a str),
    /// A line of both (unchanged).
    Both(&'a str),
    /// The end of a hunk: a header, a fold or a note.
    Break,
}

/// The runs of each row, by offsets into the row's line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowHighlights {
    /// `starts[row]..starts[row + 1]` index `spans`.
    starts: Vec<u32>,
    spans: Vec<Span>,
}

impl RowHighlights {
    /// The runs of row `index`; none for a break or a row past the end.
    pub fn row(&self, index: usize) -> impl Iterator<Item = (Range<usize>, Tag)> + '_ {
        let (start, end) = match (self.starts.get(index), self.starts.get(index + 1)) {
            (Some(start), Some(end)) => (*start as usize, *end as usize),
            _ => (0, 0),
        };
        self.spans[start..end].iter().map(|span| (span.range(), span.tag))
    }

    /// How many rows it covers.
    pub fn len(&self) -> usize {
        self.starts.len().saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The highlights of `rows` in `language`, parsing what wasn't before.
/// Blocking: off the UI thread for long diffs.
pub fn highlight_rows(language: Language, rows: &[Row]) -> RowHighlights {
    build(rows, |text| Some(highlight(language, text))).unwrap_or_default()
}

/// The highlights of `rows` if every part of them was highlighted before.
pub fn cached_rows(language: Language, rows: &[Row]) -> Option<RowHighlights> {
    build(rows, |text| cached(language, text))
}

fn build(
    rows: &[Row],
    mut highlight: impl FnMut(&str) -> Option<std::sync::Arc<crate::Highlights>>,
) -> Option<RowHighlights> {
    let mut out = RowHighlights { starts: Vec::with_capacity(rows.len() + 1), spans: Vec::new() };
    out.starts.push(0);
    let mut start = 0;
    while start < rows.len() {
        // A hunk: the rows up to the next break.
        let end = rows[start..].iter().position(|row| *row == Row::Break).map_or(rows.len(), |at| start + at);
        let (mut old, mut new) = (String::new(), String::new());
        // Each row's side and line in it.
        let mut lines = Vec::with_capacity(end - start);
        let (mut old_line, mut new_line) = (0, 0);
        for row in &rows[start..end] {
            let mut add = |side: &mut String, line: &mut usize, text: &str, old_side: bool| {
                side.push_str(text);
                side.push('\n');
                lines.push(Some((old_side, *line)));
                *line += 1;
            };
            match *row {
                Row::Old(text) => add(&mut old, &mut old_line, text, true),
                Row::New(text) => add(&mut new, &mut new_line, text, false),
                Row::Both(text) => {
                    old.push_str(text);
                    old.push('\n');
                    old_line += 1;
                    add(&mut new, &mut new_line, text, false);
                }
                Row::Break => lines.push(None),
            }
        }
        let old = if old.is_empty() { None } else { Some(highlight(&old)?) };
        let new = if new.is_empty() { None } else { Some(highlight(&new)?) };
        for line in lines {
            let side =
                line.and_then(|(old_side, line)| Some((if old_side { old.as_ref() } else { new.as_ref() }?, line)));
            if let Some((highlights, line)) = side {
                out.spans.extend(highlights.line(line).map(|(range, tag)| Span {
                    start: u32::try_from(range.start).unwrap_or(u32::MAX),
                    end: u32::try_from(range.end).unwrap_or(u32::MAX),
                    tag,
                }));
            }
            out.starts.push(u32::try_from(out.spans.len()).unwrap_or(u32::MAX));
        }
        if end < rows.len() {
            // The break itself.
            out.starts.push(u32::try_from(out.spans.len()).unwrap_or(u32::MAX));
        }
        start = end + 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags<'a>(highlights: &RowHighlights, rows: &[Row<'a>], index: usize) -> Vec<(Tag, &'a str)> {
        let (Row::Old(text) | Row::New(text) | Row::Both(text)) = rows[index] else { return Vec::new() };
        highlights.row(index).map(|(range, tag)| (tag, &text[range])).collect()
    }

    #[test]
    fn each_side_of_a_hunk_parses_as_one_text() {
        let rust = Language::for_fence("rust").unwrap();
        let rows = [
            Row::Both("fn rows_demo() {"),
            Row::Old("    let s = \"old"),
            Row::Old("    still the string\";"),
            Row::New("    let n = 2;"),
            Row::Both("}"),
            Row::Break,
            Row::New("// a comment"),
        ];
        let highlights = highlight_rows(rust, &rows);
        assert_eq!(highlights.len(), rows.len());
        assert!(tags(&highlights, &rows, 0).contains(&(Tag::Keyword, "fn")));
        // A string the old side opens on one line goes on on the next.
        assert!(tags(&highlights, &rows, 2).iter().any(|(tag, text)| *tag == Tag::String && text.contains("still")));
        // The new side never saw it: its line is code.
        assert!(tags(&highlights, &rows, 3).contains(&(Tag::Number, "2")));
        assert!(tags(&highlights, &rows, 4).iter().all(|(tag, _)| *tag != Tag::String));
        assert_eq!(highlights.row(5).count(), 0);
        assert!(tags(&highlights, &rows, 6).iter().any(|(tag, _)| *tag == Tag::Comment));
    }

    #[test]
    fn cached_rows_only_answers_once_parsed() {
        let rust = Language::for_fence("rust").unwrap();
        let rows = [Row::New("let cached_rows_demo = 1;"), Row::Break, Row::Both("let other_hunk = 2;")];
        assert!(cached_rows(rust, &rows).is_none());
        let parsed = highlight_rows(rust, &rows);
        assert_eq!(cached_rows(rust, &rows), Some(parsed));
    }

    #[test]
    fn breaks_and_empty_diffs_have_no_runs() {
        let rust = Language::for_fence("rust").unwrap();
        assert!(highlight_rows(rust, &[]).is_empty());
        let rows = [Row::Break, Row::Break];
        let highlights = highlight_rows(rust, &rows);
        assert_eq!(highlights.len(), 2);
        assert_eq!(highlights.row(0).count() + highlights.row(1).count(), 0);
    }
}

#[cfg(test)]
mod measure {
    use std::time::Instant;

    use super::*;

    /// How long a 10,000-line file takes to highlight, and to look a screen
    /// of its rows up afterwards (what scrolling costs a frame). Run with
    /// `cargo test --release -p ar-syntax -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    #[allow(clippy::print_stdout)]
    fn a_large_file() {
        let source = include_str!("highlight.rs");
        let lines: Vec<&str> = source.lines().cycle().take(10_000).collect();
        let rows: Vec<Row> = lines.iter().map(|line| Row::Both(line)).collect();
        let rust = Language::for_path("a.rs").unwrap();
        let started = Instant::now();
        let highlights = highlight_rows(rust, &rows);
        let first = started.elapsed();
        let started = Instant::now();
        let again = cached_rows(rust, &rows).unwrap();
        let cached = started.elapsed();
        assert_eq!(highlights, again);
        let started = Instant::now();
        let mut runs = 0;
        for top in (0..rows.len() - 60).step_by(60) {
            for row in top..top + 60 {
                runs += highlights.row(row).count();
            }
        }
        let per_screen = started.elapsed() / u32::try_from(rows.len() / 60).unwrap();
        println!(
            "10k lines: highlighted in {first:?}, from the cache in {cached:?}, a screen's runs in {per_screen:?} ({runs} runs)"
        );
    }
}
