//! Tickets and reviews are named by keys now, `AH-155` and `CR-9`, where
//! they were `t155` and `Review r9` (or `Review t12`, by the task id a review
//! had when reviews were tasks). This rewrites those names in the text Agent
//! Hub keeps and shows as its own, so it reads as new text does: tickets'
//! descriptions and outcomes, their comments, and what reviews say (their
//! summary and items, their threads' comments, their conversation's comments,
//! what reviewers said with their answers and when they were added), with
//! the `agent-hub://ticket/t155` and `agent-hub://review/r9` links in them.
//!
//! It rewrites a name only where the chat linked it before keys ([`OLD`],
//! kept here as it was), and only one that names a ticket or review there
//! is: not in code blocks or spans, paths, filenames, branches (a name joined
//! to more by a dash or a dot, `task-t12-fix`), other URLs or the text of a
//! link, nor another tracker's key (`WW-9512`). Conversations and
//! agents' transcripts are left as they were: the chat still links the old
//! names. Ids are kept as they were (`t155`, `r9`), so no row moves; only
//! text changes, locally, as no connector sends this text anywhere.
//!
//! The rows to look at are found by their text holding a `t` or `r` and a
//! digit (a scan of tasks, comments and reviews); those still holding one
//! that names nothing, or sits in code, are read again each start and left
//! as they are.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_data::data_migrations::{Run, Script};
use ar_data::{Action, Entity, Error, Refused, Tx};
use ar_tasks::data::HistoryEntry;
use ar_tasks::{CodeReview, ReviewId, Task, TaskId};

pub const SCRIPT: Script = Script { name: "2026_12_10_ticket_and_review_keys", run };

/// The tasks whose description or outcome may name one.
const TASKS: &str = "json_extract(body, '$.purpose') GLOB '*[tr][0-9]*' \
     OR json_extract(body, '$.outcome') GLOB '*[tr][0-9]*'";
/// The comments in tickets' history that may name one.
const COMMENTS: &str =
    "json_extract(body, '$.change.type') = 'comment' AND json_extract(body, '$.change.text') GLOB '*[tr][0-9]*'";
/// The reviews whose text may name one: [`review_texts`]'s fields.
const REVIEWS: &str = "EXISTS (SELECT 1 FROM json_tree(body, '$.request') \
     WHERE type = 'text' AND key IN ('summary', 'text', 'comment', 'note') AND atom GLOB '*[tr][0-9]*')";

/// The chat's references before keys, as it found them: URLs and paths whole
/// first (so a part of one names nothing), then `Review r3` (or `Review t71`,
/// `review:t13`), then a ticket's `t12`.
static OLD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
        \b[\w+.-]+://[^\s<>]+
        | [\w.-]*(?:/[\w./-]+)+
        | \b(?i:review)(?:[\t\x20]+|:)(?<review>[tr][0-9]+)\b
        | \b(?<ticket>t[0-9]+)\b
    ",
    )
    .expect("old chat reference regex")
});

/// A link of the app's own, as it wrote them before keys.
static OLD_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^agent-hub://(?<kind>ticket|review)/(?<id>[tr][0-9]+)(?:$|[^\w?#/+-])").expect("old internal link")
});

/// A row as it is, read in full so every field survives.
macro_rules! row {
    ($name:ident, $kind:expr, |$row:ident| $id:expr) => {
        #[derive(Deserialize, Serialize)]
        #[serde(transparent)]
        struct $name(Value);

        impl Entity for $name {
            const KIND: &'static str = $kind;

            fn id(&self) -> String {
                let $row = &self.0;
                $id
            }
        }
    };
}

row!(TaskRow, Task::KIND, |row| row["id"].as_str().unwrap_or_default().to_owned());
row!(EntryRow, HistoryEntry::KIND, |row| format!(
    "{}.{:08}",
    row["task"].as_str().unwrap_or_default(),
    row["n"].as_u64().unwrap_or_default()
));
row!(ReviewRow, CodeReview::KIND, |row| row["id"].as_str().unwrap_or_default().to_owned());

