//! A rich-text editor for Markdown documents: you edit the rendered text, not the Markdown.
//!
//! `DocEditor` is an entity to embed: made from Markdown, it gives Markdown back with
//! [`DocEditor::markdown`] and says [`DocEditorEvent::Changed`] when an edit changed it. In
//! read-only mode the same element renders the document (still selectable and copyable), so there's
//! no separate renderer. The document and every editing operation live in `ar-doc`, which has no
//! GPUI in it; this file draws the blocks as gpui-component's Markdown view does (so a document
//! looks like the chat's Markdown), places the caret and the pointer from where each text leaf
//! landed, and forwards keys and the platform's text input.

mod build;
mod element;
mod input;
mod link;
#[cfg(debug_assertions)]
mod test_screen;

use std::collections::HashMap;
use std::ops::Range;

use ar_doc::{Editor, Kind, Mark, Pos, Selection, Unit};
use gpui::{
    App, Bounds, ClipboardItem, Context, ElementId, EventEmitter, FocusHandle, Focusable, Hsla, IntoElement,
    KeyBinding, MouseButton, MouseDownEvent, ParentElement as _, Pixels, Point, Render, Role, ScrollHandle,
    SharedString, Styled as _, Window, actions, div, prelude::*,
};
use gpui_base::text::editor_host::{FlowPosition, LeafGeometry, RenderContext};
use gpui_component::ActiveTheme as _;

use super::sizes::{SizeExt as _, Text};
use element::DocElement;

#[cfg(debug_assertions)]
pub(super) use test_screen::TestScreen;

actions!(
    doc_editor,
    [
        Enter,
        SoftBreak,
        ExitBlock,
        Backspace,
        BackspaceWord,
        Delete,
        DeleteWord,
        Left,
        Right,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectWordLeft,
        SelectWordRight,
        Up,
        Down,
        SelectUp,
        SelectDown,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DocStart,
        DocEnd,
        SelectDocStart,
        SelectDocEnd,
        SelectAll,
        Indent,
        Outdent,
        Bold,
        Italic,
        Strike,
        Code,
        Link,
        Undo,
        Redo,
        Copy,
        Cut,
        Paste,
    ]
);

/// Binds the editor's keys, in its own context so they win only while it has focus.
pub fn init(cx: &mut App) {
    // Once, at start: the keys live as long as the app.
    fn key(keys: String, action: impl gpui::Action) -> KeyBinding {
        KeyBinding::new(Box::leak(keys.into_boxed_str()), action, Some("DocEditor"))
    }
    let primary = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };
    let word = if cfg!(target_os = "macos") { "alt" } else { "ctrl" };
    let mut bindings = vec![
        key("enter".into(), Enter),
        key("shift-enter".into(), SoftBreak),
        key(format!("{primary}-enter"), ExitBlock),
        key("backspace".into(), Backspace),
        key("shift-backspace".into(), Backspace),
        key(format!("{word}-backspace"), BackspaceWord),
        key("delete".into(), Delete),
        key(format!("{word}-delete"), DeleteWord),
        key("left".into(), Left),
        key("right".into(), Right),
        key(format!("{word}-left"), WordLeft),
        key(format!("{word}-right"), WordRight),
        key("shift-left".into(), SelectLeft),
        key("shift-right".into(), SelectRight),
        key(format!("{word}-shift-left"), SelectWordLeft),
        key(format!("{word}-shift-right"), SelectWordRight),
        key("up".into(), Up),
        key("down".into(), Down),
        key("shift-up".into(), SelectUp),
        key("shift-down".into(), SelectDown),
        key("home".into(), Home),
        key("end".into(), End),
        key("shift-home".into(), SelectHome),
        key("shift-end".into(), SelectEnd),
        key(format!("{primary}-home"), DocStart),
        key(format!("{primary}-end"), DocEnd),
        key(format!("{primary}-shift-home"), SelectDocStart),
        key(format!("{primary}-shift-end"), SelectDocEnd),
        key(format!("{primary}-a"), SelectAll),
        key("tab".into(), Indent),
        key("shift-tab".into(), Outdent),
        key(format!("{primary}-b"), Bold),
        key(format!("{primary}-i"), Italic),
        key(format!("{primary}-shift-x"), Strike),
        key(format!("{primary}-e"), Code),
        key(format!("{primary}-k"), Link),
        key(format!("{primary}-z"), Undo),
        key(format!("{primary}-shift-z"), Redo),
        key(format!("{primary}-c"), Copy),
        key(format!("{primary}-x"), Cut),
        key(format!("{primary}-v"), Paste),
    ];
    if !cfg!(target_os = "macos") {
        bindings.push(key("ctrl-y".into(), Redo));
    }
    cx.bind_keys(bindings);
}

