//! Diffs as the app shows them, set up in one place: gpui-component's diff
//! viewer, with every file of a change in one scroll, side by side or
//! unified, unchanged runs folded to "N unchanged lines", and the code
//! highlighted by the app's highlighter (`ui::syntax`) in the theme's colors.
//! The review screen builds on it.

use gpui::{App, AppContext as _, Entity};
use gpui_component::Theme;
use gpui_component::diff::{Diff, DiffFile, DiffHoverHighlight, DiffHunkSeparator, DiffMode, DiffState};

use crate::ui::syntax;

/// Unchanged lines kept around each change before the rest folds away.
const CONTEXT_LINES: usize = 3;

/// The state of a diff view, with no files yet, laid out as `mode`.
pub fn state(mode: DiffMode, cx: &mut App) -> Entity<DiffState> {
    cx.new(|cx| {
        // The highlighter resolves the theme's colors as it runs, so a new
        // theme takes a new one; the parsing itself is cached.
        cx.observe_global::<Theme>(|state: &mut DiffState, cx| {
            state.set_syntax_highlighter(syntax::diff_highlighter(cx), cx);
        })
        .detach();
        DiffState::new([], cx)
            .with_mode(mode)
            .with_context_lines(Some(CONTEXT_LINES))
            .with_syntax_highlighter(syntax::diff_highlighter(cx))
    })
}

/// `file` with the language the app's highlighter finds for it: by its
/// name, else by its first line.
pub fn with_language(file: DiffFile) -> DiffFile {
    let path = file.path().to_string();
    // A shebang only starts a file, but the first line a diff shows may be
    // any; it's taken only when it reads like one.
    let first = file.source_lines().next().map_or_default(|(_, line)| line.to_string());
    file.with_language(syntax::diff_language(&path, &first))
}

/// The view of `state`: line numbers that take comments, folds that say how
/// many lines they hide.
pub fn view(state: &Entity<DiffState>) -> Diff {
    Diff::new(state)
        .syntax_highlight(true)
        .hover_highlight(DiffHoverHighlight::LineNumber)
        .hunk_separator(DiffHunkSeparator::LineInfo)
}