/// What the old names named: the tickets there are (in the trash too), and
/// each review by its id and by the task ids it had.
#[derive(Default)]
struct Names {
    tickets: HashSet<TaskId>,
    reviews: HashMap<String, ReviewId>,
}

impl Names {
    fn read(run: &Run<'_>) -> Result<Self, Error> {
        #[derive(Deserialize)]
        struct Named {
            id: String,
            #[serde(default)]
            request: Aliases,
        }
        #[derive(Default, Deserialize)]
        struct Aliases {
            #[serde(default)]
            aliases: Vec<String>,
        }
        let (tasks, reviews) = run.read(|read| Ok((read.all::<TaskRow>()?, read.all::<ReviewRow>()?)))?;
        let tickets = tasks.iter().filter_map(|row| row.0["id"].as_str()?.parse().ok()).collect();
        let mut names = Self { tickets, reviews: HashMap::new() };
        for row in reviews {
            let Ok(review) = serde_json::from_value::<Named>(row.0) else { continue };
            let Ok(id) = review.id.parse::<ReviewId>() else { continue };
            names.reviews.insert(id.key(), id);
            for alias in review.request.aliases {
                names.reviews.insert(alias, id);
            }
        }
        Ok(names)
    }

    /// The ticket `t12` names, as it's named now.
    fn ticket(&self, old: &str) -> Option<String> {
        let id: TaskId = old.parse().ok()?;
        self.tickets.contains(&id).then(|| id.to_string())
    }

    /// The review `r3` (or `t71`) names, as it's named now.
    fn review(&self, old: &str) -> Option<String> {
        self.reviews.get(old).map(ToString::to_string)
    }
}

/// `markdown` with the tickets and reviews it names as the chat linked them
/// before keys named as they are now; `None` when nothing changes.
fn rewrite(markdown: &str, names: &Names) -> Option<String> {
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<&str> = None;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|marker| trimmed.starts_with(marker));
        match (fence, marker) {
            (None, Some(marker)) => fence = Some(marker),
            (Some(open), Some(marker)) if open == marker => fence = None,
            (None, None) => {
                rewrite_line(&mut out, line, names);
                continue;
            }
            _ => {}
        }
        out.push_str(line);
    }
    (out != markdown).then_some(out)
}

/// One line outside code blocks, as the chat's linker read it: between
/// backticks is code; references in a link's text stay as they are.
fn rewrite_line(out: &mut String, line: &str, names: &Names) {
    let kept = existing_links(line);
    let parts: Vec<&str> = line.split('`').collect();
    let closed = parts.len() % 2 == 1;
    let mut offset = 0;
    for (index, part) in parts.iter().enumerate() {
        let at = offset;
        offset += part.len() + 1;
        if index > 0 {
            out.push('`');
        }
        let code = index % 2 == 1 && (closed || index + 1 < parts.len());
        if code {
            out.push_str(part);
            continue;
        }
        let mut last = 0;
        for capture in OLD.captures_iter(part) {
            let Some(whole) = capture.get(0) else { continue };
            // A name joined to more by a dash or a dot is part of a name of
            // something else, such as the branch `task-t12-fix`: the chat
            // linked it, but it stays.
            let joined = part[..whole.start()].ends_with(['-', '.']) || part[whole.end()..].starts_with('-');
            let free =
                !joined && !kept.iter().any(|kept| kept.start < at + whole.end() && at + whole.start() < kept.end);
            let renamed = if let Some(review) = capture.name("review") {
                // `Review r9` is `CR-9`, but a "code review r9" keeps its words.
                let words = part[..whole.start()].trim_end().to_lowercase().ends_with("code");
                let range = if words { review.range() } else { whole.range() };
                free.then(|| names.review(review.as_str())).flatten().map(|new| (range, new))
            } else if let Some(ticket) = capture.name("ticket") {
                // A reference alone can end a sentence, but t12.rs is a filename.
                let file =
                    part[whole.end()..].strip_prefix('.').is_some_and(|ext| ext.starts_with(char::is_alphanumeric));
                (free && !file).then(|| names.ticket(ticket.as_str())).flatten().map(|new| (whole.range(), new))
            } else {
                internal_link(whole.as_str(), names)
                    .map(|(range, new)| (whole.start() + range.start..whole.start() + range.end, new))
            };
            if let Some((range, new)) = renamed {
                out.push_str(&part[last..range.start]);
                out.push_str(&new);
                last = range.end;
            }
        }
        out.push_str(&part[last..]);
    }
}

