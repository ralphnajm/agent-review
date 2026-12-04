//! Diffs as the app shows them, set up in one place: gpui-component's diff
//! viewer, with every file of a change in one scroll, side by side or
//! unified, unchanged runs folded to "N unchanged lines". The review screen
//! builds on it. Syntax highlighting, when it comes, goes here too: the
//! viewer's own is off.

use gpui::{App, AppContext as _, Entity};
use gpui_component::diff::{Diff, DiffHoverHighlight, DiffHunkSeparator, DiffMode, DiffState};

/// Unchanged lines kept around each change before the rest folds away.
const CONTEXT_LINES: usize = 3;

/// The state of a diff view, with no files yet, laid out as `mode`.
pub fn state(mode: DiffMode, cx: &mut App) -> Entity<DiffState> {
    cx.new(|cx| DiffState::new([], cx).with_mode(mode).with_context_lines(Some(CONTEXT_LINES)))
}

/// The view of `state`: line numbers that take comments, folds that say how
/// many lines they hide.
pub fn view(state: &Entity<DiffState>) -> Diff {
    Diff::new(state)
        .syntax_highlight(false)
        .hover_highlight(DiffHoverHighlight::LineNumber)
        .hunk_separator(DiffHunkSeparator::LineInfo)
}
