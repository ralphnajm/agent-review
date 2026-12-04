//! The conversation's items: messages, notices, errors, and what the agent is doing.

use super::find::{self, Part};
use super::fold;
use super::links::{self, chat_links, link_markdown};
use super::marks::{
    old_task_status, render_app_prompt, render_compacted, render_continued, render_old_task_status, render_thinking,
};
use super::tool::render_tool;
use super::{COLUMN, ChatView, TOOL_RADIUS};
use crate::runner::{AppPrompt, ThreadRunner};
use std::path::Path;

use std::time::Duration;

use gpui::{
    App, ClipboardItem, Context, ElementId, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::text::{SelectionFormat, TextView};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};
use gpui_component::{Disableable as _, Sizable as _};

use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::syntax;
use ar_agents::ToolKind;
use ar_agents::transcript::{Activity, Item};
use ar_orbs::{OrbSize, OrbState};
use ar_repo::hash;

/// A message of the user's, with clickable references.
fn user_text(text: &str, index: usize, cx: &App, view: &Entity<ChatView>) -> gpui::AnyElement {
    let folder = view.read(cx).folder.read(cx);
    let found = links::find_message_links(text, folder.path(), |path| folder.has_file(path));
    if found.is_empty() {
        // Code the user fenced is highlighted as it is in the agent's messages.
        let styles = ar_syntax::fenced_blocks(text)
            .into_iter()
            .flat_map(|(language, range)| {
                let start = range.start;
                syntax::text(language, &text[range], false, view.entity_id(), cx)
                    .into_iter()
                    .map(move |(range, style)| (range.start + start..range.end + start, style))
            })
            .collect();
        return find::styled_text(("user-text", index), text, styles, index, Part::Text, view, cx).into_any_element();
    }
    let marks = view.read(cx).find_marks(index, Part::Text, cx);
    links::selectable_links(("user-text", index), text, &found, &marks, view).into_any_element()
}

/// A button that copies `text`, and shows a check for a moment once it has.
fn copy_button(id: impl Into<ElementId>, key: String, text: String, view: &Entity<ChatView>, cx: &App) -> Button {
    let copied = view.read(cx).copied.as_ref().is_some_and(|(copied, _)| *copied == key);
    let view = view.clone();
    Button::new(id)
        .icon(icon(if copied { IconName::Check } else { IconName::Copy }, IconSize::Sm))
        .ghost()
        .small()
        .tooltip(if copied { "Copied" } else { "Copy" })
        .on_click(move |_, _, cx| {
            let (key, text) = (key.clone(), text.clone());
            view.update(cx, |this, cx| this.copy(key, text, cx));
        })
}

/// A message's copy button, which shows while the pointer is over the message
/// (the element in `group`), and while it says it copied.
fn hover_copy(
    group: &SharedString,
    id: (&'static str, usize),
    text: &str,
    view: &Entity<ChatView>,
    cx: &App,
) -> impl IntoElement + use<> {
    let key = format!("{}-{}", id.0, id.1);
    let copied = view.read(cx).copied.as_ref().is_some_and(|(copied, _)| *copied == key);
    div()
        .when(!copied, |this| this.opacity(0.).group_hover(group.clone(), |style| style.opacity(1.)))
        .child(copy_button(id, key, text.to_owned(), view, cx))
}

/// Edit, on the user's last message, which shows while the pointer is over it.
fn hover_edit(
    group: &SharedString,
    index: usize,
    view: &Entity<ChatView>,
    cx: &App,
) -> Option<impl IntoElement + use<>> {
    let chat = view.read(cx);
    let items = &chat.transcript(cx).items;
    if items.iter().rposition(|item| matches!(item, Item::User { .. })) != Some(index) {
        return None;
    }
    let can_edit = chat.box_is_empty(cx);
    let view = view.clone();
    Some(
        div().opacity(0.).group_hover(group.clone(), |style| style.opacity(1.)).child(
            Button::new(("edit-last", index))
                .icon(icon(IconName::SquarePen, IconSize::Sm))
                .ghost()
                .small()
                .disabled(!can_edit)
                .tooltip(if can_edit { "Edit and send again" } else { "Send or clear the message box first" })
                .on_click(move |_, window, cx| view.update(cx, |this, cx| this.edit_last(window, cx))),
        ),
    )
}

impl ChatView {
    /// Puts the user's last message back in the message box to edit and send
    /// again, taking it and what followed back from the thread and the
    /// agent's conversation; for a message the agent's conversation can't go
    /// back before, it only stops the turn it started if that still runs.
    fn edit_last(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        if !self.box_is_empty(cx) {
            return;
        }
        let items = &self.transcript(cx).items;
        let Some(index) = items.iter().rposition(|item| matches!(item, Item::User { .. })) else { return };
        // Taken back from the agent's conversation too, when it can go back to before it.
        let message = if let Some(message) = self.runner.update(cx, |runner, cx| runner.rewind(index, cx)) {
            message
        } else {
            let Some(message) = self.thread(cx).last_message() else { return };
            if self.transcript(cx).busy {
                self.runner.update(cx, ThreadRunner::stop);
            }
            message
        };
        self.restore_message(message, window, cx);
    }

    /// Copies `text`; what copied it (`key`) shows a check for a moment.
    pub(super) fn copy(&mut self, key: String, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let reset = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1500)).await;
            let _ = this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            });
        });
        self.copied = Some((key, reset));
        cx.notify();
    }
}

