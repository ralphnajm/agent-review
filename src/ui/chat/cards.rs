//! Widgets in the agent's messages ([`ar_tasks::widgets`]): a fenced
//! `agent-hub-cards` block drawn as cards where it is in the message. The
//! message stays as it was sent; each time it's drawn, the cards read their
//! tickets and reviews from the tasks, so they show where things stand now.
//!
//! The work-item list is a compact list of rows like the ticket and review
//! rows elsewhere: the ticket's status, id and title, its review's chip,
//! the agent's facts and note, and up to three actions. A block that isn't a
//! widget shows as the code it is, with a note saying it couldn't be drawn.

use std::fmt::Write as _;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ElementId, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::notification::Notification;
use gpui_component::text::{MarkdownNode, MarkdownParseContext, MarkdownPlugin, TextView};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use markdown::mdast;

use super::ChatView;
use crate::ui::hover_card::{HoverCardExt as _, Target};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::tasks::StartTask;
use ar_agents::delivery::Origin;
use ar_agents::transcript::Item;
use ar_tasks::model::{Status, Verdict};
use ar_tasks::widgets::{
    self, Action, ActionKind, ActionState, Block, Fact, LANGUAGE, Open, Widget, WorkItem, WorkItems,
};
use ar_tasks::{CodeReview, Op, Role, Tasks};

/// The name of the Markdown node a widget block becomes.
const NODE: &str = "agent-hub-cards";
/// The corner radius of a card.
const CARD_RADIUS: f32 = 10.;
/// How far a row's second line is in, to start under its title.
const INDENT: f32 = 24.;

/// A widget block, as read from the message.
struct Parsed {
    block: Block,
    /// What's between its fences.
    body: String,
    /// Whether its closing fence came: one still being written shows as code, without a note.
    closed: bool,
    /// Where it starts in the message, telling its elements from another block's.
    at: usize,
}

/// Draws the widget blocks of the agent's message `index`, whose text is
/// `message`, as cards in the chat `view`.
pub(super) struct CardsPlugin {
    pub view: Entity<ChatView>,
    pub index: usize,
    pub message: Arc<str>,
}

impl MarkdownPlugin for CardsPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        NODE
    }

    fn parse(&self, node: &mdast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Code(code) = node else { return None };
        if code.lang.as_deref() != Some(LANGUAGE) {
            return None;
        }
        let source = cx.node_source(node).unwrap_or_default();
        let block = widgets::parse(&code.value);
        // Search, selection and copying read the text it stands for.
        let text = block.fallback(&code.value, None);
        let parsed = Parsed {
            closed: closes(source),
            body: code.value.clone(),
            at: cx.offset() + node.position().map_or(0, |position| position.start.offset),
            block,
        };
        Some(MarkdownNode::new(NODE, parsed).text(text).markdown(source.to_owned()))
    }

    fn render(&self, node: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(parsed) = node.data::<Parsed>() else { return div().into_any_element() };
        let id = format!("cards-{}-{}", self.index, parsed.at);
        match &parsed.block {
            Block::Widget(Widget::WorkItems(list)) => {
                let cards = Cards { view: &self.view, index: self.index, message: &self.message, id: &id };
                cards.render_list(list, cx)
            }
            Block::Unknown { fallback: Some(fallback), .. } => {
                TextView::markdown(SharedString::from(id), SharedString::from(fallback.clone())).into_any_element()
            }
            Block::Unknown { kind, fallback: None } if parsed.closed => {
                as_code(&id, &parsed.body, Some(format!("Couldn't show this: {kind} isn't a kind of card")), cx)
            }
            Block::Malformed { error } if parsed.closed => {
                as_code(&id, &parsed.body, Some(format!("Couldn't show this: {error}")), cx)
            }
            // Still being written.
            _ => as_code(&id, &parsed.body, None, cx),
        }
    }
}

/// Whether a fenced block's source ends with its closing fence.
fn closes(source: &str) -> bool {
    let source = source.trim_end();
    let Some(marker) = ["```", "~~~"].into_iter().find(|marker| source.starts_with(marker)) else { return false };
    source.lines().count() > 1 && source.lines().last().is_some_and(|line| line.trim_start().starts_with(marker))
}

