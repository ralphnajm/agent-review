//! Search the open transcript, including the rendered text of Markdown replies.

use std::{collections::BTreeMap, ops::Range};

use gpui::{
    App, AppContext as _, Context, ElementId, Entity, FocusHandle, Focusable as _, HighlightStyle, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Styled as _, Subscription, Window, div, px,
};
use gpui_base::SelectableText;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::text::{RangeHighlight, RenderedText, TextViewState};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex};
use regex::{Regex, RegexBuilder};

use crate::runner::AppPrompt;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::transcript::Item;

use super::{COLUMN, ChatView, fold, links};
use crate::runner::ThreadRunner;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Text,
    Hint,
}

#[derive(Clone, PartialEq, Eq)]
struct Match {
    item: usize,
    part: Part,
    range: Range<usize>,
}

struct Document {
    state: Entity<TextViewState>,
    rendered: RenderedText,
    highlights: Vec<RangeHighlight>,
    _parsed: Subscription,
}

pub(super) struct Find {
    input: Entity<InputState>,
    previous_focus: Option<FocusHandle>,
    matcher: Option<Regex>,
    documents: BTreeMap<usize, Document>,
    matches: Vec<Match>,
    current: usize,
    _input: Subscription,
}

fn matcher(query: &str) -> Option<Regex> {
    if query.is_empty() {
        return None;
    }
    RegexBuilder::new(&regex::escape(query)).case_insensitive(true).build().ok()
}

fn color(active: bool, cx: &App) -> Hsla {
    cx.theme().warning.opacity(if active { 0.55 } else { 0.26 })
}