/// What an editor says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocEditorEvent {
    /// An edit changed the document's Markdown. Moving the caret or selecting doesn't.
    Changed,
}

pub struct DocEditor {
    editor: Editor,
    read_only: bool,
    /// What assistive technology and the UI tests call it.
    name: SharedString,
    focus: FocusHandle,
    /// Where each text block's leaf landed in the last frame, by block id.
    geometry: HashMap<u64, LeafGeometry>,
    bounds: Bounds<Pixels>,
    /// What an input method is composing, as a range of the flat text.
    marked: Option<Range<usize>>,
    selecting: bool,
    /// The Markdown last reported, to tell an edit that changed it from one that didn't.
    emitted: String,
    revision: u64,
    /// The box Ctrl+K opens, while it's open.
    link: Option<link::LinkPrompt>,
    /// The container that scrolls the editor, which is kept scrolled to the caret.
    scroll: Option<ScrollHandle>,
    /// Whether the next frame scrolls to the caret: set by typing and moving it by key.
    reveal_caret: bool,
}

impl EventEmitter<DocEditorEvent> for DocEditor {}

impl Focusable for DocEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

// The embedding API: the Documents screen, the next ticket, is what uses most of it.
#[allow(dead_code)]
impl DocEditor {
    pub fn new(markdown: &str, cx: &mut Context<Self>) -> Self {
        let editor = Editor::from_markdown(markdown);
        Self {
            emitted: editor.markdown(),
            revision: editor.revision(),
            editor,
            read_only: false,
            name: "Document".into(),
            focus: cx.focus_handle(),
            geometry: HashMap::new(),
            bounds: Bounds::default(),
            marked: None,
            selecting: false,
            link: None,
            scroll: None,
            reveal_caret: false,
        }
    }

    /// Keeps the caret in view in `scroll`, the container the editor sits in, as it's typed or moved.
    #[must_use]
    pub fn scroll_with(mut self, scroll: ScrollHandle) -> Self {
        self.scroll = Some(scroll);
        self
    }

    /// Shows the document without letting it be edited. It stays selectable and copyable.
    #[must_use]
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// The name assistive technology and UI tests find it by ("Document" by default).
    #[must_use]
    pub fn named(mut self, name: impl Into<SharedString>) -> Self {
        self.name = name.into();
        self
    }

    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        if self.read_only != read_only {
            self.read_only = read_only;
            self.marked = None;
            self.selecting = false;
            cx.notify();
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The document as Markdown.
    pub fn markdown(&self) -> String {
        self.editor.markdown()
    }

    /// Replaces the document, dropping its undo history. It isn't reported as an edit.
    pub fn set_markdown(&mut self, markdown: &str, cx: &mut Context<Self>) {
        self.editor.set_markdown(markdown);
        self.emitted = self.editor.markdown();
        self.revision = self.editor.revision();
        self.marked = None;
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }
}

impl DocEditor {
    /// Reports and redraws after something changed the document or the selection.
    fn after(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_input_changed(&self.focus);
        self.sync(cx);
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        if self.editor.revision() != self.revision {
            self.revision = self.editor.revision();
            let markdown = self.editor.markdown();
            if markdown != self.emitted {
                self.emitted = markdown;
                cx.emit(DocEditorEvent::Changed);
            }
        }
    }

    /// Runs an edit, unless the editor is read-only.
    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>, f: impl FnOnce(&mut Editor)) {
        if self.read_only {
            return;
        }
        f(&mut self.editor);
        self.marked = None;
        self.reveal_caret = true;
        self.after(window, cx);
    }

    /// Runs a move or a selection, which read-only editors have too.
    fn select(&mut self, window: &mut Window, cx: &mut Context<Self>, f: impl FnOnce(&mut Editor)) {
        f(&mut self.editor);
        self.marked = None;
        self.reveal_caret = true;
        self.after(window, cx);
    }

    // ---- where things are ----

