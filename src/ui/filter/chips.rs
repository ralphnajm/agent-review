//! The filters set on a list, as a row of chips under its header: "Assignee
//! is Me ×", and Clear. Nothing shows when no filter is set.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, App, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex};

use super::{Choice, Clause, Edit, Field, FilterSet, Kind, value_label};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};

/// What changes a list's filters.
pub type OnEdit = Rc<dyn Fn(Edit, &mut Window, &mut App)>;

/// The words between a field and its values: "is", "is not", "is any of"…
pub fn operator(field: &Field, clause: &Clause) -> &'static str {
    let several = clause.values.len() > 1;
    match (field.kind, clause.negate, several) {
        (Kind::Choices, false, false) => "is",
        (Kind::Choices, true, false) => "is not",
        (Kind::Choices, false, true) => "is any of",
        (Kind::Choices, true, true) => "is none of",
        (Kind::Dates, false, _) => "in",
        (Kind::Dates, true, _) => "not in",
        (Kind::Text, false, _) => "contains",
        (Kind::Text, true, _) => "doesn't contain",
        (Kind::Toggle, _, _) => "",
    }
}

/// A clause's values as a chip shows them: two, then how many more.
pub fn values_text(field: &Field, clause: &Clause, choices: &[Choice]) -> String {
    let labels: Vec<String> = clause.values.iter().map(|value| value_label(field, value, choices)).collect();
    match labels.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [first, second] => format!("{first}, {second}"),
        [first, second, rest @ ..] => format!("{first}, {second} +{}", rest.len()),
    }
}

/// The chips of `set`, or nothing when it's empty. `id` keeps the elements
/// of two lists apart.
pub fn chips(
    id: &str,
    fields: &[Field],
    set: &FilterSet,
    choices: &HashMap<&'static str, Vec<Choice>>,
    on_edit: &OnEdit,
    cx: &App,
) -> Option<AnyElement> {
    if set.is_empty() {
        return None;
    }
    let theme = cx.theme();
    let chips = set.clauses.iter().enumerate().filter_map(|(index, clause)| {
        let field = fields.iter().find(|field| field.key == clause.field)?;
        let shown = choices.get(field.key).map_or(&[][..], Vec::as_slice);
        let (negate, remove) = (on_edit.clone(), on_edit.clone());
        let key = field.key.to_owned();
        let remove_key = key.clone();
        let label = if field.kind == Kind::Toggle && clause.negate {
            format!("Not {}", field.label.to_lowercase())
        } else {
            field.label.to_owned()
        };
        Some(
            h_flex()
                .id(SharedString::from(format!("{id}-chip-{index}")))
                .h_6()
                .pl_2()
                .gap_1()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary)
                .text(Text::Sm, cx)
                .child(icon(field.icon, IconSize::Sm).text_color(theme.muted_foreground))
                .child(div().text_color(theme.muted_foreground).child(SharedString::from(label)))
                .when(field.kind != Kind::Toggle, |chip| {
                    chip.child(
                        div()
                            .id(SharedString::from(format!("{id}-chip-op-{index}")))
                            .rounded_sm()
                            .px_0p5()
                            .text_color(theme.muted_foreground)
                            .cursor_pointer()
                            .hover(|style| style.text_color(theme.foreground))
                            .on_click(move |_, window, cx| negate(Edit::Negate(key.clone()), window, cx))
                            .child(operator(field, clause)),
                    )
                    .child(div().max_w_48().truncate().child(SharedString::from(values_text(field, clause, shown))))
                })
                .child(
                    div()
                        .id(SharedString::from(format!("{id}-chip-remove-{index}")))
                        .h_full()
                        .px_1()
                        .flex()
                        .items_center()
                        .rounded_r_md()
                        .cursor_pointer()
                        .text_color(theme.muted_foreground)
                        .hover(|style| style.bg(theme.accent).text_color(theme.foreground))
                        .on_click(move |_, window, cx| remove(Edit::Remove(remove_key.clone()), window, cx))
                        .child(icon(IconName::X, IconSize::Sm)),
                ),
        )
    });
    let clear = on_edit.clone();
    Some(
        h_flex()
            .flex_wrap()
            .gap_1()
            .children(chips)
            .child(
                Button::new(SharedString::from(format!("{id}-clear")))
                    .label("Clear")
                    .ghost()
                    .small()
                    .on_click(move |_, window, cx| clear(Edit::Clear, window, cx)),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: Field =
        Field { key: "status", label: "Status", icon: IconName::Circle, kind: Kind::Choices, group: 0 };

    #[test]
    fn chips_read_as_sentences() {
        let choices: Vec<Choice> = ["Backlog", "To do", "Done"]
            .iter()
            .map(|label| Choice::new(label.to_lowercase(), *label, super::super::Mark::None))
            .collect();
        let mut clause = Clause { field: "status".into(), values: vec!["done".into()], negate: false };
        assert_eq!((operator(&STATUS, &clause), values_text(&STATUS, &clause, &choices).as_str()), ("is", "Done"));
        clause.negate = true;
        clause.values = vec!["backlog".into(), "to do".into(), "done".into()];
        assert_eq!(operator(&STATUS, &clause), "is none of");
        assert_eq!(values_text(&STATUS, &clause, &choices), "Backlog, To do +1");
    }
}
