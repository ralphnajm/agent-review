//! Deciding a request a thread's agent waits on (its questions, its plan, a
//! tool it asks to run) from outside the thread: by the bot it works for, or
//! the agent that started it. The decision is checked against the request
//! before anything goes to the agent, and the request is described in words
//! for whoever decides it.

use std::fmt::Write as _;

use crate::{PermissionRequest, Prompt, PromptAnswer};

/// The most of a tool's input a description shows.
const INPUT_MOST: usize = 2000;

/// What a request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asks {
    /// Answers to its questions.
    Answers,
    /// Approval of its plan.
    Plan,
    /// Permission to run a tool.
    Permission,
}

impl Asks {
    pub fn of(request: &PermissionRequest) -> Self {
        match &request.prompt {
            Some(Prompt::Questions { .. }) => Self::Answers,
            Some(Prompt::Plan { .. }) => Self::Plan,
            None => Self::Permission,
        }
    }
}

/// What someone decided about a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The labels picked for each question, in the questions' order.
    Answers(Vec<Vec<String>>),
    /// Allow the tool call, or deny it.
    Permit { allow: bool },
    /// Approve the plan, or have the agent keep planning.
    Plan { approve: bool },
}

/// What goes to the agent for a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// A permission, allowed or not.
    Permission(bool),
    /// An answer to what it asked.
    Prompt(PromptAnswer),
}

impl Reply {
    /// Whether the tool call goes ahead.
    pub fn allows(&self) -> bool {
        match self {
            Self::Permission(allow) => *allow,
            Self::Prompt(answer) => *answer != PromptAnswer::KeepPlanning,
        }
    }
}

impl Decision {
    /// What the decision is for.
    pub fn asks(&self) -> Asks {
        match self {
            Self::Answers(_) => Asks::Answers,
            Self::Permit { .. } => Asks::Permission,
            Self::Plan { .. } => Asks::Plan,
        }
    }

    /// The reply to `request` this decision makes, once it fits the request:
    /// the kind it asks for, an answer for each question, options it has
    /// (their labels as the request spells them), one for a question that
    /// takes one. Why it doesn't fit, otherwise.
    pub fn reply_to(&self, request: &PermissionRequest) -> Result<Reply, String> {
        let asks = Asks::of(request);
        if asks != self.asks() {
            return Err(format!("It asks for {}, not {}", asks_for(asks), asks_for(self.asks())));
        }
        Ok(match (self, &request.prompt) {
            (Self::Answers(picked), Some(Prompt::Questions { questions })) => {
                if picked.len() != questions.len() {
                    return Err(format!(
                        "It asks {} question{}: give an answer for each, in order",
                        questions.len(),
                        if questions.len() == 1 { "" } else { "s" }
                    ));
                }
                let answers = questions
                    .iter()
                    .zip(picked)
                    .map(|(question, labels)| {
                        let labels: Vec<&str> =
                            labels.iter().map(|label| label.trim()).filter(|label| !label.is_empty()).collect();
                        if labels.is_empty() {
                            return Err(format!("Pick an option for \"{}\"", question.question));
                        }
                        if labels.len() > 1 && !question.multiple {
                            return Err(format!("\"{}\" takes one option", question.question));
                        }
                        labels
                            .iter()
                            .map(|label| {
                                question
                                    .options
                                    .iter()
                                    .find(|option| option.label.trim().eq_ignore_ascii_case(label))
                                    .map(|option| option.label.clone())
                                    .ok_or_else(|| {
                                        let options: Vec<&str> =
                                            question.options.iter().map(|option| option.label.as_str()).collect();
                                        format!(
                                            "\"{label}\" isn't an option of \"{}\": pick from {}",
                                            question.question,
                                            options.join(", ")
                                        )
                                    })
                            })
                            .collect::<Result<Vec<String>, String>>()
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                Reply::Prompt(PromptAnswer::Answers(answers))
            }
            (Self::Plan { approve: true }, _) => Reply::Prompt(PromptAnswer::Approve),
            (Self::Plan { approve: false }, _) => Reply::Prompt(PromptAnswer::KeepPlanning),
            (Self::Permit { allow }, _) => Reply::Permission(*allow),
            (Self::Answers(_), _) => unreachable!("the kinds match"),
        })
    }
}

fn asks_for(asks: Asks) -> &'static str {
    match asks {
        Asks::Answers => "answers",
        Asks::Plan => "a plan's approval",
        Asks::Permission => "permission",
    }
}

/// `request` in words, for whoever decides it: its questions with their
/// options, its plan, or the tool it asks to run and the tool's input.
pub fn describe(request: &PermissionRequest) -> String {
    let mut text = String::new();
    match &request.prompt {
        Some(Prompt::Questions { questions }) => {
            for (number, question) in questions.iter().enumerate() {
                let picks = if question.multiple { "pick any" } else { "pick one" };
                let header = question.header.trim();
                let about = if header.is_empty() { picks.to_owned() } else { format!("{header}; {picks}") };
                let _ = writeln!(text, "{}. {} ({about})", number + 1, question.question.trim());
                for option in &question.options {
                    let description = option.description.trim();
                    if description.is_empty() {
                        let _ = writeln!(text, "   - {}", option.label);
                    } else {
                        let _ = writeln!(text, "   - {}: {description}", option.label);
                    }
                }
            }
        }
        Some(Prompt::Plan { plan }) => {
            let _ = writeln!(text, "Its plan:\n\n{}", plan.trim());
        }
        None => {
            let summary = request.summary.trim();
            if summary.is_empty() {
                let _ = writeln!(text, "Run {}", request.tool);
            } else {
                let _ = writeln!(text, "Run {}: {summary}", request.tool);
            }
            let input = request.input.trim();
            if !input.is_empty() && input != "{}" {
                let input = match input.char_indices().nth(INPUT_MOST) {
                    Some((at, _)) => format!("{}…", &input[..at]),
                    None => input.to_owned(),
                };
                let _ = writeln!(text, "Input: {input}");
            }
        }
    }
    text.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Choice, Question, ToolKind};

