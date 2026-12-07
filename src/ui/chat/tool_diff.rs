//! The changes a tool call makes to files, as diff rows inside its card.

use gpui::InteractiveElement as _;
use gpui::{
    App, Hsla, IntoElement, ParentElement as _, SharedString, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_base::SelectableText;
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use crate::ui::sizes::{SizeExt as _, Text};
use crate::ui::syntax;
use ar_agents::FileEdit;
use ar_repo::align::{Run, runs};
use ar_syntax::Language;
use ar_syntax::rows::{self as syntax_row, RowHighlights};
use gpui::EntityId;
use std::rc::Rc;

/// Unchanged lines kept around a change; the rest fold into a gap.
const CONTEXT: usize = 2;
/// Rows shown at most; the file viewer has the rest.
const MAX_ROWS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Same(String),
    Removed(String),
    Added(String),
    /// Unchanged lines left out.
    Gap(usize),
}

/// How many lines `edits` add and remove.
pub(super) fn counts(edits: &[FileEdit]) -> (usize, usize) {
    edits.iter().flat_map(rows).fold((0, 0), |(added, removed), row| match row {
        Row::Added(_) => (added + 1, removed),
        Row::Removed(_) => (added, removed + 1),
        _ => (added, removed),
    })
}

/// "+3 −1", for a card's row.
pub(super) fn render_counts(edits: &[FileEdit], cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (added, removed) = counts(edits);
    h_flex()
        .flex_none()
        .gap_1()
        .text(Text::Xs, cx)
        .when(added > 0, |this| {
            this.child(div().text_color(theme.success).child(SharedString::from(format!("+{added}"))))
        })
        .when(removed > 0, |this| {
            this.child(div().text_color(theme.danger).child(SharedString::from(format!("−{removed}"))))
        })
}

/// The edits' lines, removed and added, with a little unchanged text around
/// them, highlighted in their files' languages; `view` hears when highlights
/// that took a while are ready.
pub(super) fn render_edits(edits: &[FileEdit], index: usize, view: EntityId, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    // Each row, with its edit's highlights and its place in them.
    let mut all: Vec<(Row, Option<Rc<RowHighlights>>, usize)> = Vec::new();
    let mut total = 0;
    for (at, edit) in edits.iter().enumerate() {
        // Edits of one call are apart in the file.
        if at > 0 {
            all.push((Row::Gap(0), None, 0));
        }
        let mut rows = rows(edit);
        total += rows.len();
        // Only the rows that show are highlighted.
        rows.truncate(MAX_ROWS.saturating_sub(all.len()));
        let highlights = Language::for_path(&edit.path.to_string_lossy())
            .and_then(|language| syntax::rows(language, &syntax_rows(&rows), view, cx))
            .map(Rc::new);
        all.extend(rows.into_iter().enumerate().map(|(at, row)| (row, highlights.clone(), at)));
    }
    let hidden = (total + edits.len().saturating_sub(1)).saturating_sub(MAX_ROWS);
    v_flex()
        .id(("tool-diff", index))
        .rounded(px(4.))
        .bg(theme.muted)
        .py_1()
        .font_family(theme.mono_font_family.clone())
        .text(Text::Sm, cx)
        .overflow_hidden()
        .children(
            all.into_iter()
                .take(MAX_ROWS)
                .enumerate()
                .map(|(index, (row, highlights, at))| render_row(row, highlights.as_deref(), at, index, cx)),
        )
        .when(hidden > 0, |this| {
            this.child(
                div()
                    .px_2()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(format!("{hidden} more lines in the file viewer"))),
            )
        })
}