impl ChatView {
    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_open {
            self.panel.update(cx, super::FilesPanel::close);
        }
        if let Some(find) = &self.find {
            find.input.read(cx).focus_handle(cx).focus(window, cx);
            return;
        }
        // The whole thread is searched: what's earlier comes to hand first.
        self.runner.update(cx, ThreadRunner::load_all);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in thread"));
        let input_events = cx.subscribe_in(&input, window, |this, input, event, _, cx| match event {
            InputEvent::Change => {
                if let Some(find) = &mut this.find {
                    find.matcher = matcher(&input.read(cx).value());
                }
                if this.find.as_ref().is_some_and(|find| find.documents.is_empty() || find.matcher.is_none()) {
                    this.update_find_documents(0, true, cx);
                } else {
                    this.refresh_find(true, cx);
                }
            }
            InputEvent::PressEnter { shift, secondary: false } => this.step_find(*shift, cx),
            _ => {}
        });
        let previous_focus = window.focused(cx);
        self.find = Some(Find {
            input: input.clone(),
            previous_focus,
            matcher: None,
            documents: BTreeMap::new(),
            matches: Vec::new(),
            current: 0,
            _input: input_events,
        });
        input.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(find) = self.find.take() else { return false };
        if let Some(hit) = find.matches.get(find.current) {
            self.remeasure_find_item(hit.item, cx);
        }
        if let Some(focus) = find.previous_focus {
            focus.focus(window, cx);
        } else {
            self.focus_input(window, cx);
        }
        cx.notify();
        true
    }

    /// Only keep rich-text documents while a search is active. The same parser and
    /// document are used for matching, drawing highlights, and revealing a hit.
    pub(super) fn update_find_documents(&mut self, first: usize, restart: bool, cx: &mut Context<Self>) {
        let Some(find) = &self.find else { return };
        if find.matcher.is_none() {
            if let Some(find) = &mut self.find {
                find.documents.clear();
            }
            self.refresh_find(restart, cx);
            return;
        }
        let folder = self.folder.read(cx);
        let keys = crate::tasks::hosted_keys(cx);
        let items = &self.runner.read(cx).transcript.items;
        let count = items.len();
        let updates: Vec<_> = items
            .iter()
            .enumerate()
            .skip(first)
            .map(|(index, item)| {
                let markdown = match item {
                    Item::Agent { text, .. } => {
                        Some(links::link_markdown(text, folder.path(), |path| folder.has_file(path), &keys))
                    }
                    _ => None,
                };
                (index, markdown)
            })
            .collect();
        let Some(find) = &mut self.find else { return };
        find.documents.retain(|index, _| *index < count);
        for (index, text) in updates {
            match text {
                Some(text) => {
                    if let Some(document) = find.documents.get(&index) {
                        document.state.update(cx, |state, cx| state.set_text(&text, cx));
                    } else {
                        let state = cx.new(|cx| TextViewState::markdown(&text, cx));
                        let rendered = state.read(cx).rendered_text();
                        let parsed = cx.observe(&state, move |this, state, cx| {
                            let document = this.find.as_ref().and_then(|find| find.documents.get(&index));
                            if document.is_some_and(|doc| doc.rendered != state.read(cx).rendered_text()) {
                                this.refresh_find(false, cx);
                            }
                        });
                        find.documents
                            .insert(index, Document { state, rendered, highlights: Vec::new(), _parsed: parsed });
                    }
                }
                None => {
                    find.documents.remove(&index);
                }
            }
        }
        self.refresh_find(restart, cx);
    }

    fn refresh_find(&mut self, restart: bool, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        let previous = find.matches.get(find.current).cloned();
        find.matches.clear();
        if let Some(matcher) = &find.matcher {
            let items = &self.runner.read(cx).transcript.items;
            for (item, content) in items.iter().enumerate() {
                let mut add = |part, text: &str| {
                    find.matches.extend(matcher.find_iter(text).map(|result| Match {
                        item,
                        part,
                        range: result.range(),
                    }));
                };
                match content {
                    // Nothing shows of them to find.
                    content if super::items::hidden(content) => {}
                    // A line saying when the app had the agent go on shows none of the message.
                    Item::User { text, origin, .. } if AppPrompt::of(text, *origin).is_some() => {}
                    Item::Agent { .. } => {
                        if let Some(doc) = find.documents.get_mut(&item) {
                            doc.rendered = doc.state.read(cx).rendered_text();
                            add(Part::Text, doc.rendered.as_str());
                        }
                    }
                    Item::User { text, .. } | Item::Notice { text } => add(Part::Text, text),
                    Item::Thinking { text, .. } => add(Part::Text, text.trim()),
                    Item::Error { text, hint } => {
                        add(Part::Text, text);
                        if let Some(hint) = hint {
                            add(Part::Hint, hint);
                        }
                    }
                    Item::Tool(tool) => {
                        if let Some(output) = &tool.output {
                            add(Part::Text, output.trim_end());
                        }
                    }
                    // What the agent that went on was told, which its line opens to.
                    Item::FreshSession { handoff: Some(handoff), .. } => add(Part::Text, handoff.trim()),
                    Item::Compacted { .. } | Item::FreshSession { .. } => {}
                }
            }
        }
        find.current = if restart {
            0
        } else {
            previous.as_ref().and_then(|hit| find.matches.iter().position(|other| other == hit)).unwrap_or_default()
        };
        let reveal = restart || find.matches.get(find.current) != previous.as_ref();
        self.apply_find(previous.as_ref().map(|hit| hit.item), reveal, cx);
    }

    fn step_find(&mut self, backwards: bool, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        let Some(previous) = find.matches.get(find.current).map(|hit| hit.item) else { return };
        let count = find.matches.len();
        find.current = if backwards { (find.current + count - 1) % count } else { (find.current + 1) % count };
        self.apply_find(Some(previous), true, cx);
    }

    fn apply_find(&mut self, previous: Option<usize>, reveal: bool, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else { return };
        let active = find.matches.get(find.current).cloned();
        for (index, doc) in &mut find.documents {
            let first = find.matches.partition_point(|hit| hit.item < *index);
            let marks: Vec<_> = find.matches[first..]
                .iter()
                .take_while(|hit| hit.item == *index)
                .map(|hit| RangeHighlight::new(hit.range.clone(), color(Some(hit) == active.as_ref(), cx)))
                .collect();
            if marks != doc.highlights {
                doc.state.update(cx, |state, cx| {
                    let _ = state.set_range_highlights(marks.iter().cloned(), cx);
                });
                doc.highlights = marks;
            }
        }
        if reveal {
            if let Some(hit) = &active
                && let Some(doc) = find.documents.get(&hit.item)
            {
                doc.state.update(cx, |state, cx| {
                    let _ = state.reveal_range(hit.range.clone(), cx);
                });
            }
            let item = active.as_ref().map(|hit| hit.item);
            if previous != item {
                for changed in previous.into_iter().chain(item) {
                    self.remeasure_find_item(changed, cx);
                }
            }
            if let Some(hit) = active {
                self.scroller.update(cx, |scroller, cx| scroller.scroll_to_item(hit.item, cx));
            }
        }
        cx.notify();
    }

    fn remeasure_find_item(&self, index: usize, cx: &mut Context<Self>) {
        let transcript = self.transcript(cx);
        let mut group = fold::run_at(&transcript.items, index).unwrap_or(index..index + 1);
        // A match in a turn's closed work opens it.
        if let Some(worked) = super::worked::worked_at(&transcript.items, index, transcript.busy) {
            group = group.start.min(worked.range.start)..group.end.max(worked.range.end);
        }
        self.scroller.update(cx, |scroller, cx| scroller.remeasure_items(group, cx));
    }

    pub(super) fn find_document(&self, item: usize) -> Option<&Entity<TextViewState>> {
        self.find.as_ref()?.documents.get(&item).map(|doc| &doc.state)
    }

    pub(super) fn find_item(&self) -> Option<usize> {
        let find = self.find.as_ref()?;
        find.matches.get(find.current).map(|hit| hit.item)
    }

    pub(super) fn find_marks(&self, item: usize, part: Part, cx: &App) -> Vec<(Range<usize>, Hsla)> {
        let Some(find) = &self.find else { return Vec::new() };
        let start = find.matches.partition_point(|hit| hit.item < item);
        find.matches[start..]
            .iter()
            .take_while(|hit| hit.item == item)
            .enumerate()
            .filter(|(_, hit)| hit.part == part)
            .map(|(offset, hit)| (hit.range.clone(), color(start + offset == find.current, cx)))
            .collect()
    }

    pub(super) fn render_find(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let find = self.find.as_ref()?;
        let count = find.matches.len();
        let label = if count == 0 { "0 matches".to_owned() } else { format!("{} of {count}", find.current + 1) };
        let theme = cx.theme().clone();
        let step = |id, glyph, tooltip, backwards, cx: &mut Context<Self>| {
            Button::new(id)
                .icon(icon(glyph, IconSize::Sm))
                .small()
                .ghost()
                .tooltip(tooltip)
                .disabled(count == 0)
                .on_click(cx.listener(move |this, _, _, cx| this.step_find(backwards, cx)))
        };
        Some(
            div()
                .flex_none()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .w_full()
                        .max_w(px(COLUMN))
                        .mx_auto()
                        .px_4()
                        .py_2()
                        .gap_1()
                        .key_context("ChatFind")
                        .on_action(cx.listener(|this, _: &crate::ui::DismissFind, window, cx| {
                            this.close_find(window, cx);
                        }))
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&find.input)
                                    .small()
                                    .prefix(icon(IconName::Search, IconSize::Sm).text_color(theme.muted_foreground)),
                            ),
                        )
                        .child(
                            div().flex_none().px_1().text(Text::Sm, cx).text_color(theme.muted_foreground).child(label),
                        )
                        .child(step("previous-hit", IconName::ChevronUp, "Previous match (Shift+Enter)", true, cx))
                        .child(step("next-hit", IconName::ChevronDown, "Next match (Enter)", false, cx))
                        .child(
                            Button::new("close-find")
                                .icon(icon(IconName::X, IconSize::Sm))
                                .small()
                                .ghost()
                                .tooltip("Close find (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_find(window, cx);
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}

pub(super) fn text(
    id: impl Into<ElementId>,
    value: &str,
    item: usize,
    part: Part,
    view: &Entity<ChatView>,
    cx: &App,
) -> SelectableText {
    styled_text(id, value, Vec::new(), item, part, view, cx)
}

/// [`text`] with `styles` (syntax highlights) under the matches.
pub(super) fn styled_text(
    id: impl Into<ElementId>,
    value: &str,
    styles: Vec<(Range<usize>, HighlightStyle)>,
    item: usize,
    part: Part,
    view: &Entity<ChatView>,
    cx: &App,
) -> SelectableText {
    let chat = view.read(cx);
    let marks =
        chat.find_marks(item, part, cx).into_iter().filter(|(range, _)| value.get(range.clone()).is_some()).map(
            |(range, background)| (range, HighlightStyle { background_color: Some(background), ..Default::default() }),
        );
    let mut rendered = SelectableText::new(id, value.to_owned()).highlights(gpui::combine_highlights(styles, marks));
    if let Some(find) = &chat.find
        && let Some(hit) = find.matches.get(find.current)
        && hit.item == item
        && hit.part == part
        && value.get(hit.range.clone()).is_some()
    {
        rendered = rendered.reveal_range(hit.range.clone());
    }
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_literal_unicode_text_with_original_byte_offsets() {
        let original = "A [Å] and [å]";
        let matcher = matcher("[å]").unwrap();
        let found: Vec<_> = matcher.find_iter(original).map(|hit| &original[hit.range()]).collect();
        assert_eq!(found, ["[Å]", "[å]"]);
        assert!(super::matcher("").is_none());
    }
}
