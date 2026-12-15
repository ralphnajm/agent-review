//! The conversation's items: messages, notices, errors, and what the agent is doing.

use super::find::{self, Part};
use super::fold;
use super::links::{self, chat_links, link_markdown};
use super::marks::{
    old_task_status, render_app_prompt, render_compacted, render_continued, render_old_task_status, render_thinking,
};
use super::tool::{Place, place, render_tool};
use super::worked;
use super::{COLUMN, ChatView, TOOL_RADIUS};
use crate::runner::{AppPrompt, ThreadRunner};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    App, Context, ElementId, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::text::{MarkdownExtensions, SelectionFormat, TextView};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};
use gpui_component::{Disableable as _, Sizable as _};

use crate::ui::copy_button::CopyFeedback;
use crate::ui::icons::{IconName, icon};
use crate::ui::lightbox::Picture;
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::syntax;
use ar_agents::ToolKind;
use ar_agents::transcript::{Activity, Item, ToolStatus};
use ar_orbs::{OrbSize, OrbState};
use ar_repo::hash;

/// A message of the user's, with clickable references.
fn user_text(
    text: &str,
    images: &[PathBuf],
    gallery: Arc<[Picture]>,
    index: usize,
    cx: &App,
    view: &Entity<ChatView>,
) -> gpui::AnyElement {
    let found = message_links(text, images, view.read(cx).folder.read(cx), &crate::tasks::hosted_keys(cx));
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
    links::selectable_links(("user-text", index), text, &found, &marks, gallery, view).into_any_element()
}

