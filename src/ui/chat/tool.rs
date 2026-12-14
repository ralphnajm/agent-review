//! A tool call's card: a row saying what was called, which opens to the
//! call in full and what it returned; with the permission prompt when it
//! waits for the user. Questions the agent asks read as a record of what it
//! asked and what it was told; they're answered in the message box's place.

use super::find::{self, Part};
use super::items::activity_orb;
use super::links::{self, linked_text};
use super::{ChatView, TOOL_RADIUS};
use super::{prompt, review_card, subagent, tool_diff};
use gpui_base::SelectableText;
use std::path::Path;

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use serde_json::Value;

use crate::agents;
use crate::reviews::review_id;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::syntax;
use ar_agents::transcript::{Activity, Tool, ToolStatus, relative_paths};
use ar_agents::{Answer, Prompt, Question, ToolKind};
use ar_orbs::OrbSize;
use ar_syntax::Language;
use ar_tools::mcp::{self, Described};

/// Output lines shown before "Show all".
const OUTPUT_LINES: usize = 20;

/// Where a call shows in the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// With the rest of the turn's work, folded into its row.
    Work,
    /// Nowhere: shown elsewhere already, such as the plan.
    Hidden,
    /// On its own, outside the turn's work: what waits for the user, the
    /// questions the agent asked, and the review it asked for.
    Own,
}

/// Where the call `tool` shows.
pub(super) fn place(tool: &Tool) -> Place {
    if matches!(tool.status, ToolStatus::Asking(_)) || asked(tool).is_some() {
        return Place::Own;
    }
    // Only the app's own tools have a look of their own.
    if tool.server.as_deref() != Some(mcp::SERVER_NAME) {
        return Place::Work;
    }
    match mcp::describe(tool.label(), &tool.input) {
        Some(Described::Hidden) => Place::Hidden,
        Some(Described::Review)
            if tool.status == ToolStatus::Done && tool.output.as_deref().and_then(review_id).is_some() =>
        {
            Place::Own
        }
        _ => Place::Work,
    }
}

