//! Mentions on a ticket's page ([`ar_tasks::mentions`]): typing `@` in its
//! comment box offers the operator and the bots, and what is picked becomes
//! a chip, kept in the comment as a link to the party. Comments show their
//! mentions as chips with the party's name now, which lead to them. Moving
//! a ticket to Blocked opens the comment box with `@` ready: sending it
//! blocks the ticket on whoever it mentions, and the ticket shows whom it
//! waits on.
//!
//! Typing `#` in the comment box or the description offers the tickets and
//! reviews instead, and what is picked is written as its id (`AH-12`,
//! `CR-3`), plain text that shows as a link.

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, ElementId, Entity, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{
    Enter, Escape, IndentInline, InlineToken, InlineTokenContext, InlineTokenSpan, MoveDown, MoveUp, TextareaState,
};
use gpui_component::text::{InlineElement, InlineRenderContext, MarkdownNode, MarkdownParseContext, MarkdownPlugin};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};
use markdown::mdast;

use super::board::PageHost;
use super::workspace::WorkspaceView;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_repo::fuzzy;
use ar_tasks::mentions::{self, Mentionable};
use ar_tasks::{Party, Status, Task, TaskId, Tasks};

/// How a mention's chip id starts in a text being written: `mention:bot/hubie`.
const TOKEN: &str = "mention:";

/// The most tickets and reviews the `#` picker offers at once.
const REFERENCES_SHOWN: usize = 8;

/// The picker of a ticket's comment box or description, while a name (`@`)
/// or a ticket or review (`#`) is being typed.
pub struct MentionPicker {
    /// The box it's in.
    input: PickerBox,
    trigger: Trigger,
    /// Where the `@` or `#` is in the text, in bytes.
    start: usize,
    query: String,
    found: Vec<Pick>,
    selected: usize,
}

/// The box of a ticket's page a picker is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerBox {
    Comment,
    Purpose,
}

/// What a picker offers: `@` the parties to mention, `#` the tickets and
/// reviews to reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    Party,
    Reference,
}

/// One of a picker's rows.
#[derive(Clone, Debug)]
enum Pick {
    Party(Mentionable),
    Reference(Reference),
}

/// A ticket or review the `#` picker offers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Reference {
    /// What is written for it: `AH-12`, `CR-3`.
    key: String,
    title: String,
    /// A ticket's status; none for a review.
    status: Option<Status>,
    open: bool,
    updated: i64,
}

/// The chip of `party`, called `name`, in a text being written: the comment
/// gets its link.
pub fn token(party: &Party, name: &str) -> InlineToken {
    let id = format!("{TOKEN}{}", mentions::url(party).trim_start_matches(mentions::SCHEME));
    InlineToken::new(id, mentions::link(party, name)).with_label(format!("@{name}"))
}

/// Whether a chip in a text being written is a mention.
pub fn is_token(id: &str) -> bool {
    id.starts_with(TOKEN)
}

/// A mention's chip in a text being written.
pub fn render_token(token: &InlineTokenContext, cx: &App) -> impl IntoElement + use<> {
    let id = token.token().id().to_string();
    chip(&id, token.token().label(), token.line_height(), token.is_selected(), cx).max_w(token.available_width())
}

/// A mention's face: an `@` and the party's name, in the accent's tint.
fn chip(id: &str, label: &SharedString, height: gpui::Pixels, selected: bool, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    let bot = id.contains("bot/");
    h_flex()
        .gap_0p5()
        .px_1()
        .h(height)
        .rounded_md()
        .border_1()
        .border_color(if selected { theme.ring } else { theme.primary.opacity(0.35) })
        .bg(if selected { theme.selection } else { theme.primary.opacity(0.12) })
        .text_color(theme.foreground)
        .child(
            icon(if bot { IconName::Bot } else { IconName::AtSign }, IconSize::Sm)
                .flex_none()
                .text_color(theme.primary),
        )
        .child(div().min_w_0().truncate().child(SharedString::from(label.trim_start_matches('@').to_owned())))
}