/// A block shown as the code it is, with `note` under it.
fn as_code(id: &str, body: &str, note: Option<String>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let code = format!("```json\n{}\n```", body.trim_end());
    v_flex()
        .gap_1()
        .child(TextView::markdown(SharedString::from(format!("{id}-code")), SharedString::from(code)))
        .when_some(note, |this, note| {
            this.child(
                h_flex()
                    .id(SharedString::from(format!("{id}-note")))
                    .role(gpui::Role::Note)
                    .aria_label(SharedString::from(note.clone()))
                    .gap_1p5()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(icon(IconName::Info, IconSize::Sm))
                    .child(SharedString::from(note)),
            )
        })
        .into_any_element()
}

/// What a widget is drawn in.
struct Cards<'a> {
    view: &'a Entity<ChatView>,
    /// The agent's message, by its place in the conversation and its text.
    index: usize,
    message: &'a str,
    /// The widget's own id, which its elements' start with.
    id: &'a str,
}

impl Cards<'_> {
    fn element_id(&self, part: &str, number: usize) -> ElementId {
        ElementId::Name(SharedString::from(format!("{}-{part}-{number}", self.id)))
    }

    fn render_list(&self, list: &WorkItems, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let chat = self.view.read(cx);
        let Some(workspace) = chat.workspace.as_ref().and_then(gpui::WeakEntity::upgrade) else {
            return div().into_any_element();
        };
        let tasks = workspace.read(cx).tasks.tasks();
        v_flex()
            .id(SharedString::from(self.id.to_owned()))
            .w_full()
            .my_2()
            .gap_1()
            .when_some(list.title.clone(), |this, title| {
                this.child(
                    div()
                        .px_1()
                        .text(Text::Sm, cx)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(title)),
                )
            })
            .child(
                v_flex()
                    .p_1()
                    .gap_0p5()
                    .rounded(px(CARD_RADIUS))
                    .border_1()
                    .border_color(theme.border)
                    .text(Text::Sm, cx)
                    .children(
                        list.items.iter().enumerate().map(|(number, item)| self.render_item(item, number, tasks, cx)),
                    ),
            )
            .when(!list.actions.is_empty(), |this| {
                this.child(
                    h_flex().flex_wrap().justify_end().gap_1p5().children(
                        list.actions
                            .iter()
                            .enumerate()
                            .map(|(number, action)| self.render_action(action, 1000 + number, true, tasks, cx)),
                    ),
                )
            })
            .into_any_element()
    }

    /// An item as a row: its whole area opens its ticket, or its review.
    fn render_item(&self, item: &WorkItem, number: usize, tasks: &Tasks, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let bound = item.bind(tasks);
        let (glyph, color) = match (bound.task, bound.review, bound.missing) {
            (_, _, true) => (IconName::CircleDashed, theme.muted_foreground),
            (Some(task), _, false) => crate::ui::board::status_icon(task.status, cx),
            (None, Some(review), false) => crate::ui::review::state_icon(review, cx),
            (None, None, false) => (IconName::Minus, theme.muted_foreground),
        };
        // What the row opens: its ticket, or else its review.
        let opens = match (bound.task, bound.review) {
            (Some(task), _) => Some(Open::Ticket(task.id)),
            (None, Some(review)) => Some(Open::Review(widgets::ReviewOf::Named(review.id.into()))),
            (None, None) => None,
        };
        let mut label = "Work item ".to_owned();
        if let Some(id) = item.ticket {
            let _ = write!(label, "{id} ");
        }
        label.push_str(&bound.title);
        if let Some(task) = bound.task {
            let _ = write!(label, " · {}", task.status.label());
        } else if bound.missing {
            label.push_str(" · Not there");
        }
        if let Some(review) = bound.review {
            let _ = write!(label, " · Review {} {}", review.id, crate::ui::review::state_words(review));
        }
        let second_line = !item.facts.is_empty() || item.note.is_some() || !item.actions.is_empty();
        let view = self.view.clone();
        v_flex()
            .id(self.element_id("item", number))
            .role(gpui::Role::Group)
            .aria_label(SharedString::from(label))
            .px_2()
            .py_1p5()
            .gap_1()
            .rounded_md()
            .when_some(opens.clone(), |this, opens| {
                this.cursor_pointer().hover(|style| style.bg(theme.secondary)).on_click(move |_, window, cx| {
                    open(&view, &opens, window, cx);
                })
            })
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(icon(glyph, IconSize::Md).text_color(color).flex_none())
                    .when_some(item.ticket, |this, id| {
                        this.child(
                            div()
                                .id(self.element_id("ticket", number))
                                .flex_none()
                                .text(Text::Xs, cx)
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(id.to_string()))
                                .hover_card(Target::Ticket(id)),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(bound.missing, |this| this.text_color(theme.muted_foreground))
                            .child(SharedString::from(bound.title.clone())),
                    )
                    .when_some(bound.review, |this, review| this.child(self.review_chip(review, number, cx)))
                    .when(bound.review.is_none(), |this| {
                        // A review the agent named that isn't there.
                        this.when_some(item.review, |this, name| {
                            this.child(
                                div()
                                    .flex_none()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(name.to_string())),
                            )
                        })
                    }),
            )
            .when(second_line, |this| {
                this.child(
                    h_flex()
                        .pl(px(INDENT))
                        .gap_1p5()
                        .flex_wrap()
                        .children(
                            item.facts
                                .iter()
                                .enumerate()
                                .map(|(at, fact)| self.render_fact(fact, number * 100 + at, cx)),
                        )
                        .when_some(item.note.clone(), |this, note| {
                            this.child(
                                div()
                                    .min_w_0()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(note)),
                            )
                        })
                        .child(div().flex_1())
                        .children(
                            item.actions
                                .iter()
                                .enumerate()
                                .map(|(at, action)| self.render_action(action, number * 100 + at, false, tasks, cx)),
                        ),
                )
            })
            .into_any_element()
    }

    /// The item's review, as the rows that link reviews show it: its state's icon, id and words.
    fn review_chip(&self, review: &CodeReview, number: usize, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (glyph, color) = crate::ui::review::state_icon(review, cx);
        let words = crate::ui::review::state_words(review);
        let id = review.id;
        let view = self.view.clone();
        h_flex()
            .id(self.element_id("review", number))
            .role(gpui::Role::Link)
            .aria_label(SharedString::from(format!("Review {id} {words}")))
            .flex_none()
            .gap_1()
            .px_1p5()
            .py_0p5()
            .rounded_md()
            .border_1()
            .border_color(if review.awaits_operator() { theme.primary.opacity(0.5) } else { theme.border })
            .text(Text::Xs, cx)
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary_hover))
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                ChatView::open_review(&view, id, window, cx);
            })
            .child(icon(glyph, IconSize::Sm).text_color(color))
            .child(SharedString::from(id.to_string()))
            .child(SharedString::from(words))
            .hover_card(Target::Review(id.into()))
            .into_any_element()
    }

    /// A fact as a small labelled chip: a web address opens.
    fn render_fact(&self, fact: &Fact, number: usize, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let chip = h_flex()
            .id(self.element_id("fact", number))
            .flex_none()
            .max_w(px(320.))
            .gap_1()
            .px_1p5()
            .py_0p5()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .text(Text::Xs, cx)
            .child(div().flex_none().text_color(theme.muted_foreground).child(SharedString::from(fact.label.clone())));
        match fact.link() {
            Some(url) => {
                let shown = url.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
                let (url, tooltip) = (url.to_owned(), SharedString::from(url.to_owned()));
                chip.role(gpui::Role::Link)
                    .aria_label(SharedString::from(format!("{} {shown}", fact.label)))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.secondary_hover))
                    .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.open_url(&url);
                    })
                    .child(icon(IconName::Globe, IconSize::Sm).text_color(theme.primary).flex_none())
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.primary)
                            .child(SharedString::from(shown.to_owned())),
                    )
                    .into_any_element()
            }
            None => chip
                .aria_label(SharedString::from(format!("{} {}", fact.label, fact.value)))
                .child(div().min_w_0().truncate().child(SharedString::from(fact.value.clone())))
                .into_any_element(),
        }
    }

    /// An action's button; once it's done, what it did instead. `primary`
    /// for the list's own actions, which stand out a little more.
    fn render_action(&self, action: &Action, number: usize, primary: bool, tasks: &Tasks, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let chat = self.view.read(cx);
        let key = taken_key(self.message, &action.kind);
        let mut state = action.kind.state(tasks);
        if state == ActionState::Ready {
            if let ActionKind::Reply(message) = &action.kind
                && replied(&chat.transcript(cx).items, self.index, message)
            {
                state = ActionState::Done("Sent");
            }
            if chat.taken_actions.contains(&key) {
                state = ActionState::Done(done_word(&action.kind));
            }
        }
        match state {
            ActionState::Done(word) => {
                done_mark(self.element_id("done", number), &action.label, word, theme.success, cx)
            }
            ActionState::Unavailable(why) => Button::new(self.element_id("action", number))
                .label(SharedString::from(action.label.clone()))
                .ghost()
                .small()
                .disabled(true)
                .tooltip(why)
                .into_any_element(),
            ActionState::Ready => {
                let (view, action) = (self.view.clone(), action.clone());
                let glyph = match &action.kind {
                    ActionKind::Open(Open::Url(_)) => Some(IconName::ExternalLink),
                    ActionKind::Reply(_) => Some(IconName::CornerDownRight),
                    ActionKind::Start(_) | ActionKind::Continue(_) => Some(IconName::Play),
                    ActionKind::Approve(_) => Some(IconName::Check),
                    _ => None,
                };
                let message: Arc<str> = self.message.into();
                Button::new(self.element_id("action", number))
                    .label(SharedString::from(action.label.clone()))
                    .when_some(glyph, |button, glyph| button.icon(icon(glyph, IconSize::Sm)))
                    .map(|button| if primary { button.outline() } else { button.ghost() })
                    .small()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        take(&view, &message, &action, window, cx);
                    })
                    .into_any_element()
            }
        }
    }
}

