//! A section's views: filter sets shown as pill tabs above its list, like Linear's. The app has
//! views of its own (their filters are always the app's; each keeps the layout last picked), and
//! the filter menu's "Save as new view" adds more, which can be renamed and deleted from the
//! tab's right-click menu. Choosing a view shows it; each keeps its own filters and layout.

use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, WindowExt as _, h_flex};

use super::{FilterSet, QuickFilter, QuickFilters, ViewLayout};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};

/// A change to a section's views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickEdit {
    /// Shows it.
    Apply(String),
    /// Lays it out as a board or a list.
    SetLayout(String, ViewLayout),
    /// Renames a saved view.
    Rename(String, String),
    /// Deletes a saved view.
    Remove(String),
}

pub type OnQuick = Rc<dyn Fn(QuickEdit, &mut Window, &mut App)>;

/// The prefix of saved views' ids.
const PINNED: &str = "pin-";

pub fn is_pinned(id: &str) -> bool {
    id.starts_with(PINNED)
}

/// The section's views: the app's own in its order, with the app's filters and the layout saved,
/// then those saved, in their order.
pub fn merged(saved: &QuickFilters, defaults: &[QuickFilter]) -> Vec<QuickFilter> {
    let mut items: Vec<QuickFilter> = defaults
        .iter()
        .map(|default| {
            let layout =
                saved.items.iter().find(|item| item.id == default.id).map_or(default.layout, |item| item.layout);
            QuickFilter { layout, ..default.clone() }
        })
        .collect();
    items.extend(saved.items.iter().filter(|item| is_pinned(&item.id)).cloned());
    items
}

/// The view shown, if it's still there.
pub fn active<'a>(state: &QuickFilters, items: &'a [QuickFilter]) -> Option<&'a QuickFilter> {
    let id = state.active.as_deref()?;
    items.iter().find(|item| item.id == id)
}

/// Makes `edit` to `state`; `first` is the view shown when the one shown is deleted.
pub fn edit(state: &mut QuickFilters, defaults: &[QuickFilter], first: &str, edit: &QuickEdit) {
    state.items = merged(state, defaults);
    let find = |state: &QuickFilters, id: &str| state.items.iter().position(|item| item.id == id);
    match edit {
        QuickEdit::Apply(id) => {
            if find(state, id).is_some() {
                state.active = Some(id.clone());
            }
        }
        QuickEdit::SetLayout(id, layout) => {
            if let Some(index) = find(state, id) {
                state.items[index].layout = *layout;
            }
        }
        QuickEdit::Rename(id, name) => {
            if let (Some(index), false, true) = (find(state, id), name.trim().is_empty(), is_pinned(id)) {
                name.trim().clone_into(&mut state.items[index].name);
            }
        }
        QuickEdit::Remove(id) => {
            let Some(index) = find(state, id) else { return };
            if !is_pinned(id) {
                return;
            }
            state.items.remove(index);
            if state.active.as_deref() == Some(id) {
                state.active = Some(first.to_owned());
            }
        }
    }
}

/// Saves `filters` as a new view named `name`, shown; returns its id.
pub fn pin(
    state: &mut QuickFilters,
    defaults: &[QuickFilter],
    name: String,
    filters: FilterSet,
    layout: ViewLayout,
) -> String {
    state.items = merged(state, defaults);
    let taken = |n: usize| state.items.iter().any(|item| item.id == format!("{PINNED}{n}"));
    let number = (1..=state.items.len() + 1).find(|n| !taken(*n)).unwrap_or(1);
    let id = format!("{PINNED}{number}");
    state.items.push(QuickFilter { id: id.clone(), name, filters, layout });
    state.active = Some(id.clone());
    id
}

/// A view's tab, in the row above the list: a pill, filled while it's the one shown. Saved views
/// are renamed and deleted from its right-click menu.
pub fn tab(prefix: &str, view: &QuickFilter, selected: bool, on: &OnQuick, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (id, name) = (view.id.clone(), view.name.clone());
    let apply = on.clone();
    let menu_on = on.clone();
    let apply_id = id.clone();
    let pinned = is_pinned(&id);
    let menu_name = name.clone();
    let base = h_flex()
        .id(SharedString::from(format!("{prefix}-view-{id}")))
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(name.clone()))
        .flex_none()
        .px_3()
        .h_7()
        .rounded_full()
        .border_1()
        .border_color(if selected { theme.secondary } else { theme.border })
        .tab_index(0)
        .cursor_pointer()
        .text(Text::Sm, cx)
        .when(selected, |tab| tab.bg(theme.secondary).text_color(theme.secondary_foreground))
        .when(!selected, |tab| tab.text_color(theme.muted_foreground).hover(|style| style.bg(theme.secondary)))
        .on_click(move |_, window, cx| apply(QuickEdit::Apply(apply_id.clone()), window, cx))
        .child(SharedString::from(name));
    if !pinned {
        return base.into_any_element();
    }
    base.context_menu(move |menu, _, _| {
        let (rename_on, remove_on) = (menu_on.clone(), menu_on.clone());
        let (rename_id, remove_id, current) = (id.clone(), id.clone(), menu_name.clone());
        menu.item(PopupMenuItem::new("Rename…").icon(icon(IconName::Pencil, IconSize::Sm)).on_click(
            move |_, window, cx| {
                rename(rename_id.clone(), current.clone(), rename_on.clone(), window, cx);
            },
        ))
        .separator()
        .item(
            PopupMenuItem::new("Delete view")
                .icon(icon(IconName::Trash, IconSize::Sm))
                .danger()
                .on_click(move |_, window, cx| remove_on(QuickEdit::Remove(remove_id.clone()), window, cx)),
        )
    })
    .into_any_element()
}