/// `@` and the names of `parties`, as a ticket shows whom it waits on:
/// "you" for the operator.
pub fn names(parties: &[Party], name_of: impl Fn(&Party) -> String) -> String {
    let names: Vec<String> = parties
        .iter()
        .map(|party| if party.is_operator() { "you".to_owned() } else { format!("@{}", name_of(party)) })
        .collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Draws the mentions in a ticket's text (see [`ar_tasks::mentions`]) as
/// chips with their party's name now; a click opens the bot.
pub struct MentionPlugin {
    /// The text's id, which the chips' own start with.
    pub id: ElementId,
}

impl MarkdownPlugin for MentionPlugin {
    fn name(&self) -> &'static str {
        "mention"
    }

    fn parse(&self, node: &mdast::Node, _: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Link(link) = node else { return None };
        let party = mentions::party_of(&link.url)?;
        Some(MarkdownNode::new("mention", Arc::new(party)))
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let party = node.data::<Arc<Party>>()?.as_ref().clone();
        let workspace = super::hover_card::workspace(cx);
        let name = workspace.as_ref().map_or_else(
            || mentions::plain_name(&party),
            |workspace| format!("@{}", workspace.read(cx).party_name(&party)),
        );
        let id = format!("{TOKEN}{}", mentions::url(&party).trim_start_matches(mentions::SCHEME));
        let label = SharedString::from(name);
        let element_id = ElementId::NamedChild(Arc::new(self.id.clone()), SharedString::from(id.clone()));
        let face = chip(&id, &label, context.line_height(), false, cx)
            .id(element_id)
            .role(gpui::Role::Link)
            .aria_label(label)
            .when_some(workspace.filter(|_| matches!(party, Party::Bot { .. })), |face, workspace| {
                face.cursor_pointer().on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    if let Party::Bot { id } = &party {
                        workspace.update(cx, |workspace, cx| workspace.open_bot(id, window, cx));
                    }
                })
            });
        Some(InlineElement::new(face))
    }
}

/// What is being typed after an `@` or a `#` before `cursor` in `text`,
/// outside the chips at `tokens`: which picker it opens, where the `@` or
/// `#` is, and the query so far. Either starts a word; a `#` followed by a
/// space is a heading, not a reference.
fn query_at<'a>(text: &'a str, cursor: usize, tokens: &[Range<usize>]) -> Option<(Trigger, usize, &'a str)> {
    let before = text.get(..cursor)?;
    let at = before.rfind(['@', '#'])?;
    let trigger = if before[at..].starts_with('#') { Trigger::Reference } else { Trigger::Party };
    let query = &before[at + 1..];
    // Names and titles can have a space; a line can't.
    if query.contains('\n') || query.len() > 40 || tokens.iter().any(|token| token.contains(&at)) {
        return None;
    }
    if trigger == Trigger::Reference && query.starts_with(char::is_whitespace) {
        return None;
    }
    if before[..at].chars().next_back().is_some_and(|c| !c.is_whitespace() && c != '(') {
        return None;
    }
    Some((trigger, at, query))
}

