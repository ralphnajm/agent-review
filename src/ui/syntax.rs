//! Syntax highlighting, one way everywhere: every view that shows code
//! highlights it with `ar_syntax` and colors it from the theme's
//! `highlight.syntax`. The file viewer and the chat's diffs and tool output
//! go through [`rows`]; the review screen's diff viewer through
//! [`diff_highlighter`]; markdown code blocks (chat, plans, tasks) through
//! the text views' code block highlighter, installed by [`init`].

use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;

use ar_syntax::rows::{Row, RowHighlights, cached_rows, highlight_rows};
use ar_syntax::{Language, Tag};
use gpui::{App, EntityId, HighlightStyle, SharedString};
use gpui_base::TextViewDefaults;
use gpui_component::highlighter::HighlightTheme;
use gpui_component::{ActiveTheme as _, Theme};

/// Diffs and outputs up to this size (in bytes) are highlighted at once when
/// they paint; larger ones off the UI thread, showing plain meanwhile.
const HIGHLIGHT_NOW_BYTES: usize = 32 << 10;

/// Installs the code block highlighter, again whenever the theme changes.
pub fn init(cx: &mut App) {
    // Loading the syntaxes takes a moment; not on the UI thread.
    cx.background_executor().spawn(async { ar_syntax::preload() }).detach();
    install_code_blocks(cx);
    cx.observe_global::<Theme>(install_code_blocks).detach();
}

/// Markdown code blocks are highlighted by the language their fence names.
/// A block streaming in carries on from what was parsed of it before.
fn install_code_blocks(cx: &mut App) {
    let theme = cx.theme().highlight_theme.clone();
    TextViewDefaults::global(cx)
        .with_code_block_highlighter(move |block| {
            let Some(language) = block.lang().and_then(|lang| Language::for_fence(&lang)) else {
                return Vec::new();
            };
            let code = block.code();
            let highlights = ar_syntax::highlight_growing(language, &code);
            highlights.spans().iter().filter_map(|span| Some((span.range(), style(span.tag, &theme)?))).collect()
        })
        .install(cx);
}

/// The theme's style for `tag`.
pub fn style(tag: Tag, theme: &HighlightTheme) -> Option<HighlightStyle> {
    theme.style.syntax.style(tag.name())
}

/// The highlighter for gpui-component's diff viewer, in the theme's colors
/// now: it's given the language a file was set to with
/// [`diff_language`] and a hunk side's text.
pub fn diff_highlighter(
    cx: &App,
) -> impl Fn(&str, &str) -> Vec<(Range<usize>, HighlightStyle)> + Send + Sync + 'static {
    let theme = cx.theme().highlight_theme.clone();
    move |language, text| {
        let Some(language) = Language::named(language) else { return Vec::new() };
        let highlights = ar_syntax::highlight(language, text);
        highlights.spans().iter().filter_map(|span| Some((span.range(), style(span.tag, &theme)?))).collect()
    }
}

/// The language to set on a diff viewer's file at `path` whose first line is
/// `first_line`: `text` for none, so the viewer leaves it plain.
pub fn diff_language(path: &str, first_line: &str) -> SharedString {
    Language::detect(path, first_line).map_or(SharedString::new_static("text"), |language| language.name().into())
}

/// The highlights of `rows` in `language`: at once when they were parsed
/// before or are small; else parsed off the UI thread, notifying `entity` when
/// they're ready, and `None` (plain) meanwhile.
pub fn rows(language: Language, rows: &[Row], entity: EntityId, cx: &App) -> Option<RowHighlights> {
    if let Some(found) = cached_rows(language, rows) {
        return Some(found);
    }
    let bytes: usize = rows
        .iter()
        .map(|row| match row {
            Row::Old(text) | Row::New(text) | Row::Both(text) => text.len() + 1,
            Row::Break => 0,
        })
        .sum();
    if bytes <= HIGHLIGHT_NOW_BYTES {
        return Some(highlight_rows(language, rows));
    }
    thread_local! {
        /// What's being highlighted, so a frame painted meanwhile doesn't start it again.
        static PENDING: RefCell<HashSet<(EntityId, u64)>> = RefCell::default();
    }
    let owned: Vec<OwnedRow> = rows.iter().map(OwnedRow::from).collect();
    let key = (entity, {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::hash::DefaultHasher::new();
        language.hash(&mut hasher);
        owned.hash(&mut hasher);
        hasher.finish()
    });
    if !PENDING.with(|pending| pending.borrow_mut().insert(key)) {
        return None;
    }
    let work = cx.background_executor().spawn(async move {
        let rows: Vec<Row> = owned.iter().map(OwnedRow::as_row).collect();
        highlight_rows(language, &rows);
    });
    cx.spawn(async move |cx| {
        work.await;
        PENDING.with(|pending| pending.borrow_mut().remove(&key));
        cx.update(|cx| cx.notify(entity));
    })
    .detach();
    None
}

