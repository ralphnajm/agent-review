//! What an agent taking over a thread starts with: the thread goes on in
//! place with another agent or model (its first one hit its usage limit,
//! say), in a new session that knows nothing of the conversation. The app
//! writes it this first message ([`continuation_prompt`]), which the
//! conversation doesn't show: what the thread is for, the conversation so far,
//! condensed, the plan, and the state of the folder it works in.
//!
//! It stays within a size ([`HANDOFF_CAP`]) however long the thread is: the
//! newest turns are kept whole, older ones shortened, the oldest left out.

use std::fmt::Write as _;

use crate::delivery::Origin;
use crate::transcript::{Item, Tool, ToolStatus};
use crate::{PlanStep, StepStatus};

/// How the first message of an agent taking over a thread begins.
pub const CONTINUATION: &str = "Agent Hub: you're continuing work that";

/// The most characters a continuation's first message has.
pub const HANDOFF_CAP: usize = 32_000;

/// The most of each part that isn't the conversation.
const TASK_MOST: usize = 8_000;
const PLAN_MOST: usize = 2_500;
const FOLDER_MOST: usize = 4_000;
/// The most of the conversation's first message, which says what the thread is about.
const FIRST_MOST: usize = 2_000;

const HEADING: &str = "## The conversation so far";
/// What stands for tool calls left out in a row, between messages that are kept.
const TOOLS_LEFT_OUT: &str = "[tool calls left out]";
/// What stands for the middle left out of a tool's result.
const MARK: &str = "\n[…]\n";

/// A thread, as the agent that carries it on needs to know it.
#[derive(Debug, Clone, Default)]
pub struct Continuation<'a> {
    /// Who worked on it until now, by name: "Codex".
    pub previous: &'a str,
    /// Why it goes on with another: "Codex reached its usage limit".
    pub reason: Option<&'a str>,
    /// What the thread's ticket asks for, if it works on one.
    pub task: Option<&'a str>,
    /// The conversation's items at hand, oldest first.
    pub items: &'a [Item],
    /// How many of the conversation's first items aren't among them.
    pub earlier: usize,
    /// The agent's plan for its work, as last set.
    pub plan: &'a [PlanStep],
    /// The folder the thread works in: where, its branch, what `git status`
    /// and a diff stat say.
    pub folder: Option<&'a str>,
}

/// How much of the conversation's entries is kept, by how far back they are:
/// while less than `until` percent of the conversation's room is used.
struct Tier {
    until: usize,
    /// The most of a message of the user's or the app's, and of the agent's.
    told: usize,
    said: usize,
    /// The most of a tool call's line and of its result; `None` leaves tool calls out.
    tool: Option<(usize, usize)>,
}

const TIERS: [Tier; 3] = [
    Tier { until: 55, told: 4_000, said: 4_000, tool: Some((400, 600)) },
    Tier { until: 85, told: 1_500, said: 700, tool: Some((160, 0)) },
    Tier { until: 100, told: 500, said: 200, tool: None },
];

/// One thing in the conversation worth telling.
enum Entry<'a> {
    /// What the user or the app told the agent.
    Told {
        who: &'static str,
        text: &'a str,
    },
    /// What the agent said, an error, or a notice.
    Said {
        who: &'a str,
        text: &'a str,
    },
    Tool(&'a Tool),
}