fn render_row(row: Row, highlights: Option<&RowHighlights>, at: usize, index: usize, cx: &App) -> gpui::AnyElement {
    let theme = cx.theme();
    let line = |sign: &'static str, text: String, background: Option<Hsla>| {
        let (shown, styles) = syntax::line(&text, syntax::row_runs(highlights, at), &theme.highlight_theme);
        h_flex()
            .px_2()
            .when_some(background, gpui::Styled::bg)
            .child(div().w(px(14.)).flex_none().text_color(theme.muted_foreground).child(sign))
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .child(SelectableText::new(("changed-text", index), shown).highlights(styles)),
            )
            .into_any_element()
    };
    match row {
        Row::Same(text) => line(" ", text, None),
        Row::Removed(text) => line("-", text, Some(theme.danger.opacity(0.14))),
        Row::Added(text) => line("+", text, Some(theme.success.opacity(0.14))),
        Row::Gap(_) => div().h(px(1.)).my_1().bg(theme.border).into_any_element(),
    }
}

/// Rows as the highlighter sees them.
fn syntax_rows(rows: &[Row]) -> Vec<syntax_row::Row<'_>> {
    rows.iter()
        .map(|row| match row {
            Row::Same(text) => syntax_row::Row::Both(text),
            Row::Removed(text) => syntax_row::Row::Old(text),
            Row::Added(text) => syntax_row::Row::New(text),
            Row::Gap(_) => syntax_row::Row::Break,
        })
        .collect()
}

/// One edit as rows: its changes, with up to [`CONTEXT`] unchanged lines
/// around each.
fn rows(edit: &FileEdit) -> Vec<Row> {
    let old: Vec<&str> = if edit.old.is_empty() { Vec::new() } else { edit.old.lines().collect() };
    let new: Vec<&str> = if edit.new.is_empty() { Vec::new() } else { edit.new.lines().collect() };
    let runs = runs(&old, &new);
    let mut rows = Vec::new();
    let (mut at_old, mut at_new) = (0, 0);
    for (index, run) in runs.iter().enumerate() {
        match *run {
            Run::Keep(count) => {
                let first = index == 0;
                let last = index == runs.len() - 1;
                let same = |from: usize, to: usize| old[from..to].iter().map(|line| Row::Same((*line).to_owned()));
                let (start, end) = (at_old, at_old + count);
                // Before the first change only its last lines, after the last only the first ones.
                let head = if first { 0 } else { CONTEXT.min(count) };
                let tail = if last { 0 } else { CONTEXT.min(count - head) };
                rows.extend(same(start, start + head));
                if count > head + tail && !first && !last {
                    rows.push(Row::Gap(count - head - tail));
                }
                rows.extend(same(end - tail, end));
                at_old += count;
                at_new += count;
            }
            Run::Change { delete, insert } => {
                rows.extend(old[at_old..at_old + delete].iter().map(|line| Row::Removed((*line).to_owned())));
                rows.extend(new[at_new..at_new + insert].iter().map(|line| Row::Added((*line).to_owned())));
                at_old += delete;
                at_new += insert;
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str) -> FileEdit {
        FileEdit { path: "a.rs".into(), old: old.into(), new: new.into() }
    }

    #[test]
    fn an_edit_shows_its_change_with_a_little_context() {
        let old = "fn a() {\n    1\n}\n\nfn b() {\n    2\n}";
        let new = "fn a() {\n    1\n}\n\nfn b() {\n    3\n}";
        let rows = rows(&edit(old, new));
        assert_eq!(
            rows,
            [
                Row::Same(String::new()),
                Row::Same("fn b() {".into()),
                Row::Removed("    2".into()),
                Row::Added("    3".into()),
                Row::Same("}".into()),
            ]
        );
        assert_eq!(counts(&[edit(old, new)]), (1, 1));
    }

    #[test]
    fn a_written_file_is_all_added_and_far_changes_keep_a_gap() {
        assert_eq!(rows(&edit("", "a\nb")), [Row::Added("a".into()), Row::Added("b".into())]);
        let old = "x\n1\n2\n3\n4\n5\n6\ny";
        let new = "X\n1\n2\n3\n4\n5\n6\nY";
        let rows = rows(&edit(old, new));
        assert!(rows.contains(&Row::Gap(2)), "{rows:?}");
        assert_eq!(counts(&[edit(old, new)]), (2, 2));
    }
}