    /// The position in the document nearest a point in the window.
    fn pos_at(&self, at: Point<Pixels>) -> Option<Pos> {
        let blocks = &self.editor.doc().blocks;
        let mut best: Option<(Pixels, usize)> = None;
        for (i, block) in blocks.iter().enumerate() {
            let Some(leaf) = self.geometry.get(&block.id) else { continue };
            let bounds = leaf.bounds();
            let away = if at.y < bounds.top() {
                bounds.top() - at.y
            } else if at.y > bounds.bottom() {
                at.y - bounds.bottom()
            } else {
                Pixels::ZERO
            };
            if best.is_none_or(|(least, _)| away < least) {
                best = Some((away, i));
            }
        }
        let (_, i) = best?;
        let offset = self.geometry.get(&blocks[i].id)?.index_for_position(at);
        Some(Pos::new(i, offset.min(blocks[i].text.len())))
    }

    /// The caret's place and size in the window.
    fn caret(&self) -> Option<Bounds<Pixels>> {
        let sel = self.editor.selection();
        if !sel.is_collapsed() {
            return None;
        }
        let block = self.editor.doc().blocks.get(sel.head.block)?;
        let leaf = self.geometry.get(&block.id)?;
        let at = leaf.position_for_index(sel.head.offset.min(leaf.len()));
        Some(Bounds::new(at, gpui::size(Pixels::ZERO, leaf.caret_height())))
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let Some(pos) = self.pos_at(event.position) else { return };
        let blocks = &self.editor.doc().blocks;
        let leaf = self.geometry.get(&blocks[pos.block].id);

        // The box of a task item sits left of its text.
        if !self.read_only
            && event.click_count == 1
            && matches!(blocks[pos.block].kind, Kind::Task(_))
            && let Some(leaf) = leaf
            && event.position.x < leaf.bounds().left()
            && event.position.y >= leaf.bounds().top()
            && event.position.y <= leaf.bounds().bottom()
        {
            self.editor.toggle_task(pos.block);
            self.after(window, cx);
            return;
        }
        if (event.modifiers.secondary(cx) || self.read_only)
            && event.click_count == 1
            && let Some(url) = self.editor.link_at(pos)
        {
            open_link(&url, cx);
            return;
        }
        match event.click_count {
            1 => {
                // Below the last block, make room to write after it.
                let below = event.position.y > self.bounds.bottom();
                self.editor.move_to_pos(pos, event.modifiers.shift);
                if below && !event.modifiers.shift && !self.read_only {
                    self.editor.move_doc_end(false);
                    self.editor.open_last_block();
                }
            }
            2 => self.editor.select_word(pos),
            _ => self.editor.select_block(pos.block),
        }
        self.selecting = true;
        self.marked = None;
        self.after(window, cx);
    }

    fn drag_to(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pos) = self.pos_at(at) {
            self.editor.move_to_pos(pos, true);
            self.after(window, cx);
        }
    }

    /// Up and down by visual line, keeping the column, through the blocks as they were laid out.
    fn move_vertically(&mut self, up: bool, extend: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Pos { block, offset } = self.editor.selection().head;
        let blocks = &self.editor.doc().blocks;
        let target = (|| {
            let leaf = self.geometry.get(&blocks.get(block)?.id)?;
            let from = leaf.position_for_index(offset.min(leaf.len()));
            let line = leaf.line_height();
            let probe = gpui::point(from.x, if up { from.y - line * 0.5 } else { from.y + line * 1.5 });
            if leaf.bounds().contains(&probe) {
                return Some(Pos::new(block, leaf.index_for_position(probe).min(blocks[block].text.len())));
            }
            let next = if up { block.checked_sub(1)? } else { (block + 1 < blocks.len()).then_some(block + 1)? };
            if blocks[next].kind.is_void() {
                return Some(Pos::new(next, 0));
            }
            let other = self.geometry.get(&blocks[next].id)?;
            let bounds = other.bounds();
            let y =
                if up { bounds.bottom() - other.line_height() * 0.5 } else { bounds.top() + other.line_height() * 0.5 };
            Some(Pos::new(next, other.index_for_position(gpui::point(from.x, y)).min(blocks[next].text.len())))
        })();
        match target {
            Some(pos) => self.editor.move_to_pos(pos, extend),
            None if up => self.editor.move_doc_start(extend),
            None => {
                self.editor.move_doc_end(extend);
                if !extend && !self.read_only {
                    self.editor.open_last_block();
                }
            }
        }
        self.marked = None;
        self.after(window, cx);
    }

    /// Home and End: the start or end of the visual line the caret is on.
    fn move_to_line_edge(&mut self, end: bool, extend: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Pos { block, offset } = self.editor.selection().head;
        let blocks = &self.editor.doc().blocks;
        let target = (|| {
            let leaf = self.geometry.get(&blocks.get(block)?.id)?;
            let from = leaf.position_for_index(offset.min(leaf.len()));
            let bounds = leaf.bounds();
            let x = if end { bounds.right() } else { bounds.left() };
            let probe = gpui::point(x, from.y + leaf.line_height() * 0.5);
            Some(leaf.index_for_position(probe).min(blocks[block].text.len()))
        })();
        let to = Pos::new(block, target.unwrap_or(if end { blocks[block].text.len() } else { 0 }));
        self.editor.move_to_pos(to, extend);
        self.after(window, cx);
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if !self.editor.selection().is_collapsed() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.editor.copy_text()));
        }
    }

    fn toggle(&mut self, mark: &Mark, window: &mut Window, cx: &mut Context<Self>) {
        self.edit(window, cx, |editor| editor.toggle_mark(mark));
    }
}