/// The styles of `text` in `language`, such as a tool's output: as [`rows`]
/// does, plain meanwhile. With `numbered`, each line's leading line number
/// (`  12\t…` or `12→…`, as file reads print them) is left out of the code.
pub fn text(
    language: Language,
    text: &str,
    numbered: bool,
    entity: EntityId,
    cx: &App,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut starts = Vec::new();
    let mut lines = Vec::new();
    let mut at = 0;
    for line in text.split('\n') {
        let skip = if numbered { number_prefix(line) } else { 0 };
        lines.push(Row::New(&line[skip..]));
        starts.push(at + skip);
        at += line.len() + 1;
    }
    let Some(highlights) = rows(language, &lines, entity, cx) else { return Vec::new() };
    let theme = &cx.theme().highlight_theme;
    starts
        .iter()
        .enumerate()
        .flat_map(|(index, start)| {
            highlights
                .row(index)
                .filter_map(|(range, tag)| Some((range.start + start..range.end + start, style(tag, theme)?)))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The length of a line's leading number and the tab or arrow after it.
fn number_prefix(line: &str) -> usize {
    let digits = line.trim_start_matches(' ');
    let spaces = line.len() - digits.len();
    let count = digits.bytes().take_while(u8::is_ascii_digit).count();
    if count == 0 {
        return 0;
    }
    let rest = &digits[count..];
    rest.chars().next().filter(|c| *c == '\t' || *c == '→').map_or(0, |c| spaces + count + c.len_utf8())
}

#[derive(Hash)]
enum OwnedRow {
    Old(String),
    New(String),
    Both(String),
    Break,
}

impl OwnedRow {
    fn from(row: &Row) -> Self {
        match *row {
            Row::Old(text) => Self::Old(text.to_owned()),
            Row::New(text) => Self::New(text.to_owned()),
            Row::Both(text) => Self::Both(text.to_owned()),
            Row::Break => Self::Break,
        }
    }

    fn as_row(&self) -> Row<'_> {
        match self {
            Self::Old(text) => Row::Old(text),
            Self::New(text) => Row::New(text),
            Self::Both(text) => Row::Both(text),
            Self::Break => Row::Break,
        }
    }
}

/// A line as it shows: tabs as four spaces, with the styles of `runs` (by
/// offsets into `text`) moved to match.
pub fn line(
    text: &str,
    runs: impl Iterator<Item = (Range<usize>, Tag)>,
    theme: &HighlightTheme,
) -> (SharedString, Vec<(Range<usize>, HighlightStyle)>) {
    let styled = runs.filter_map(|(range, tag)| Some((range, style(tag, theme)?)));
    if !text.contains('\t') {
        return (SharedString::from(text.to_owned()), styled.collect());
    }
    // Each tab before an offset moves it on by three.
    let moved = |at: usize| at + 3 * text[..at.min(text.len())].matches('\t').count();
    let shown = text.replace('\t', "    ");
    (SharedString::from(shown), styled.map(|(range, style)| (moved(range.start)..moved(range.end), style)).collect())
}

/// The runs of a row of `highlights`, if there are any.
pub fn row_runs(highlights: Option<&RowHighlights>, index: usize) -> impl Iterator<Item = (Range<usize>, Tag)> + '_ {
    highlights.into_iter().flat_map(move |highlights| highlights.row(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_numbers_of_file_reads_are_left_out() {
        assert_eq!(number_prefix("     1\tfn main() {"), 7);
        assert_eq!(number_prefix("12→let a = 1;"), 5);
        assert_eq!(number_prefix("let a = 1;"), 0);
        assert_eq!(number_prefix("12 apples"), 0);
    }

    #[test]
    fn tabs_move_the_runs_with_them() {
        let theme = HighlightTheme::default_dark();
        let rust = Language::for_fence("rust").unwrap();
        let text = "\tlet a = 1;";
        let highlights = ar_syntax::highlight(rust, text);
        let (shown, styles) = line(text, highlights.line(0), &theme);
        assert_eq!(shown.as_ref(), "    let a = 1;");
        let keyword = styles.first().expect("the keyword is styled").0.clone();
        assert_eq!(&shown[keyword], "let");
    }
}