pub(super) fn render_tool(tool: &Tool, index: usize, cwd: &Path, cx: &App, view: &Entity<ChatView>) -> AnyElement {
    if let Some((questions, answers)) = asked(tool) {
        return render_asked(tool, questions, answers, index, cx, view);
    }
    let theme = cx.theme();
    let asking = matches!(tool.status, ToolStatus::Asking(_));
    // A question or a plan, waiting for the user, shows in place of Allow and Deny.
    let prompt = match &tool.status {
        ToolStatus::Asking(request) => request.prompt.clone(),
        _ => None,
    };
    // The app's own tools read as words; the plan has a card of its own.
    let described =
        (tool.server.as_deref() == Some(mcp::SERVER_NAME)).then(|| mcp::describe(tool.label(), &tool.input)).flatten();
    let show_match = view.read(cx).find_item() == Some(index);
    if described == Some(Described::Hidden) && !asking && !show_match {
        return div().into_any_element();
    }
    // A review the agent asked for shows as the review's card.
    if described == Some(Described::Review)
        && !show_match
        && tool.status == ToolStatus::Done
        && let Some(id) = tool.output.as_deref().and_then(review_id)
    {
        return review_card::render(id, index, cx, view);
    }
    // What went to the thread's bot waits on it; the user may still answer.
    let bot = match &tool.status {
        ToolStatus::Asking(request) => view
            .read(cx)
            .runner()
            .read(cx)
            .waiting_on(&request.id)
            .map(|bot| SharedString::from(format!("Waiting on {bot}"))),
        _ => None,
    };
    let (glyph, status, color): (_, SharedString, _) = match &tool.status {
        ToolStatus::Asking(_) if prompt.is_some() => {
            (IconName::MessageCircleQuestionMark, bot.unwrap_or("Asks you".into()), theme.warning)
        }
        ToolStatus::Asking(_) => (IconName::TriangleAlert, bot.unwrap_or("Asks to run".into()), theme.warning),
        ToolStatus::Running => (IconName::Check, "Running".into(), theme.muted_foreground),
        ToolStatus::Done => (IconName::Check, "Ran".into(), theme.muted_foreground),
        ToolStatus::Failed => (IconName::CircleX, "Failed".into(), theme.danger),
        ToolStatus::Denied => (IconName::Ban, "Denied".into(), theme.muted_foreground),
        ToolStatus::Interrupted | ToolStatus::Held(_) => (IconName::CircleX, "Stopped".into(), theme.muted_foreground),
    };
    let mark = if tool.status == ToolStatus::Running {
        orb(("tool-orb", index), activity_orb(Activity::Tool(tool.kind)).0, OrbSize::Small)
            .tint(theme.primary)
            .into_any_element()
    } else if tool.kind == ToolKind::Skill && tool.status == ToolStatus::Done {
        icon(IconName::Sparkles, IconSize::Md).text_color(color).into_any_element()
    } else {
        icon(glyph, IconSize::Md).text_color(color).into_any_element()
    };
    // A change to files shows as a diff.
    let edits = view
        .read(cx)
        .agent_kind(cx)
        .and_then(agents::adapter)
        .map_or_default(|adapter| adapter.edits(&tool.name, &tool.input));
    let failed = tool.status == ToolStatus::Failed;
    let run = tool.subagent.as_ref();
    let body = if let Some(run) = run {
        // A subagent's calls, then its answer.
        Some(subagent::render_run(run, body(tool, index, cx, view), cx).into_any_element())
    } else if show_match {
        body(tool, index, cx, view)
    } else if !edits.is_empty() && !failed {
        Some(tool_diff::render_edits(&edits, index, view.entity_id(), cx).into_any_element())
    } else if described.is_none() || failed {
        // The app's own calls say all there is in their row, unless they failed.
        body(tool, index, cx, view)
    } else {
        None
    };
    let has_body = body.is_some();
    // A failed call opens to its error, a change to its diff.
    let open = has_body && (show_match || view.read(cx).is_open(index, failed || !edits.is_empty()));
    let what = match (&prompt, described) {
        // What the agent asks reads as what it is; the question or plan follows below.
        (Some(prompt), _) => h_flex()
            .gap_2()
            .child(div().flex_none().text_color(color).child(status))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(match prompt {
                Prompt::Questions { questions } if questions.len() == 1 => "A question",
                Prompt::Questions { .. } => "Questions",
                Prompt::Plan { .. } => "A plan",
            }))
            .into_any_element(),
        (None, Some(Described::Shown { title, file })) => h_flex()
            .gap_2()
            .min_w_0()
            .child(div().flex_none().child(title))
            .when_some(file, |this, file| this.child(mono(file_link(&file, index, cwd, cx, view), cx)))
            .into_any_element(),
        (None, _) => h_flex()
            .gap_2()
            .min_w_0()
            .child(div().flex_none().text_color(color).child(status))
            .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(
                // A subagent goes by its own name.
                run.and_then(|run| run.kind.clone()).unwrap_or_else(|| tool.label().to_owned()),
            )))
            .when_some(tool.server.clone(), |this, server| this.child(badge(server, cx)))
            .child(mono(summary(tool, index, cwd, cx, view), cx))
            .into_any_element(),
    };
    let toggle = view.clone();
    v_flex()
        .relative()
        .gap_1p5()
        .px_3()
        .py_2()
        .when(asking, |this| this.rounded(px(TOOL_RADIUS)).border_1().border_color(theme.warning))
        .text(Text::Sm, cx)
        .child(
            h_flex()
                .id(("tool-head", index))
                .gap_2()
                .min_w_0()
                .when(has_body, |this| {
                    this.cursor_pointer().on_click(move |_, _, cx| toggle.update(cx, |this, cx| this.toggle(index, cx)))
                })
                .child(mark)
                .child(div().flex_1().min_w_0().child(what))
                .when(!edits.is_empty(), |this| this.child(tool_diff::render_counts(&edits, cx)))
                .children(run.and_then(|run| subagent::render_count(run, cx)))
                .when(has_body, |this| {
                    this.child(
                        icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, IconSize::Sm)
                            .text_color(theme.muted_foreground),
                    )
                }),
        )
        .when(!open, |this| this.children(run.and_then(|run| subagent::render_progress(run, cx))))
        .children(body.filter(|_| open || (asking && prompt.is_none())))
        .when_some(prompt, |this, prompt| {
            let request = match &tool.status {
                ToolStatus::Asking(request) => Some(request.id.as_str()),
                _ => None,
            };
            this.children(prompt::render_prompt(&prompt, request, index, view, cx))
        })
        .when(asking && !matches!(&tool.status, ToolStatus::Asking(request) if request.prompt.is_some()), |this| {
            let (allow_view, always_view, deny_view) = (view.clone(), view.clone(), view.clone());
            let always = matches!(&tool.status, ToolStatus::Asking(request) if request.always.is_some());
            this.child(
                h_flex()
                    .gap_2()
                    .child(Button::new(("allow", index)).label("Allow").primary().small().on_click(move |_, _, cx| {
                        allow_view.update(cx, |this, cx| this.answer(index, true, cx));
                    }))
                    .when(always, |this| {
                        this.child(
                            Button::new(("always", index)).label("Always allow").ghost().small().on_click(
                                move |_, _, cx| always_view.update(cx, |this, cx| this.answer_always(index, cx)),
                            ),
                        )
                    })
                    .child(Button::new(("deny", index)).label("Deny").ghost().small().on_click(move |_, _, cx| {
                        deny_view.update(cx, |this, cx| this.answer(index, false, cx));
                    })),
            )
        })
        .into_any_element()
}

