//! The filter menu, behind one filter button: "Add filter…" to search, the
//! fields in groups, and each field's submenu beside it with its own search
//! and checkboxes (presets and a custom range for dates, a box for text).
//! Typing in "Add filter…" finds fields and their values at once.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Backspace, Enter, Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_component::popover::Popover;
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use super::chips::OnEdit;
use super::{Choice, DATE_PRESETS, Edit, Field, FilterSet, Kind, Mark, ON, Tone, custom_days, custom_range};
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};

const PANEL_WIDTH: f32 = 248.;
const LIST_HEIGHT: f32 = 480.;
/// Values listed at most when "Add filter…" finds them across fields.
const MAX_FOUND: usize = 40;

/// What the menu shows: the list's fields, each field's choices, the filters set.
pub struct MenuData {
    pub fields: Vec<Field>,
    pub choices: HashMap<&'static str, Vec<Choice>>,
    pub set: FilterSet,
    /// Whether "Save as new view" is offered (when filters are set).
    pub pin: bool,
}

/// Reads the menu's data from the list's owner as it draws.
pub type Source = Rc<dyn Fn(&App) -> Option<MenuData>>;

/// A row of the menu or a submenu, which a click or Enter acts on.
#[derive(Debug, Clone)]
enum Row {
    Field(Field),
    /// A value; `found` when listed under "Add filter…", with its field's name.
    Choice {
        field: Field,
        choice: Choice,
        found: bool,
    },
    Date {
        field: Field,
        value: &'static str,
        label: &'static str,
    },
    Custom,
    Pin,
}

pub struct FilterMenu {
    id: SharedString,
    source: Source,
    on_edit: OnEdit,
    open: bool,
    /// What had the keyboard before the menu took it, to give it back on closing.
    before: Option<gpui::FocusHandle>,
    query: Entity<InputState>,
    search: Entity<InputState>,
    text: Entity<InputState>,
    from: Entity<InputState>,
    to: Entity<InputState>,
    /// The field whose submenu is open.
    field: Option<Field>,
    /// Whether the dates submenu shows its custom range.
    custom: bool,
    /// The row picked with the arrow keys, in the submenu while one is open.
    highlight: usize,
    _subscriptions: Vec<Subscription>,
}

impl FilterMenu {
    pub fn new(
        id: impl Into<SharedString>,
        source: Source,
        on_edit: OnEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = |placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = SharedString::from(placeholder.to_owned());
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let query = input("Add filter…", window, cx);
        let search = input("Filter…", window, cx);
        let text = input("Contains…", window, cx);
        let from = input("From 2026-01-31", window, cx);
        let to = input("To 2026-12-31", window, cx);
        let reset = |this: &mut Self, _: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>| {
            if matches!(event, InputEvent::Change) {
                this.highlight = 0;
                cx.notify();
            }
        };
        let subscriptions = vec![
            cx.subscribe(&query, reset),
            cx.subscribe(&search, reset),
            cx.subscribe_in(&text, window, |this, input, event: &InputEvent, window, cx| {
                if let (InputEvent::Change, Some(field)) = (event, this.field) {
                    let value = input.read(cx).value().trim().to_owned();
                    let value = (!value.is_empty()).then_some(value);
                    (this.on_edit)(Edit::Set { field: field.key.to_owned(), value }, window, cx);
                }
            }),
        ];
        Self {
            id: id.into(),
            source,
            on_edit,
            open: false,
            before: None,
            query,
            search,
            text,
            from,
            to,
            field: None,
            custom: false,
            highlight: 0,
            _subscriptions: subscriptions,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the menu on "Add filter…", empty.
    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open {
            self.before = window.focused(cx);
        }
        self.open = true;
        self.field = None;
        self.custom = false;
        self.highlight = 0;
        self.query.update(cx, |input, cx| input.set_value("", window, cx));
        let query = self.query.clone();
        window.defer(cx, move |window, cx| query.update(cx, |input, cx| input.focus(window, cx)));
        cx.notify();
    }

    /// Closes the menu as the view moves on elsewhere, leaving the keyboard where it is.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.field = None;
        self.before = None;
        cx.notify();
    }