/// The parties whose names match `query`, best first; all of them for none.
fn matching(query: &str, parties: &[Mentionable]) -> Vec<Mentionable> {
    if query.is_empty() {
        return parties.to_vec();
    }
    let names: Vec<String> = parties.iter().map(|party| party.names.join(" ")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    fuzzy::rank(query, &names, parties.len()).into_iter().map(|found| parties[found.index].clone()).collect()
}

/// The tickets and reviews in `tasks` to reference, open ones first, then
/// the most recently updated.
fn references(tasks: &Tasks) -> Vec<Reference> {
    let tickets = tasks.all().map(|task| Reference {
        key: task.key(),
        title: task.title.clone(),
        status: Some(task.status),
        open: task.is_open(),
        updated: task.updated,
    });
    let reviews = tasks.reviews().map(|review| Reference {
        key: review.key(),
        title: review.title.clone(),
        status: None,
        open: review.is_open(),
        updated: review.updated,
    });
    let mut references: Vec<Reference> = tickets.chain(reviews).collect();
    references.sort_by_key(|reference| (!reference.open, std::cmp::Reverse(reference.updated)));
    references
}

/// The `references` whose id and title match `query`, at most
/// [`REFERENCES_SHOWN`]: the one it names exactly first, then open ones,
/// each best match first, then in their order.
fn matching_references(query: &str, references: &[Reference]) -> Vec<Reference> {
    let texts: Vec<String> =
        references.iter().map(|reference| format!("{} {}", reference.key, reference.title)).collect();
    let mut found = fuzzy::rank(query, &texts, references.len());
    let exact = |index: usize| references[index].key.eq_ignore_ascii_case(query.trim());
    // Stable, so equal ones keep their order: the most recently updated first.
    found.sort_by_key(|found| (!exact(found.index), !references[found.index].open, std::cmp::Reverse(found.score)));
    found.into_iter().take(REFERENCES_SHOWN).map(|found| references[found.index].clone()).collect()
}

impl WorkspaceView {
    /// Whom a comment can mention: the operator, then the bots by name.
    pub(crate) fn mentionable(&self) -> Vec<Mentionable> {
        let operator = self.tasks.people().first().filter(|person| person.is_operator());
        let mut parties = vec![Mentionable::operator(operator.map(|person| person.name.as_str()))];
        let mut bots: Vec<_> = self.bots.iter().map(|bot| Mentionable::bot(&bot.id, &bot.name)).collect();
        bots.sort_by_key(|bot| bot.name().to_lowercase());
        parties.extend(bots);
        parties
    }

    /// Opens, follows or closes the picker as the box `which` changes.
    pub(super) fn update_mention_picker(
        &mut self,
        host: PageHost,
        which: PickerBox,
        input: &Entity<TextareaState>,
        cx: &mut Context<Self>,
    ) {
        let input = input.read(cx);
        let text = input.value();
        let tokens: Vec<Range<usize>> = input.tokens().iter().map(InlineTokenSpan::range).collect();
        let Some((trigger, start, query)) = query_at(&text, input.cursor(), &tokens) else {
            self.close_mention_picker(host, which, cx);
            return;
        };
        let found: Vec<Pick> = match trigger {
            Trigger::Party => matching(query, &self.mentionable()).into_iter().map(Pick::Party).collect(),
            Trigger::Reference => {
                matching_references(query, &references(self.tasks.tasks())).into_iter().map(Pick::Reference).collect()
            }
        };
        // A space after a query that matches nothing closes it.
        if found.is_empty() && query.ends_with(' ') {
            self.page_mut(host).mention_picker = None;
        } else {
            let selected =
                self.page(host)
                    .mention_picker
                    .as_ref()
                    .filter(|picker| picker.input == which && picker.trigger == trigger && picker.start == start)
                    .map_or(0, |picker| {
                        if picker.query == query { picker.selected.min(found.len().saturating_sub(1)) } else { 0 }
                    });
            let picker = MentionPicker { input: which, trigger, start, query: query.to_owned(), found, selected };
            self.page_mut(host).mention_picker = Some(picker);
        }
        cx.notify();
    }

    /// Closes the picker of the box `which`, if it's open.
    pub(super) fn close_mention_picker(&mut self, host: PageHost, which: PickerBox, cx: &mut Context<Self>) {
        let page = self.page_mut(host);
        if page.mention_picker.as_ref().is_some_and(|picker| picker.input == which) {
            page.mention_picker = None;
            cx.notify();
        }
    }

    /// Puts what was picked in place of what was typed: a party as a chip,
    /// a ticket or review as its id.
    fn accept_pick(&mut self, host: PageHost, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.page_mut(host).mention_picker.take() else { return };
        let input = match picker.input {
            PickerBox::Comment => self.page(host).comment.clone(),
            PickerBox::Purpose => self.page(host).editing.as_ref().and_then(|editing| editing.purpose.clone()),
        };
        let (Some(input), Some(pick)) = (input, picker.found.get(index)) else { return };
        match pick {
            Pick::Party(party) => {
                let name = self.party_name(&party.party);
                let token = token(&party.party, &name);
                input.update(cx, |input, cx| {
                    let range = picker.start..input.cursor();
                    match input.replace_range_with_token(range, token, window, cx) {
                        Ok(()) => input.insert(" ", window, cx),
                        Err(err) => tracing::warn!("Couldn't add the mention: {err}"),
                    }
                });
            }
            Pick::Reference(reference) => {
                let text = format!("{} ", reference.key);
                input.update(cx, |input, cx| {
                    let range = picker.start..input.cursor();
                    input.set_selected_range(range, cx);
                    input.replace(text, window, cx);
                });
            }
        }
        // A click on its row leaves the box to type on.
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn party_up(&mut self, host: PageHost, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        self.move_party_selection(host, -1, cx);
    }

    fn party_down(&mut self, host: PageHost, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        self.move_party_selection(host, 1, cx);
    }

    fn move_party_selection(&mut self, host: PageHost, by: isize, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.page_mut(host).mention_picker else { return };
        if !picker.found.is_empty() {
            picker.selected = picker.selected.saturating_add_signed(by).min(picker.found.len() - 1);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn party_enter(&mut self, host: PageHost, enter: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        // Shift-Enter starts a new line, and Ctrl+Enter sends.
        if !enter.shift && !enter.secondary {
            self.accept_selected_party(host, window, cx);
        }
    }

    fn party_tab(&mut self, host: PageHost, _: &IndentInline, window: &mut Window, cx: &mut Context<Self>) {
        self.accept_selected_party(host, window, cx);
    }

    fn accept_selected_party(&mut self, host: PageHost, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.page(host).mention_picker.as_ref().filter(|picker| !picker.found.is_empty()) else {
            return;
        };
        cx.stop_propagation();
        self.accept_pick(host, picker.selected, window, cx);
    }

    fn party_escape(&mut self, host: PageHost, _: &Escape, _: &mut Window, cx: &mut Context<Self>) {
        if self.page_mut(host).mention_picker.take().is_some() {
            cx.stop_propagation();
            cx.notify();
        }
    }

    /// `comment_box` (or the description's editor) taking the keys that move
    /// through the picker while it's open.
    pub(super) fn takes_picker_keys(
        host: PageHost,
        comment_box: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        comment_box
            .capture_action(
                cx.listener(move |this, action: &MoveUp, window, cx| this.party_up(host, action, window, cx)),
            )
            .capture_action(
                cx.listener(move |this, action: &MoveDown, window, cx| this.party_down(host, action, window, cx)),
            )
            .capture_action(
                cx.listener(move |this, action: &Enter, window, cx| this.party_enter(host, action, window, cx)),
            )
            .capture_action(
                cx.listener(move |this, action: &IndentInline, window, cx| this.party_tab(host, action, window, cx)),
            )
            .capture_action(
                cx.listener(move |this, action: &Escape, window, cx| this.party_escape(host, action, window, cx)),
            )
    }

    /// The picker under the box `which`, while a name or a ticket or review is
    /// being typed in it. A click outside it closes it.
    pub(super) fn render_mention_picker(
        &self,
        host: PageHost,
        which: PickerBox,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let picker = self.page(host).mention_picker.as_ref().filter(|picker| picker.input == which)?;
        let theme = cx.theme().clone();
        let mut list = v_flex().gap_0p5();
        if picker.found.is_empty() {
            let none = match picker.trigger {
                Trigger::Party => "No one by that name",
                Trigger::Reference => "No ticket or review by that id or title",
            };
            list = list.child(div().px_2().py_1().text(Text::Sm, cx).text_color(theme.muted_foreground).child(none));
        }
        for (index, pick) in picker.found.iter().enumerate() {
            let (mark, name, detail): (AnyElement, SharedString, SharedString) = match pick {
                Pick::Party(party) => {
                    let detail = match &party.party {
                        Party::Bot { id } if !party.name().eq_ignore_ascii_case(id) => format!("@{id}"),
                        Party::Bot { .. } => "Bot".to_owned(),
                        Party::Person { .. } => "The operator".to_owned(),
                    };
                    let mark = self.party_mark(&party.party, IconSize::Md, cx).into_any_element();
                    (mark, self.party_name(&party.party).into(), detail.into())
                }
                Pick::Reference(reference) => {
                    let (name, color) = match reference.status {
                        Some(status) => super::board::status_icon(status, cx),
                        None if reference.open => (IconName::GitPullRequest, theme.primary),
                        None => (IconName::GitPullRequestClosed, theme.muted_foreground),
                    };
                    let mark = icon(name, IconSize::Md).flex_none().text_color(color).into_any_element();
                    (mark, reference.key.clone().into(), reference.title.clone().into())
                }
            };
            let label = match pick {
                Pick::Party(_) => name.clone(),
                Pick::Reference(_) => SharedString::from(format!("{name} {detail}")),
            };
            list = list.child(
                h_flex()
                    .id(("mention-pick", index))
                    .role(gpui::Role::ListItem)
                    .aria_label(label)
                    .gap_2()
                    .px_2()
                    .h(px(30.))
                    .rounded_md()
                    .cursor_pointer()
                    .when(index == picker.selected, |this| this.bg(theme.accent))
                    .hover(|style| style.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, window, cx| this.accept_pick(host, index, window, cx)))
                    .child(mark)
                    .child(
                        div()
                            .flex_none()
                            .when(matches!(pick, Pick::Reference(_)), |this| this.text_color(theme.muted_foreground))
                            .child(name),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .when(matches!(pick, Pick::Party(_)), |this| {
                                this.text(Text::Sm, cx).text_color(theme.muted_foreground)
                            })
                            .child(detail),
                    ),
            );
        }
        Some(
            div()
                .id("mention-picker")
                .role(gpui::Role::ListBox)
                .aria_label(match picker.trigger {
                    Trigger::Party => "Mention",
                    Trigger::Reference => "Reference",
                })
                .max_h(px(260.))
                .overflow_y_scroll()
                .p_1()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .text(Text::Base, cx)
                .on_mouse_down_out(cx.listener(move |this, _, _, cx| this.close_mention_picker(host, which, cx)))
                // Keeps the focus in the box, whose description saves when it leaves.
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .child(list)
                .into_any_element(),
        )
    }

    /// Opens task `id`'s page with its comment box asking someone, `@` ready:
    /// sending it blocks the task on whoever it mentions.
    pub(super) fn start_blocking(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        let host = PageHost::Board;
        if self.tasks.tasks().get(id).is_none_or(|task| task.status == Status::Blocked) {
            return;
        }
        self.show_rail(super::board::Rail::Tasks, cx);
        self.open_task_detail(id, window, cx);
        self.page_mut(host).blocking = Some(id);
        let Some(input) = self.page(host).comment.clone() else { return };
        input.update(cx, |input, cx| {
            let text = input.value();
            let at_start = text.trim().is_empty();
            if at_start {
                input.set_value("", window, cx);
            } else {
                super::attachments::cursor_to_end(input, window, cx);
                if !text.ends_with([' ', '\n']) {
                    input.insert(" ", window, cx);
                }
            }
            input.insert("@", window, cx);
            input.focus(window, cx);
        });
        self.update_mention_picker(host, PickerBox::Comment, &input, cx);
        // The comment box is the page's last part: bring it, and the picker under it, into view.
        self.page(host).page_scroll.scroll_to_bottom();
        cx.notify();
    }

    /// Leaves the comment box as it was before blocking was asked for.
    pub(super) fn cancel_blocking(&mut self, host: PageHost, cx: &mut Context<Self>) {
        self.page_mut(host).blocking = None;
        cx.notify();
    }

    /// Whom `task` waits on while it's blocked, in words: "Waiting on
    /// @Hubie", or "@Hubie answered" once they did, until its owner moves it.
    pub(super) fn waiting_on_label(&self, task: &Task) -> Option<String> {
        let name = |party: &Party| self.party_name(party);
        let (waiting, answered) = (task.waiting_on(), task.answered());
        if !answered.is_empty() {
            let who = names(answered, name);
            let mut chars = who.chars();
            let who: String = chars.next().into_iter().flat_map(char::to_uppercase).chain(chars).collect();
            return Some(format!("{who} answered"));
        }
        (!waiting.is_empty()).then(|| format!("Waiting on {}", names(waiting, name)))
    }

    /// A blocked task's mark on its card, list row and page: whom it waits
    /// on, or who answered.
    pub(super) fn waiting_mark(&self, task: &Task, cx: &App) -> Option<AnyElement> {
        let label = SharedString::from(self.waiting_on_label(task)?);
        Some(
            h_flex()
                .id(("waiting-on", task.id.0))
                .role(gpui::Role::Status)
                .aria_label(label.clone())
                .flex_none()
                .min_w_0()
                .gap_1()
                .text(Text::Xs, cx)
                .text_color(cx.theme().danger)
                .child(icon(IconName::AtSign, IconSize::Sm).flex_none())
                .child(div().min_w_0().truncate().child(label))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_at_starting_a_word_opens_the_picker() {
        assert_eq!(query_at("Ask @hu", 7, &[]), Some((Trigger::Party, 4, "hu")));
        assert_eq!(query_at("@", 1, &[]), Some((Trigger::Party, 0, "")));
        assert_eq!(query_at("Ask @Code Re", 12, &[]), Some((Trigger::Party, 4, "Code Re")));
        assert_eq!(query_at("mail a@b", 8, &[]), None);
        assert_eq!(query_at("@hu\nnext", 8, &[]), None);
        let chip = 0..11;
        assert_eq!(query_at("[@Hubie](x) ok", 14, std::slice::from_ref(&chip)), None);
    }

    #[test]
    fn a_hash_starting_a_word_opens_the_reference_picker() {
        assert_eq!(query_at("See #log", 8, &[]), Some((Trigger::Reference, 4, "log")));
        assert_eq!(query_at("#", 1, &[]), Some((Trigger::Reference, 0, "")));
        assert_eq!(query_at("(#cr-3", 6, &[]), Some((Trigger::Reference, 1, "cr-3")));
        assert_eq!(query_at("#login scr", 10, &[]), Some((Trigger::Reference, 0, "login scr")));
        // Mid-word, or followed by a space, it's text.
        assert_eq!(query_at("C#sharp", 7, &[]), None);
        assert_eq!(query_at("## Notes", 8, &[]), None);
        assert_eq!(query_at("# Heading", 9, &[]), None);
        assert_eq!(query_at("#a\nnext", 7, &[]), None);
        // The later of `@` and `#` is the one being typed.
        assert_eq!(query_at("@hubie see #lo", 14, &[]), Some((Trigger::Reference, 11, "lo")));
        assert_eq!(query_at("#lo ask @hu", 11, &[]), Some((Trigger::Party, 8, "hu")));
    }

    fn reference(key: &str, title: &str, open: bool, updated: i64) -> Reference {
        let status = key.starts_with("AH-").then_some(if open { Status::ToDo } else { Status::Done });
        Reference { key: key.into(), title: title.into(), status, open, updated }
    }

    fn keys(found: &[Reference]) -> Vec<&str> {
        found.iter().map(|reference| reference.key.as_str()).collect()
    }

    #[test]
    fn references_match_by_id_and_title_open_and_recent_first() {
        let mut all = vec![
            reference("AH-1", "Old login bug", false, 900),
            reference("AH-12", "Login screen", true, 100),
            reference("CR-3", "Check the login screen", true, 500),
            reference("CR-30", "Tidy the README", false, 950),
            reference("AH-30", "Release notes", true, 300),
        ];
        // As `references` orders them: open first, then the most recently updated.
        all.sort_by_key(|reference| (!reference.open, std::cmp::Reverse(reference.updated)));
        assert_eq!(keys(&all), ["CR-3", "AH-30", "AH-12", "CR-30", "AH-1"]);
        assert_eq!(keys(&matching_references("", &all)), keys(&all));
        // Open ones first, the closed one after.
        assert_eq!(keys(&matching_references("login", &all)), ["AH-12", "CR-3", "AH-1"]);
        // The id named exactly first, closed or not.
        assert_eq!(keys(&matching_references("cr-3", &all))[0], "CR-3");
        assert_eq!(keys(&matching_references("cr-30", &all))[0], "CR-30");
        let many: Vec<Reference> = (0..20).map(|n| reference(&format!("AH-{n}"), "Task", true, n)).collect();
        assert_eq!(matching_references("task", &many).len(), REFERENCES_SHOWN);
    }

    #[test]
    fn names_match_by_name_or_id() {
        let parties =
            [Mentionable::operator(Some("Ralph")), Mentionable::bot("hubie", "Hubie"), Mentionable::bot("g2", "Genie")];
        assert_eq!(matching("", &parties).len(), 3);
        let found: Vec<String> = matching("gen", &parties).iter().map(|party| party.name().to_owned()).collect();
        assert_eq!(found, ["Genie"]);
        assert_eq!(matching("you", &parties)[0].party, Party::operator());
        assert_eq!(
            names(&[Party::operator(), Party::Bot { id: "hubie".into() }], |_| "Hubie".into()),
            "you and @Hubie"
        );
    }

    #[test]
    fn a_chip_keeps_the_link() {
        let chip = token(&Party::Bot { id: "hubie".into() }, "Hubie");
        assert!(is_token(chip.id()));
        assert_eq!(chip.text().as_ref(), "[@Hubie](ar-mention:bot/hubie)");
        assert_eq!(chip.label().as_ref(), "@Hubie");
    }
}
