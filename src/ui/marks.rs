//! Letters a search matched, marked in the text it found.

use gpui::{App, FontWeight, HighlightStyle, StyledText};
use gpui_component::ActiveTheme as _;

/// `text` with the characters at `positions` (char indices) marked.
pub(super) fn marked(text: &str, positions: &[usize], cx: &App) -> StyledText {
    let theme = cx.theme();
    let mark =
        HighlightStyle { color: Some(theme.primary), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() };
    let ranges: Vec<_> = text
        .char_indices()
        .enumerate()
        .filter(|(index, _)| positions.contains(index))
        .map(|(_, (at, c))| (at..at + c.len_utf8(), mark))
        .collect();
    StyledText::new(text.to_owned()).with_highlights(ranges)
}