    fn request(prompt: Option<Prompt>) -> PermissionRequest {
        PermissionRequest {
            id: "r1".into(),
            tool_call_id: None,
            tool: if prompt.is_some() { "AskUserQuestion".into() } else { "Bash".into() },
            kind: ToolKind::Run,
            summary: if prompt.is_some() { String::new() } else { "cargo test".into() },
            input: r#"{"command":"cargo test"}"#.into(),
            always: None,
            prompt,
        }
    }

    fn questions() -> Prompt {
        let choice = |label: &str| Choice { label: label.into(), description: format!("Pick {label}") };
        Prompt::Questions {
            questions: vec![
                Question {
                    question: "Which color?".into(),
                    header: "Color".into(),
                    options: vec![choice("Red"), choice("Blue")],
                    multiple: false,
                },
                Question {
                    question: "Which platforms?".into(),
                    header: String::new(),
                    options: vec![choice("Linux"), choice("macOS")],
                    multiple: true,
                },
            ],
        }
    }

    fn answers(picked: &[&[&str]]) -> Decision {
        Decision::Answers(picked.iter().map(|labels| labels.iter().map(|&label| label.to_owned()).collect()).collect())
    }

    #[test]
    fn answers_take_the_options_as_the_request_spells_them() {
        let asked = request(Some(questions()));
        assert_eq!(
            answers(&[&["blue"], &["Linux", " macos "]]).reply_to(&asked),
            Ok(Reply::Prompt(PromptAnswer::Answers(vec![vec!["Blue".into()], vec!["Linux".into(), "macOS".into()]])))
        );
        let refused = |decision: Decision| decision.reply_to(&asked).unwrap_err();
        assert_eq!(refused(answers(&[&["Red"]])), "It asks 2 questions: give an answer for each, in order");
        assert_eq!(refused(answers(&[&["Red", "Blue"], &["Linux"]])), "\"Which color?\" takes one option");
        assert_eq!(refused(answers(&[&[" "], &["Linux"]])), "Pick an option for \"Which color?\"");
        assert_eq!(
            refused(answers(&[&["Green"], &["Linux"]])),
            "\"Green\" isn't an option of \"Which color?\": pick from Red, Blue"
        );
        assert_eq!(refused(Decision::Permit { allow: true }), "It asks for answers, not permission");
    }

    #[test]
    fn plans_and_permissions_take_their_own_decisions() {
        let plan = request(Some(Prompt::Plan { plan: "1. Do it".into() }));
        assert_eq!(Decision::Plan { approve: true }.reply_to(&plan), Ok(Reply::Prompt(PromptAnswer::Approve)));
        let keep = Decision::Plan { approve: false }.reply_to(&plan).unwrap();
        assert_eq!((keep.clone(), keep.allows()), (Reply::Prompt(PromptAnswer::KeepPlanning), false));
        assert_eq!(answers(&[&["Red"]]).reply_to(&plan).unwrap_err(), "It asks for a plan's approval, not answers");
        let tool = request(None);
        assert_eq!(Decision::Permit { allow: false }.reply_to(&tool), Ok(Reply::Permission(false)));
        assert!(Decision::Permit { allow: true }.reply_to(&tool).unwrap().allows());
        assert_eq!(
            Decision::Plan { approve: true }.reply_to(&tool).unwrap_err(),
            "It asks for permission, not a plan's approval"
        );
    }

    #[test]
    fn requests_read_as_what_they_ask() {
        assert_eq!(
            describe(&request(Some(questions()))),
            "1. Which color? (Color; pick one)\n   - Red: Pick Red\n   - Blue: Pick Blue\n\
             2. Which platforms? (pick any)\n   - Linux: Pick Linux\n   - macOS: Pick macOS"
        );
        assert_eq!(describe(&request(Some(Prompt::Plan { plan: "1. Do it\n".into() }))), "Its plan:\n\n1. Do it");
        assert_eq!(describe(&request(None)), "Run Bash: cargo test\nInput: {\"command\":\"cargo test\"}");
    }
}
