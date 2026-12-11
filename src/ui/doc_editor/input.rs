//! The platform's text input (typing, input methods, dead keys) for the editor.

use std::ops::Range;

use ar_doc::Selection;
use gpui::{Bounds, Context, EntityInputHandler, Pixels, Point, UTF16Selection, Window, size};

use super::DocEditor;
use super::element::caret_width;

fn to_utf8(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        if units >= utf16 {
            return i;
        }
        units += c.len_utf16();
    }
    text.len()
}

fn to_utf16(text: &str, utf8: usize) -> usize {
    text[..utf8.min(text.len())].encode_utf16().count()
}

impl DocEditor {
    fn flat_range(&self, utf16: &Range<usize>) -> Range<usize> {
        let flat = self.editor.flat_text();
        to_utf8(&flat, utf16.start)..to_utf8(&flat, utf16.end)
    }

    fn flat_selection(&self) -> Range<usize> {
        let sel = self.editor.selection();
        self.editor.flat_offset(sel.start())..self.editor.flat_offset(sel.end())
    }
}

impl EntityInputHandler for DocEditor {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let flat = self.editor.flat_text();
        let range = to_utf8(&flat, range.start)..to_utf8(&flat, range.end);
        adjusted.replace(to_utf16(&flat, range.start)..to_utf16(&flat, range.end));
        Some(flat[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let flat = self.editor.flat_text();
        let range = self.flat_selection();
        let sel = self.editor.selection();
        Some(UTF16Selection {
            range: to_utf16(&flat, range.start)..to_utf16(&flat, range.end),
            reversed: sel.anchor > sel.head,
        })
    }

    fn marked_text_range(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        let flat = self.editor.flat_text();
        self.marked.as_ref().map(|range| to_utf16(&flat, range.start)..to_utf16(&flat, range.end))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range.map(|r| self.flat_range(&r)).or(self.marked.clone());
        match range {
            Some(range) => self.editor.replace_flat(range, text),
            None => self.editor.insert_text(text),
        }
        self.marked = None;
        self.reveal_caret = true;
        self.after(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range.map(|r| self.flat_range(&r)).or(self.marked.clone()).unwrap_or_else(|| self.flat_selection());
        let start = range.start;
        self.editor.replace_flat(range, text);
        self.marked = (!text.is_empty()).then(|| start..start + text.len());
        if let Some(selected) = selected {
            // The input method's own selection inside what it's composing.
            let flat = self.editor.flat_text();
            let base = to_utf16(&flat, start);
            let from = to_utf8(&flat, base + selected.start);
            let to = to_utf8(&flat, base + selected.end);
            let (anchor, head) = (self.editor.pos_from_flat(from), self.editor.pos_from_flat(to));
            self.editor.set_selection(Selection { anchor, head });
        }
        self.reveal_caret = true;
        self.after(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.flat_range(&range);
        let pos = self.editor.pos_from_flat(range.start);
        let block = self.editor.doc().blocks.get(pos.block)?;
        let geometry = self.geometry.get(&block.id)?;
        let at = geometry.position_for_index(pos.offset);
        let height = geometry.line_height();
        Some(Bounds::new(at, size(caret_width(height), height)))
    }

    fn character_index_for_point(
        &mut self,
        at: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let pos = self.pos_at(at)?;
        let flat = self.editor.flat_text();
        Some(to_utf16(&flat, self.editor.flat_offset(pos)))
    }
}