impl Entry<'_> {
    /// The entry as `tier` keeps it; `None` when it leaves it out.
    fn render(&self, tier: &Tier) -> Option<String> {
        match self {
            Self::Told { who, text } => Some(format!("{who}: {}", clip(text, tier.told))),
            Self::Said { who, text } => Some(format!("{who}: {}", clip(text, tier.said))),
            Self::Tool(tool) => {
                // What the agent asked the user, and what they answered, is kept as long as messages are.
                let asked = asked(tool);
                let Some((line, result)) = tier.tool else { return asked };
                let outcome = match tool.status {
                    ToolStatus::Failed => " (failed)",
                    ToolStatus::Denied => " (denied)",
                    ToolStatus::Interrupted | ToolStatus::Running | ToolStatus::Asking(_) | ToolStatus::Held(_) => {
                        " (cut short)"
                    }
                    ToolStatus::Done => "",
                };
                let what = if tool.summary.trim().is_empty() { tool.input.trim() } else { tool.summary.trim() };
                let mut text = format!("[tool] {}: {}{outcome}", tool.label(), clip(what, line));
                if let Some(output) = tool.output.as_deref().map(str::trim).filter(|output| !output.is_empty())
                    && result > 0
                {
                    let _ = write!(text, "\n  → {}", clip_middle(output, result).replace('\n', "\n    "));
                }
                if let Some(asked) = asked {
                    let _ = write!(text, "\n{asked}");
                }
                Some(text)
            }
        }
    }
}