/// The questions the tool call asks or asked, and the answers they got, if any.
fn asked(tool: &Tool) -> Option<(&[Question], Option<&[Answer]>)> {
    match (&tool.status, &tool.asked) {
        (ToolStatus::Asking(request) | ToolStatus::Held(request), None) => match &request.prompt {
            Some(Prompt::Questions { questions }) => Some((questions.as_slice(), None)),
            _ => None,
        },
        (_, Some(asked)) => Some((asked.questions.as_slice(), asked.answers.as_deref())),
        _ => None,
    }
}

/// Questions the agent asked, read-only: each with the answer it got. While
/// they wait on a bot, the operator may answer them instead.
fn render_asked(
    tool: &Tool,
    questions: &[Question],
    answers: Option<&[Answer]>,
    index: usize,
    cx: &App,
    view: &Entity<ChatView>,
) -> AnyElement {
    let theme = cx.theme();
    let chat = view.read(cx);
    // Held questions, from before a restart, wait on the user until decided.
    let held = matches!(tool.status, ToolStatus::Held(_)) && tool.asked.is_none();
    let waiting = match &tool.status {
        ToolStatus::Asking(request) => Some(request.id.clone()),
        ToolStatus::Held(request) if held => Some(request.id.clone()),
        _ => None,
    };
    let bot = waiting.as_deref().and_then(|id| chat.runner().read(cx).waiting_on(id));
    let (status, color): (SharedString, _) = match (&tool.status, answers) {
        (ToolStatus::Asking(_), _) => {
            (bot.map_or_else(|| "Asks you".into(), |bot| format!("Waiting on {bot}").into()), theme.warning)
        }
        _ if held => ("Asks you".into(), theme.warning),
        (_, Some(_)) => ("Answered".into(), theme.muted_foreground),
        (ToolStatus::Denied | ToolStatus::Held(_), None) => ("Skipped".into(), theme.muted_foreground),
        (_, None) => ("Not answered".into(), theme.muted_foreground),
    };
    // What went to the thread's bot, the operator may answer here instead.
    // Held questions too, when the questionnaire was put away to write a message.
    let answer_instead = waiting.clone().filter(|id| (bot.is_some() || held) && !chat.answers_here(id)).map(|id| {
        let view = view.clone();
        Button::new(("answer-instead", index))
            .label("Answer")
            .ghost()
            .small()
            .on_click(move |_, _, cx| view.update(cx, |this, cx| this.answer_directly(id.clone(), cx)))
    });
    let asked = questions.iter().enumerate().map(|(at, question)| {
        let answer = answers.and_then(|answers| answers.get(at)).map(Answer::text).filter(|text| !text.is_empty());
        v_flex()
            .gap_0p5()
            .child(div().text_color(theme.muted_foreground).child(SharedString::from(question.question.clone())))
            .when_some(answer, |this, answer| {
                this.child(
                    h_flex()
                        .gap_1p5()
                        .child(icon(IconName::CornerDownRight, IconSize::Sm).text_color(theme.muted_foreground))
                        .child(div().min_w_0().child(SharedString::from(answer))),
                )
            })
    });
    v_flex()
        .id(("asked", index))
        .gap_1p5()
        .px_3()
        .py_2()
        .rounded(px(TOOL_RADIUS))
        .border_1()
        .border_color(if waiting.is_some() { theme.warning } else { theme.border })
        .text(Text::Sm, cx)
        .child(
            h_flex()
                .gap_2()
                .min_w_0()
                .child(icon(IconName::MessageCircleQuestionMark, IconSize::Md).text_color(color))
                .child(div().flex_none().text_color(color).child(status))
                .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(if questions.len() == 1 {
                    "A question"
                } else {
                    "Questions"
                }))
                .children(answer_instead),
        )
        .child(v_flex().gap_1p5().children(asked))
        .into_any_element()
}

