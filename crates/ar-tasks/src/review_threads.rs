//! A review's comment threads through its updates (which stay where they
//! were, move with their lines, or are outdated), and the reviews from
//! before a ticket had one that stays open: each chain of follow-ups made
//! one review ([`merge_chains`]).

use std::collections::BTreeMap;

use crate::model::{
    Actor, CommentThread, LineComment, ReviewChange, ReviewEvent, ReviewFile, ReviewRequest, Status, Task, TaskId,
    TaskKind, ThreadComment, Verdict, WaitingOn,
};
use crate::tasks::Tasks;

/// Files as they are at a review's head, by path.
pub type Texts = BTreeMap<String, String>;

/// The paths that differ between what a review showed (`before`) and what it shows `now`.
pub fn changed_paths(before: &[ReviewFile], now: &[ReviewFile]) -> Vec<String> {
    let blob = |files: &[ReviewFile], path: &str| files.iter().find(|file| file.path == path).map(|f| f.blob.clone());
    let mut changed: Vec<String> = now
        .iter()
        .filter(|file| blob(before, &file.path).as_ref() != Some(&file.blob))
        .map(|f| f.path.clone())
        .collect();
    changed.extend(before.iter().filter(|file| blob(now, &file.path).is_none()).map(|file| file.path.clone()));
    changed
}

/// The least a thread's lines must say to be found again elsewhere in their
/// file: a lone brace is on many lines.
const FINDABLE: usize = 8;

/// Follows `thread` through an update of its review, which now shows
/// `files` (`texts` has them as they are, `changed` those that differ from
/// before): a thread whose lines are as they were stays (moved along, when
/// they're elsewhere in the file now), one whose lines changed is outdated.
/// Threads on a whole file or on the review never are.
pub(crate) fn follow(thread: &mut CommentThread, files: &[ReviewFile], texts: &Texts, changed: &[String]) {
    let (Some(path), Some(line)) = (thread.path.as_deref(), thread.line) else { return };
    if thread.outdated {
        return;
    }
    if thread.old_side {
        // A removed line stays removed while its file is part of the work.
        thread.outdated = !files.iter().any(|file| file.path == path);
        return;
    }
    let touched = changed.iter().any(|changed| changed == path);
    let (Some(text), Some(code)) = (texts.get(path), thread.code.as_deref()) else {
        // Without the lines it was written on, any change to the file may be to them.
        thread.outdated = touched;
        return;
    };
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let code: Vec<&str> = code.lines().map(str::trim_end).collect();
    let at = |start: usize| start + code.len() <= lines.len() && lines[start..start + code.len()] == code[..];
    let first = line.saturating_sub(1) as usize;
    if !code.is_empty() && at(first) {
        return;
    }
    let findable =
        code.iter().map(|line| line.chars().filter(|c| !c.is_whitespace()).count()).sum::<usize>() >= FINDABLE;
    let moved = findable
        .then(|| (0..lines.len()).filter(|start| at(*start)).min_by_key(|start| start.abs_diff(first)))
        .flatten();
    match moved.and_then(|start| u32::try_from(start + 1).ok()) {
        Some(start) => {
            thread.end_line = thread.end_line.map(|end| start + end.saturating_sub(line));
            thread.line = Some(start);
        }
        None => thread.outdated = true,
    }
}

/// What [`merge_chains`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainsMerged {
    /// The reviews rewritten: each chain's newest, and those that were alone.
    pub kept: Vec<TaskId>,
    /// The follow-ups made part of another review: (theirs, the review they're part of).
    pub removed: Vec<(TaskId, TaskId)>,
}

/// Whether `task` is a review as they were kept before they stayed open
/// through updates: it has no timeline.
pub fn is_legacy(task: &Task) -> bool {
    task.review_request().is_some_and(|request| request.timeline.is_empty())
}