    /// Closes the menu, giving the keyboard back to what had it before, so
    /// the view's keys (such as N on the board) work again at once.
    pub fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = false;
        self.field = None;
        if let Some(before) = self.before.take() {
            before.focus(window, cx);
        }
        cx.notify();
    }

    /// Opens `field`'s submenu, with `search` typed in its search (for screenshots).
    pub fn open_field(&mut self, key: &str, search: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = (self.source)(cx).and_then(|data| data.fields.into_iter().find(|field| field.key == key))
        else {
            return;
        };
        self.enter(field, window, cx);
        self.search.update(cx, |input, cx| input.set_value(search.to_owned(), window, cx));
    }

    fn enter(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        if field.kind == Kind::Toggle {
            (self.on_edit)(Edit::Toggle { field: field.key.to_owned(), value: ON.to_owned() }, window, cx);
            return;
        }
        let set = (self.source)(cx).map_or_default(|data| data.set);
        let value = set.clause(field.key).and_then(|clause| clause.values.first().cloned()).unwrap_or_default();
        self.field = Some(field);
        self.highlight = 0;
        self.search.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(format!("{}…", field.label), window, cx);
        });
        let (from, to) = custom_days(&value).unwrap_or_default();
        self.custom = !from.is_empty() || !to.is_empty();
        let (from, to) = (from.to_owned(), to.to_owned());
        self.from.update(cx, |input, cx| input.set_value(from, window, cx));
        self.to.update(cx, |input, cx| input.set_value(to, window, cx));
        let focus = match field.kind {
            Kind::Text => {
                self.text.update(cx, |input, cx| input.set_value(value, window, cx));
                self.text.clone()
            }
            _ => self.search.clone(),
        };
        focus.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.field.take() else { return };
        let data = (self.source)(cx);
        self.highlight = data
            .map(|data| self.main_rows(&data, cx))
            .and_then(|rows| rows.iter().position(|row| matches!(row, Row::Field(known) if known.key == field.key)))
            .unwrap_or_default();
        self.query.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn main_rows(&self, data: &MenuData, cx: &App) -> Vec<Row> {
        let query = self.query.read(cx).value().trim().to_lowercase();
        if query.is_empty() {
            let mut rows: Vec<Row> = data.fields.iter().copied().map(Row::Field).collect();
            if data.pin && !data.set.is_empty() {
                rows.push(Row::Pin);
            }
            return rows;
        }
        let words: Vec<&str> = query.split_whitespace().collect();
        let found = |text: &str| {
            let text = text.to_lowercase();
            words.iter().all(|word| text.contains(word))
        };
        let mut rows: Vec<Row> =
            data.fields.iter().filter(|field| found(field.label)).copied().map(Row::Field).collect();
        let values = data
            .fields
            .iter()
            .filter(|field| field.kind == Kind::Choices)
            .flat_map(|field| {
                data.choices
                    .get(field.key)
                    .into_iter()
                    .flatten()
                    .filter(|choice| found(&choice.label))
                    .map(|choice| Row::Choice { field: *field, choice: choice.clone(), found: true })
            })
            .take(MAX_FOUND);
        rows.extend(values);
        rows
    }

    fn sub_rows(&self, field: &Field, data: &MenuData, cx: &App) -> Vec<Row> {
        match field.kind {
            Kind::Choices => {
                let query = self.search.read(cx).value().trim().to_lowercase();
                data.choices
                    .get(field.key)
                    .into_iter()
                    .flatten()
                    .filter(|choice| query.split_whitespace().all(|word| choice.label.to_lowercase().contains(word)))
                    .map(|choice| Row::Choice { field: *field, choice: choice.clone(), found: false })
                    .collect()
            }
            Kind::Dates => DATE_PRESETS
                .iter()
                .map(|(value, label)| Row::Date { field: *field, value, label })
                .chain([Row::Custom])
                .collect(),
            Kind::Text | Kind::Toggle => Vec::new(),
        }
    }

    fn rows(&self, cx: &App) -> Vec<Row> {
        let Some(data) = (self.source)(cx) else { return Vec::new() };
        match &self.field {
            Some(field) => self.sub_rows(field, &data, cx),
            None => self.main_rows(&data, cx),
        }
    }

    fn activate(&mut self, row: Row, window: &mut Window, cx: &mut Context<Self>) {
        match row {
            Row::Field(field) => self.enter(field, window, cx),
            Row::Choice { field, choice, .. } => {
                (self.on_edit)(Edit::Toggle { field: field.key.to_owned(), value: choice.value }, window, cx);
            }
            Row::Date { field, value, .. } => {
                let set = (self.source)(cx).map_or_default(|data| data.set);
                let value = (!set.has(field.key, value)).then(|| value.to_owned());
                self.custom = false;
                (self.on_edit)(Edit::Set { field: field.key.to_owned(), value }, window, cx);
            }
            Row::Custom => {
                self.custom = !self.custom;
                if self.custom {
                    self.from.update(cx, |input, cx| input.focus(window, cx));
                }
            }
            Row::Pin => {
                (self.on_edit)(Edit::Pin, window, cx);
                self.hide(window, cx);
            }
        }
        cx.notify();
    }

    fn apply_custom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.field else { return };
        let (from, to) = (self.from.read(cx).value().to_string(), self.to.read(cx).value().to_string());
        if let Some(value) = custom_range(&from, &to) {
            (self.on_edit)(Edit::Set { field: field.key.to_owned(), value: Some(value) }, window, cx);
        }
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let count = self.rows(cx).len();
        if count == 0 {
            return;
        }
        self.highlight = self.highlight.saturating_add_signed(by).min(count - 1);
        cx.notify();
    }

    fn on_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dates_focused =
            [&self.from, &self.to].iter().any(|input| input.read(cx).focus_handle(cx).is_focused(window));
        if dates_focused {
            self.apply_custom(window, cx);
            return;
        }
        if self.field.is_some_and(|field| field.kind == Kind::Text) {
            self.leave(window, cx);
            return;
        }
        if let Some(row) = self.rows(cx).get(self.highlight).cloned() {
            self.activate(row, window, cx);
        }
    }

    fn on_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.field.is_some() {
            self.leave(window, cx);
        } else {
            self.hide(window, cx);
        }
    }

    fn on_backspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let in_search = self.search.read(cx).focus_handle(cx).is_focused(window);
        if self.field.is_some() && in_search && self.search.read(cx).value().is_empty() {
            self.leave(window, cx);
        } else {
            cx.propagate();
        }
    }

    fn render_row(&self, index: usize, row: &Row, picked: bool, set: &FilterSet, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let in_sub = self.field.is_some() && !matches!(row, Row::Field(_) | Row::Pin);
        let highlighted = self.highlight == index && in_sub == self.field.is_some();
        let open = matches!(row, Row::Field(field) if self.field.is_some_and(|open| open.key == field.key));
        let id = SharedString::from(format!("{}-{}-{index}", self.id, if in_sub { "sub" } else { "row" }));
        let clicked = row.clone();
        // What a screen reader (and a steps file) calls it: a choice with its field.
        let name: SharedString = match row {
            Row::Choice { field, choice, .. } => format!("{}: {}", field.label, choice.label).into(),
            _ => SharedString::default(),
        };
        let (lead, label, trail): (AnyElement, SharedString, Option<AnyElement>) = match row {
            Row::Field(field) => {
                let count = set.clause(field.key).map_or(0, |clause| clause.values.len());
                let trail = match field.kind {
                    Kind::Toggle => checkbox(set.has(field.key, ON), cx).into_any_element(),
                    _ => h_flex()
                        .gap_1()
                        .when(count > 0, |this| {
                            this.child(
                                div()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.primary)
                                    .child(SharedString::from(count.to_string())),
                            )
                        })
                        .child(icon(IconName::ChevronRight, IconSize::Sm).text_color(theme.muted_foreground))
                        .into_any_element(),
                };
                (field_icon(field.icon, cx), field.label.into(), Some(trail))
            }
            Row::Choice { field, choice, found } => {
                let label = if *found { format!("{} · {}", field.label, choice.label) } else { choice.label.clone() };
                let mark = mark(choice.mark, cx);
                let lead = h_flex()
                    .gap_2()
                    .when(choice.nested && !found, gpui::Styled::pl_4)
                    .child(checkbox(picked, cx))
                    .children(mark)
                    .into_any_element();
                let count = (choice.count > 0).then(|| {
                    div()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(choice.count.to_string()))
                        .into_any_element()
                });
                (lead, label.into(), count)
            }
            Row::Date { label, .. } => (checkbox(picked, cx).into_any_element(), (*label).into(), None),
            Row::Custom => (
                field_icon(IconName::CalendarDays, cx),
                "Custom range…".into(),
                Some(
                    icon(if self.custom { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm)
                        .text_color(theme.muted_foreground)
                        .into_any_element(),
                ),
            ),
            Row::Pin => (field_icon(IconName::Plus, cx), "Save as new view".into(), None),
        };
        let name = if name.is_empty() { label.clone() } else { name };
        h_flex()
            .id(id)
            .role(gpui::Role::MenuItem)
            .aria_label(name)
            .mx_1()
            .px_2()
            .h_8()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .text(Text::Sm, cx)
            .when(open, |this| this.bg(theme.secondary))
            .when(highlighted, |this| this.bg(theme.accent))
            .hover(|style| style.bg(theme.accent))
            .on_click(cx.listener(move |this, _, window, cx| {
                if !in_sub && this.field.is_some() {
                    this.field = None;
                }
                this.highlight = index;
                this.activate(clicked.clone(), window, cx);
            }))
            .child(lead)
            .child(div().flex_1().min_w_0().truncate().child(label))
            .children(trail)
            .into_any_element()
    }

    fn render_main(&self, data: &MenuData, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let rows = self.main_rows(data, cx);
        let searching = !self.query.read(cx).value().trim().is_empty();
        let mut list = Vec::new();
        let mut group = None;
        for (index, row) in rows.iter().enumerate() {
            let starts_group = match row {
                Row::Field(field) if !searching => group.replace(field.group).is_some_and(|last| last != field.group),
                Row::Pin => true,
                _ => false,
            };
            if starts_group {
                list.push(separator(cx));
            }
            let picked = match row {
                Row::Choice { field, choice, .. } => data.set.has(field.key, &choice.value),
                _ => false,
            };
            list.push(self.render_row(index, row, picked, &data.set, cx));
        }
        let empty = list.is_empty();
        v_flex()
            .w(px(PANEL_WIDTH))
            .py_1()
            .child(
                div().px_1().child(
                    Input::new(&self.query).appearance(false).suffix(
                        div()
                            .px_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(theme.border)
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child("F"),
                    ),
                ),
            )
            .child(separator(cx))
            .child(
                v_flex()
                    .id(SharedString::from(format!("{}-list", self.id)))
                    .max_h(px(LIST_HEIGHT))
                    .overflow_y_scroll()
                    .when(empty, |this| {
                        this.child(
                            div()
                                .px_3()
                                .py_2()
                                .text(Text::Sm, cx)
                                .text_color(theme.muted_foreground)
                                .child("No filters"),
                        )
                    })
                    .children(list),
            )
            .into_any_element()
    }

    fn render_sub(&self, field: Field, data: &MenuData, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let rows = self.sub_rows(&field, data, cx);
        let empty = rows.is_empty() && field.kind == Kind::Choices;
        let list: Vec<AnyElement> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let picked = match row {
                    Row::Choice { choice, .. } => data.set.has(field.key, &choice.value),
                    Row::Date { value, .. } => data.set.has(field.key, value),
                    _ => false,
                };
                self.render_row(index, row, picked, &data.set, cx)
            })
            .collect();
        let header = match field.kind {
            Kind::Text => Input::new(&self.text).appearance(false).cleanable(true),
            _ => Input::new(&self.search).appearance(false),
        };
        let custom = (field.kind == Kind::Dates && self.custom).then(|| {
            v_flex()
                .px_2()
                .pb_1()
                .gap_1()
                .child(Input::new(&self.from).small())
                .child(Input::new(&self.to).small())
                .child(
                    Button::new(SharedString::from(format!("{}-apply-range", self.id)))
                        .label("Apply")
                        .small()
                        .primary()
                        .on_click(cx.listener(|this, _, window, cx| this.apply_custom(window, cx))),
                )
        });
        v_flex()
            .w(px(PANEL_WIDTH))
            .py_1()
            .border_r_1()
            .border_color(theme.border)
            .child(div().px_1().child(header))
            .when(field.kind != Kind::Text, |this| this.child(separator(cx)))
            .child(
                v_flex()
                    .id(SharedString::from(format!("{}-sub-list", self.id)))
                    .max_h(px(LIST_HEIGHT))
                    .overflow_y_scroll()
                    .when(empty, |this| {
                        this.child(
                            div()
                                .px_3()
                                .py_2()
                                .text(Text::Sm, cx)
                                .text_color(theme.muted_foreground)
                                .child("No matches"),
                        )
                    })
                    .children(list),
            )
            .children(custom)
            .into_any_element()
    }
}