/// Where in `url` an app's link names a ticket or review there is, and its name now.
fn internal_link(url: &str, names: &Names) -> Option<(Range<usize>, String)> {
    let capture = OLD_URL.captures(url)?;
    let id = capture.name("id")?;
    let new = match (&capture["kind"], id.as_str().starts_with('t')) {
        ("ticket", true) => names.ticket(id.as_str())?,
        ("review", _) => names.review(id.as_str())?,
        _ => return None,
    };
    Some((id.range(), new))
}

/// Where `line` has links already, as the chat's linker found them: `[text](target)` and `<scheme://…>`.
fn existing_links(line: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(middle) = line[from..].find("](").map(|at| from + at) {
        let start = line[..middle].rfind('[').unwrap_or(middle);
        let end = line[middle..].find(')').map_or(line.len(), |at| middle + at + 1);
        found.push(start..end);
        from = end.max(middle + 2);
    }
    from = 0;
    while let Some(start) = line[from..].find('<').map(|at| from + at) {
        let Some(end) = line[start..].find('>').map(|at| start + at + 1) else { break };
        if line[start..end].contains("://") {
            found.push(start..end);
        }
        from = end;
    }
    found
}

/// Rewrites the string at `value`, if it's one and changes; whether it did.
fn rewrite_value(value: &mut Value, names: &Names) -> bool {
    let Value::String(text) = value else { return false };
    match rewrite(text, names) {
        Some(new) => {
            *text = new;
            true
        }
        None => false,
    }
}