/// Opens a link, if it's one that's safe to hand to the desktop.
fn open_link(url: &str, cx: &mut App) {
    if ["http://", "https://", "mailto:"].iter().any(|scheme| url.starts_with(scheme)) {
        cx.open_url(url);
    }
}

impl Render for DocEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let sel = self.editor.selection();
        let doc = self.editor.doc();
        let (start, end) = (sel.start(), sel.end());

        // What's selected is painted by each text leaf, behind its text.
        let mut decorations: HashMap<u64, Vec<(Range<usize>, Hsla)>> = HashMap::new();
        if !sel.is_collapsed() {
            for (i, block) in doc.blocks.iter().enumerate().take(end.block + 1).skip(start.block) {
                let from = if i == start.block { start.offset } else { 0 };
                let to = if i == end.block { end.offset } else { block.text.len() };
                if from < to && !block.kind.is_void() {
                    decorations.insert(block.id, vec![(from..to, theme.selection)]);
                }
            }
        }

        let pieces = build::build(doc);
        let nodes: Vec<_> = pieces.iter().map(|piece| &piece.node).collect();
        let render_cx = RenderContext::from_app(cx).with_body_font_size(Text::Base.px(cx));
        let mut children = Vec::with_capacity(pieces.len());
        for (ix, piece) in pieces.iter().enumerate() {
            let flow = FlowPosition::at(&nodes, ix, ix + 1 == nodes.len());
            let element = piece.node.render_with_id(ElementId::from(("doc-node", ix)), flow, &render_cx, window, cx);
            let Some(block) = piece.void else {
                children.push(element);
                continue;
            };
            // A rule or a table has no text to put a caret in: it's selected whole.
            let selected =
                block >= start.block && block <= end.block && (!sel.is_collapsed() || sel.head.block == block);
            children.push(
                div()
                    .id(ElementId::from(("doc-void", ix)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            this.editor.set_selection(Selection::caret(Pos::new(block, 0)));
                            this.after(window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .when(selected, |this| this.bg(theme.selection))
                    .child(element)
                    .into_any_element(),
            );
        }
        let column = div().w_full().flex().flex_col().children(children).into_any_element();

        let editor = div()
            .id(self.name.clone())
            .key_context("DocEditor")
            .track_focus(&self.focus)
            .role(Role::MultilineTextInput)
            .aria_label(self.name.clone())
            .w_full()
            .text(Text::Base, cx)
            .text_color(theme.foreground)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| this.mouse_down(event, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Enter, window, cx| this.edit(window, cx, Editor::enter)))
            .on_action(cx.listener(|this, _: &SoftBreak, window, cx| this.edit(window, cx, Editor::soft_break)))
            .on_action(cx.listener(|this, _: &ExitBlock, window, cx| this.edit(window, cx, Editor::exit_block)))
            .on_action(
                cx.listener(|this, _: &Backspace, window, cx| this.edit(window, cx, |e| e.backspace(Unit::Char))),
            )
            .on_action(
                cx.listener(|this, _: &BackspaceWord, window, cx| this.edit(window, cx, |e| e.backspace(Unit::Word))),
            )
            .on_action(
                cx.listener(|this, _: &Delete, window, cx| this.edit(window, cx, |e| e.delete_forward(Unit::Char))),
            )
            .on_action(
                cx.listener(|this, _: &DeleteWord, window, cx| this.edit(window, cx, |e| e.delete_forward(Unit::Word))),
            )
            .on_action(
                cx.listener(|this, _: &Left, window, cx| this.select(window, cx, |e| e.move_left(Unit::Char, false))),
            )
            .on_action(
                cx.listener(|this, _: &Right, window, cx| this.select(window, cx, |e| e.move_right(Unit::Char, false))),
            )
            .on_action(cx.listener(|this, _: &WordLeft, window, cx| {
                this.select(window, cx, |e| e.move_left(Unit::Word, false));
            }))
            .on_action(cx.listener(|this, _: &WordRight, window, cx| {
                this.select(window, cx, |e| e.move_right(Unit::Word, false));
            }))
            .on_action(cx.listener(|this, _: &SelectLeft, window, cx| {
                this.select(window, cx, |e| e.move_left(Unit::Char, true));
            }))
            .on_action(cx.listener(|this, _: &SelectRight, window, cx| {
                this.select(window, cx, |e| e.move_right(Unit::Char, true));
            }))
            .on_action(cx.listener(|this, _: &SelectWordLeft, window, cx| {
                this.select(window, cx, |e| e.move_left(Unit::Word, true));
            }))
            .on_action(cx.listener(|this, _: &SelectWordRight, window, cx| {
                this.select(window, cx, |e| e.move_right(Unit::Word, true));
            }))
            .on_action(cx.listener(|this, _: &Up, window, cx| this.move_vertically(true, false, window, cx)))
            .on_action(cx.listener(|this, _: &Down, window, cx| this.move_vertically(false, false, window, cx)))
            .on_action(cx.listener(|this, _: &SelectUp, window, cx| this.move_vertically(true, true, window, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, window, cx| this.move_vertically(false, true, window, cx)))
            .on_action(cx.listener(|this, _: &Home, window, cx| this.move_to_line_edge(false, false, window, cx)))
            .on_action(cx.listener(|this, _: &End, window, cx| this.move_to_line_edge(true, false, window, cx)))
            .on_action(cx.listener(|this, _: &SelectHome, window, cx| this.move_to_line_edge(false, true, window, cx)))
            .on_action(cx.listener(|this, _: &SelectEnd, window, cx| this.move_to_line_edge(true, true, window, cx)))
            .on_action(
                cx.listener(|this, _: &DocStart, window, cx| this.select(window, cx, |e| e.move_doc_start(false))),
            )
            .on_action(cx.listener(|this, _: &DocEnd, window, cx| this.select(window, cx, |e| e.move_doc_end(false))))
            .on_action(
                cx.listener(|this, _: &SelectDocStart, window, cx| this.select(window, cx, |e| e.move_doc_start(true))),
            )
            .on_action(
                cx.listener(|this, _: &SelectDocEnd, window, cx| this.select(window, cx, |e| e.move_doc_end(true))),
            )
            .on_action(cx.listener(|this, _: &SelectAll, window, cx| this.select(window, cx, Editor::select_all)))
            .on_action(cx.listener(|this, _: &Indent, window, cx| {
                if this.read_only {
                    cx.propagate();
                    return;
                }
                let mut moved = false;
                this.edit(window, cx, |e| moved = e.indent());
                if !moved {
                    // Not in a list: Tab goes on to whatever comes next.
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Outdent, window, cx| {
                if this.read_only {
                    cx.propagate();
                    return;
                }
                let mut moved = false;
                this.edit(window, cx, |e| moved = e.outdent());
                if !moved {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Bold, window, cx| this.toggle(&Mark::Bold, window, cx)))
            .on_action(cx.listener(|this, _: &Italic, window, cx| this.toggle(&Mark::Italic, window, cx)))
            .on_action(cx.listener(|this, _: &Strike, window, cx| this.toggle(&Mark::Strike, window, cx)))
            .on_action(cx.listener(|this, _: &Code, window, cx| this.toggle(&Mark::Code, window, cx)))
            .on_action(cx.listener(|this, _: &Link, window, cx| this.open_link_prompt(window, cx)))
            .on_action(cx.listener(|this, _: &Undo, window, cx| this.edit(window, cx, |e| _ = e.undo())))
            .on_action(cx.listener(|this, _: &Redo, window, cx| this.edit(window, cx, |e| _ = e.redo())))
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &Cut, window, cx| {
                this.copy(cx);
                this.edit(window, cx, |e| _ = e.cut_text());
            }))
            .on_action(cx.listener(|this, _: &Paste, window, cx| {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    this.edit(window, cx, |e| e.paste(&text));
                }
            }))
            .child(DocElement::new(cx.entity(), column, decorations));

        div().relative().w_full().child(editor).children(self.render_link_prompt(cx))
    }
}
