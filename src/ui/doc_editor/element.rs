//! The element that lays the document's blocks out and reports where each text leaf landed, so the
//! editor can place the caret, hit-test the pointer and answer the platform's text input.

use std::collections::HashMap;
use std::ops::Range;

use gpui::{
    AnyElement, App, Bounds, CursorStyle, DispatchPhase, Element, ElementId, ElementInputHandler, Entity,
    GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, MouseButton, MouseMoveEvent,
    MouseUpEvent, Pixels, ScrollHandle, Window, fill, point, size,
};
use gpui_base::text::editor_host::collect_leaf_geometry;
use gpui_component::ActiveTheme as _;

use super::DocEditor;

pub(super) struct DocElement {
    editor: Entity<DocEditor>,
    child: AnyElement,
    decorations: HashMap<u64, Vec<(Range<usize>, Hsla)>>,
}

impl DocElement {
    pub(super) fn new(
        editor: Entity<DocEditor>,
        child: AnyElement,
        decorations: HashMap<u64, Vec<(Range<usize>, Hsla)>>,
    ) -> Self {
        Self { editor, child, decorations }
    }
}

/// How thick the caret is for a line this tall.
pub(super) fn caret_width(line_height: Pixels) -> Pixels {
    line_height * 0.08
}

/// Scrolls `scroll` just far enough to bring `caret` into view, with a line to spare.
fn reveal(scroll: &ScrollHandle, caret: Bounds<Pixels>, window: &mut Window) {
    let view = scroll.bounds();
    if view.size.height <= Pixels::ZERO {
        return;
    }
    let margin = caret.size.height;
    let below = caret.bottom() - (view.bottom() - margin);
    let above = (view.top() + margin) - caret.top();
    let mut offset = scroll.offset();
    if below > Pixels::ZERO {
        offset.y -= below;
    } else if above > Pixels::ZERO {
        offset.y = (offset.y + above).min(Pixels::ZERO);
    } else {
        return;
    }
    scroll.set_offset(offset);
    window.refresh();
}

/// Underlines what an input method is composing, line by line.
fn underline_composition(editor: &DocEditor, window: &mut Window, color: Hsla) {
    let Some(marked) = editor.marked.clone() else { return };
    let (from, to) = (editor.editor.pos_from_flat(marked.start), editor.editor.pos_from_flat(marked.end));
    let blocks = &editor.editor.doc().blocks;
    for block in from.block..=to.block {
        let Some(leaf) = blocks.get(block).and_then(|block| editor.geometry.get(&block.id)) else { continue };
        let start = if block == from.block { from.offset } else { 0 };
        let end = if block == to.block { to.offset } else { leaf.len() };
        let (start, end) = (start.min(leaf.len()), end.min(leaf.len()));
        if start >= end {
            continue;
        }
        let (a, b) = (leaf.position_for_index(start), leaf.position_for_index(end));
        let line = leaf.line_height();
        let thickness = line * 0.06;
        let mut paint = |left: Pixels, right: Pixels, top: Pixels| {
            if right > left {
                window.paint_quad(fill(
                    Bounds::new(point(left, top + line - thickness), size(right - left, thickness)),
                    color,
                ));
            }
        };
        if a.y == b.y {
            paint(a.x, b.x, a.y);
        } else {
            // Wrapped: the first line from where it starts, the last up to where it ends.
            let edges = leaf.bounds();
            paint(a.x, edges.right(), a.y);
            paint(edges.left(), b.x, b.y);
        }
    }
}

impl Element for DocElement {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        let decorations = std::mem::take(&mut self.decorations);
        let child = &mut self.child;
        let (_, geometry) = collect_leaf_geometry(decorations, || child.prepaint(window, cx));
        self.editor.update(cx, |editor, _| {
            editor.geometry = geometry;
            editor.bounds = bounds;
            if std::mem::take(&mut editor.reveal_caret)
                && let Some(scroll) = &editor.scroll
                && let Some(caret) = editor.caret()
            {
                reveal(scroll, caret, window);
            }
        });
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);

        let (focus, editable, caret) = {
            let editor = self.editor.read(cx);
            (editor.focus.clone(), !editor.read_only, editor.caret())
        };
        if editable {
            window.handle_input(&focus, ElementInputHandler::new(bounds, self.editor.clone()), cx);
            window.set_cursor_style(CursorStyle::IBeam, hitbox);
        }
        if editable {
            let color = cx.theme().foreground;
            underline_composition(self.editor.read(cx), window, color);
        }
        if editable
            && focus.is_focused(window)
            && let Some(caret) = caret
        {
            let color = cx.theme().caret;
            window.paint_quad(fill(
                Bounds::new(
                    point(caret.origin.x, caret.origin.y),
                    size(caret_width(caret.size.height), caret.size.height),
                ),
                color,
            ));
        }

        // Dragging goes on past the editor's edge.
        let editor = self.editor.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && event.pressed_button == Some(MouseButton::Left) {
                editor.update(cx, |editor, cx| {
                    if editor.selecting {
                        editor.drag_to(event.position, window, cx);
                    }
                });
            }
        });
        let editor = self.editor.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                editor.update(cx, |editor, _| editor.selecting = false);
            }
        });
    }
}