/// Retry, on the failed or stopped turn that ends the thread: sends the
/// user's last message again.
fn retry_button(index: usize, view: &Entity<ChatView>, cx: &App) -> Option<Button> {
    let transcript = view.read(cx).transcript(cx);
    // A thread a usage limit paused goes on by itself, or with the banner's Resume now.
    if transcript.busy || index + 1 != transcript.items.len() || view.read(cx).runner.read(cx).pause().is_some() {
        return None;
    }
    let view = view.clone();
    Some(
        Button::new(("retry", index))
            .icon(icon(IconName::RotateCcw, IconSize::Sm))
            .label("Retry")
            .ghost()
            .small()
            .on_click(move |_, _, cx| {
                view.update(cx, |this, cx| this.runner.update(cx, ThreadRunner::retry));
            }),
    )
}

/// Whether `item` stays out of the conversation as the user sees it: where a
/// bot's session gave way to a fresh one, which the transcript keeps for the
/// runner and for debugging. Hidden items render as nothing, find skips them
/// and exports leave them out. Where a thread went on with another agent
/// shows, as one line.
pub(super) fn hidden(item: &Item) -> bool {
    match item {
        Item::FreshSession { continued, .. } => continued.is_none(),
        // As threads from before the handoff was kept out of sight marked it.
        Item::Notice { text } => text == "New session, from memory",
        _ => false,
    }
}

