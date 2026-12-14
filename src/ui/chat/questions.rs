//! The agent's questions, answered in the message box's place: one at a
//! time, each by picking among its options or writing one's own answer,
//! then sent together. Skip declines them all. The message box, and what
//! was being written in it, come back once they're answered.
//!
//! What's picked and written is kept with the message being written, so it
//! survives switching threads and restarting the app.

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
    transparent_black,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use super::{COMPOSER_RADIUS, ChatView};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::{Answer, PermissionRequest, Prompt, PromptAnswer, Question};
use ar_store::threads::{AnswerDraft, Answering};

/// The questions of one request the agent waits on, being answered.
pub(super) struct Questionnaire {
    /// The request they came with.
    request: String,
    questions: Vec<Question>,
    answering: Answering,
    /// The row the keys are on: an option, or after them one's own answer.
    highlighted: usize,
    /// One's own answer to the question on screen.
    own: Entity<InputState>,
    focus: FocusHandle,
    _own_events: Subscription,
}

impl ChatView {
    /// The questions to answer here, with their request: the first the agent
    /// waits on that's the operator's, or that went to a bot but the
    /// operator chose to answer (or began to).
    fn pending_questions(&self, cx: &App) -> Option<(String, Vec<Question>)> {
        let runner = self.runner.read(cx);
        // Questions held from before a restart come after any live ones; Escape puts them away.
        let held = runner
            .transcript
            .held_questions()
            .map(|(_, request)| request)
            .filter(|request| !self.put_away.contains(&request.id));
        runner.transcript.requests().chain(held).find_map(|request| {
            let Some(Prompt::Questions { questions }) = &request.prompt else { return None };
            if questions.is_empty() {
                return None;
            }
            let operators = runner.waiting_on(&request.id).is_none()
                || self.answer_directly.contains(&request.id)
                || self.saved_answering.as_ref().is_some_and(|saved| saved.questions == texts(questions));
            operators.then(|| (request.id.clone(), questions.clone()))
        })
    }

    /// Whether the questions of request `id` are being answered here.
    pub(super) fn answers_here(&self, id: &str) -> bool {
        self.questionnaire.as_ref().is_some_and(|shown| shown.request == id)
    }

    /// Answers request `id` here, though it went to a bot.
    pub(super) fn answer_directly(&mut self, id: String, cx: &mut Context<Self>) {
        self.put_away.remove(&id);
        self.answer_directly.insert(id);
        // The questionnaire, once shown, takes the keys.
        self.refocus_input = true;
        cx.notify();
    }

    /// Shows the questionnaire for the questions waiting on the operator,
    /// or takes it away once nothing waits; before drawing.
    pub(super) fn sync_questionnaire(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted = self.pending_questions(cx);
        if self.questionnaire.as_ref().map(|shown| &shown.request) == wanted.as_ref().map(|(id, _)| id) {
            return;
        }
        // It takes the keys from the message box, whose place it takes, or
        // from the questionnaire it follows; not from what else has them.
        let had_keys = window.focused(cx).is_none()
            || self.input.read(cx).focus_handle(cx).is_focused(window)
            || self.questionnaire.as_ref().is_some_and(|shown| shown.focus.contains_focused(window, cx));
        let was_shown = self.questionnaire.take().is_some();
        let Some((request, questions)) = wanted else {
            if was_shown {
                // The message box comes back, as it was, with the keys.
                self.refocus_input = true;
                self.draft_changed(cx);
            }
            return;
        };
        let wanted_texts = texts(&questions);
        let saved = self.saved_answering.take_if(|saved| saved.questions == wanted_texts);
        let answering = answering_for(&questions, saved);
        let draft = answering.answers.get(answering.at).cloned().unwrap_or_default();
        let own = cx.new(|cx| {
            let mut own = InputState::new(window, cx).placeholder("Your own answer");
            own.set_value(draft.typed.clone(), window, cx);
            own
        });
        let own_events = cx.subscribe_in(&own, window, |this, own, event, window, cx| match event {
            InputEvent::Change => {
                let text = own.read(cx).value().to_string();
                this.write_own(text, cx);
            }
            InputEvent::PressEnter { .. } => this.next_question(window, cx),
            InputEvent::Focus => this.own_focused(cx),
            InputEvent::Blur => {}
        });
        let highlighted = first_row(&questions[answering.at], &draft);
        let focus = cx.focus_handle();
        if had_keys {
            focus.focus(window, cx);
        }
        self.questionnaire =
            Some(Questionnaire { request, questions, answering, highlighted, own, focus, _own_events: own_events });
        cx.notify();
    }

