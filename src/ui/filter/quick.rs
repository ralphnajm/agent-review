//! Quick filters: saved filter sets listed above a section's list in the
//! sidebar, each with how many items it finds. Clicking one applies it
//! (clicking it again clears it), and it combines with the list's own
//! filters. A section has defaults, which can be hidden, renamed and
//! reordered; the filter menu's "Pin to sidebar" adds more, which can be
//! unpinned.

use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, WindowExt as _, h_flex};

use super::{FilterSet, QuickFilter, QuickFilters};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};

/// A change to a section's quick filters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickEdit {
    /// Applies it, or clears it when it's applied.
    Apply(String),
    Rename(String, String),
    /// Moves it up (-1) or down (1) among those shown.
    Move(String, isize),
    /// Unpins a pinned one, hides a default.
    Remove(String),
    /// Shows a hidden default again.
    Show(String),
}

pub type OnQuick = Rc<dyn Fn(QuickEdit, &mut Window, &mut App)>;

/// The prefix of pinned quick filters' ids.
const PINNED: &str = "pin-";

pub fn is_pinned(id: &str) -> bool {
    id.starts_with(PINNED)
}

/// The section's quick filters: those saved, in their order, with the
/// defaults' own filters, and the defaults not saved yet at the end.
pub fn merged(saved: &QuickFilters, defaults: &[QuickFilter]) -> Vec<QuickFilter> {
    let mut items: Vec<QuickFilter> = saved
        .items
        .iter()
        .filter_map(|item| {
            if is_pinned(&item.id) {
                return Some(item.clone());
            }
            let default = defaults.iter().find(|default| default.id == item.id)?;
            Some(QuickFilter { filters: default.filters.clone(), ..item.clone() })
        })
        .collect();
    for default in defaults {
        if !items.iter().any(|item| item.id == default.id) {
            items.push(default.clone());
        }
    }
    items
}

/// The quick filter applied, if it's still there and shown.
pub fn active<'a>(state: &QuickFilters, items: &'a [QuickFilter]) -> Option<&'a QuickFilter> {
    let id = state.active.as_deref()?;
    items.iter().find(|item| item.id == id && !item.hidden)
}

/// Makes `edit` to `state`.
pub fn edit(state: &mut QuickFilters, defaults: &[QuickFilter], edit: &QuickEdit) {
    state.items = merged(state, defaults);
    let find = |state: &QuickFilters, id: &str| state.items.iter().position(|item| item.id == id);
    match edit {
        QuickEdit::Apply(id) => {
            state.active = if state.active.as_deref() == Some(id) { None } else { Some(id.clone()) };
        }
        QuickEdit::Rename(id, name) => {
            if let (Some(index), false) = (find(state, id), name.trim().is_empty()) {
                name.trim().clone_into(&mut state.items[index].name);
            }
        }
        QuickEdit::Move(id, by) => {
            let Some(index) = find(state, id) else { return };
            let shown: Vec<usize> = (0..state.items.len()).filter(|at| !state.items[*at].hidden).collect();
            let Some(place) = shown.iter().position(|at| *at == index) else { return };
            if let Some(other) = place.checked_add_signed(*by).and_then(|place| shown.get(place)) {
                state.items.swap(index, *other);
            }
        }
        QuickEdit::Remove(id) => {
            let Some(index) = find(state, id) else { return };
            if is_pinned(id) {
                state.items.remove(index);
            } else {
                state.items[index].hidden = true;
            }
            if state.active.as_deref() == Some(id) {
                state.active = None;
            }
        }
        QuickEdit::Show(id) => {
            if let Some(index) = find(state, id) {
                state.items[index].hidden = false;
            }
        }
    }
}

/// Saves `filters` as a new quick filter named `name`, applied; returns its id.
pub fn pin(state: &mut QuickFilters, defaults: &[QuickFilter], name: String, filters: FilterSet) -> String {
    state.items = merged(state, defaults);
    let taken = |n: usize| state.items.iter().any(|item| item.id == format!("{PINNED}{n}"));
    let number = (1..=state.items.len() + 1).find(|n| !taken(*n)).unwrap_or(1);
    let id = format!("{PINNED}{number}");
    state.items.push(QuickFilter { id: id.clone(), name, filters, hidden: false });
    state.active = Some(id.clone());
    id
}

/// A quick filter's row, as the sidebar lists it.
pub struct QuickRow {
    pub id: String,
    pub name: String,
    pub icon: IconName,
    pub count: usize,
    pub active: bool,
    pub first: bool,
    pub last: bool,
}