/// What an action that was taken shows in its place: a check, and what it did.
fn done_mark(id: ElementId, label: &str, word: &str, color: Hsla, cx: &App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .id(id)
        .role(gpui::Role::Status)
        .aria_label(SharedString::from(format!("{label}: {word}")))
        .flex_none()
        .h(px(28.))
        .gap_1()
        .px_1p5()
        .text(Text::Xs, cx)
        .text_color(theme.muted_foreground)
        .child(icon(IconName::Check, IconSize::Sm).text_color(color))
        .child(SharedString::from(word.to_owned()))
        .into_any_element()
}

/// What a taken action says it did.
fn done_word(kind: &ActionKind) -> &'static str {
    match kind {
        ActionKind::Start(_) => "Started",
        ActionKind::Continue(_) => "Continued",
        ActionKind::Approve(_) => "Approved",
        ActionKind::Reply(_) => "Sent",
        ActionKind::Open(_) | ActionKind::RequestChanges(_) => "Opened",
    }
}

/// The key of an action taken from message `message`.
fn taken_key(message: &str, kind: &ActionKind) -> String {
    format!("{}:{}", ar_repo::hash::hex(message.as_bytes()), kind.key())
}

/// Whether the operator sent `message` after the agent's message `index`.
fn replied(items: &[Item], index: usize, message: &str) -> bool {
    items
        .iter()
        .skip(index + 1)
        .any(|item| matches!(item, Item::User { text, origin: Origin::User, .. } if text.trim() == message.trim()))
}