/// The links in a message of the user's to `text` in the workspace at
/// `folder`: its files, tickets and reviews, files from elsewhere, and its
/// references to the `images` sent with it.
pub(super) fn message_links(
    text: &str,
    images: &[PathBuf],
    folder: &crate::ui::files::Folder,
    keys: &ar_tasks::hosted_keys::HostedKeys,
) -> Vec<links::Link> {
    let mut found = links::find_message_links(text, folder.path(), |path| folder.has_file(path), keys);
    links::add_links(&mut found, links::outside_files(text, folder.path()));
    links::add_links(&mut found, links::image_links(text, images));
    found.sort_by_key(|link| link.range.start);
    found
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
    let id = ElementId::from(id);
    let feedback = &view.read(cx).copy_feedback;
    let copied = feedback.read(cx).is_copied(&id);
    div()
        .when(!copied, |this| this.opacity(0.).group_hover(group.clone(), |style| style.opacity(1.)))
        .child(CopyFeedback::button(feedback, id, text.to_owned(), cx))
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
    if chat.thread(cx).is_done() || items.iter().rposition(|item| matches!(item, Item::User { .. })) != Some(index) {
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
        if self.thread(cx).is_done() || !self.box_is_empty(cx) {
            return;
        }
        let Some(index) = self.transcript(cx).last_message_index() else { return };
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
}

/// Retry, on the failed or stopped turn that ends the thread: sends the
/// user's last message again.
fn retry_button(index: usize, view: &Entity<ChatView>, cx: &App) -> Option<Button> {
    let thread = view.read(cx).thread(cx);
    let transcript = &thread.transcript;
    // A thread a usage limit paused goes on by itself, or with the banner's Resume now.
    if thread.is_done() || transcript.busy || index + 1 != transcript.items.len() || thread.pause().is_some() {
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

/// The agent's message, with its copy button below it on hover; beside its
/// last line instead when `amid` its turn's work, so the message sits as close
/// to the work after it as to the work before.
pub(super) fn render_agent(
    text: &str,
    index: usize,
    amid: bool,
    view: &Entity<ChatView>,
    cx: &App,
) -> gpui::AnyElement {
    let chat = view.read(cx);
    // While chat search has it, its ticket and review links stay links of
    // the text, which the search marks.
    let (markdown, extensions) = chat.find_document(index).map_or_else(
        || {
            let folder = chat.folder.read(cx);
            let linked =
                link_markdown(text, folder.path(), |path| folder.has_file(path), &crate::tasks::hosted_keys(cx));
            (TextView::markdown(("agent", index), SharedString::from(linked)), Some(links::extensions()))
        },
        |document| (TextView::new(document), None),
    );
    let feedback = chat.copy_feedback.clone();
    // Its widget blocks show as cards.
    let extensions = if text.contains(ar_tasks::widgets::LANGUAGE) {
        let cards = super::cards::CardsPlugin { view: view.clone(), index, message: text.into() };
        Some(extensions.unwrap_or_else(|| MarkdownExtensions::default().parser_revision(1)).plugin(cards))
    } else {
        extensions
    };
    let markdown = match extensions {
        Some(extensions) => markdown.markdown_extensions(extensions),
        None => markdown,
    };
    let markdown = chat_links(markdown, view)
        .selectable(true)
        .selection_format(SelectionFormat::Plain)
        // Each code block has its own copy button.
        .code_block_actions(move |block, _, cx| {
            let code = block.code();
            let id = SharedString::from(format!("code-{index}-{}", hash::hex(code.as_bytes())));
            CopyFeedback::button(&feedback, id.into(), code.to_string(), cx)
        });
    let group = SharedString::from(format!("agent-{index}"));
    let copy = hover_copy(&group, ("copy-agent", index), text, view, cx);
    if amid {
        return h_flex()
            .group(group)
            .items_end()
            .gap_2()
            .child(div().flex_1().min_w_0().child(markdown))
            .child(copy)
            .into_any_element();
    }
    v_flex().group(group).gap_1().child(markdown).child(h_flex().child(copy)).into_any_element()
}

/// A tool call's card; a run of finished reads and searches shows as one row
/// until opened, on its first call, so the others show nothing (`None`) then.
pub(super) fn render_call(
    tool: &ar_agents::transcript::Tool,
    index: usize,
    cwd: &Path,
    cx: &App,
    view: &Entity<ChatView>,
) -> Option<gpui::AnyElement> {
    let chat = view.read(cx);
    let items = &chat.transcript(cx).items;
    let open = |run: &std::ops::Range<usize>| {
        chat.unfolded.contains(&run.start) || chat.find_item().is_some_and(|item| run.contains(&item))
    };
    match fold::run_at(items, index) {
        Some(run) if run.start == index => {
            let open = open(&run);
            let header = fold::render_header(run, items, open, view, cx);
            Some(
                v_flex()
                    .gap_1p5()
                    .child(header)
                    .when(open, |this| this.child(render_tool(tool, index, cwd, cx, view)))
                    .into_any_element(),
            )
        }
        Some(run) if !open(&run) => None,
        _ => Some(render_tool(tool, index, cwd, cx, view)),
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
            .is_user_chat(&ar_tasks::ThreadRef { repo: cwd.to_path_buf(), id: view.read(cx).id.clone() }, cx)
    {
        return row.py_3().child(render_old_task_status(label, cx)).into_any_element();
    }
    // Each run of the turn's thoughts and tool calls folds into a row; the agent's words show between them.
    let transcript = view.read(cx).transcript(cx);
    if let Some(worked) = worked::worked_at(&transcript.items, index, transcript.busy) {
        return worked::render(item, index, &worked, cwd, cx, view);
    }
    match item {
        // What the user wrote elsewhere, such as a comment on a review: the agent has it, the chat doesn't show it.
        Item::User { origin: ar_agents::delivery::Origin::Quiet, .. } => div().into_any_element(),
        // What the app told the agent for the user, to go on: a line, not a message.
        Item::User { text, origin, at, .. } if AppPrompt::of(text, *origin).is_some() => {
            let prompt = AppPrompt::of(text, *origin).expect("matched above");
            row.py_3().child(render_app_prompt(prompt, *at, cx)).into_any_element()
        }
        Item::User { text, origin, cards, .. } if super::updates::is_update(*origin) => {
            row.pb_2().child(super::updates::render(cards, text, *origin, index, view, cx)).into_any_element()
        }
        Item::User { text, attachments, images, origin, .. } => {
            let gallery: Arc<[Picture]> = super::attached::gallery(images, &view.read(cx).thread(cx).scratch()).into();
            let referenced: Vec<usize> =
                super::attached::references(text).into_iter().map(|(_, number)| number).collect();
            let mut unreferenced =
                images.iter().enumerate().filter(|(number, _)| !referenced.contains(&(number + 1))).peekable();
            row.child(
                v_flex()
                    .max_w_full()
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
                    // An image shows as its chip where the text refers to it; one it
                    // doesn't (sent before chips, or by the app) shows above it.
                    .when(unreferenced.peek().is_some(), |this| {
                        this.child(h_flex().flex_wrap().justify_end().gap_1p5().children(unreferenced.map(
                            |(number, path)| {
                                crate::ui::attachments::image_tile(
                                    ("user-image", index * 100 + number),
                                    path,
                                    gallery.clone(),
                                    160.,
                                    120.,
                                    cx,
                                )
                            },
                        )))
                    })
                    .when(!text.is_empty(), |this| {
                        // Its copy button shows beside it on hover.
                        let group = SharedString::from(format!("user-{index}"));
                        this.child(
                            h_flex()
                                .max_w_full()
                                .group(group.clone())
                                .items_start()
                                .gap_1()
                                .children(hover_edit(&group, index, view, cx))
                                .child(hover_copy(&group, ("copy-user", index), text, view, cx))
                                .child(
                                    div()
                                        .min_w_0()
                                        .max_w(px(600.))
                                        .px_3()
                                        .py_2()
                                        .rounded_lg()
                                        .bg(theme.secondary)
                                        .text_color(theme.secondary_foreground)
                                        .child(user_text(text, images, gallery.clone(), index, cx, view)),
                                ),
                        )
                    }),
            )
            .into_any_element()
        }
        // A turn reads as one block: its words sit close to the work around them.
        Item::Agent { text, .. } if worked::leads_to_work(&transcript.items, index, transcript.busy) => {
            row.pb_3().child(render_agent(text, index, true, view, cx)).into_any_element()
        }
        Item::Agent { text, .. } => row.child(render_agent(text, index, false, view, cx)).into_any_element(),
        Item::Tool(tool) => match render_call(tool, index, cwd, cx, view) {
            Some(call) => row.child(call).into_any_element(),
            None => div().into_any_element(),
        },
        Item::Thinking { text, seconds } => row
            .when(worked::leads_to_words(&transcript.items, index), gpui::Styled::pb_1)
            .child(render_thinking(text, *seconds, index, cx, view))
            .into_any_element(),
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

/// Whether the last of `items` is a call's row that already shows it running,
/// on its own or as the latest step of its run of work.
pub(super) fn running_row_shown(items: &[Item]) -> bool {
    matches!(items.last(), Some(Item::Tool(tool)) if tool.status == ToolStatus::Running && place(tool) == Place::Work)
}

/// What the agent is doing, where its reply's text will appear.
/// `bot`: the bot it waits on, by name, when what it asks went to its bot.
/// `shown`: a call's row above already says it; the row stays, blank, so
/// nothing moves as calls come and go.
pub(super) fn render_activity(
    activity: Option<Activity>,
    bot: Option<&str>,
    shown: bool,
    cx: &App,
) -> gpui::AnyElement {
    let Some(activity) = activity else { return div().into_any_element() };
    let row = h_flex()
        .w_full()
        .max_w(px(COLUMN))
        .mx_auto()
        .px_4()
        .py_1p5()
        .gap_2()
        // As tall blank as with its orb.
        .min_h(px(OrbSize::Small.px() + 12.))
        .text(Text::Sm, cx)
        .text_color(cx.theme().muted_foreground);
    if shown && matches!(activity, Activity::Tool(_)) {
        return row.into_any_element();
    }
    let (state, label) = activity_orb(activity);
    let label: SharedString = match bot {
        Some(bot) if activity == Activity::Waiting => format!("Waiting on {bot}").into(),
        _ => label.into(),
    };
    row.child(orb("activity-orb", state, OrbSize::Small).tint(cx.theme().primary)).child(label).into_any_element()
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

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::transcript::Tool;

    fn call(status: ToolStatus, server: Option<&str>, name: &str) -> Item {
        Item::Tool(Box::new(Tool {
            id: String::new(),
            name: name.into(),
            kind: ToolKind::Run,
            summary: String::new(),
            status,
            output: None,
            label: name.into(),
            server: server.map(Into::into),
            input: "{}".into(),
            subagent: None,
            asked: None,
        }))
    }

    #[test]
    fn a_running_call_last_says_it_already() {
        assert!(running_row_shown(&[call(ToolStatus::Running, None, "Bash")]));
        assert!(!running_row_shown(&[call(ToolStatus::Done, None, "Bash")]));
        assert!(!running_row_shown(&[]));
        // The agent's words after it say something else.
        let words = Item::Agent { text: "Hm".into(), at: None };
        assert!(!running_row_shown(&[call(ToolStatus::Running, None, "Bash"), words]));
        // A call that shows nowhere says nothing.
        assert!(!running_row_shown(&[call(ToolStatus::Running, Some(ar_tools::mcp::SERVER_NAME), "set_plan")]));
    }
}