/// What an open card shows: a command in full, and what the call returned.
fn body(tool: &Tool, index: usize, cx: &App, view: &Entity<ChatView>) -> Option<AnyElement> {
    let theme = cx.theme();
    let input: Value = serde_json::from_str(&tool.input).unwrap_or_default();
    // A shell command in full, when the summary had to cut it.
    let command = (tool.kind == ToolKind::Run)
        .then(|| input.get("command").and_then(Value::as_str).map(str::trim).map(str::to_owned))
        .flatten()
        .filter(|command| *command != tool.summary);
    let output = tool.output.as_deref().map(str::trim_end).filter(|output| !output.trim().is_empty());
    if command.is_none() && output.is_none() {
        return None;
    }
    let output = output.map(|output| {
        let chat = view.read(cx);
        let full = chat.shows_full_output(index) || chat.find_item() == Some(index);
        let preview = (!full).then(|| output.match_indices('\n').nth(OUTPUT_LINES - 1)).flatten();
        let shown = preview.map_or(output, |(end, _)| &output[..end]);
        let lines = output.lines().count();
        let show_all = view.clone();
        v_flex()
            .gap_1()
            .child(block(cx).when(tool.status == ToolStatus::Failed, |this| this.text_color(theme.danger)).child(
                find::styled_text(
                    ("tool-output", index),
                    shown,
                    output_language(tool, command.as_deref()).map_or_default(|(language, numbered)| {
                        syntax::text(language, shown, numbered, view.entity_id(), cx)
                    }),
                    index,
                    Part::Text,
                    view,
                    cx,
                ),
            ))
            .when(preview.is_some(), |this| {
                this.child(
                    Button::new(("show-all", index))
                        .label(SharedString::from(format!("Show all {lines} lines")))
                        .ghost()
                        .small()
                        .on_click(move |_, _, cx| show_all.update(cx, |this, cx| this.show_full_output(index, cx))),
                )
            })
    });
    Some(
        v_flex()
            .gap_1p5()
            .when_some(command, |this, command| {
                this.child(block(cx).child(SelectableText::new(("tool-command", index), format!("$ {command}"))))
            })
            .children(output)
            .into_any_element(),
    )
}

/// The language of what `tool` returned, when it's known, and whether its
/// lines are numbered: a file it read, or what a command such as `git diff`
/// or `cat` printed.
fn output_language(tool: &Tool, command: Option<&str>) -> Option<(Language, bool)> {
    match tool.kind {
        ToolKind::Read if !tool.summary.contains("://") => {
            Language::for_path(tool.summary.trim()).map(|language| (language, true))
        }
        ToolKind::Run => Language::for_command(command.unwrap_or(&tool.summary)).map(|language| (language, false)),
        _ => None,
    }
}

/// Text in the monospace font, in a quiet box.
fn block(cx: &App) -> gpui::Div {
    let theme = cx.theme();
    div()
        .px_2()
        .py_1p5()
        .rounded(px(TOOL_RADIUS - 2.))
        .bg(theme.muted)
        .font_family(theme.mono_font_family.clone())
        .text(Text::Sm, cx)
        .text_color(theme.muted_foreground)
}

/// An MCP server's name beside its tool's.
fn badge(server: String, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .flex_none()
        .px_1p5()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .text(Text::Xs, cx)
        .text_color(theme.muted_foreground)
        .child(SharedString::from(server))
}

fn mono(content: AnyElement, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .min_w_0()
        .truncate()
        .font_family(theme.mono_font_family.clone())
        .text_color(theme.muted_foreground)
        .child(content)
}

/// What a tool call is about, its files as links.
fn summary(tool: &Tool, index: usize, cwd: &Path, cx: &App, view: &Entity<ChatView>) -> AnyElement {
    let text = relative_paths(&tool.summary, cwd);
    let folder = view.read(cx).folder.read(cx);
    let found = links::find(&text, folder.path(), |path| folder.has_file(path));
    if found.is_empty() {
        return SharedString::from(text).into_any_element();
    }
    linked_text(("tool-summary", index), &text, found, view, cx).into_any_element()
}

/// A file the app's own tool was about, as a link.
fn file_link(file: &str, index: usize, cwd: &Path, cx: &App, view: &Entity<ChatView>) -> AnyElement {
    let text = relative_paths(file, cwd);
    let folder = view.read(cx).folder.read(cx);
    let found = links::find(&text, folder.path(), |path| folder.has_file(path));
    if found.is_empty() {
        return SharedString::from(text).into_any_element();
    }
    linked_text(("tool-file", index), &text, found, view, cx).into_any_element()
}