/// Opens what `target` points at, as its links do.
fn open(view: &Entity<ChatView>, target: &Open, window: &mut Window, cx: &mut App) {
    let Some(workspace) = view.read(cx).workspace.as_ref().and_then(gpui::WeakEntity::upgrade) else { return };
    match target {
        Open::Url(url) => cx.open_url(url),
        Open::Ticket(id) => workspace.update(cx, |workspace, cx| {
            if workspace.tasks.tasks().get(*id).is_some() {
                workspace.select_task(*id, window, cx);
            }
        }),
        Open::Review(of) => {
            let id = of.review(workspace.read(cx).tasks.tasks()).map(|review| review.id);
            if let Some(id) = id {
                ChatView::open_review(view, id, window, cx);
            }
        }
        Open::Thread(id) => workspace.update(cx, |workspace, cx| {
            if let Some(thread) = workspace.message_thread(id) {
                workspace.open_linked_thread(thread, window, cx);
            }
        }),
    }
}

/// Takes `action` from the agent's message `message` as the operator: asking
/// first when it can't be taken back.
fn take(view: &Entity<ChatView>, message: &Arc<str>, action: &Action, window: &mut Window, cx: &mut App) {
    if action.kind.asks_first() {
        confirm(view, message, action, window, cx);
    } else {
        carry_out(view, message, action, window, cx);
    }
}