/// Makes each chain of follow-up reviews one review, as a ticket has now:
/// the newest keeps its id (so what's open, drafted or waited on stays
/// reachable) and the older ones' ids open it; their comments become
/// threads (resolved where a later round showed they were dealt with,
/// outdated otherwise), their answers and follow-ups its timeline. A review
/// that ended with changes requested is open again, waiting on its author,
/// while its ticket is. Reviews that were alone get their thread and
/// timeline the same way. Safe to run again: it leaves nothing to rewrite.
pub fn merge_chains(tasks: &mut Tasks) -> ChainsMerged {
    let legacy: Vec<Task> = tasks.records().filter(|task| is_legacy(task)).cloned().collect();
    let mut merged = ChainsMerged::default();
    for chain in chains(&legacy) {
        let Some(newest) = chain.last() else { continue };
        let ticket_open = newest.parent.and_then(|parent| tasks.get(parent)).is_some_and(Task::is_open);
        let review = merge(&chain, ticket_open);
        merged.kept.push(review.id);
        for old in &chain[..chain.len() - 1] {
            merged.removed.push((old.id, review.id));
            tasks.records_mut().remove(&old.id);
        }
        tasks.records_mut().insert(review.id, review);
    }
    // What named a removed follow-up names the review it's part of.
    let part_of: BTreeMap<TaskId, TaskId> = merged.removed.iter().copied().collect();
    for task in tasks.records_mut().values_mut() {
        if let Some(kept) = task.parent.and_then(|parent| part_of.get(&parent)) {
            task.parent = Some(*kept);
        }
        if task.blocked_by.iter().any(|by| part_of.contains_key(by)) {
            let mut waits: Vec<TaskId> = Vec::new();
            for by in &task.blocked_by {
                let by = part_of.get(by).copied().unwrap_or(*by);
                if by != task.id && !waits.contains(&by) {
                    waits.push(by);
                }
            }
            task.blocked_by = waits;
        }
    }
    merged
}

/// `reviews` as chains, each oldest first: a review follows the one it
/// names as its previous, or the one before it on its ticket when that was
/// still open or ended with changes requested. Deleted reviews stay alone.
fn chains(reviews: &[Task]) -> Vec<Vec<Task>> {
    // Each review's chain, by the index of the chain's oldest.
    let mut chain_of: Vec<usize> = (0..reviews.len()).collect();
    let goes_on = |task: &Task| {
        let changes = task.review_request().and_then(|request| request.answer.as_ref());
        task.is_open() || changes.is_some_and(|answer| answer.verdict == Verdict::ChangesRequested)
    };
    for (index, review) in reviews.iter().enumerate() {
        if review.deleted {
            continue;
        }
        let previous = review.review_request().and_then(|request| request.previous);
        let named = previous.and_then(|previous| reviews[..index].iter().rposition(|r| r.id == previous && !r.deleted));
        let before = || {
            let on_ticket = |other: &Task| !other.deleted && other.parent.is_some() && other.parent == review.parent;
            reviews[..index].iter().rposition(on_ticket).filter(|before| goes_on(&reviews[*before]))
        };
        if let Some(earlier) = named.or_else(before) {
            chain_of[index] = chain_of[earlier];
        }
    }
    let mut chains: BTreeMap<usize, Vec<Task>> = BTreeMap::new();
    for (index, review) in reviews.iter().enumerate() {
        chains.entry(chain_of[index]).or_default().push(review.clone());
    }
    chains.into_values().collect()
}

