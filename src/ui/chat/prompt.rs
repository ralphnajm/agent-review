//! What the agent asks the user through a tool call, answered in place:
//! questions with options to pick, or a plan to approve before it starts.

use gpui::{
    App, Entity, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};

use super::{ChatView, TOOL_RADIUS};
use crate::ui::sizes::{SizeExt as _, Text};
use ar_agents::{Prompt, PromptAnswer, Question};

impl ChatView {
    /// Picks or unpicks option `choice` of question `question` of the prompt at `index`.
    fn pick(&mut self, index: usize, question: usize, choice: usize, multiple: bool, cx: &mut gpui::Context<Self>) {
        let picks = self.picks.entry(index).or_default();
        if picks.len() <= question {
            picks.resize(question + 1, Vec::new());
        }
        let picked = &mut picks[question];
        if let Some(at) = picked.iter().position(|picked| *picked == choice) {
            picked.remove(at);
        } else if multiple {
            picked.push(choice);
        } else {
            *picked = vec![choice];
        }
        cx.notify();
    }

    fn answer_prompt(&mut self, index: usize, answer: &PromptAnswer, cx: &mut gpui::Context<Self>) {
        self.picks.remove(&index);
        self.runner.update(cx, |runner, cx| runner.answer_prompt(index, answer, cx));
    }
}

/// The labels picked for each of `questions`, when every one has an answer.
pub(super) fn answers(questions: &[Question], picks: &[Vec<usize>]) -> Option<Vec<Vec<String>>> {
    questions
        .iter()
        .enumerate()
        .map(|(at, question)| {
            let picked = picks.get(at).filter(|picked| !picked.is_empty())?;
            Some(picked.iter().filter_map(|choice| question.options.get(*choice)).map(|c| c.label.clone()).collect())
        })
        .collect()
}

/// The prompt of the tool call at `index`, waiting for the user's answer.
pub(super) fn render_prompt(prompt: &Prompt, index: usize, view: &Entity<ChatView>, cx: &App) -> gpui::AnyElement {
    match prompt {
        Prompt::Questions { questions } => render_questions(questions, index, view, cx).into_any_element(),
        Prompt::Plan { plan } => render_plan(plan, index, view, cx).into_any_element(),
    }
}

fn render_questions(questions: &[Question], index: usize, view: &Entity<ChatView>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let picks = view.read(cx).picks.get(&index).cloned().unwrap_or_default();
    let answered = answers(questions, &picks);
    let asked = questions.iter().enumerate().map(|(at, question)| {
        let picked = picks.get(at).cloned().unwrap_or_default();
        let options = question.options.iter().enumerate().map(|(choice, option)| {
            let view = view.clone();
            let multiple = question.multiple;
            Button::new(("choice", index * 1000 + at * 100 + choice))
                .label(SharedString::from(option.label.clone()))
                .outline()
                .small()
                .selected(picked.contains(&choice))
                .when(!option.description.is_empty(), |this| {
                    this.tooltip(SharedString::from(option.description.clone()))
                })
                .on_click(move |_, _, cx| view.update(cx, |this, cx| this.pick(index, at, choice, multiple, cx)))
        });
        v_flex()
            .gap_1p5()
            .when(!question.header.is_empty(), |this| {
                this.child(
                    div()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(question.header.clone())),
                )
            })
            .child(div().font_weight(FontWeight::MEDIUM).child(SharedString::from(question.question.clone())))
            .child(h_flex().flex_wrap().gap_1p5().children(options))
    });
    let (send_view, skip_view) = (view.clone(), view.clone());
    v_flex().gap_3().text(Text::Base, cx).children(asked).child(
        h_flex()
            .gap_2()
            .child(
                Button::new(("answer", index)).label("Answer").primary().small().disabled(answered.is_none()).on_click(
                    move |_, _, cx| {
                        if let Some(answers) = answered.clone() {
                            send_view
                                .update(cx, |this, cx| this.answer_prompt(index, &PromptAnswer::Answers(answers), cx));
                        }
                    },
                ),
            )
            .child(Button::new(("skip", index)).label("Skip").ghost().small().on_click(move |_, _, cx| {
                skip_view.update(cx, |this, cx| this.answer(index, false, cx));
            })),
    )
}

fn render_plan(plan: &str, index: usize, view: &Entity<ChatView>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (approve_view, keep_view) = (view.clone(), view.clone());
    v_flex()
        .gap_2()
        .child(
            div()
                .px_3()
                .py_2()
                .rounded(px(TOOL_RADIUS))
                .border_1()
                .border_color(theme.border)
                .text(Text::Base, cx)
                .child(TextView::markdown(("plan", index), SharedString::from(plan.to_owned())).selectable(true)),
        )
        .child(
            h_flex()
                .gap_2()
                .child(Button::new(("approve", index)).label("Approve").primary().small().on_click(move |_, _, cx| {
                    approve_view.update(cx, |this, cx| this.answer_prompt(index, &PromptAnswer::Approve, cx));
                }))
                .child(Button::new(("keep-planning", index)).label("Keep planning").ghost().small().on_click(
                    move |_, _, cx| {
                        keep_view.update(cx, |this, cx| this.answer_prompt(index, &PromptAnswer::KeepPlanning, cx));
                    },
                )),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::Choice;

    #[test]
    fn every_question_needs_an_answer() {
        let question = |options: &[&str]| Question {
            question: "Which?".into(),
            header: String::new(),
            options: options
                .iter()
                .map(|label| Choice { label: (*label).into(), description: String::new() })
                .collect(),
            multiple: true,
        };
        let questions = [question(&["a", "b"]), question(&["c"])];
        assert_eq!(answers(&questions, &[vec![1]]), None);
        assert_eq!(answers(&questions, &[vec![1], vec![]]), None);
        assert_eq!(
            answers(&questions, &[vec![1, 0], vec![0]]),
            Some(vec![vec!["b".into(), "a".into()], vec!["c".into()]])
        );
    }
}