fn confirm(view: &Entity<ChatView>, message: &Arc<str>, action: &Action, window: &mut Window, cx: &mut App) {
    let Some(workspace) = view.read(cx).workspace.as_ref().and_then(gpui::WeakEntity::upgrade) else { return };
    let tasks = workspace.read(cx).tasks.tasks();
    let (title, text) = match &action.kind {
        ActionKind::Approve(of) => match of.review(tasks) {
            Some(review) => (format!("Approve {}?", review.id), review.title.clone()),
            None => return,
        },
        _ => (format!("{}?", action.label), String::new()),
    };
    let (view, message, action) = (view.clone(), message.clone(), action.clone());
    window.open_dialog(cx, move |dialog, _, cx| {
        let (view, message, action) = (view.clone(), message.clone(), action.clone());
        dialog
            .title(SharedString::from(title.clone()))
            .centered()
            .close_button(false)
            .on_ok(move |_, window, cx| {
                carry_out(&view, &message, &action, window, cx);
                true
            })
            .child(
                div()
                    .id("card-action-message")
                    .role(gpui::Role::Label)
                    .aria_value(SharedString::from(text.clone()))
                    .text(Text::Sm, cx)
                    .child(SharedString::from(text.clone())),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("cancel-card-action")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("confirm-card-action").label("Approve").primary().on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                    })),
            )
    });
}

/// Does what `action` says, through the same paths as the rest of the app.
fn carry_out(view: &Entity<ChatView>, message: &str, action: &Action, window: &mut Window, cx: &mut App) {
    let Some(workspace) = view.read(cx).workspace.as_ref().and_then(gpui::WeakEntity::upgrade) else { return };
    let result: Result<(), String> = match &action.kind {
        ActionKind::Open(target) => {
            open(view, target, window, cx);
            Ok(())
        }
        ActionKind::RequestChanges(of) => {
            open(view, &Open::Review(*of), window, cx);
            Ok(())
        }
        ActionKind::Start(id) => workspace.update(cx, |workspace, cx| {
            let op = Op::SetStatus { id: *id, status: Status::InDevelopment, comment: None };
            workspace.apply_task(&Role::Operator, op, cx).map(drop).map_err(|err| err.to_string())
        }),
        // Its agent goes on in the thread working on it, or starts.
        ActionKind::Continue(id) => workspace.update(cx, |workspace, cx| {
            let thread = workspace.tasks.tasks().get(*id).and_then(|task| task.threads.executing.clone());
            if let Some(thread) = thread {
                workspace
                    .start_task(&Role::Operator, *id, &StartTask { thread: Some(thread), worktree: None }, cx)
                    .map(drop)
            } else {
                let op = Op::SetStatus { id: *id, status: Status::InDevelopment, comment: None };
                workspace.apply_task(&Role::Operator, op, cx).map(drop).map_err(|err| err.to_string())
            }
        }),
        ActionKind::Approve(of) => {
            let id = of.review(workspace.read(cx).tasks.tasks()).map(|review| review.id);
            match id {
                Some(id) => {
                    let reviews = view.read(cx).runner.read(cx).reviews.clone();
                    reviews.update(cx, |reviews, cx| reviews.answer(id, Verdict::Approved, cx));
                    Ok(())
                }
                None => Err("That review isn't there anymore".to_owned()),
            }
        }
        ActionKind::Reply(text) => {
            let text = text.clone();
            view.update(cx, |chat, cx| {
                // While a turn runs, it goes at the earliest point the agent can take it in.
                let busy = chat.transcript(cx).busy && chat.thread(cx).has_session();
                chat.runner.update(cx, |runner, cx| {
                    if busy {
                        runner.queue_user(text, Vec::new(), Vec::new(), cx);
                        true
                    } else {
                        runner.send_user(text, Vec::new(), Vec::new(), cx)
                    }
                })
            })
            .then_some(())
            .ok_or_else(|| "The agent couldn't start".to_owned())
        }
    };
    match result {
        Ok(()) if action.kind.changes() => view.update(cx, |chat, cx| {
            chat.taken_actions.insert(taken_key(message, &action.kind));
            cx.notify();
        }),
        Ok(()) => {}
        Err(err) => window.push_notification(Notification::error(err), cx),
    }
}