pub(super) fn render_item(
    item: &Item,
    index: usize,
    cwd: &Path,
    cx: &App,
    view: &Entity<ChatView>,
) -> gpui::AnyElement {
    let theme = cx.theme();
    // The conversation reads at the size of the message box.
    // The space after each item is its own, so a folded one takes none; less of it when compact.
    let after = if crate::ui::settings::prefs(cx).compact() { 20. } else { 38. };
    let row = div().w_full().max_w(px(COLUMN)).mx_auto().px_4().pt_1p5().pb(px(after)).text(Text::Base, cx);
    if let Some(label) = old_task_status(item)
        && let Some(workspace) = view.read(cx).workspace.as_ref().and_then(gpui::WeakEntity::upgrade)
        && workspace
            .read(cx)
            .is_user_chat(&ar_tasks::ThreadRef { project: cwd.to_path_buf(), id: view.read(cx).id.clone() }, cx)
    {
        return row.py_3().child(render_old_task_status(label, cx)).into_any_element();
    }
    match item {
        // What the app told the agent for the user, to go on: a line, not a message.
        Item::User { text, origin, at, .. } if AppPrompt::of(text, *origin).is_some() => {
            let prompt = AppPrompt::of(text, *origin).expect("matched above");
            row.py_3().child(render_app_prompt(prompt, *at, cx)).into_any_element()
        }
        Item::User { text, origin, cards, .. } if super::updates::is_update(*origin) => {
            row.pb_2().child(super::updates::render(cards, text, *origin, index, view, cx)).into_any_element()
        }
        Item::User { text, attachments, images, origin, .. } => row
            .child(
                v_flex()
                    .items_end()
                    .gap_1p5()
                    // Who it's from: the operator's name and face, or the app's, sending for them.
                    .child({
                        let header = h_flex().gap_2().text(Text::Sm, cx).text_color(theme.muted_foreground);
                        if origin.is_user() {
                            let operator = crate::ui::avatar::operator(Some(cwd), cx);
                            let name =
                                operator.as_ref().map_or_else(|| "You".to_owned(), |profile| profile.name.clone());
                            header.child(SharedString::from(name)).child(crate::ui::avatar::avatar(
                                operator.as_ref(),
                                IconSize::Lg,
                                cx,
                            ))
                        } else {
                            header.child("Agent Hub").child(crate::ui::avatar::actor_mark(
                                &ar_tasks::Actor::App,
                                Some(cwd),
                                IconSize::Lg,
                                cx,
                            ))
                        }
                    })
                    .when(!attachments.is_empty(), |this| {
                        this.child(h_flex().flex_wrap().justify_end().gap_1p5().children(attachments.iter().map(
                            |label| {
                                h_flex()
                                    .gap_1()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.border)
                                    .text(Text::Sm, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(icon(IconName::Paperclip, IconSize::Sm))
                                    .child(SharedString::from(label.clone()))
                            },
                        )))
                    })
                    .when(!images.is_empty(), |this| {
                        this.child(h_flex().flex_wrap().justify_end().gap_1p5().children(
                            images.iter().enumerate().map(|(number, path)| {
                                crate::ui::attachments::image_tile(
                                    ("user-image", index * 100 + number),
                                    path,
                                    160.,
                                    120.,
                                    cx,
                                )
                            }),
                        ))
                    })
                    .when(!text.is_empty(), |this| {
                        // Its copy button shows beside it on hover.
                        let group = SharedString::from(format!("user-{index}"));
                        this.child(
                            h_flex()
                                .group(group.clone())
                                .items_start()
                                .gap_1()
                                .children(hover_edit(&group, index, view, cx))
                                .child(hover_copy(&group, ("copy-user", index), text, view, cx))
                                .child(
                                    div()
                                        .max_w(px(600.))
                                        .px_3()
                                        .py_2()
                                        .rounded_lg()
                                        .bg(theme.secondary)
                                        .text_color(theme.secondary_foreground)
                                        .child(user_text(text, index, cx, view)),
                                ),
                        )
                    }),
            )
            .into_any_element(),
        Item::Agent { text } => {
            let chat = view.read(cx);
            let markdown = chat.find_document(index).map_or_else(
                || {
                    let folder = chat.folder.read(cx);
                    let linked = link_markdown(text, folder.path(), |path| folder.has_file(path));
                    TextView::markdown(("agent", index), SharedString::from(linked))
                },
                TextView::new,
            );
            let blocks_view = view.clone();
            let markdown = chat_links(markdown, view)
                .selectable(true)
                .selection_format(SelectionFormat::Plain)
                // Each code block has its own copy button.
                .code_block_actions(move |block, _, cx| {
                    let code = block.code();
                    let key = format!("code-{index}-{}", hash::hex(code.as_bytes()));
                    copy_button(SharedString::from(key.clone()), key, code.to_string(), &blocks_view, cx)
                });
            // The message's copy button shows below it on hover.
            let group = SharedString::from(format!("agent-{index}"));
            row.child(v_flex().group(group.clone()).gap_1().child(markdown).child(h_flex().child(hover_copy(
                &group,
                ("copy-agent", index),
                text,
                view,
                cx,
            ))))
            .into_any_element()
        }
        Item::Tool(tool) => {
            // A run of finished reads and searches shows as one row until opened.
            let chat = view.read(cx);
            let items = &chat.transcript(cx).items;
            let open = |run: &std::ops::Range<usize>| {
                chat.unfolded.contains(&run.start) || chat.find_item().is_some_and(|item| run.contains(&item))
            };
            match fold::run_at(items, index) {
                Some(run) if run.start == index => {
                    let open = open(&run);
                    let header = fold::render_header(run, items, open, view, cx);
                    row.child(
                        v_flex()
                            .gap_1p5()
                            .child(header)
                            .when(open, |this| this.child(render_tool(tool, index, cwd, cx, view))),
                    )
                    .into_any_element()
                }
                Some(run) if !open(&run) => div().into_any_element(),
                _ => row.child(render_tool(tool, index, cwd, cx, view)).into_any_element(),
            }
        }
        Item::Thinking { text, seconds } => {
            row.child(render_thinking(text, *seconds, index, cx, view)).into_any_element()
        }
        Item::Compacted { manual, tokens_before, tokens_after } => {
            row.py_3().child(render_compacted(*manual, *tokens_before, *tokens_after, cx)).into_any_element()
        }
        // A thread that went on with another agent or model says so, in one line.
        Item::FreshSession { handoff, continued: Some(continued), .. } => {
            row.child(render_continued(continued, handoff.as_deref(), index, cx, view)).into_any_element()
        }
        // A bot's fresh session is how it keeps its own context: nothing to see, not even a gap.
        Item::FreshSession { .. } => div().into_any_element(),
        Item::Notice { .. } if hidden(item) => div().into_any_element(),
        Item::Notice { text } => row
            .child(
                h_flex()
                    // As tall with its Retry button as without, so the list's measure holds.
                    .min_h(px(28.))
                    .gap_1p5()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child(icon(IconName::Square, IconSize::Sm))
                    .child(find::text(("notice", index), text, index, Part::Text, view, cx))
                    .children(retry_button(index, view, cx)),
            )
            .into_any_element(),
        Item::Error { text: error, hint } => row
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(px(TOOL_RADIUS))
                    .border_1()
                    .border_color(theme.danger.opacity(0.5))
                    .text(Text::Sm, cx)
                    .child(div().pt_0p5().child(icon(IconName::CircleAlert, IconSize::Md).text_color(theme.danger)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(find::text(("error", index), error, index, Part::Text, view, cx))
                            .when_some(hint.as_deref(), |this, hint| {
                                this.child(div().text_color(theme.muted_foreground).child(find::text(
                                    ("error-hint", index),
                                    hint,
                                    index,
                                    Part::Hint,
                                    view,
                                    cx,
                                )))
                            }),
                    )
                    .child(div().flex_none().min_h(px(28.)).children(retry_button(index, view, cx))),
            )
            .into_any_element(),
    }
}