/// The questions a tool call asked the user, with their answers.
fn asked(tool: &Tool) -> Option<String> {
    let asked = tool.asked.as_ref()?;
    let mut lines = Vec::new();
    for (index, question) in asked.questions.iter().enumerate() {
        let answer = asked.answers.as_ref().and_then(|answers| answers.get(index)).filter(|answer| !answer.is_empty());
        let answer = answer.map_or_else(
            || "not answered".to_owned(),
            |answer| {
                let mut parts: Vec<&str> = answer.picked.iter().map(String::as_str).collect();
                if !answer.typed.trim().is_empty() {
                    parts.push(answer.typed.trim());
                }
                clip(&parts.join("; "), 400)
            },
        );
        lines.push(format!("The agent asked: {} → the answer: {answer}", clip(&question.question, 300)));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The first message of the agent that carries a thread on, within `cap`
/// characters: older turns are shortened first, then left out.
pub fn continuation_prompt(thread: &Continuation<'_>, cap: usize) -> String {
    let previous = if thread.previous.trim().is_empty() { "another agent" } else { thread.previous.trim() };
    let mut head = format!(
        "{CONTINUATION} {previous} started; don't redo what's done; verify the current state first. \
         This thread goes on with you in place of {previous}"
    );
    match thread.reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        Some(reason) => {
            let _ = write!(head, " ({reason}).");
        }
        None => head.push('.'),
    }
    head.push_str(
        " You work in the same folder, on the same branch: what's done is there, uncommitted changes included, \
         so nothing needs applying or copying. The user sees neither this message nor the notes below, and isn't \
         waiting for an answer to them. Look at where things stand (the notes, then the folder itself), then \
         carry on from where the work stopped. If it was finished, or it waits on the user, say where things \
         stand in a few lines instead.",
    );
    let mut parts = vec![head];
    if let Some(task) = thread.task.map(str::trim).filter(|task| !task.is_empty()) {
        parts.push(format!("## What the thread is for\n\n{}", clip(task, TASK_MOST)));
    }
    if !thread.plan.is_empty() {
        let steps: Vec<String> = thread
            .plan
            .iter()
            .map(|step| match step.status {
                StepStatus::Done => format!("- [x] {}", step.text.trim()),
                StepStatus::InProgress => format!("- [ ] {} (in progress)", step.text.trim()),
                StepStatus::Pending => format!("- [ ] {}", step.text.trim()),
            })
            .collect();
        parts.push(format!("## The plan, as {previous} last set it\n\n{}", clip(&steps.join("\n"), PLAN_MOST)));
    }
    let folder = thread.folder.map(str::trim).filter(|folder| !folder.is_empty());
    let folder = folder.map(|folder| format!("## The folder you work in\n\n{}", clip(folder, FOLDER_MOST)));
    let close = "Carry on now.";
    // What the rest leaves is the conversation's room.
    let taken: usize = parts.iter().chain(&folder).map(|part| count(part) + 2).sum::<usize>() + count(close);
    let room = cap.saturating_sub(taken + count(HEADING) + 4);
    if let Some(conversation) = conversation(thread, previous, room) {
        parts.push(format!("{HEADING}\n\n{conversation}"));
    }
    parts.extend(folder);
    parts.push(close.to_owned());
    // The parts are each within their share; a cap smaller than them cuts the end.
    clip(&parts.join("\n\n"), cap)
}

/// The conversation's entries within `room` characters, newest kept best;
/// `None` when it has none or there's no room.
fn conversation(thread: &Continuation<'_>, previous: &str, room: usize) -> Option<String> {
    let entries = entries(thread.items, previous);
    if entries.is_empty() {
        return None;
    }
    // Room for the line that counts what's left out.
    let room = room.saturating_sub(64);
    let mut left_out = thread.earlier;
    let mut lines = Vec::new();
    let mut used = 0;
    // The first message says what the thread is about: it's kept whatever else isn't.
    let first = match entries.first() {
        Some(Entry::Told { who, text }) if thread.earlier == 0 && entries.len() > 1 => {
            let line = format!("{who}: {}", clip(text, FIRST_MOST.min(room / 4)));
            used += count(&line) + 2;
            Some(line)
        }
        _ => None,
    };
    let rest = &entries[usize::from(first.is_some())..];
    // Tool calls left out since the last entry kept: one line stands for them, with the next kept.
    let mut tools_left_out = 0;
    let mut full = false;
    for entry in rest.iter().rev() {
        let note = if tools_left_out > 0 { count(TOOLS_LEFT_OUT) + 2 } else { 0 };
        let fitting = TIERS.iter().filter(|tier| !full && used * 100 < tier.until * room).find_map(|tier| {
            let line = entry.render(tier)?;
            (used + note + count(&line) + 2 <= room).then_some(line)
        });
        match (fitting, entry) {
            (Some(line), _) => {
                if std::mem::take(&mut tools_left_out) > 0 {
                    lines.push(TOOLS_LEFT_OUT.to_owned());
                }
                used += note + count(&line) + 2;
                lines.push(line);
            }
            // A tool call an older turn has no room for: the messages around it may still fit.
            (None, Entry::Tool(_)) if !full => tools_left_out += 1,
            (None, _) => {
                full = true;
                left_out += 1;
            }
        }
    }
    // Those before the oldest entry kept are part of what's left out.
    left_out += tools_left_out;
    if left_out > 0 {
        lines.push(format!("[{left_out} earlier items of the conversation left out]"));
    }
    lines.extend(first);
    lines.reverse();
    (!lines.is_empty()).then(|| lines.join("\n\n"))
}

/// What's worth telling of `items`, oldest first. What an agent said is
/// under its name: `previous` since the thread last changed agents, and
/// whoever the conversation's marks name before that.
fn entries<'a>(items: &'a [Item], previous: &'a str) -> Vec<Entry<'a>> {
    let mut speaker = previous;
    let mut entries = Vec::new();
    for item in items.iter().rev() {
        match item {
            Item::User { origin: Origin::Handoff, .. } | Item::Thinking { .. } | Item::Compacted { .. } => {}
            Item::User { text, attachments, origin, .. } => {
                let who = match origin {
                    Origin::User => "User",
                    Origin::Review => "User (answering a review)",
                    Origin::ReviewRound => "Code review",
                    Origin::Task => "Agent Hub (the task)",
                    Origin::Worker => "Agent Hub (a worker's report)",
                    Origin::Thread => "Another thread",
                    Origin::App | Origin::Handoff => "Agent Hub",
                    Origin::Quiet => "User (in a review)",
                };
                if !text.trim().is_empty() {
                    entries.push(Entry::Told { who, text });
                } else if let Some(first) = attachments.first() {
                    entries.push(Entry::Told { who, text: first });
                }
            }
            Item::Agent { text, .. } if !text.trim().is_empty() => entries.push(Entry::Said { who: speaker, text }),
            Item::Agent { .. } => {}
            Item::Tool(tool) => entries.push(Entry::Tool(tool)),
            Item::Notice { text } => entries.push(Entry::Said { who: "Note", text }),
            Item::Error { text, .. } => entries.push(Entry::Said { who: "Error", text }),
            Item::FreshSession { continued: Some(continued), .. } => {
                entries.push(Entry::Said { who: "Note", text: "The thread went on with another agent here." });
                speaker = &continued.from;
            }
            Item::FreshSession { .. } => {
                entries.push(Entry::Said { who: "Note", text: "A fresh session started here." });
            }
        }
    }
    entries.reverse();
    entries
}

fn count(text: &str) -> usize {
    text.chars().count()
}

/// `text` trimmed, cut to `most` characters with a mark where it was cut.
fn clip(text: &str, most: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(most) {
        None => text.to_owned(),
        Some(_) if most == 0 => String::new(),
        Some(_) => {
            let kept: String = text.chars().take(most - 1).collect();
            format!("{}…", kept.trim_end())
        }
    }
}

/// `text` cut to `most` characters by leaving out its middle: a command's
/// result says most at its start and its end.
fn clip_middle(text: &str, most: usize) -> String {
    let text = text.trim();
    let length = count(text);
    if length <= most {
        return text.to_owned();
    }
    let Some(kept) = most.checked_sub(count(MARK)).filter(|kept| *kept >= 2) else { return clip(text, most) };
    let head = kept / 3;
    let tail = kept - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(length - tail).collect();
    format!("{}{MARK}{}", start.trim_end(), end.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{Asked, Continued};
    use crate::{Answer, Question, ToolKind};

    fn user(text: &str) -> Item {
        told(text, Origin::User)
    }

    fn told(text: &str, origin: Origin) -> Item {
        Item::User {
            text: text.into(),
            attachments: Vec::new(),
            images: Vec::new(),
            rewind: None,
            origin,
            cards: Vec::new(),
            at: None,
        }
    }

    fn agent(text: &str) -> Item {
        Item::Agent { text: text.into(), at: None }
    }

    fn tool(name: &str, summary: &str, output: &str, status: ToolStatus) -> Item {
        Item::Tool(Box::new(Tool {
            id: "t".into(),
            name: name.into(),
            kind: ToolKind::Run,
            summary: summary.into(),
            status,
            output: Some(output.into()),
            label: String::new(),
            server: None,
            input: String::new(),
            subagent: None,
            asked: None,
        }))
    }

    #[test]
    fn it_tells_the_next_agent_what_the_thread_is_and_where_it_stands() {
        let mut question = tool("AskUserQuestion", "Which database?", "", ToolStatus::Done);
        if let Item::Tool(tool) = &mut question {
            tool.asked = Some(Asked {
                questions: vec![Question {
                    question: "Which database?".into(),
                    header: "Database".into(),
                    options: Vec::new(),
                    multiple: false,
                }],
                answers: Some(vec![Answer::picked(["SQLite"])]),
            });
        }
        let items = [
            told("Task t45: Add an index", Origin::Task),
            Item::Thinking { text: "Let me see".into(), seconds: Some(2) },
            agent("I'll add the index, then the tests."),
            question,
            tool("Shell", "cargo test", "test result: FAILED. 1 failed", ToolStatus::Failed),
            agent("One test fails; fixing it."),
            user("Keep the old column too"),
            Item::Error { text: "Your workspace is out of credits.".into(), hint: None },
        ];
        let plan = [
            PlanStep { text: "Add the index".into(), status: StepStatus::Done },
            PlanStep { text: "Fix the failing test".into(), status: StepStatus::InProgress },
            PlanStep { text: "Update the docs".into(), status: StepStatus::Pending },
        ];
        let prompt = continuation_prompt(
            &Continuation {
                previous: "Codex",
                reason: Some("Codex reached its usage limit"),
                task: Some("t45: Add an index\n\nQueries on `tasks` are slow."),
                items: &items,
                earlier: 0,
                plan: &plan,
                folder: Some("/work/demo/.codex/worktrees/t45, on the branch codex-t45\n M src/db.rs | +12 -3"),
            },
            HANDOFF_CAP,
        );
        assert!(prompt.starts_with(
            "Agent Hub: you're continuing work that Codex started; don't redo what's done; verify the current \
             state first. This thread goes on with you in place of Codex (Codex reached its usage limit)."
        ));
        assert!(prompt.contains("The user sees neither this message"));
        // The ticket, the plan with what's done, the conversation and the folder, in that order.
        let places: Vec<usize> = [
            "## What the thread is for\n\nt45: Add an index\n\nQueries on `tasks` are slow.",
            "## The plan, as Codex last set it\n\n- [x] Add the index\n- [ ] Fix the failing test (in progress)\n- [ ] Update the docs",
            "## The conversation so far\n\nAgent Hub (the task): Task t45: Add an index\n\nCodex: I'll add the index, then the tests.",
            "The agent asked: Which database? → the answer: SQLite",
            "[tool] Shell: cargo test (failed)\n  → test result: FAILED. 1 failed",
            "Codex: One test fails; fixing it.\n\nUser: Keep the old column too\n\nError: Your workspace is out of credits.",
            "## The folder you work in\n\n/work/demo/.codex/worktrees/t45, on the branch codex-t45\n M src/db.rs | +12 -3",
            "Carry on now.",
        ]
        .iter()
        .map(|part| prompt.find(part).unwrap_or_else(|| panic!("{part:?} isn't in:\n{prompt}")))
        .collect();
        assert!(places.is_sorted(), "{places:?}");
        // What the agent thought isn't told.
        assert!(!prompt.contains("Let me see"));
    }

    #[test]
    fn a_thread_without_a_ticket_plan_or_folder_tells_only_its_conversation() {
        let items = [user("Fix the login"), agent("Looking.")];
        let thread = Continuation { previous: "Claude Code", items: &items, ..Continuation::default() };
        let prompt = continuation_prompt(&thread, HANDOFF_CAP);
        assert!(prompt.contains("in place of Claude Code. You work in the same folder"));
        assert!(prompt.contains("## The conversation so far\n\nUser: Fix the login\n\nClaude Code: Looking."));
        assert!(!prompt.contains("## What the thread is for"));
        assert!(!prompt.contains("## The plan"));
        assert!(!prompt.contains("## The folder"));
        // Nothing said yet: no conversation either.
        let empty = Continuation { previous: "Codex", ..Continuation::default() };
        assert!(!continuation_prompt(&empty, HANDOFF_CAP).contains("## The conversation"));
    }

    #[test]
    fn earlier_agents_are_named_by_the_conversations_marks() {
        let continued = Continued { with: "Claude Opus 5.5".into(), from: "Codex".into(), reason: None };
        let items = [
            user("Start"),
            agent("On it."),
            Item::FreshSession {
                bot: String::new(), handoff: Some("…".into()), at: None, continued: Some(continued)
            },
            agent("Carrying on."),
        ];
        let thread = Continuation { previous: "Claude Code", items: &items, ..Continuation::default() };
        let prompt = continuation_prompt(&thread, HANDOFF_CAP);
        assert!(prompt.contains("Codex: On it."));
        assert!(prompt.contains("Note: The thread went on with another agent here.\n\nClaude Code: Carrying on."));
    }

    #[test]
    fn a_long_thread_stays_within_the_cap_and_shortens_older_turns_first() {
        let mut items = vec![user(&format!("The first request. {}", "context ".repeat(600)))];
        for turn in 0..400 {
            items.push(user(&format!("Request {turn}: {}", "please ".repeat(80))));
            items.push(tool("Shell", &format!("make step-{turn}"), &"output line\n".repeat(200), ToolStatus::Done));
            items.push(agent(&format!("Reply {turn}: {}", "done that ".repeat(300))));
        }
        let task = "t9: A long ticket. ".repeat(2_000);
        let folder = " M file.rs | +1 -1\n".repeat(2_000);
        let plan: Vec<PlanStep> =
            (0..400).map(|step| PlanStep { text: format!("Step {step}"), status: StepStatus::Pending }).collect();
        let thread = Continuation {
            previous: "Codex",
            reason: Some("Codex reached its usage limit"),
            task: Some(&task),
            items: &items,
            earlier: 120,
            plan: &plan,
            folder: Some(&folder),
        };
        let prompt = continuation_prompt(&thread, HANDOFF_CAP);
        assert!(count(&prompt) <= HANDOFF_CAP, "{} characters", count(&prompt));
        // It uses the room it has, and still ends with every part.
        assert!(count(&prompt) > HANDOFF_CAP * 9 / 10);
        assert!(prompt.contains("## The folder you work in"));
        assert!(prompt.ends_with("Carry on now."));
        // The newest turn is whole, with its tool call and the ends of its result.
        let newest = format!("Agent: Reply 399: {}", "done that ".repeat(300).trim());
        assert!(prompt.contains(&newest.replace("Agent:", "Codex:")));
        assert!(prompt.contains(&format!("User: Request 399: {}", "please ".repeat(80).trim())));
        assert!(prompt.contains("[tool] Shell: make step-399\n  → output line"));
        assert!(prompt.contains("[…]"));
        // Older turns are cut shorter, the oldest kept only as a count.
        let reply = |turn: usize| {
            let start = prompt.find(&format!("Codex: Reply {turn}:"))?;
            Some(prompt[start..].split("\n\n").next().unwrap_or_default().chars().count())
        };
        let kept: Vec<(usize, usize)> = (0..400).filter_map(|turn| Some((turn, reply(turn)?))).collect();
        assert!(kept.len() > 3 && kept.len() < 400, "{} replies kept", kept.len());
        assert!(kept.windows(2).all(|pair| pair[0].1 <= pair[1].1), "older replies are no longer: {kept:?}");
        assert!(kept.first().unwrap().1 < kept.last().unwrap().1);
        // Tool calls go before the messages around them do.
        let oldest_kept = kept.first().unwrap().0;
        assert!(!prompt.contains(&format!("make step-{oldest_kept}\n")));
        assert!(prompt.contains("[tool calls left out]"));
        // Everything before the oldest reply kept is counted, with what wasn't at hand.
        let counted = prompt.split(" earlier items of the conversation left out]").next().unwrap();
        let counted: usize = counted.rsplit('[').next().unwrap().parse().expect("a count of what's left out");
        assert!(counted >= 120 + oldest_kept * 3, "{counted} left out, the oldest reply kept is {oldest_kept}");
        assert!(counted < 120 + items.len());
        // The thread's first message isn't at hand, so it can't lead.
        assert!(!prompt.contains("The first request."));

        // With the whole conversation at hand, its first message leads, shortened.
        let whole = Continuation { earlier: 0, ..thread.clone() };
        let prompt = continuation_prompt(&whole, HANDOFF_CAP);
        assert!(count(&prompt) <= HANDOFF_CAP);
        assert!(prompt.contains("## The conversation so far\n\nUser: The first request. context"));

        // Any cap holds, however small.
        for cap in [0, 50, 700, 3_000] {
            assert!(count(&continuation_prompt(&thread, cap)) <= cap, "cap {cap}");
        }
    }

    #[test]
    fn cut_text_says_so() {
        assert_eq!(clip("  hello  ", 10), "hello");
        assert_eq!(clip("hello world", 8), "hello w…");
        assert_eq!(clip("hello", 0), "");
        assert_eq!(clip_middle("short", 20), "short");
        let cut = clip_middle(&format!("start {} end", "x".repeat(100)), 30);
        assert!(cut.starts_with("start x") && cut.ends_with("x end") && cut.contains("[…]"));
        assert!(count(&cut) <= 30);
        assert_eq!(count(&clip_middle(&"é".repeat(50), 6)), 6);
    }
}
