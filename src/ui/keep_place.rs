//! A scrolled column that keeps the reader's place while what's in it changes.
//!
//! Content that grows or appears above the viewport would push what's read down, as a plain
//! scroll offset stays where it was. Rows wrapped in [`KeepPlace::anchor`] are measured as the
//! column is laid out: the one that was at the top of the viewport is held at the same place on
//! screen, in the same frame it moved in. A reader at the very top stays at the top.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels,
    ScrollHandle, SharedString, Window, point, px,
};

/// The rows' keys with their tops.
type Tops = Vec<(SharedString, Pixels)>;

#[derive(Default)]
struct Place {
    /// The rows laid out in the frame in progress.
    laying: Vec<(SharedString, LayoutId)>,
    /// Their tops in the previous frame, and the scroll offset then.
    tops: Tops,
    offset: Pixels,
}

/// Shared by a column and its rows: keep one in the view that renders them.
#[derive(Clone, Default)]
pub struct KeepPlace(Rc<RefCell<Place>>);

impl KeepPlace {
    /// `child` as a row of the column, known by `key` across updates.
    pub fn anchor(&self, key: impl Into<SharedString>, child: impl IntoElement) -> impl IntoElement {
        Anchor { key: key.into(), child: child.into_any_element(), place: self.clone() }
    }

    /// `scroll`, a column scrolling with `handle`, held at the reader's place.
    pub fn column(&self, handle: &ScrollHandle, scroll: impl IntoElement) -> impl IntoElement {
        Column { handle: handle.clone(), child: scroll.into_any_element(), place: self.clone() }
    }
}

/// The scroll offset that keeps the row that was at or above the top of the viewport where it
/// was: `previous` and `current` are the rows' tops, `previous_offset` and `offset` the scroll
/// offset then and now (negative when scrolled), `viewport` the viewport's top. None when
/// nothing needs moving.
pub fn correction(
    previous: &[(SharedString, Pixels)],
    current: &[(SharedString, Pixels)],
    previous_offset: Pixels,
    offset: Pixels,
    viewport: Pixels,
) -> Option<Pixels> {
    // Scrolled to the top, the reader stays at the top.
    if previous_offset >= px(0.) {
        return None;
    }
    let (key, before) = previous
        .iter()
        .filter(|(_, top)| *top + previous_offset <= viewport)
        .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))?;
    let now = current.iter().find(|(found, _)| found == key)?.1;
    let moved = now - *before;
    (moved.abs() > px(0.5)).then(|| (offset - moved).min(px(0.)))
}

struct Anchor {
    key: SharedString,
    child: AnyElement,
    place: KeepPlace,
}

impl Element for Anchor {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let id = self.child.request_layout(window, cx);
        self.place.0.borrow_mut().laying.push((self.key.clone(), id));
        (id, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

struct Column {
    handle: ScrollHandle,
    child: AnyElement,
    place: KeepPlace,
}

impl Element for Column {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        self.place.0.borrow_mut().laying.clear();
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let laying = std::mem::take(&mut self.place.0.borrow_mut().laying);
        let current: Tops = laying.into_iter().map(|(key, id)| (key, window.layout_bounds(id).top())).collect();
        let offset = self.handle.offset();
        let viewport = self.handle.bounds().top();
        {
            let mut place = self.place.0.borrow_mut();
            if let Some(y) = correction(&place.tops, &current, place.offset, offset.y, viewport) {
                self.handle.set_offset(point(offset.x, y));
            }
            place.offset = self.handle.offset().y;
            place.tops = current;
        }
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tops(rows: &[(&'static str, f32)]) -> Tops {
        rows.iter().map(|(key, top)| (SharedString::from(*key), px(*top))).collect()
    }

    #[test]
    fn the_row_at_the_top_stays_where_it_was() {
        let before = tops(&[("a", 0.), ("b", 100.), ("c", 300.)]);
        // Scrolled 150 down: "b" is the one at the top.
        let at = |after: &Tops| correction(&before, after, px(-150.), px(-150.), px(0.));
        // Something 40 tall appeared above it.
        assert_eq!(at(&tops(&[("a", 0.), ("x", 100.), ("b", 140.), ("c", 340.)])), Some(px(-190.)));
        // A row below grew: nothing moves.
        assert_eq!(at(&tops(&[("a", 0.), ("b", 100.), ("c", 300.)])), None);
        // Growth above it, in "a".
        assert_eq!(at(&tops(&[("a", 0.), ("b", 160.), ("c", 360.)])), Some(px(-210.)));
        // The row went: nothing to hold on to.
        assert_eq!(at(&tops(&[("a", 0.), ("c", 300.)])), None);
    }

    #[test]
    fn a_reader_at_the_top_stays_at_the_top() {
        let before = tops(&[("a", 0.), ("b", 100.)]);
        let after = tops(&[("x", 0.), ("a", 50.), ("b", 150.)]);
        assert_eq!(correction(&before, &after, px(0.), px(0.), px(0.)), None);
        assert_eq!(correction(&[], &after, px(-10.), px(-10.), px(0.)), None);
    }
}