/// A compact row: icon, name and count; right-click to rename, reorder, unpin or hide it.
pub fn row(prefix: &str, row: QuickRow, on: &OnQuick, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let QuickRow { id, name, icon: glyph, count, active, first, last } = row;
    let apply = on.clone();
    let menu_on = on.clone();
    let apply_id = id.clone();
    h_flex()
        .id(SharedString::from(format!("{prefix}-quick-{id}")))
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(format!("{name}, {count}")))
        .mx_1()
        .px_2()
        .h_7()
        .gap_2()
        .rounded_md()
        .tab_index(0)
        .cursor_pointer()
        .text(Text::Sm, cx)
        .when(active, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
        .hover(|style| style.bg(theme.sidebar_accent))
        .on_click(move |_, window, cx| apply(QuickEdit::Apply(apply_id.clone()), window, cx))
        .child(icon(glyph, IconSize::Md).text_color(if active { theme.primary } else { theme.muted_foreground }))
        .child(div().flex_1().min_w_0().truncate().child(SharedString::from(name.clone())))
        .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(count.to_string())))
        .context_menu(move |menu, _, _| {
            let item = |label: &'static str, glyph: IconName, edit: QuickEdit| {
                let on = menu_on.clone();
                let name = name.clone();
                PopupMenuItem::new(label).icon(icon(glyph, IconSize::Sm)).on_click(move |_, window, cx| {
                    if let QuickEdit::Rename(id, _) = &edit {
                        rename(id.clone(), name.clone(), on.clone(), window, cx);
                    } else {
                        on(edit.clone(), window, cx);
                    }
                })
            };
            let remove = if is_pinned(&id) { ("Unpin", IconName::PinOff) } else { ("Hide", IconName::EyeOff) };
            menu.item(item("Rename…", IconName::Pencil, QuickEdit::Rename(id.clone(), String::new())))
                .when(!first, |menu| menu.item(item("Move up", IconName::ArrowUp, QuickEdit::Move(id.clone(), -1))))
                .when(!last, |menu| menu.item(item("Move down", IconName::ArrowDown, QuickEdit::Move(id.clone(), 1))))
                .separator()
                .item(item(remove.0, remove.1, QuickEdit::Remove(id.clone())))
        })
        .into_any_element()
}

/// Asks for a quick filter's new name.
fn rename(id: String, name: String, on: OnQuick, window: &mut Window, cx: &mut App) {
    let input = cx.new(|cx| InputState::new(window, cx).default_value(name));
    let focused = std::cell::Cell::new(false);
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused.replace(true) {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        let (on, id, value) = (on.clone(), id.clone(), input.clone());
        dialog
            .title("Rename quick filter")
            .overlay_closable(true)
            .on_ok(move |_, window, cx| {
                let name = value.read(cx).value().to_string();
                on(QuickEdit::Rename(id.clone(), name), window, cx);
                true
            })
            .child(Input::new(&input))
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("cancel-rename").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("confirm-rename").label("Rename").primary().on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                    })),
            )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default(id: &str) -> QuickFilter {
        let mut filters = FilterSet::default();
        filters.toggle("status", id);
        QuickFilter { id: id.into(), name: id.to_uppercase(), filters, hidden: false }
    }

    fn ids(state: &QuickFilters, defaults: &[QuickFilter]) -> Vec<String> {
        merged(state, defaults).into_iter().filter(|item| !item.hidden).map(|item| item.id).collect()
    }

    #[test]
    fn defaults_show_until_changed_and_new_ones_are_added() {
        let defaults = [default("a"), default("b")];
        let mut state = QuickFilters::default();
        assert_eq!(ids(&state, &defaults), ["a", "b"]);
        edit(&mut state, &defaults, &QuickEdit::Move("b".into(), -1));
        edit(&mut state, &defaults, &QuickEdit::Rename("b".into(), " Mine ".into()));
        let more = [default("a"), default("b"), default("c")];
        let items = merged(&state, &more);
        assert_eq!(items.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(), ["b", "a", "c"]);
        assert_eq!(items[0].name, "Mine");
        // A default's filters are always the app's own.
        assert_eq!(items[0].filters, more[1].filters);
        state.items[0].filters = FilterSet::default();
        assert_eq!(merged(&state, &more)[0].filters, more[1].filters);
    }

    #[test]
    fn applying_again_clears_and_hidden_ones_drop_out() {
        let defaults = [default("a"), default("b"), default("c")];
        let mut state = QuickFilters::default();
        edit(&mut state, &defaults, &QuickEdit::Apply("b".into()));
        assert_eq!(active(&state, &merged(&state, &defaults)).map(|item| item.id.as_str()), Some("b"));
        edit(&mut state, &defaults, &QuickEdit::Apply("b".into()));
        assert_eq!(state.active, None);
        edit(&mut state, &defaults, &QuickEdit::Apply("b".into()));
        edit(&mut state, &defaults, &QuickEdit::Remove("b".into()));
        assert_eq!((ids(&state, &defaults), state.active.clone()), (vec!["a".into(), "c".into()], None));
        // Moving steps over hidden ones.
        edit(&mut state, &defaults, &QuickEdit::Move("c".into(), -1));
        assert_eq!(ids(&state, &defaults), ["c", "a"]);
        edit(&mut state, &defaults, &QuickEdit::Show("b".into()));
        assert_eq!(ids(&state, &defaults).len(), 3);
    }

    #[test]
    fn pinned_ones_are_added_and_unpinned() {
        let defaults = [default("a")];
        let mut state = QuickFilters::default();
        let first = pin(&mut state, &defaults, "Urgent".into(), default("x").filters);
        let second = pin(&mut state, &defaults, "Mine".into(), default("y").filters);
        assert_eq!((first.as_str(), second.as_str()), ("pin-1", "pin-2"));
        assert_eq!(state.active.as_deref(), Some("pin-2"));
        assert_eq!(ids(&state, &defaults), ["a", "pin-1", "pin-2"]);
        edit(&mut state, &defaults, &QuickEdit::Remove(first));
        assert_eq!(ids(&state, &defaults), ["a", "pin-2"]);
        assert_eq!(pin(&mut state, &defaults, "Again".into(), FilterSet::default()), "pin-1");
    }
}