/// Where a turn cut short (the app quit, or the agent ended, mid-turn) ended,
/// with Continue to let the agent go on.
pub(super) fn render_carry_on(view: &Entity<ChatView>, cx: &App) -> gpui::AnyElement {
    let view = view.clone();
    h_flex()
        .w_full()
        .max_w(px(COLUMN))
        .mx_auto()
        .px_4()
        .py_1p5()
        .gap_1p5()
        .min_h(px(28.))
        .text(Text::Sm, cx)
        .text_color(cx.theme().muted_foreground)
        .child(icon(IconName::CircleAlert, IconSize::Sm).text_color(cx.theme().warning))
        .child("Interrupted")
        .child(
            Button::new("carry-on")
                .icon(icon(IconName::Play, IconSize::Sm))
                .label("Continue")
                .ghost()
                .small()
                .on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| this.runner.update(cx, ThreadRunner::carry_on));
                }),
        )
        .into_any_element()
}

/// What the agent is doing, where its reply's text will appear.
/// `bot`: the bot it waits on, by name, when what it asks went to its bot.
pub(super) fn render_activity(activity: Option<Activity>, bot: Option<&str>, cx: &App) -> gpui::AnyElement {
    let Some(activity) = activity else { return div().into_any_element() };
    let (state, label) = activity_orb(activity);
    let label: SharedString = match bot {
        Some(bot) if activity == Activity::Waiting => format!("Waiting on {bot}").into(),
        _ => label.into(),
    };
    h_flex()
        .w_full()
        .max_w(px(COLUMN))
        .mx_auto()
        .px_4()
        .py_1p5()
        .gap_2()
        .text_color(cx.theme().muted_foreground)
        .child(orb("activity-orb", state, OrbSize::Small).tint(cx.theme().primary))
        .child(label)
        .into_any_element()
}

/// The orb and the word for what the agent is doing.
pub fn activity_orb(activity: Activity) -> (OrbState, &'static str) {
    match activity {
        Activity::Starting => (OrbState::Connecting, "Starting"),
        // A bot handing over to a fresh session is just thinking, as far as the user sees.
        Activity::Thinking | Activity::HandingOver => (OrbState::Solving, "Thinking"),
        Activity::Writing => (OrbState::Composing, "Writing"),
        Activity::Waiting => (OrbState::Breathing, "Waiting for you"),
        Activity::Tool(ToolKind::Read) => (OrbState::Searching, "Reading"),
        Activity::Tool(ToolKind::Search) => (OrbState::Searching, "Searching"),
        Activity::Tool(ToolKind::Edit) => (OrbState::Shaping, "Editing"),
        Activity::Tool(ToolKind::Run) => (OrbState::Working, "Running"),
        Activity::Tool(ToolKind::Delegate) => (OrbState::Weaving, "Delegating"),
        Activity::Tool(ToolKind::Skill) => (OrbState::Solving, "Using a skill"),
        Activity::Tool(ToolKind::Other) => (OrbState::Working, "Working"),
    }
}