/// The one review `chain` (oldest first, never empty) becomes.
fn merge(chain: &[Task], ticket_open: bool) -> Task {
    let (oldest, newest) = (&chain[0], &chain[chain.len() - 1]);
    let mut review = newest.clone();
    let request_of = |task: &Task| task.review_request().cloned().unwrap_or_default();
    let last = request_of(newest);
    let mut request = ReviewRequest {
        summary: request_of(oldest).summary,
        items: last.items.clone(),
        choices: last.choices.clone(),
        completes_parent: last.completes_parent,
        aliases: chain[..chain.len() - 1].iter().map(|task| task.id).collect(),
        ..ReviewRequest::default()
    };
    // The round each thread was started in, to tell what later rounds made of it.
    let mut started_in: Vec<(u64, usize, LineComment)> = Vec::new();
    for (round, task) in chain.iter().enumerate() {
        let asked = request_of(task);
        let what = if round == 0 {
            ReviewChange::Requested
        } else {
            let summary = Some(asked.summary.trim().to_owned()).filter(|summary| !summary.is_empty());
            ReviewChange::Updated { summary, changed: Vec::new() }
        };
        request.timeline.push(ReviewEvent { at: task.created, by: task.created_by.clone(), what });
        let reviewer = task.assignee.actor().unwrap_or(Actor::Operator);
        if let Some(answer) = &asked.answer {
            let said =
                |text: &str| vec![ThreadComment { by: reviewer.clone(), at: task.updated, text: text.to_owned() }];
            let mut threads = Vec::new();
            let comment = answer.comment.as_deref().map(str::trim).filter(|comment| !comment.is_empty());
            let closing = comment.filter(|_| answer.verdict.ends()).map(str::to_owned);
            if let Some(comment) = comment.filter(|_| !answer.verdict.ends()) {
                let id = request.next_thread();
                threads.push(id);
                request.threads.push(CommentThread {
                    id,
                    path: None,
                    line: None,
                    end_line: None,
                    old_side: false,
                    code: None,
                    comments: said(comment),
                    // What was said on the whole of an earlier round was about that round.
                    resolved: round + 1 < chain.len(),
                    outdated: false,
                });
            }
            // Comments carried over from an earlier round have their thread already.
            for comment in answer.line_comments.iter().filter(|comment| comment.from.is_none()) {
                let id = request.next_thread();
                threads.push(id);
                started_in.push((id, round, comment.clone()));
                request.threads.push(CommentThread {
                    id,
                    path: Some(comment.path.clone()),
                    line: comment.line,
                    end_line: comment.end_line.filter(|end| Some(*end) != comment.line),
                    old_side: comment.old_side,
                    code: comment.code.clone(),
                    comments: said(&comment.text),
                    resolved: false,
                    outdated: false,
                });
            }
            let what = ReviewChange::Submitted { verdict: answer.verdict.clone(), comment: closing, threads };
            request.timeline.push(ReviewEvent { at: task.updated, by: reviewer, what });
        } else if task.status == Status::Cancelled && round + 1 == chain.len() {
            request.timeline.push(ReviewEvent { at: task.updated, by: Actor::App, what: ReviewChange::Cancelled });
        }
    }
    for (id, round, comment) in started_in {
        let later = chain[round + 1..].iter().filter_map(|task| task.review_request()?.answer.as_ref()).next_back();
        let still_open = |answer: &crate::model::ReviewAnswer| {
            answer.verdict != Verdict::Approved
                && answer.line_comments.iter().any(|carried| {
                    carried.from == Some(chain[round].id)
                        && (carried.path.as_str(), carried.line, carried.text.as_str())
                            == (comment.path.as_str(), comment.line, comment.text.as_str())
                })
        };
        let Some(thread) = request.threads.iter_mut().find(|thread| thread.id == id) else { continue };
        match later {
            Some(answer) if !still_open(answer) => thread.resolved = true,
            // Still open, or never looked at again: the work changed since it was written.
            _ => thread.outdated = round + 1 < chain.len(),
        }
    }
    // How it ended, as its newest round did.
    request.answer = last.answer.map(|answer| crate::model::ReviewAnswer { line_comments: Vec::new(), ..answer });
    let changes_requested = request.answer.as_ref().is_some_and(|answer| answer.verdict == Verdict::ChangesRequested);
    if review.status == Status::Done && changes_requested && ticket_open && !review.deleted {
        // Changes were requested and the work goes on: the review does too.
        review.status = Status::ToDo;
        request.answer = None;
        request.waiting_on = WaitingOn::Author;
    }
    review.title.clone_from(&oldest.title);
    review.created = oldest.created;
    review.kind = TaskKind::Review(request);
    review
}