/// Asks for a view's new name.
fn rename(id: String, name: String, on: OnQuick, window: &mut Window, cx: &mut App) {
    let input = cx.new(|cx| InputState::new(window, cx).default_value(name));
    let focused = std::cell::Cell::new(false);
    window.open_dialog(cx, move |dialog, window, cx| {
        if !focused.replace(true) {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        let (on, id, value) = (on.clone(), id.clone(), input.clone());
        dialog
            .title("Rename view")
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

    fn default(id: &str, layout: ViewLayout) -> QuickFilter {
        let mut filters = FilterSet::default();
        filters.toggle("status", id);
        QuickFilter { id: id.into(), name: id.to_uppercase(), filters, layout }
    }

    fn ids(state: &QuickFilters, defaults: &[QuickFilter]) -> Vec<String> {
        merged(state, defaults).into_iter().map(|item| item.id).collect()
    }

    #[test]
    fn the_apps_views_keep_their_own_filters_and_the_layout_saved() {
        let defaults = [default("a", ViewLayout::Board), default("b", ViewLayout::List)];
        let mut state = QuickFilters::default();
        assert_eq!(ids(&state, &defaults), ["a", "b"]);
        edit(&mut state, &defaults, "a", &QuickEdit::SetLayout("b".into(), ViewLayout::Board));
        // A name or filters saved for one of the app's views are the app's.
        state.items[1].name = "Mine".into();
        state.items[1].filters = FilterSet::default();
        let more = [default("a", ViewLayout::Board), default("b", ViewLayout::List), default("c", ViewLayout::List)];
        let items = merged(&state, &more);
        assert_eq!(items.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!((items[1].name.as_str(), items[1].layout), ("B", ViewLayout::Board));
        assert_eq!(items[1].filters, more[1].filters);
        assert_eq!(items[2].layout, ViewLayout::List);
    }

    #[test]
    fn applying_shows_a_view_and_the_apps_cant_be_deleted_or_renamed() {
        let defaults = [default("a", ViewLayout::Board), default("b", ViewLayout::List)];
        let mut state = QuickFilters::default();
        edit(&mut state, &defaults, "a", &QuickEdit::Apply("b".into()));
        edit(&mut state, &defaults, "a", &QuickEdit::Apply("b".into()));
        assert_eq!(active(&state, &merged(&state, &defaults)).map(|item| item.id.as_str()), Some("b"));
        edit(&mut state, &defaults, "a", &QuickEdit::Apply("nope".into()));
        assert_eq!(state.active.as_deref(), Some("b"));
        edit(&mut state, &defaults, "a", &QuickEdit::Remove("b".into()));
        edit(&mut state, &defaults, "a", &QuickEdit::Rename("b".into(), "Other".into()));
        assert_eq!(ids(&state, &defaults), ["a", "b"]);
        assert_eq!(merged(&state, &defaults)[1].name, "B");
    }

    #[test]
    fn saved_views_are_added_renamed_and_deleted() {
        let defaults = [default("a", ViewLayout::Board)];
        let mut state = QuickFilters::default();
        let first =
            pin(&mut state, &defaults, "Urgent".into(), default("x", ViewLayout::Board).filters, ViewLayout::List);
        let second =
            pin(&mut state, &defaults, "Mine".into(), default("y", ViewLayout::Board).filters, ViewLayout::Board);
        assert_eq!((first.as_str(), second.as_str()), ("pin-1", "pin-2"));
        assert_eq!(state.active.as_deref(), Some("pin-2"));
        assert_eq!(ids(&state, &defaults), ["a", "pin-1", "pin-2"]);
        edit(&mut state, &defaults, "a", &QuickEdit::Rename(first.clone(), " Hot ".into()));
        assert_eq!(merged(&state, &defaults)[1].name, "Hot");
        assert_eq!(merged(&state, &defaults)[1].layout, ViewLayout::List);
        edit(&mut state, &defaults, "a", &QuickEdit::Remove(second));
        assert_eq!((ids(&state, &defaults), state.active.as_deref()), (vec!["a".into(), "pin-1".into()], Some("a")));
        assert_eq!(pin(&mut state, &defaults, "Again".into(), FilterSet::default(), ViewLayout::Board), "pin-2");
    }
}