impl Render for FilterMenu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(data) = (self.source)(cx) else { return div().into_any_element() };
        let main = self.render_main(&data, cx);
        let sub = self.field.map(|field| self.render_sub(field, &data, cx));
        h_flex()
            .items_start()
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| this.step(-1, cx)))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| this.step(1, cx)))
            .capture_action(cx.listener(|this, _: &Enter, window, cx| this.on_enter(window, cx)))
            .capture_action(cx.listener(|this, _: &Escape, window, cx| this.on_escape(window, cx)))
            .capture_action(cx.listener(|this, _: &Backspace, window, cx| this.on_backspace(window, cx)))
            .children(sub)
            .child(main)
            .into_any_element()
    }
}

/// The filter button, which opens `menu` below it; `anchor` is the menu's
/// corner at the button. Shown selected while filters are set.
pub fn filter_button(
    id: &str,
    menu: &Entity<FilterMenu>,
    filtered: bool,
    anchor: gpui::Anchor,
    cx: &App,
) -> impl IntoElement + use<> {
    let open = menu.read(cx).is_open();
    let (toggle, content) = (menu.clone(), menu.clone());
    let focus = menu.read(cx).query.read(cx).focus_handle(cx);
    Popover::new(SharedString::from(format!("{id}-popover")))
        .anchor(anchor)
        .p_0()
        .open(open)
        .track_focus(&focus)
        .on_open_change(move |open, window, cx| {
            toggle.update(cx, |menu, cx| if *open { menu.show(window, cx) } else { menu.hide(window, cx) });
        })
        .trigger(
            Button::new(SharedString::from(id.to_owned()))
                .icon(icon(IconName::ListFilter, IconSize::Md))
                .ghost()
                .small()
                .tooltip("Filter (F)")
                .selected(filtered),
        )
        .content(move |_, _, _| content.clone())
}

