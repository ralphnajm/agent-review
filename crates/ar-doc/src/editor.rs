//! A document with a selection and an undo history, and the operations that edit it.
//!
//! Everything here is plain data in and out, so the UI only forwards keys and the tests drive
//! it directly. Offsets are byte offsets into a block's text, always on a character boundary.

use std::mem::discriminant;
use std::ops::Range;
use std::time::{Duration, Instant};

use unicode_segmentation::UnicodeSegmentation as _;

use crate::marks;
use crate::model::{Doc, Kind, Mark};
use crate::parse::{self, Options};
use crate::serialize::serialize;
use crate::shortcuts;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Pos {
    pub block: usize,
    pub offset: usize,
}

impl Pos {
    pub fn new(block: usize, offset: usize) -> Pos {
        Pos { block, offset }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Selection {
    pub anchor: Pos,
    pub head: Pos,
}

impl Selection {
    pub fn caret(at: Pos) -> Selection {
        Selection { anchor: at, head: at }
    }

    pub fn is_collapsed(&self) -> bool {
        self.anchor == self.head
    }

    pub fn start(&self) -> Pos {
        self.anchor.min(self.head)
    }

    pub fn end(&self) -> Pos {
        self.anchor.max(self.head)
    }
}

/// How far a move or a delete goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Char,
    Word,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditKind {
    Typing,
    Delete,
    Other,
}

#[derive(Debug, Clone)]
struct Snapshot {
    doc: Doc,
    sel: Selection,
}

const HISTORY: usize = 200;
const COALESCE: Duration = Duration::from_millis(1000);

#[derive(Debug, Clone)]
pub struct Editor {
    pub(crate) doc: Doc,
    pub(crate) sel: Selection,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    last: Option<(EditKind, Instant)>,
    /// Marks the next typed text takes or leaves, set by toggling at a caret.
    pending_on: Vec<Mark>,
    pending_off: Vec<Mark>,
    revision: u64,
    /// The edit under way ends its undo step, so what comes next starts a new one.
    split_next: bool,
}

impl Editor {
    pub fn new(doc: Doc) -> Editor {
        let mut editor = Editor {
            doc,
            sel: Selection::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            last: None,
            pending_on: Vec::new(),
            pending_off: Vec::new(),
            revision: 0,
            split_next: false,
        };
        editor.settle();
        editor
    }

    pub fn from_markdown(source: &str) -> Editor {
        Editor::new(parse::parse(source))
    }

    /// Replaces the document, dropping the history.
    pub fn set_markdown(&mut self, source: &str) {
        *self = Editor::from_markdown(source);
    }

    pub fn markdown(&self) -> String {
        serialize(&self.doc)
    }

    pub fn doc(&self) -> &Doc {
        &self.doc
    }

    pub fn selection(&self) -> Selection {
        self.sel
    }

    /// Counts the edits, so a view knows when to rebuild.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    // ---- the selection ----

    pub fn set_selection(&mut self, sel: Selection) {
        self.sel = sel;
        self.clamp();
        self.last = None;
        self.pending_on.clear();
        self.pending_off.clear();
    }

    pub fn select_all(&mut self) {
        let last = self.doc.blocks.len() - 1;
        self.set_selection(Selection {
            anchor: Pos::new(0, 0),
            head: Pos::new(last, self.doc.blocks[last].text.len()),
        });
    }

    pub fn select_word(&mut self, at: Pos) {
        let text = &self.doc.blocks[at.block.min(self.doc.blocks.len() - 1)].text;
        let off = at.offset.min(text.len());
        let mut found = off..off;
        for (i, word) in text.split_word_bound_indices() {
            let end = i + word.len();
            if i <= off && (off < end || end == text.len()) && word.chars().any(char::is_alphanumeric) {
                found = i..end;
                break;
            }
        }
        self.set_selection(Selection { anchor: Pos::new(at.block, found.start), head: Pos::new(at.block, found.end) });
    }

    pub fn select_block(&mut self, block: usize) {
        let block = block.min(self.doc.blocks.len() - 1);
        let len = self.doc.blocks[block].text.len();
        self.set_selection(Selection { anchor: Pos::new(block, 0), head: Pos::new(block, len) });
    }

    fn clamp(&mut self) {
        let last = self.doc.blocks.len() - 1;
        for pos in [&mut self.sel.anchor, &mut self.sel.head] {
            pos.block = pos.block.min(last);
            let block = &self.doc.blocks[pos.block];
            pos.offset =
                if block.kind.is_void() { 0 } else { block.text.floor_char_boundary(pos.offset.min(block.text.len())) };
        }
    }

    /// Puts the caret at `pos`, or with `extend` moves the selection's end there.
    pub fn move_to_pos(&mut self, pos: Pos, extend: bool) {
        self.move_to(pos, extend);
    }

    /// The URL of the link at `pos`, if there is one.
    pub fn link_at(&self, pos: Pos) -> Option<String> {
        let block = self.doc.blocks.get(pos.block)?;
        match marks::link_at(&block.marks, pos.offset.min(block.text.len()))?.mark.clone() {
            Mark::Link { url, .. } => Some(url),
            _ => None,
        }
    }

    fn move_to(&mut self, pos: Pos, extend: bool) {
        let anchor = if extend { self.sel.anchor } else { pos };
        self.set_selection(Selection { anchor, head: pos });
    }

    pub fn move_left(&mut self, unit: Unit, extend: bool) {
        if !extend && !self.sel.is_collapsed() {
            self.move_to(self.sel.start(), false);
            return;
        }
        let Pos { block, offset } = self.sel.head;
        let text = &self.doc.blocks[block].text;
        let pos = if offset > 0 {
            let to = match unit {
                Unit::Char => prev_grapheme(text, offset),
                Unit::Word => word_start(text, offset),
            };
            Pos::new(block, to)
        } else if block > 0 {
            Pos::new(block - 1, self.doc.blocks[block - 1].text.len())
        } else {
            Pos::new(0, 0)
        };
        self.move_to(pos, extend);
    }

    pub fn move_right(&mut self, unit: Unit, extend: bool) {
        if !extend && !self.sel.is_collapsed() {
            self.move_to(self.sel.end(), false);
            return;
        }
        let Pos { block, offset } = self.sel.head;
        let text = &self.doc.blocks[block].text;
        let pos = if offset < text.len() {
            let to = match unit {
                Unit::Char => next_grapheme(text, offset),
                Unit::Word => word_end(text, offset),
            };
            Pos::new(block, to)
        } else if block + 1 < self.doc.blocks.len() {
            Pos::new(block + 1, 0)
        } else {
            if !extend {
                self.open_last_block();
            }
            Pos::new(self.doc.blocks.len() - 1, self.doc.blocks.last().map_or(0, |b| b.text.len()))
        };
        self.move_to(pos, extend);
    }

    /// Moving on past a document that ends in something you can't type after makes room to type.
    pub fn open_last_block(&mut self) {
        let last = self.doc.blocks.last().expect("a document has a block");
        if last.kind.is_void() || last.kind.is_code() {
            self.edit(EditKind::Other, |e| {
                let block = e.doc.make(Kind::Paragraph, 0, String::new(), Vec::new());
                e.doc.blocks.push(block);
                let at = Pos::new(e.doc.blocks.len() - 1, 0);
                e.sel = Selection::caret(at);
            });
        }
    }

    pub fn move_block_start(&mut self, extend: bool) {
        self.move_to(Pos::new(self.sel.head.block, 0), extend);
    }

    pub fn move_block_end(&mut self, extend: bool) {
        let block = self.sel.head.block;
        let len = self.doc.blocks[block].text.len();
        self.move_to(Pos::new(block, len), extend);
    }

    pub fn move_doc_start(&mut self, extend: bool) {
        self.move_to(Pos::new(0, 0), extend);
    }

    pub fn move_doc_end(&mut self, extend: bool) {
        let last = self.doc.blocks.len() - 1;
        self.move_to(Pos::new(last, self.doc.blocks[last].text.len()), extend);
    }

    /// Up or down a block, keeping the offset as far as it goes: for when the view has no lines
    /// to go by.
    pub fn move_vertical(&mut self, up: bool, extend: bool) {
        let Pos { block, offset } = self.sel.head;
        let to = if up {
            if block == 0 { Pos::new(0, 0) } else { Pos::new(block - 1, offset) }
        } else if block + 1 >= self.doc.blocks.len() {
            let last = self.doc.blocks.len() - 1;
            Pos::new(last, self.doc.blocks[last].text.len())
        } else {
            Pos::new(block + 1, offset)
        };
        self.move_to(to, extend);
    }

    // ---- history ----

    /// Starts a new undo step with the next edit, even a typing one.
    pub fn break_history(&mut self) {
        self.last = None;
    }

    pub fn undo(&mut self) -> bool {
        let Some(snapshot) = self.undo.pop() else { return false };
        self.redo.push(Snapshot { doc: std::mem::replace(&mut self.doc, snapshot.doc), sel: self.sel });
        self.sel = snapshot.sel;
        self.after_history();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(snapshot) = self.redo.pop() else { return false };
        self.undo.push(Snapshot { doc: std::mem::replace(&mut self.doc, snapshot.doc), sel: self.sel });
        self.sel = snapshot.sel;
        self.after_history();
        true
    }

    fn after_history(&mut self) {
        self.last = None;
        self.pending_on.clear();
        self.pending_off.clear();
        self.settle();
    }

    pub(crate) fn edit<R>(&mut self, kind: EditKind, f: impl FnOnce(&mut Self) -> R) -> R {
        let now = Instant::now();
        let joins =
            kind != EditKind::Other && self.last.is_some_and(|(k, at)| k == kind && now.duration_since(at) < COALESCE);
        if !joins {
            self.undo.push(Snapshot { doc: self.doc.clone(), sel: self.sel });
            if self.undo.len() > HISTORY {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        let result = f(self);
        self.last = if std::mem::take(&mut self.split_next) { None } else { Some((kind, now)) };
        self.settle();
        result
    }

    fn settle(&mut self) {
        if self.doc.blocks.is_empty() {
            self.doc = Doc::default();
        }
        for block in &mut self.doc.blocks {
            if block.kind.is_code() || block.kind.is_void() {
                block.marks.clear();
            }
            if block.kind.is_void() {
                block.text.clear();
            }
            marks::normalise(&block.text, &mut block.marks);
        }
        self.clamp();
        self.revision += 1;
    }

    // ---- typing ----

    /// Types `text` over the selection. A newline splits the block.
    pub fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.edit(EditKind::Typing, |e| {
            e.delete_selection();
            e.insert_here(text);
            let mut chars = text.chars();
            if let (Some(c), None) = (chars.next(), chars.next()) {
                shortcuts::after_typed(e, c);
            }
        });
    }

    /// Inserts without touching the selection or the history.
    fn insert_here(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut pieces = text.split('\n');
        let first = pieces.next().unwrap_or_default();
        self.insert_line(first);
        for piece in pieces {
            self.split_here(false);
            self.insert_line(piece);
        }
    }

    fn insert_line(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.ensure_text_block();
        let Pos { block, offset } = self.sel.head;
        let on = self.pending_on.clone();
        let off = self.pending_off.clone();
        let b = &mut self.doc.blocks[block];
        b.text.insert_str(offset, text);
        marks::insert_shift(&mut b.marks, offset, text.len(), true);
        let range = offset..offset + text.len();
        if !b.kind.is_code() {
            for mark in &off {
                marks::remove(&mut b.marks, &range, |m| discriminant(m) == discriminant(mark));
            }
            for mark in on {
                marks::add(&mut b.marks, range.clone(), mark);
            }
        }
        self.sel = Selection::caret(Pos::new(block, offset + text.len()));
    }

    /// A caret on a block with no text (a rule, a table) gets a paragraph after it to type in.
    fn ensure_text_block(&mut self) {
        let block = self.sel.head.block;
        if self.doc.blocks[block].kind.is_void() {
            self.insert_paragraph_after(block);
        }
    }

    fn insert_paragraph_after(&mut self, block: usize) {
        let new = self.doc.make(Kind::Paragraph, 0, String::new(), Vec::new());
        self.doc.blocks.insert(block + 1, new);
        self.sel = Selection::caret(Pos::new(block + 1, 0));
    }

    /// Enter: splits the block, continuing a list; an empty item steps out of it.
    pub fn enter(&mut self) {
        self.edit(EditKind::Other, |e| {
            e.delete_selection();
            e.split_here(true);
        });
    }

    /// Shift+Enter: a line break inside the block.
    pub fn soft_break(&mut self) {
        self.edit(EditKind::Other, |e| {
            e.delete_selection();
            e.ensure_text_block();
            let kind = &e.doc.blocks[e.sel.head.block].kind;
            let text = if matches!(kind, Kind::Heading(_)) { " " } else { "\n" };
            e.insert_line(text);
        });
    }

    /// Ctrl+Enter: a new paragraph after the block, whatever it is.
    pub fn exit_block(&mut self) {
        self.edit(EditKind::Other, |e| {
            e.delete_selection();
            let block = e.sel.head.block;
            e.insert_paragraph_after(block);
        });
    }

    /// The part of Enter after the selection is gone. `shortcuts`: whether a typed rule or fence
    /// becomes the block it stands for.
    fn split_here(&mut self, shortcuts: bool) {
        let Pos { block, offset } = self.sel.head;
        let kind = self.doc.blocks[block].kind.clone();
        let text_len = self.doc.blocks[block].text.len();
        match kind {
            k if k.is_void() => self.insert_paragraph_after(block),
            Kind::Code(_) => self.insert_line("\n"),
            Kind::Paragraph if shortcuts && offset == text_len && self.try_block_shortcut(block) => {}
            Kind::Bullet | Kind::Numbered(_) | Kind::Task(_) | Kind::Quote if text_len == 0 => {
                let b = &mut self.doc.blocks[block];
                if b.indent > 0 {
                    b.indent -= 1;
                } else {
                    b.kind = Kind::Paragraph;
                }
            }
            kind => {
                let next_kind = match kind {
                    Kind::Heading(_) => Kind::Paragraph,
                    Kind::Task(_) => Kind::Task(false),
                    other => other,
                };
                let indent = self.doc.blocks[block].indent;
                let b = &mut self.doc.blocks[block];
                let tail = b.text.split_off(offset);
                let tail_marks = marks::slice(&b.marks, &(offset..offset + tail.len()));
                marks::remove(&mut b.marks, &(offset..usize::MAX), |_| true);
                let new = self.doc.make(next_kind, indent, tail, tail_marks);
                self.doc.blocks.insert(block + 1, new);
                self.sel = Selection::caret(Pos::new(block + 1, 0));
            }
        }
    }

    /// A paragraph that reads `---` becomes a rule, and one that reads ```` ```lang ```` a code block.
    fn try_block_shortcut(&mut self, block: usize) -> bool {
        let text = self.doc.blocks[block].text.clone();
        if text == "---" {
            let b = &mut self.doc.blocks[block];
            b.kind = Kind::Rule;
            b.text.clear();
            b.marks.clear();
            self.insert_paragraph_after(block);
            return true;
        }
        if let Some(info) = text.strip_prefix("```")
            && !info.contains('`')
        {
            let b = &mut self.doc.blocks[block];
            b.kind = Kind::Code(info.trim().to_string());
            b.text.clear();
            b.marks.clear();
            self.sel = Selection::caret(Pos::new(block, 0));
            return true;
        }
        false
    }

    // ---- deleting ----

    pub fn backspace(&mut self, unit: Unit) {
        self.edit(EditKind::Delete, |e| {
            if e.delete_selection() {
                return;
            }
            let Pos { block, offset } = e.sel.head;
            let kind = e.doc.blocks[block].kind.clone();
            if kind.is_void() {
                e.remove_block(block);
            } else if offset > 0 {
                let text = &e.doc.blocks[block].text;
                let from = match unit {
                    Unit::Char => prev_grapheme(text, offset),
                    Unit::Word => word_start(text, offset),
                };
                e.delete_in_block(block, from..offset);
            } else if kind != Kind::Paragraph {
                let b = &mut e.doc.blocks[block];
                b.kind = Kind::Paragraph;
                b.indent = 0;
            } else if block > 0 {
                let prev = &e.doc.blocks[block - 1];
                if prev.kind.is_void() {
                    e.doc.blocks.remove(block - 1);
                    e.sel = Selection::caret(Pos::new(block - 1, 0));
                } else if prev.kind.is_code() {
                    let len = prev.text.len();
                    e.sel = Selection::caret(Pos::new(block - 1, len));
                } else {
                    e.merge_with_next(block - 1);
                }
            }
        });
    }

    pub fn delete_forward(&mut self, unit: Unit) {
        self.edit(EditKind::Delete, |e| {
            if e.delete_selection() {
                return;
            }
            let Pos { block, offset } = e.sel.head;
            let len = e.doc.blocks[block].text.len();
            if e.doc.blocks[block].kind.is_void() {
                e.remove_block(block);
            } else if offset < len {
                let text = &e.doc.blocks[block].text;
                let to = match unit {
                    Unit::Char => next_grapheme(text, offset),
                    Unit::Word => word_end(text, offset),
                };
                e.delete_in_block(block, offset..to);
            } else if block + 1 < e.doc.blocks.len() {
                let next = &e.doc.blocks[block + 1];
                if next.kind.is_void() {
                    e.doc.blocks.remove(block + 1);
                } else if !next.kind.is_code() && !e.doc.blocks[block].kind.is_code() {
                    e.merge_with_next(block);
                }
            }
        });
    }

    /// Takes the block out; the caret goes to the end of the one before it, or the start of the next.
    fn remove_block(&mut self, block: usize) {
        self.doc.blocks.remove(block);
        if self.doc.blocks.is_empty() {
            self.doc = Doc::default();
            self.sel = Selection::caret(Pos::new(0, 0));
        } else if block > 0 {
            let prev = block - 1;
            let len = self.doc.blocks[prev].text.len();
            self.sel = Selection::caret(Pos::new(prev, len));
        } else {
            self.sel = Selection::caret(Pos::new(0, 0));
        }
    }

    fn delete_in_block(&mut self, block: usize, range: Range<usize>) {
        let b = &mut self.doc.blocks[block];
        b.text.replace_range(range.clone(), "");
        marks::delete_shift(&mut b.marks, &range);
        self.sel = Selection::caret(Pos::new(block, range.start));
    }

    /// Joins the block after `block` onto it; an empty one before takes the other's place.
    fn merge_with_next(&mut self, block: usize) {
        let next = self.doc.blocks.remove(block + 1);
        let b = &mut self.doc.blocks[block];
        if b.text.is_empty() && b.kind == Kind::Paragraph && !next.kind.is_code() {
            let id = b.id;
            *b = next;
            b.id = id;
            self.sel = Selection::caret(Pos::new(block, 0));
            return;
        }
        let at = b.text.len();
        b.text.push_str(&next.text);
        marks::append(&mut b.marks, next.marks, at);
        self.sel = Selection::caret(Pos::new(block, at));
    }

    /// Deletes what's selected. False when nothing was.
    fn delete_selection(&mut self) -> bool {
        if self.sel.is_collapsed() {
            return false;
        }
        let (start, end) = (self.sel.start(), self.sel.end());
        self.delete_range(start, end);
        true
    }

    fn delete_range(&mut self, start: Pos, end: Pos) {
        if start.block == end.block {
            if !self.doc.blocks[start.block].kind.is_void() {
                self.delete_in_block(start.block, start.offset..end.offset);
            }
            return;
        }
        let tail_block = &self.doc.blocks[end.block];
        let (tail, tail_marks) = if tail_block.kind.is_void() {
            (String::new(), Vec::new())
        } else {
            let range = end.offset..tail_block.text.len();
            (tail_block.text[range.clone()].to_string(), marks::slice(&tail_block.marks, &range))
        };
        self.doc.blocks.drain(start.block + 1..=end.block);
        let head = &mut self.doc.blocks[start.block];
        if head.kind.is_void() {
            head.kind = Kind::Paragraph;
            head.text = tail;
            head.marks = tail_marks;
            self.sel = Selection::caret(Pos::new(start.block, 0));
            return;
        }
        let range = start.offset..head.text.len();
        head.text.replace_range(range.clone(), "");
        marks::delete_shift(&mut head.marks, &range);
        let at = head.text.len();
        head.text.push_str(&tail);
        marks::append(&mut head.marks, tail_marks, at);
        self.sel = Selection::caret(Pos::new(start.block, start.offset));
    }

    // ---- marks and links ----

    /// Ctrl+B and friends: the selected text takes the mark, or loses it if it all has it; at a
    /// caret, the text typed next does.
    pub fn toggle_mark(&mut self, mark: &Mark) {
        let ranges = self.selected_ranges();
        if self.sel.is_collapsed() {
            let Pos { block, offset } = self.sel.head;
            let b = &self.doc.blocks[block];
            if b.kind.is_code() || b.kind.is_void() {
                return;
            }
            let on = offset > 0 && marks::covers(&b.marks, &(offset - 1..offset), |m| m == mark);
            let on = on && !self.pending_off.contains(mark) || self.pending_on.contains(mark);
            self.pending_on.retain(|m| m != mark);
            self.pending_off.retain(|m| m != mark);
            if on {
                self.pending_off.push(mark.clone());
            } else {
                self.pending_on.push(mark.clone());
            }
            return;
        }
        let ranges: Vec<_> = ranges.into_iter().filter(|(b, _)| !self.doc.blocks[*b].kind.is_code()).collect();
        let all = ranges.iter().all(|(b, r)| marks::covers(&self.doc.blocks[*b].marks, r, |m| m == mark));
        self.edit(EditKind::Other, |e| {
            for (b, range) in ranges {
                let block = &mut e.doc.blocks[b];
                if all {
                    marks::remove(&mut block.marks, &range, |m| m == mark);
                } else {
                    marks::add(&mut block.marks, range, mark.clone());
                }
            }
        });
    }

    /// Whether everything selected (or the character before the caret) has the mark.
    pub fn has_mark(&self, mark: &Mark) -> bool {
        if self.sel.is_collapsed() {
            let Pos { block, offset } = self.sel.head;
            let b = &self.doc.blocks[block];
            let on = offset > 0 && marks::covers(&b.marks, &(offset - 1..offset), |m| m == mark);
            return on && !self.pending_off.contains(mark) || self.pending_on.contains(mark);
        }
        self.selected_ranges().iter().all(|(b, r)| marks::covers(&self.doc.blocks[*b].marks, r, |m| m == mark))
    }

    /// The text ranges the selection covers, per block.
    fn selected_ranges(&self) -> Vec<(usize, Range<usize>)> {
        let (start, end) = (self.sel.start(), self.sel.end());
        (start.block..=end.block)
            .filter(|b| !self.doc.blocks[*b].kind.is_void())
            .map(|b| {
                let len = self.doc.blocks[b].text.len();
                let from = if b == start.block { start.offset } else { 0 };
                let to = if b == end.block { end.offset } else { len };
                (b, from..to)
            })
            .filter(|(_, r)| r.start < r.end)
            .collect()
    }

    /// The link under the caret, or the selection's, for editing it.
    pub fn link_at_caret(&self) -> Option<String> {
        let Pos { block, offset } = self.sel.head;
        let b = &self.doc.blocks[block];
        let at = if self.sel.is_collapsed() { offset } else { self.sel.start().offset.min(offset) + 1 };
        match marks::link_at(&b.marks, at.min(b.text.len()))?.mark.clone() {
            Mark::Link { url, .. } => Some(url),
            _ => None,
        }
    }

    /// Ctrl+K: links the selection (the word at a caret, or the link there), or with `None`
    /// takes the link off.
    pub fn set_link(&mut self, url: Option<&str>) {
        let mut ranges = self.selected_ranges();
        if self.sel.is_collapsed() {
            let Pos { block, offset } = self.sel.head;
            let b = &self.doc.blocks[block];
            if b.kind.is_code() || b.kind.is_void() {
                return;
            }
            if let Some(span) = marks::link_at(&b.marks, offset) {
                ranges = vec![(block, span.range.clone())];
            } else {
                let from = word_start(&b.text, offset);
                let to = word_end(&b.text, offset.saturating_sub(1).max(from));
                ranges = vec![(block, from..to.max(from))];
            }
        }
        let ranges: Vec<_> =
            ranges.into_iter().filter(|(b, r)| !self.doc.blocks[*b].kind.is_code() && r.start < r.end).collect();
        if ranges.is_empty() {
            return;
        }
        self.edit(EditKind::Other, |e| {
            for (b, range) in ranges {
                let block = &mut e.doc.blocks[b];
                marks::remove(&mut block.marks, &range, |m| matches!(m, Mark::Link { .. }));
                if let Some(url) = url {
                    marks::add(&mut block.marks, range, Mark::Link { url: url.to_string(), title: None });
                }
            }
        });
    }

    // ---- blocks ----

    /// Sets the kind of the selected blocks; the kind they already are turns them back into
    /// paragraphs, as a toggle.
    pub fn set_kind(&mut self, kind: &Kind) {
        let (start, end) = (self.sel.start().block, self.sel.end().block);
        self.edit(EditKind::Other, |e| {
            let all_same = (start..=end).all(|b| &e.doc.blocks[b].kind == kind);
            for block in &mut e.doc.blocks[start..=end] {
                if block.kind.is_void() {
                    continue;
                }
                block.kind = if all_same { Kind::Paragraph } else { kind.clone() };
                if !block.kind.is_list() {
                    block.indent = 0;
                }
            }
        });
    }

    pub fn toggle_task(&mut self, block: usize) {
        if let Some(Kind::Task(checked)) = self.doc.blocks.get(block).map(|b| b.kind.clone()) {
            self.edit(EditKind::Other, |e| e.doc.blocks[block].kind = Kind::Task(!checked));
        }
    }

    /// Tab: nests list items under the one above, or types two spaces in code. False when it
    /// did nothing.
    pub fn indent(&mut self) -> bool {
        let (start, end) = (self.sel.start().block, self.sel.end().block);
        if self.doc.blocks[start].kind.is_code() && start == end {
            self.insert_text("  ");
            return true;
        }
        let mut targets = Vec::new();
        for b in start..=end {
            if self.doc.blocks[b].kind.is_list() && b > 0 {
                let prev = &self.doc.blocks[b - 1];
                if prev.kind.is_list() && self.doc.blocks[b].indent <= prev.indent {
                    targets.push(b);
                }
            }
        }
        if targets.is_empty() {
            return false;
        }
        self.edit(EditKind::Other, |e| {
            for b in targets {
                e.shift_subtree(b, 1);
            }
        });
        true
    }

    /// Shift+Tab: one level out.
    pub fn outdent(&mut self) -> bool {
        let (start, end) = (self.sel.start().block, self.sel.end().block);
        let targets: Vec<usize> =
            (start..=end).filter(|b| self.doc.blocks[*b].kind.is_list() && self.doc.blocks[*b].indent > 0).collect();
        if targets.is_empty() {
            return false;
        }
        self.edit(EditKind::Other, |e| {
            for b in targets {
                e.shift_subtree(b, -1);
            }
        });
        true
    }

    /// Moves an item and the items nested under it a level.
    fn shift_subtree(&mut self, block: usize, by: i8) {
        let base = self.doc.blocks[block].indent;
        let mut end = block + 1;
        while end < self.doc.blocks.len() && self.doc.blocks[end].kind.is_list() && self.doc.blocks[end].indent > base {
            end += 1;
        }
        for b in &mut self.doc.blocks[block..end] {
            b.indent = b.indent.saturating_add_signed(by);
        }
    }

    // ---- the clipboard ----

    /// What copying the selection puts on the clipboard: its Markdown, or plain text from inside
    /// a code block.
    pub fn copy_text(&self) -> String {
        let (start, end) = (self.sel.start(), self.sel.end());
        if start.block == end.block {
            let b = &self.doc.blocks[start.block];
            if b.kind.is_code() {
                return b.text[start.offset..end.offset].to_string();
            }
        }
        serialize(&self.slice(start, end))
    }

    pub fn cut_text(&mut self) -> String {
        let text = self.copy_text();
        if !self.sel.is_collapsed() {
            self.edit(EditKind::Other, |e| {
                e.delete_selection();
            });
        }
        text
    }

    fn slice(&self, start: Pos, end: Pos) -> Doc {
        let mut doc = Doc::empty();
        for (b, block) in self.doc.blocks.iter().enumerate().take(end.block + 1).skip(start.block) {
            let from = if b == start.block { start.offset } else { 0 };
            let to = if b == end.block { end.offset } else { block.text.len() };
            let (from, to) = if block.kind.is_void() { (0, 0) } else { (from, to) };
            let whole = from == 0 && to == block.text.len();
            let kind = if start.block == end.block && !whole && !block.kind.is_void() {
                Kind::Paragraph
            } else {
                block.kind.clone()
            };
            doc.push(kind, block.indent, block.text[from..to].to_string(), marks::slice(&block.marks, &(from..to)));
        }
        let least = doc.blocks.iter().filter(|b| b.kind.is_list()).map(|b| b.indent).min().unwrap_or(0);
        for b in &mut doc.blocks {
            if b.kind.is_list() {
                b.indent -= least;
            }
        }
        doc
    }

    /// Pastes Markdown, or plain text, which is Markdown too. Inside code it goes in as it is.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n");
        if text.is_empty() {
            return;
        }
        if self.sel.start().block == self.sel.end().block && self.doc.blocks[self.sel.start().block].kind.is_code() {
            self.edit(EditKind::Other, |e| {
                e.delete_selection();
                e.insert_here(&text);
            });
            return;
        }
        let trimmed = text.trim();
        if !self.sel.is_collapsed()
            && self.sel.start().block == self.sel.end().block
            && (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
            && !trimmed.contains(char::is_whitespace)
        {
            self.set_link(Some(trimmed));
            return;
        }
        let mut pasted = parse::parse(&text);
        if pasted.blocks.len() == 1 && pasted.blocks[0].kind == Kind::Paragraph && text.trim_end().contains('\n') {
            pasted = parse::parse_with(&text, Options { keep_line_breaks: true });
        }
        self.edit(EditKind::Other, |e| {
            e.delete_selection();
            e.splice(pasted);
        });
    }

    fn splice(&mut self, pasted: Doc) {
        let blocks = self.doc.adopt(pasted.blocks);
        let Pos { block, offset } = self.sel.head;
        let current = &self.doc.blocks[block];
        let inline = blocks.len() == 1 && blocks[0].kind == Kind::Paragraph && !current.kind.is_void();
        if inline {
            let piece = &blocks[0];
            let at = offset;
            let b = &mut self.doc.blocks[block];
            b.text.insert_str(at, &piece.text);
            marks::insert_shift(&mut b.marks, at, piece.text.len(), false);
            marks::append(&mut b.marks, piece.marks.clone(), at);
            self.sel = Selection::caret(Pos::new(block, at + piece.text.len()));
            return;
        }
        // Split the block at the caret; the pasted blocks go between the halves.
        let current = &mut self.doc.blocks[block];
        let void = current.kind.is_void();
        let tail = if void { String::new() } else { current.text.split_off(offset) };
        let tail_marks = if void { Vec::new() } else { marks::slice(&current.marks, &(offset..offset + tail.len())) };
        if !void {
            marks::remove(&mut current.marks, &(offset..usize::MAX), |_| true);
        }
        let drop_current = !void && current.kind == Kind::Paragraph && current.text.is_empty();
        let mut at = block + 1;
        if drop_current {
            self.doc.blocks.remove(block);
            at = block;
        }
        let count = blocks.len();
        for (i, b) in blocks.into_iter().enumerate() {
            self.doc.blocks.insert(at + i, b);
        }
        let last = at + count - 1;
        let last_block = &mut self.doc.blocks[last];
        let caret_at = last_block.text.len();
        if last_block.kind.is_void() || last_block.kind.is_code() {
            if !tail.is_empty() {
                let rest = self.doc.make(Kind::Paragraph, 0, tail, tail_marks);
                self.doc.blocks.insert(last + 1, rest);
            }
            self.sel = Selection::caret(Pos::new(last, caret_at));
        } else {
            last_block.text.push_str(&tail);
            marks::append(&mut last_block.marks, tail_marks, caret_at);
            self.sel = Selection::caret(Pos::new(last, caret_at));
        }
    }

    // ---- the flat text, for the platform's input methods ----

    /// The text of every block, one per line: what the platform's text input sees.
    pub fn flat_text(&self) -> String {
        self.doc.blocks.iter().map(|b| b.text.as_str()).collect::<Vec<_>>().join("\n")
    }

    /// Where a position is in [`flat_text`](Self::flat_text).
    pub fn flat_offset(&self, pos: Pos) -> usize {
        let before: usize =
            self.doc.blocks[..pos.block.min(self.doc.blocks.len())].iter().map(|b| b.text.len() + 1).sum();
        before + pos.offset
    }

    /// The position at an offset of the flat text.
    pub fn pos_from_flat(&self, mut offset: usize) -> Pos {
        for (i, b) in self.doc.blocks.iter().enumerate() {
            if offset <= b.text.len() {
                return Pos::new(i, offset);
            }
            offset -= b.text.len() + 1;
        }
        let last = self.doc.blocks.len() - 1;
        Pos::new(last, self.doc.blocks[last].text.len())
    }

    /// Replaces a range of the flat text with `text` (what an input method does when it commits).
    pub fn replace_flat(&mut self, range: Range<usize>, text: &str) {
        let (start, end) = (self.pos_from_flat(range.start), self.pos_from_flat(range.end));
        self.sel = Selection { anchor: start, head: end };
        self.clamp();
        if text.is_empty() {
            self.edit(EditKind::Delete, |e| {
                e.delete_selection();
            });
        } else {
            self.insert_text(text);
        }
    }

    // ---- used by shortcuts ----

    pub(crate) fn delete_text(&mut self, block: usize, range: Range<usize>) {
        self.delete_in_block(block, range);
    }

    pub(crate) fn split_step(&mut self) {
        self.split_next = true;
    }

    pub(crate) fn set_pending_off(&mut self, mark: Mark) {
        self.pending_on.clear();
        self.pending_off = vec![mark];
    }
}

fn prev_grapheme(text: &str, offset: usize) -> usize {
    text[..offset].grapheme_indices(true).next_back().map_or(0, |(i, _)| i)
}

fn next_grapheme(text: &str, offset: usize) -> usize {
    text[offset..].graphemes(true).next().map_or(text.len(), |g| offset + g.len())
}

fn word_start(text: &str, offset: usize) -> usize {
    let mut best = 0;
    for (i, word) in text.split_word_bound_indices() {
        if i >= offset {
            break;
        }
        if word.chars().any(char::is_alphanumeric) {
            best = i;
        }
    }
    best
}

fn word_end(text: &str, offset: usize) -> usize {
    for (i, word) in text.split_word_bound_indices() {
        let end = i + word.len();
        if end > offset && word.chars().any(char::is_alphanumeric) {
            return end;
        }
    }
    text.len()
}