/// A review's text the chat links in: its summary, items, threads'
/// comments, conversation's comments, reviewers' notes and its answer.
fn review_texts(review: &mut Value) -> Vec<&mut Value> {
    let request = &mut review["request"];
    let Some(request) = request.as_object_mut() else { return Vec::new() };
    let mut texts = Vec::new();
    for (field, value) in request.iter_mut() {
        match field.as_str() {
            "summary" => texts.push(value),
            "items" => texts.extend(each(value).filter_map(|item| item.get_mut("text"))),
            "threads" => texts.extend(
                each(value)
                    .filter_map(|thread| thread.get_mut("comments"))
                    .flat_map(each)
                    .filter_map(|c| c.get_mut("text")),
            ),
            "timeline" => texts.extend(each(value).flat_map(|event| {
                let event = event.as_object_mut().into_iter().flatten();
                event.filter(|(key, _)| matches!(key.as_str(), "text" | "comment" | "note")).map(|(_, text)| text)
            })),
            "answer" => {
                let Some(answer) = value.as_object_mut() else { continue };
                for (field, value) in answer.iter_mut() {
                    match field.as_str() {
                        "comment" => texts.push(value),
                        "replies" | "line_comments" => {
                            texts.extend(each(value).filter_map(|said| said.get_mut("text")));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    texts
}

fn each(value: &mut Value) -> impl Iterator<Item = &mut Value> {
    value.as_array_mut().into_iter().flatten()
}

/// The rows whose text changes, rewritten.
#[derive(Default)]
struct Renamed {
    tasks: Vec<TaskRow>,
    comments: Vec<EntryRow>,
    reviews: Vec<ReviewRow>,
}

impl Renamed {
    fn len(&self) -> usize {
        self.tasks.len() + self.comments.len() + self.reviews.len()
    }
}

fn run(run: &mut Run<'_>) -> Result<usize, Error> {
    let (tasks, comments, reviews) = run.read(|read| {
        Ok((
            read.filter::<TaskRow>(TASKS, &[])?,
            read.filter::<EntryRow>(COMMENTS, &[])?,
            read.filter::<ReviewRow>(REVIEWS, &[])?,
        ))
    })?;
    if tasks.is_empty() && comments.is_empty() && reviews.is_empty() {
        return Ok(0);
    }
    let names = Names::read(run)?;
    let mut renamed = Renamed::default();
    for mut task in tasks {
        let purpose = task.0.get_mut("purpose").is_some_and(|text| rewrite_value(text, &names));
        if task.0.get_mut("outcome").is_some_and(|text| rewrite_value(text, &names)) || purpose {
            renamed.tasks.push(task);
        }
    }
    for mut entry in comments {
        if entry
            .0
            .get_mut("change")
            .and_then(|change| change.get_mut("text"))
            .is_some_and(|text| rewrite_value(text, &names))
        {
            renamed.comments.push(entry);
        }
    }
    for mut review in reviews {
        let mut changed = false;
        for text in review_texts(&mut review.0) {
            changed |= rewrite_value(text, &names);
        }
        if changed {
            renamed.reviews.push(review);
        }
    }
    let count = renamed.len();
    if count > 0 {
        run.apply(&Rename(renamed))?;
    }
    Ok(count)
}

struct Rename(Renamed);

impl Action for Rename {
    fn name(&self) -> &'static str {
        "tasks.ticket_and_review_keys"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        self.0.tasks.iter().for_each(|row| tx.put(row));
        self.0.comments.iter().for_each(|row| tx.put(row));
        self.0.reviews.iter().for_each(|row| tx.put(row));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ar_data::{Actor, Hub};
    use serde_json::json;

    use super::*;

    fn names() -> Names {
        Names {
            tickets: [TaskId(12), TaskId(155)].into(),
            reviews: [("r9".to_owned(), ReviewId(9)), ("t71".to_owned(), ReviewId(9)), ("r3".to_owned(), ReviewId(3))]
                .into(),
        }
    }

    #[test]
    fn renames_what_the_chat_linked_and_leaves_the_rest() {
        let names = names();
        let cases = [
            ("See t155 and Review r9.", "See AH-155 and CR-9."),
            ("review:t71, review r3 and t12: done", "CR-9, CR-3 and AH-12: done"),
            ("Code review t71 in the repo", "Code review CR-9 in the repo"),
            (
                "[the review](agent-hub://review/r9) and <agent-hub://ticket/t12>",
                "[the review](agent-hub://review/CR-9) and <agent-hub://ticket/AH-12>",
            ),
            ("[Review t71](agent-hub://review/t71)", "[Review t71](agent-hub://review/CR-9)"),
            // Nothing by that number, another tracker's key, a bare review number.
            ("t999, Review r99, WW-9512 and r9 stay", ""),
            // Code, paths, filenames, other URLs and links the app didn't write.
            ("`t155`, src/t155/a.rs, t155.rs, https://host/t155, agent-hub://ticket/t155?x", ""),
            ("```\nt155 Review r9\n```\nand t155", "```\nt155 Review r9\n```\nand AH-155"),
            // Branches and other names a ticket's is part of.
            ("on worktree-task-t155-fix, codex-t12, t12-old and v2.t12", ""),
            ("t12–t155, (t12) and t12's", "AH-12–AH-155, (AH-12) and AH-12's"),
            // An unclosed backtick opens nothing.
            ("a ` t12", "a ` AH-12"),
            // A former review's task id names no ticket.
            ("t71 and agent-hub://ticket/t71", ""),
            // Already renamed.
            ("AH-155 and CR-9", ""),
        ];
        for (old, new) in cases {
            let expected = (!new.is_empty()).then(|| new.to_owned());
            assert_eq!(rewrite(old, &names), expected, "{old}");
        }
    }

    struct Put(Vec<(&'static str, Value)>);

    impl Action for Put {
        fn name(&self) -> &'static str {
            "test.put"
        }

        fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
            for (kind, row) in &self.0 {
                match *kind {
                    "task" => tx.put(&TaskRow(row.clone())),
                    "task_entry" => tx.put(&EntryRow(row.clone())),
                    _ => tx.put(&ReviewRow(row.clone())),
                }
            }
            Ok(())
        }
    }

    fn task(id: &str, purpose: &str, outcome: Option<&str>) -> (&'static str, Value) {
        let mut task = json!({
            "id": id, "title": format!("Ticket {id}"), "purpose": purpose,
            "created_by": {"type": "operator"}, "created": 1, "updated": 2,
        });
        if let Some(outcome) = outcome {
            task["outcome"] = json!(outcome);
        }
        ("task", task)
    }

    #[test]
    fn renames_tickets_comments_and_reviews_once() {
        let hub = Hub::in_memory().unwrap();
        let review = json!({
            "id": "r1", "title": "Login fix", "on": {"type": "ticket", "ticket": "t1"}, "status": "open",
            "created_by": {"type": "operator"}, "created": 1, "updated": 2,
            "request": {
                "summary": "Fixes t1; see `t1` and src/t1/main.rs",
                "items": [{"type": "text", "text": "Like Review t40"}, {"type": "file", "path": "t1.rs"}],
                "threads": [{"id": 1, "path": "a.rs", "comments": [
                    {"by": {"type": "operator"}, "at": 3, "text": "Why not t2?"},
                    {"by": {"type": "operator"}, "at": 4, "text": "WW-9512 has it"}
                ]}],
                "timeline": [
                    {"at": 3, "by": {"type": "operator"}, "event": "comment", "text": "Done in review r1"},
                    {"at": 4, "by": {"type": "operator"}, "event": "submitted", "verdict": {"type": "approved"}, "comment": "t2 next"}
                ],
                "aliases": ["t40"],
                "answer": {"verdict": {"type": "approved"}, "comment": "Ship t1", "replies": [{"thread": 1, "text": "t2 then"}]}
            }
        });
        let rows = vec![
            task("t1", "Do it like t2 ([spec](agent-hub://ticket/t2)), as `t2` did.", Some("Merged; Review r1")),
            task("t2", "Nothing named, WW-9512 aside", None),
            task("t3", "After t9, which isn't one", None),
            (
                "task_entry",
                json!({"task": "t1", "n": 1, "at": 5, "actor": {"type": "operator"}, "change": {"type": "comment", "text": "Waits on t2"}}),
            ),
            (
                "task_entry",
                json!({"task": "t1", "n": 2, "at": 6, "actor": {"type": "operator"}, "change": {"type": "comment", "text": "In `t2`"}}),
            ),
            ("review", review),
        ];
        hub.apply(&Actor::App, &Put(rows)).unwrap();
        assert_eq!(super::super::run_one(&hub, SCRIPT), 3);
        assert_eq!(super::super::run_one(&hub, SCRIPT), 0, "once");

        let tasks = hub.read(ar_tasks::data::load).unwrap();
        let one = tasks.get(TaskId(1)).unwrap();
        assert_eq!(one.purpose, "Do it like AH-2 ([spec](agent-hub://ticket/AH-2)), as `t2` did.");
        assert_eq!(one.outcome.as_deref(), Some("Merged; CR-1"));
        assert_eq!(tasks.get(TaskId(2)).unwrap().purpose, "Nothing named, WW-9512 aside");
        assert_eq!(tasks.get(TaskId(3)).unwrap().purpose, "After t9, which isn't one");
        let comments: Vec<String> = hub
            .read(|read| ar_tasks::data::history(read, TaskId(1)))
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.change {
                ar_tasks::history::Change::Comment { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(comments, ["Waits on AH-2", "In `t2`"]);
        let review = tasks.review(ReviewId(1)).unwrap();
        let request = &review.request;
        assert_eq!(request.summary, "Fixes AH-1; see `t1` and src/t1/main.rs");
        assert_eq!(request.items[0], ar_tasks::model::ReviewItem::Text { text: "Like CR-1".into() });
        let said: Vec<&str> = request.threads[0].comments.iter().map(|comment| comment.text.as_str()).collect();
        assert_eq!(said, ["Why not AH-2?", "WW-9512 has it"]);
        let events = serde_json::to_value(&request.timeline).unwrap();
        assert_eq!((&events[0]["text"], &events[1]["comment"]), (&json!("Done in CR-1"), &json!("AH-2 next")));
        let answer = request.answer.as_ref().unwrap();
        assert_eq!((answer.comment.as_deref(), answer.replies[0].text.as_str()), (Some("Ship AH-1"), "AH-2 then"));
    }
}