    /// Picks or unpicks `row` of the question on screen.
    fn pick_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = &mut self.questionnaire else { return };
        let at = shown.answering.at;
        let (Some(question), Some(draft)) = (shown.questions.get(at), shown.answering.answers.get_mut(at)) else {
            return;
        };
        let row = row.min(question.options.len());
        pick(draft, question, row);
        shown.highlighted = row;
        if row == question.options.len() && draft.own {
            shown.own.update(cx, |own, cx| own.focus(window, cx));
        } else {
            shown.focus.focus(window, cx);
        }
        self.draft_changed(cx);
        cx.notify();
    }

    /// Moves the keys `by` rows: a question that takes one answer picks the
    /// row they land on; one's own answer takes the keys to write it.
    fn move_row(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = &mut self.questionnaire else { return };
        let Some(question) = shown.questions.get(shown.answering.at) else { return };
        let own_row = question.options.len();
        let row = shown.highlighted.saturating_add_signed(by).min(own_row);
        if !question.multiple {
            self.pick_row(row, window, cx);
            return;
        }
        shown.highlighted = row;
        if row == own_row {
            shown.own.update(cx, |own, cx| own.focus(window, cx));
        } else {
            shown.focus.focus(window, cx);
        }
        cx.notify();
    }

    /// One's own answer was written: it's picked.
    fn write_own(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(shown) = &mut self.questionnaire else { return };
        let at = shown.answering.at;
        let (Some(question), Some(draft)) = (shown.questions.get(at), shown.answering.answers.get_mut(at)) else {
            return;
        };
        // Brought back when the question shows again, not written.
        if draft.typed == text {
            return;
        }
        write(draft, question, text);
        shown.highlighted = question.options.len();
        self.draft_changed(cx);
        cx.notify();
    }

    /// The field for one's own answer took the keys: its row is the one
    /// they're on, picked when the question takes one answer.
    fn own_focused(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = &mut self.questionnaire else { return };
        let at = shown.answering.at;
        let (Some(question), Some(draft)) = (shown.questions.get(at), shown.answering.answers.get_mut(at)) else {
            return;
        };
        shown.highlighted = question.options.len();
        if !question.multiple && !draft.own {
            pick(draft, question, question.options.len());
            self.draft_changed(cx);
        }
        cx.notify();
    }

    /// Goes on to the next question once this one is answered; after the
    /// last, sends the answers.
    fn next_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = &self.questionnaire else { return };
        let at = shown.answering.at;
        let answered = shown
            .questions
            .get(at)
            .zip(shown.answering.answers.get(at))
            .is_some_and(|(question, draft)| answer(question, draft).is_some());
        if !answered {
            return;
        }
        if at + 1 < shown.questions.len() {
            self.show_question(at + 1, window, cx);
        } else {
            self.send_answers(cx);
        }
    }

    /// Goes back to the question before, to change its answer.
    fn previous_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.questionnaire.as_ref().and_then(|shown| shown.answering.at.checked_sub(1)) else { return };
        self.show_question(at, window, cx);
    }

    fn show_question(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = &mut self.questionnaire else { return };
        let (Some(question), Some(draft)) = (shown.questions.get(at), shown.answering.answers.get(at)) else { return };
        shown.answering.at = at;
        shown.highlighted = first_row(question, draft);
        let typed = draft.typed.clone();
        shown.own.update(cx, |own, cx| own.set_value(typed, window, cx));
        shown.focus.focus(window, cx);
        self.draft_changed(cx);
        cx.notify();
    }

    /// The tool call that asks the questions on screen, while it waits.
    fn questionnaire_item(&self, cx: &App) -> Option<usize> {
        let shown = self.questionnaire.as_ref()?;
        let transcript = &self.runner.read(cx).transcript;
        transcript.asking(&shown.request).or_else(|| transcript.held_at(&shown.request)).map(|(index, _)| index)
    }

    /// Sends the answers to the agent, once every question has one.
    fn send_answers(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = &self.questionnaire else { return };
        let (Some(answers), Some(index)) = (answers(&shown.questions, &shown.answering), self.questionnaire_item(cx))
        else {
            return;
        };
        self.runner.update(cx, |runner, cx| runner.answer_prompt(index, &PromptAnswer::Answers(answers), cx));
    }

    /// Declines all the questions, as their Skip does.
    fn skip_questions(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.questionnaire_item(cx) else { return };
        self.runner.update(cx, |runner, cx| runner.answer(index, false, cx));
    }

    /// Escape: puts held questions (from before a restart) away to write a
    /// message first, their card offering to answer them; any other it skips.
    fn escape_questions(&mut self, cx: &mut Context<Self>) {
        let held = self
            .questionnaire
            .as_ref()
            .map(|shown| shown.request.clone())
            .filter(|id| self.runner.read(cx).transcript.held_at(id).is_some());
        let Some(id) = held else { return self.skip_questions(cx) };
        // What's picked so far is there again when they come back.
        self.saved_answering = self.questionnaire.as_ref().map(|shown| shown.answering.clone());
        self.put_away.insert(id);
        self.refocus_input = true;
        cx.notify();
    }

    /// The keys, while the questionnaire has them and not the field for
    /// one's own answer: arrows and numbers pick, Enter goes on. (Escape
    /// skips, through [`crate::ui::SkipQuestions`].)
    fn questionnaire_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = &self.questionnaire else { return };
        let keys = &event.keystroke;
        let modifiers = keys.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        if shown.own.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        let highlighted = shown.highlighted;
        match keys.key.as_str() {
            "up" => self.move_row(-1, window, cx),
            "down" => self.move_row(1, window, cx),
            "left" => self.previous_question(window, cx),
            "right" | "enter" => self.next_question(window, cx),
            "space" => self.pick_row(highlighted, window, cx),
            key => match key.parse::<usize>() {
                Ok(number @ 1..=9) => self.pick_row(number - 1, window, cx),
                _ => return,
            },
        }
        cx.stop_propagation();
    }

    /// The question on screen and its choices, with Back, Skip and Next
    /// (Send after the last), in the message box's place.
    pub(super) fn render_questionnaire(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown = self.questionnaire.as_ref()?;
        let at = shown.answering.at;
        let question = shown.questions.get(at)?;
        let draft = shown.answering.answers.get(at).cloned().unwrap_or_default();
        let theme = cx.theme().clone();
        let answered = answer(question, &draft).is_some();
        let last = at + 1 == shown.questions.len();
        let keyed = shown.focus.is_focused(window);
        let multiple = question.multiple;
        let row =
            |id: usize, picked: bool, cx: &mut Context<Self>| {
                let indicator = match (multiple, picked) {
                    (false, false) => IconName::Circle,
                    (false, true) => IconName::CircleDot,
                    (true, false) => IconName::Square,
                    (true, true) => IconName::SquareCheck,
                };
                h_flex()
                    .id(("question-choice", id))
                    .min_h(px(36.))
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(if keyed && shown.highlighted == id { theme.ring } else { transparent_black() })
                    .cursor_pointer()
                    .map(|row| {
                        if picked { row.bg(theme.primary.opacity(0.15)) } else { row.hover(|row| row.bg(theme.accent)) }
                    })
                    .child(
                        div()
                            .w(px(12.))
                            .flex_none()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .when(id < 9, |hint| hint.child(SharedString::from((id + 1).to_string()))),
                    )
                    .child(
                        div()
                            .id(("question-indicator", id))
                            .flex_none()
                            .child(icon(indicator, IconSize::Md).text_color(if picked {
                                theme.primary
                            } else {
                                theme.muted_foreground
                            }))
                            // Its mark picks and unpicks it, also one's own answer.
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.pick_row(id, window, cx);
                            })),
                    )
            };
        let options = question
            .options
            .iter()
            .enumerate()
            .map(|(id, option)| {
                row(id, draft.picked.contains(&id), cx)
                    .on_click(cx.listener(move |this, _, window, cx| this.pick_row(id, window, cx)))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().text(Text::Base, cx).child(SharedString::from(option.label.clone())))
                            .when(!option.description.trim().is_empty(), |label| {
                                label.child(
                                    div()
                                        .text(Text::Sm, cx)
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(option.description.clone())),
                                )
                            }),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let own_row = question.options.len();
        let own = row(own_row, draft.own, cx)
            .on_click(cx.listener(move |this, _, window, cx| {
                let Some(shown) = &this.questionnaire else { return };
                // Its field takes the keys; picked once something's written.
                shown.own.update(cx, |own, cx| own.focus(window, cx));
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text(Text::Base, cx)
                    .child(Input::new(&shown.own).appearance(false).cleanable(false).px_0()),
            );
        let dots = (shown.questions.len() > 1).then(|| {
            h_flex().gap_1().children(shown.questions.iter().enumerate().map(|(index, question)| {
                let done = shown.answering.answers.get(index).is_some_and(|draft| answer(question, draft).is_some());
                let color = if index == at {
                    theme.primary
                } else if done {
                    theme.muted_foreground
                } else {
                    theme.border
                };
                div().size(px(6.)).rounded_full().bg(color)
            }))
        });
        let header = question.header.trim();
        Some(
            v_flex()
                .id("questionnaire")
                .track_focus(&shown.focus)
                .key_context("Questionnaire")
                .gap_2()
                .p_3()
                .rounded(px(COMPOSER_RADIUS))
                .border_1()
                // The agent waits on these: a warning edge, as on a request to run a tool.
                .border_color(theme.warning.opacity(0.55))
                .bg(theme.muted)
                .on_key_down(cx.listener(Self::questionnaire_key))
                .on_action(cx.listener(|this, _: &crate::ui::SkipQuestions, _, cx| this.escape_questions(cx)))
                // In the field for one's own answer, Up goes back to the options
                // and Escape leaves the field; Escape again skips.
                .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                    let Some(shown) = &this.questionnaire else { return };
                    if shown.own.read(cx).focus_handle(cx).is_focused(window) {
                        cx.stop_propagation();
                        this.move_row(-1, window, cx);
                    }
                }))
                .capture_action(cx.listener(|_, _: &MoveDown, _, cx| cx.stop_propagation()))
                .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                    let Some(shown) = &this.questionnaire else { return };
                    cx.stop_propagation();
                    shown.focus.focus(window, cx);
                    cx.notify();
                }))
                .child(
                    h_flex()
                        .gap_2()
                        .min_h(px(16.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text(Text::Sm, cx)
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(header.to_owned())),
                        )
                        .children(dots),
                )
                .child(
                    div()
                        .text(Text::Base, cx)
                        .font_weight(FontWeight::MEDIUM)
                        .child(SharedString::from(question.question.clone())),
                )
                .child(v_flex().gap_0p5().children(options).child(own))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("question-back")
                                .label("Back")
                                .ghost()
                                .small()
                                .disabled(at == 0)
                                .on_click(cx.listener(|this, _, window, cx| this.previous_question(window, cx))),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("questions-skip")
                                .label("Skip")
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.skip_questions(cx))),
                        )
                        .child(
                            Button::new("question-next")
                                .label(if last { "Send" } else { "Next" })
                                .primary()
                                .small()
                                .disabled(!answered)
                                .on_click(cx.listener(|this, _, window, cx| this.next_question(window, cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Answers in progress, to keep with the message being written.
    pub(super) fn answering(&self, cx: &App) -> Option<Answering> {
        draft_answering(
            self.questionnaire.as_ref().map(|shown| &shown.answering),
            self.saved_answering.as_ref(),
            self.transcript(cx).held_questions().map(|(_, request)| request),
        )
        .cloned()
    }

    /// Answers in progress kept from before, for when their questions show.
    pub(super) fn restore_answering(&mut self, saved: Option<Answering>) {
        if saved.is_some() {
            self.saved_answering = saved;
            // Shown afresh, with them.
            self.questionnaire = None;
        }
    }

    /// The questionnaire takes the keys again, after something took them.
    pub(super) fn focus_questionnaire(&self, window: &mut Window, cx: &mut App) -> bool {
        let Some(shown) = &self.questionnaire else { return false };
        shown.focus.focus(window, cx);
        true
    }
}

/// Escape puts the questionnaire away, but the draft is still for a held request.
fn draft_answering<'a, 'r>(
    shown: Option<&'a Answering>,
    saved: Option<&'a Answering>,
    mut held: impl Iterator<Item = &'r PermissionRequest>,
) -> Option<&'a Answering> {
    shown.or_else(|| {
        saved.filter(|saved| {
            held.any(|request| {
                matches!(&request.prompt, Some(Prompt::Questions { questions }) if saved.questions == texts(questions))
            })
        })
    })
}

/// The questions' texts, which tell them apart.
fn texts(questions: &[Question]) -> Vec<String> {
    questions.iter().map(|question| question.question.clone()).collect()
}

/// Answers in progress for `questions`: those `saved`, if any, else none yet.
fn answering_for(questions: &[Question], saved: Option<Answering>) -> Answering {
    let mut answering = saved.unwrap_or_else(|| Answering { questions: texts(questions), ..Answering::default() });
    answering.answers.resize(questions.len(), AnswerDraft::default());
    for (question, draft) in questions.iter().zip(&mut answering.answers) {
        draft.picked.retain(|row| *row < question.options.len());
    }
    answering.at = answering.at.min(questions.len().saturating_sub(1));
    answering
}

/// The row the keys start on for `question`: its first pick, else its first row.
fn first_row(question: &Question, draft: &AnswerDraft) -> usize {
    draft.picked.first().copied().unwrap_or(if draft.own { question.options.len() } else { 0 })
}

/// Picks or unpicks `row` of `question`: one of its options, or after them
/// one's own answer. A question that takes one answer keeps one picked.
fn pick(draft: &mut AnswerDraft, question: &Question, row: usize) {
    let own = row >= question.options.len();
    if question.multiple {
        if own {
            draft.own = !draft.own;
        } else if let Some(at) = draft.picked.iter().position(|picked| *picked == row) {
            draft.picked.remove(at);
        } else {
            draft.picked.push(row);
            draft.picked.sort_unstable();
        }
    } else if own {
        draft.picked.clear();
        draft.own = true;
    } else {
        draft.picked = vec![row];
        draft.own = false;
    }
}

/// One's own answer to `question` is now `text`: written, it's picked.
fn write(draft: &mut AnswerDraft, question: &Question, text: String) {
    draft.typed = text;
    if !draft.own && !draft.typed.trim().is_empty() {
        pick(draft, question, question.options.len());
    }
}

/// The answer `draft` gives `question`, when it gives one.
fn answer(question: &Question, draft: &AnswerDraft) -> Option<Answer> {
    let picked = draft.picked.iter().filter_map(|row| question.options.get(*row)).map(|o| o.label.clone()).collect();
    let typed = if draft.own { draft.typed.trim().to_owned() } else { String::new() };
    Some(Answer { picked, typed }).filter(|answer| !answer.is_empty())
}

/// The answer to each question, once every one has one.
fn answers(questions: &[Question], answering: &Answering) -> Option<Vec<Answer>> {
    questions.iter().enumerate().map(|(at, question)| answer(question, answering.answers.get(at)?)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::Choice;

    fn question(multiple: bool) -> Question {
        Question {
            question: if multiple { "Which platforms?" } else { "Which color?" }.into(),
            header: String::new(),
            options: ["a", "b", "c"]
                .iter()
                .map(|label| Choice { label: (*label).into(), description: String::new() })
                .collect(),
            multiple,
        }
    }

    #[test]
    fn a_question_that_takes_one_answer_keeps_one_picked() {
        let one = question(false);
        let mut draft = AnswerDraft::default();
        assert_eq!(answer(&one, &draft), None);
        pick(&mut draft, &one, 1);
        pick(&mut draft, &one, 2);
        assert_eq!(answer(&one, &draft), Some(Answer::picked(["c"])));
        pick(&mut draft, &one, 2);
        assert_eq!(answer(&one, &draft), Some(Answer::picked(["c"])), "picking it again keeps it");
        // Writing one's own answer picks it in the option's place, and an option picked keeps what was written.
        write(&mut draft, &one, "teal".into());
        assert_eq!(answer(&one, &draft), Some(Answer::typed("teal")));
        pick(&mut draft, &one, 0);
        assert_eq!((answer(&one, &draft), draft.typed.as_str()), (Some(Answer::picked(["a"])), "teal"));
        pick(&mut draft, &one, 3);
        assert_eq!(answer(&one, &draft), Some(Answer::typed("teal")));
    }

    #[test]
    fn a_question_that_takes_any_adds_ones_own_answer_to_the_options() {
        let any = question(true);
        let mut draft = AnswerDraft::default();
        pick(&mut draft, &any, 2);
        pick(&mut draft, &any, 0);
        assert_eq!(answer(&any, &draft), Some(Answer::picked(["a", "c"])), "in the options' order");
        write(&mut draft, &any, "d".into());
        assert_eq!(answer(&any, &draft), Some(Answer { picked: vec!["a".into(), "c".into()], typed: "d".into() }));
        pick(&mut draft, &any, 3);
        pick(&mut draft, &any, 0);
        pick(&mut draft, &any, 2);
        assert_eq!(answer(&any, &draft), None, "nothing picked");
        // Picked but blank: no answer.
        pick(&mut draft, &any, 3);
        draft.typed = " ".into();
        assert_eq!(answer(&any, &draft), None);
    }

    #[test]
    fn answers_go_once_every_question_has_one_and_come_back_for_the_same_questions() {
        let questions = [question(false), question(true)];
        let mut answering = answering_for(&questions, None);
        assert_eq!(answering.answers.len(), 2);
        pick(&mut answering.answers[0], &questions[0], 1);
        assert_eq!(answers(&questions, &answering), None);
        write(&mut answering.answers[1], &questions[1], "own".into());
        assert_eq!(answers(&questions, &answering), Some(vec![Answer::picked(["b"]), Answer::typed("own")]));
        // Kept: brought back as they were, what no longer fits left out.
        answering.at = 5;
        answering.answers[0].picked = vec![7];
        let back = answering_for(&questions, Some(answering));
        assert_eq!((back.at, back.answers[0].picked.as_slice()), (1, &[][..]));
        assert_eq!(back.answers[1].typed, "own");
    }

    #[test]
    fn a_hidden_answer_is_saved_while_its_question_is_held() {
        let questions = vec![question(false)];
        let mut saved = answering_for(&questions, None);
        write(&mut saved.answers[0], &questions[0], "teal".into());
        let mut held = PermissionRequest {
            id: "held-question".into(),
            tool_call_id: None,
            tool: "AskUserQuestion".into(),
            kind: ar_agents::ToolKind::Other,
            summary: String::new(),
            input: "{}".into(),
            always: None,
            prompt: Some(Prompt::Questions { questions }),
        };
        assert_eq!(draft_answering(None, Some(&saved), std::iter::once(&held)), Some(&saved));
        held.prompt = Some(Prompt::Questions { questions: vec![question(true)] });
        assert_eq!(draft_answering(None, Some(&saved), std::iter::once(&held)), None);
        assert_eq!(draft_answering(None, Some(&saved), std::iter::empty()), None);
        assert_eq!(draft_answering(Some(&saved), None, std::iter::empty()), Some(&saved));
    }
}