fn separator(cx: &App) -> AnyElement {
    div().my_1().h_px().w_full().bg(cx.theme().border).into_any_element()
}

fn field_icon(glyph: IconName, cx: &App) -> AnyElement {
    icon(glyph, IconSize::Md).text_color(cx.theme().muted_foreground).into_any_element()
}

fn checkbox(checked: bool, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    div()
        .size(IconSize::Md.px())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .map(|this| {
            if checked {
                this.bg(theme.primary).border_color(theme.primary).text_color(theme.primary_foreground)
            } else {
                this.border_color(theme.input)
            }
        })
        .when(checked, |this| this.child(icon(IconName::Check, IconSize::Sm)))
}

/// A choice's mark, in its tone.
pub fn mark(mark: Mark, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    match mark {
        Mark::None => None,
        Mark::Agent(kind) => Some(agent_icon(kind).size(IconSize::Md.px()).into_any_element()),
        Mark::Host(host) => Some(
            crate::ui::assets::host_icon(host)
                .size(IconSize::Md.px())
                .text_color(theme.muted_foreground)
                .into_any_element(),
        ),
        Mark::Icon(glyph, tone) => {
            let color = match tone {
                Tone::Muted => theme.muted_foreground,
                Tone::Accent => theme.primary,
                Tone::Warning => theme.warning,
                Tone::Danger => theme.danger,
                Tone::Success => theme.success,
            };
            Some(icon(glyph, IconSize::Md).text_color(color).into_any_element())
        }
    }
}
